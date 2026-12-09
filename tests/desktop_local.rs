//! Scratch-runtime verification for the desktop's managed local server
//! (`workbench::desktop_local`): a real `workbench serve` child started,
//! authenticated, and stopped by the module, and an externally started
//! server that is adopted rather than owned.

#![cfg(feature = "desktop")]

use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::Result;
use reqwest::Url;
use workbench::desktop_local::{
    LocalServerConfig, LocalStartOutcome, ManagedLocalServer, loopback_http_origin, probe_ready,
};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

fn origin_for(port: u16) -> Url {
    loopback_http_origin(&format!("http://127.0.0.1:{port}")).expect("loopback origin")
}

/// An externally spawned server (the way a user runs `workbench serve`
/// today); killed and reaped when the guard drops.
struct ExternalServer(Child);

impl Drop for ExternalServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_ready(origin: &Url) {
    for _ in 0..200 {
        if probe_ready(origin) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("server at {origin} did not become ready");
}

#[tokio::test]
async fn managed_local_server_starts_connects_with_token_and_stops() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let data_dir = dir.path().join("data");
    let origin = origin_for(free_port());
    let config = LocalServerConfig::new(
        Some(PathBuf::from(env!("CARGO_BIN_EXE_workbench"))),
        data_dir.clone(),
        &origin,
    )
    .map_err(anyhow::Error::msg)?;

    let mut server = match ManagedLocalServer::start_with_timeout(&config, Duration::from_secs(30))
        .map_err(anyhow::Error::msg)?
    {
        LocalStartOutcome::Managed(server) => server,
        LocalStartOutcome::External { .. } => panic!("nothing was listening to adopt"),
    };
    assert!(server.is_running());
    assert_eq!(server.origin(), &origin);

    // Existing token contract: the server created the 32-byte hex token
    // file in its data dir; the desktop reads it from there.
    let token_path = data_dir.join("access-token");
    let token = std::fs::read_to_string(&token_path)?;
    let token = token.trim();
    assert_eq!(token.len(), 64, "token file holds a 32-byte hex token");
    assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    // Unauthenticated API access is refused by the token-protected
    // managed server...
    let denied = client.get(origin.join("/api/v1/projects")?).send().await?;
    assert_eq!(denied.status(), reqwest::StatusCode::UNAUTHORIZED);
    // ...and the bearer token from the data dir connects.
    let projects: serde_json::Value = client
        .get(origin.join("/api/v1/projects")?)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(projects, serde_json::json!([]));

    let note = server.stop().map_err(anyhow::Error::msg)?;
    assert!(note.contains("stopped"), "{note}");
    assert!(!probe_ready(&origin), "stopped server must not answer");
    // Stopping again is a no-op, not an error or a stray signal.
    let again = server.stop().map_err(anyhow::Error::msg)?;
    assert!(again.contains("already stopped"), "{again}");
    Ok(())
}

#[tokio::test]
async fn managed_start_adopts_an_external_server_without_owning_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let external_data = dir.path().join("external-data");
    let managed_data = dir.path().join("managed-data");
    let origin = origin_for(free_port());

    let listen = origin.authority().to_string();
    let mut external = ExternalServer(
        Command::new(env!("CARGO_BIN_EXE_workbench"))
            .arg("--data-dir")
            .arg(&external_data)
            .args(["serve", "--listen", listen.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?,
    );
    wait_ready(&origin).await;

    let config = LocalServerConfig::new(
        Some(PathBuf::from(env!("CARGO_BIN_EXE_workbench"))),
        managed_data.clone(),
        &origin,
    )
    .map_err(anyhow::Error::msg)?;
    match ManagedLocalServer::start_with_timeout(&config, Duration::from_secs(5))
        .map_err(anyhow::Error::msg)?
    {
        LocalStartOutcome::External { origin: adopted } => {
            assert_eq!(adopted, origin);
        }
        LocalStartOutcome::Managed(_) => panic!("must not spawn over an external server"),
    }
    // No managed data dir was created and the external process is
    // untouched (still running, still answering).
    assert!(!managed_data.exists(), "adoption must not spawn anything");
    assert!(
        external.0.try_wait()?.is_none(),
        "external server must still be running"
    );
    assert!(probe_ready(&origin));
    Ok(())
}
