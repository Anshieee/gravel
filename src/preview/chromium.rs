use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use axum::body::Bytes;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
};

const MAX_REPLY: usize = 48 * 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

/// One Chromium browser process. Tabs opened on a persistent profile share
/// a core (one process per profile, upstream's model); ephemeral tabs own
/// a private core. CDP calls are serialized through the core lock.
pub(super) struct BrowserCore {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    request_id: u64,
}

/// A tab's handle onto a browser core: one target/session.
pub(super) struct Chromium {
    core: Arc<Mutex<BrowserCore>>,
    session: String,
    target_id: String,
    /// True only for ephemeral private processes: closing the tab closes
    /// the browser. Shared-profile handles close just their target; the
    /// profile owner closes the browser when the last tab goes away.
    owns: bool,
    _profile: Option<TempDir>,
}

impl BrowserCore {
    async fn call(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<Value> {
        self.request_id += 1;
        let id = self.request_id;
        let mut message = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session
            && !method.starts_with("Browser.")
        {
            message["sessionId"] = json!(session);
        }
        let mut message = serde_json::to_vec(&message)?;
        message.push(0);
        let response = tokio::time::timeout(COMMAND_TIMEOUT, self.exchange(id, session, &message)).await;
        match response {
            Ok(result) => result,
            Err(_) => {
                let _ = self.child.kill().await;
                Err(anyhow!("Chromium did not respond to {method}"))
            }
        }
    }

    async fn exchange(&mut self, id: u64, session: Option<&str>, message: &[u8]) -> Result<Value> {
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
                        "id": self.request_id, "sessionId": session,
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

    async fn shutdown(&mut self) {
        // Graceful close must have time to flush profile state (cookies,
        // storage) to disk; killing mid-shutdown loses it.
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            self.call(None, "Browser.close", json!({})),
        )
        .await;
        if tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

/// Shut down a shared browser core (last profile tab closed / cleared).
pub(super) async fn shutdown_core(core: &Arc<Mutex<BrowserCore>>) {
    let mut core = core.lock().await;
    core.shutdown().await;
}

#[cfg(unix)]
async fn launch_process(user_data_dir: &Path) -> Result<(Arc<Mutex<BrowserCore>>, String, String)> {
    let binary = crate::browser::browser_binary()?;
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
        .arg(format!("--user-data-dir={}", user_data_dir.display()))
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
    let core = Arc::new(Mutex::new(BrowserCore {
        child,
        input,
        output: BufReader::new(output),
        request_id: 0,
    }));
    let (target_id, session) = attach_first_target(&core).await?;
    Ok((core, target_id, session))
}

#[cfg(unix)]
async fn attach_to_target(core: &Arc<Mutex<BrowserCore>>, target_id: &str) -> Result<String> {
    let attached = {
        let mut core = core.lock().await;
        core.call(
            None,
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )
        .await?
    };
    let session = attached["sessionId"]
        .as_str()
        .context("Chromium session missing")?
        .to_string();
    let mut handle = Chromium {
        core: Arc::clone(core),
        session: session.clone(),
        target_id: target_id.to_string(),
        owns: false,
        _profile: None,
    };
    handle.call("Page.enable", json!({})).await?;
    handle
        .call("Browser.setDownloadBehavior", json!({"behavior":"deny"}))
        .await?;
    // Let the remote page's clipboard APIs work without a native prompt;
    // the harness only exposes them to a controlling viewer.
    let _ = handle
        .call("Browser.grantPermissions", json!({"permissions":["clipboardReadWrite","clipboardSanitizedWrite"]}))
        .await;
    Ok(session)
}

#[cfg(unix)]
async fn attach_first_target(core: &Arc<Mutex<BrowserCore>>) -> Result<(String, String)> {
    let targets = {
        let mut core = core.lock().await;
        core.call(None, "Target.getTargets", json!({}))
            .await
            .context("Chromium did not start with an accessible sandbox and profile")?
    };
    let target = targets["targetInfos"]
        .as_array()
        .and_then(|targets| targets.iter().find(|target| target["type"] == "page"))
        .and_then(|target| target["targetId"].as_str())
        .context("Chromium did not create a page")?
        .to_string();
    let session = attach_to_target(core, &target).await?;
    Ok((target, session))
}

impl Chromium {
    /// Launch a private ephemeral browser (fresh temp profile).
    #[cfg(unix)]
    pub(super) async fn launch() -> Result<Self> {
        let binary = crate::browser::browser_binary()?;
        let profile = tempfile::Builder::new()
            .prefix("workbench-browser-")
            .tempdir_in(crate::browser::capture_temp_parent(&binary))?;
        let (core, target_id, session) = launch_process(profile.path()).await?;
        Ok(Self {
            core,
            session,
            target_id,
            owns: true,
            _profile: Some(profile),
        })
    }

    /// Launch the browser process owning a persistent profile directory;
    /// further tabs attach to the returned core.
    #[cfg(unix)]
    pub(super) async fn launch_persistent(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating browser profile directory {}", dir.display()))?;
        let (core, target_id, session) = launch_process(dir).await?;
        Ok(Self {
            core,
            session,
            target_id,
            owns: false,
            _profile: None,
        })
    }

    /// Open a new target on an existing profile browser core.
    #[cfg(unix)]
    pub(super) async fn attach(core: Arc<Mutex<BrowserCore>>) -> Result<Self> {
        let created = {
            let mut core = core.lock().await;
            core.call(None, "Target.createTarget", json!({ "url": "about:blank" }))
                .await?
        };
        let target_id = created["targetId"]
            .as_str()
            .context("Chromium did not create a target")?
            .to_string();
        let session = attach_to_target(&core, &target_id).await?;
        Ok(Self {
            core,
            session,
            target_id,
            owns: false,
            _profile: None,
        })
    }

    #[cfg(not(unix))]
    pub(super) async fn launch() -> Result<Self> {
        Err(anyhow!("Interactive Chromium requires a Unix host"))
    }

    #[cfg(not(unix))]
    pub(super) async fn launch_persistent(_dir: &Path) -> Result<Self> {
        Err(anyhow!("Interactive Chromium requires a Unix host"))
    }

    #[cfg(not(unix))]
    pub(super) async fn attach(_core: Arc<Mutex<BrowserCore>>) -> Result<Self> {
        Err(anyhow!("Interactive Chromium requires a Unix host"))
    }

    pub(super) fn core_handle(&self) -> Arc<Mutex<BrowserCore>> {
        Arc::clone(&self.core)
    }

    pub(super) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut core = self.core.lock().await;
        core.call(Some(&self.session), method, params).await
    }

    pub(super) async fn resize(&mut self, width: u32, height: u32, zoom: f64) -> Result<()> {
        // Upstream: layout viewport is the setting size; zoom rides the
        // device scale factor at 2x per zoom step.
        self.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width.max(1),
                "height": height.max(1),
                "deviceScaleFactor": zoom * 2.0,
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
        if self.owns {
            let mut core = self.core.lock().await;
            core.shutdown().await;
        } else {
            let target_id = self.target_id.clone();
            let mut core = self.core.lock().await;
            let _ = core
                .call(None, "Target.closeTarget", json!({ "targetId": target_id }))
                .await;
        }
    }
}

pub(super) type BrowserCoreHandle = Arc<Mutex<BrowserCore>>;
