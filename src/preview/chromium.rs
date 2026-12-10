use std::{process::Stdio, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

const MAX_REPLY: usize = 48 * 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

pub(super) struct Chromium {
    // Dropping the process closes both pipes and tears down the isolated profile.
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    _profile: TempDir,
    request_id: u64,
    session: Option<String>,
}

impl Chromium {
    #[cfg(unix)]
    pub(super) async fn launch() -> Result<Self> {
        let binary = crate::browser::browser_binary()?;
        let profile = tempfile::Builder::new()
            .prefix("workbench-browser-")
            .tempdir_in(crate::browser::capture_temp_parent(&binary))?;
        let mut command = Command::new(binary);
        command
            .args([
                "--headless=new",
                "--remote-debugging-pipe",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-dev-shm-usage",
                "--disable-background-networking",
                "--disable-extensions",
                "--disable-sync",
                "--mute-audio",
            ])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg("about:blank")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // Chromium's private DevTools transport reads fd 3 and writes fd 4.
        // std has already installed the child side of the pipes as stdin/stdout.
        unsafe {
            command.pre_exec(|| {
                if libc::dup2(libc::STDIN_FILENO, 3) < 0 || libc::dup2(libc::STDOUT_FILENO, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = command
            .spawn()
            .context("Could not launch headless Chromium")?;
        let input = child.stdin.take().context("Chromium stdin pipe missing")?;
        let output = child
            .stdout
            .take()
            .context("Chromium stdout pipe missing")?;
        let mut browser = Self {
            child,
            input,
            output: BufReader::new(output),
            _profile: profile,
            request_id: 0,
            session: None,
        };
        let targets = browser
            .call("Target.getTargets", json!({}))
            .await
            .context("Chromium did not start with an accessible sandbox and profile")?;
        let target = targets["targetInfos"]
            .as_array()
            .and_then(|targets| targets.iter().find(|target| target["type"] == "page"))
            .and_then(|target| target["targetId"].as_str())
            .context("Chromium did not create a page")?;
        let attached = browser
            .call(
                "Target.attachToTarget",
                json!({
                    "targetId": target, "flatten": true
                }),
            )
            .await?;
        browser.session = Some(
            attached["sessionId"]
                .as_str()
                .context("Chromium session missing")?
                .into(),
        );
        browser.call("Page.enable", json!({})).await?;
        browser
            .call("Browser.setDownloadBehavior", json!({"behavior":"deny"}))
            .await?;
        // Let the remote page's clipboard APIs work without a native prompt;
        // the harness only exposes them to a controlling viewer.
        let _ = browser
            .call(
                "Browser.grantPermissions",
                json!({"permissions":["clipboardReadWrite","clipboardSanitizedWrite"]}),
            )
            .await;
        Ok(browser)
    }

    #[cfg(not(unix))]
    pub(super) async fn launch() -> Result<Self> {
        Err(anyhow!("Interactive Chromium requires a Unix host"))
    }

    pub(super) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_id += 1;
        let id = self.request_id;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = &self.session
            && !method.starts_with("Browser.")
        {
            message["sessionId"] = json!(session);
        }
        let mut message = serde_json::to_vec(&message)?;
        message.push(0);
        let response = tokio::time::timeout(COMMAND_TIMEOUT, self.exchange(id, &message)).await;
        match response {
            Ok(result) => result,
            Err(_) => {
                let _ = self.child.kill().await;
                Err(anyhow!("Chromium did not respond to {method}"))
            }
        }
    }

    async fn exchange(&mut self, id: u64, message: &[u8]) -> Result<Value> {
        self.input
            .write_all(message)
            .await
            .context("Chromium closed its command pipe")?;
        let mut reply = Vec::new();
        loop {
            let chunk = self
                .output
                .fill_buf()
                .await
                .context("Chromium closed its reply pipe")?;
            ensure!(!chunk.is_empty(), "Chromium exited");
            let end = chunk.iter().position(|byte| *byte == 0);
            let length = end.unwrap_or(chunk.len());
            ensure!(
                reply.len() + length <= MAX_REPLY,
                "Chromium reply exceeded the size limit"
            );
            reply.extend_from_slice(&chunk[..length]);
            self.output.consume(length + usize::from(end.is_some()));
            if end.is_none() {
                continue;
            }
            let value: Value = serde_json::from_slice(&reply)?;
            reply.clear();
            // Chromium sends events as well as responses on this pipe.
            if value["id"].as_u64() != Some(id) {
                if value["method"] == "Page.javascriptDialogOpening" {
                    self.request_id += 1;
                    let mut dismiss = serde_json::to_vec(&json!({
                        "id": self.request_id, "sessionId": self.session,
                        "method": "Page.handleJavaScriptDialog", "params": {"accept":false}
                    }))?;
                    dismiss.push(0);
                    self.input.write_all(&dismiss).await?;
                }
                continue;
            }
            ensure!(
                value.get("error").is_none(),
                "{}",
                value["error"]["message"]
            );
            return Ok(value["result"].clone());
        }
    }

    pub(super) async fn resize(&mut self, width: u32, height: u32, zoom: f64) -> Result<()> {
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": ((f64::from(width) / zoom).round() as u32).max(1),
                "height": ((f64::from(height) / zoom).round() as u32).max(1),
                "deviceScaleFactor": zoom,
                "mobile": false
            }),
        )
        .await?;
        Ok(())
    }

    pub(super) async fn color_scheme(&mut self, scheme: &str) -> Result<()> {
        let features = if scheme == "system" {
            json!([])
        } else {
            json!([{ "name":"prefers-color-scheme", "value":scheme }])
        };
        self.call("Emulation.setEmulatedMedia", json!({"features":features}))
            .await?;
        Ok(())
    }

    pub(super) async fn frame(&mut self) -> Result<Bytes> {
        let reply = self
            .call(
                "Page.captureScreenshot",
                json!({
                    "format":"jpeg", "quality":70, "captureBeyondViewport":false
                }),
            )
            .await?;
        let encoded = reply["data"]
            .as_str()
            .context("Chromium returned no frame")?;
        Ok(Bytes::from(STANDARD.decode(encoded)?))
    }

    pub(super) async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(
            Duration::from_millis(750),
            self.call("Browser.close", json!({})),
        )
        .await;
        if tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}
