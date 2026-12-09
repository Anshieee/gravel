//! Isolated, local-only HTML preview capture using an installed headless
//! Chrome/Chromium binary, launched explicitly by each public call.
//!
//! Security boundary:
//! - The only input is in-memory HTML bytes supplied by the caller. There is
//!   no API that accepts a URL, navigates to a remote target, or automates an
//!   arbitrary page.
//! - The document is written to a fresh temporary directory together with a
//!   fresh `--user-data-dir` profile, and the child process `HOME` is
//!   redirected into that directory, so no ambient user profile is read.
//! - The document runs inside a sandboxed iframe with its own default-deny
//!   Content Security Policy. The outer page can load only the inline
//!   frame, and browser proxy requests go to a loopback endpoint that
//!   drops them.
//! - No remote-debugging flag is passed, so the browser opens no listening
//!   debug port. `--no-sandbox`, `--disable-web-security`, and
//!   `--allow-file-access-from-files` are never passed.
//! - Capture fails closed: if no suitable binary exists, the browser cannot
//!   run under its sandbox, times out, or produces no valid PNG, the call
//!   returns an error instead of partial output.
//!
//! Snap-packaged Chromium cannot read the host `/tmp` (it sees a private
//! tmp namespace) or hidden directories under `$HOME`, so for a snap binary
//! the isolated temporary directory is created non-hidden directly under
//! `$HOME`; all other binaries use the system temporary directory. In both
//! cases the directory is removed when the call returns.
//!
//! Recording is a bounded sequence of individually launched PNG frames at
//! increasing virtual-time budgets, returned as [`Recording`] frames rather
//! than a muxed container (no encoder dependency is used).

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;

/// Maximum accepted HTML document size, in bytes.
pub(crate) const MAX_HTML_BYTES: usize = 10 * 1024 * 1024;
/// Maximum accepted screenshot PNG size, in bytes.
pub(crate) const MAX_SCREENSHOT_BYTES: usize = 25 * 1024 * 1024;
/// Maximum accepted capture width/height, in pixels.
pub(crate) const MAX_CAPTURE_DIMENSION: u32 = 4096;
/// Maximum accepted pre-capture delay / virtual-time budget, in milliseconds.
pub(crate) const MAX_DELAY_MS: u32 = 10_000;
/// Maximum accepted recording duration, in milliseconds.
pub(crate) const MAX_RECORDING_DURATION_MS: u32 = 10_000;
/// Fixed interval between recording frames, in milliseconds.
pub(crate) const RECORDING_FRAME_INTERVAL_MS: u32 = 500;

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const BROWSER_BIN_ENV: &str = "WORKBENCH_BROWSER_BIN";
const BROWSER_CANDIDATES: &[&str] = &[
    "google-chrome",
    "google-chrome-stable",
    "chromium",
    "chromium-browser",
    "chrome",
];
const DEFAULT_DENY_CSP: &str = "default-src 'none'; \
    script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
    img-src data: blob:; font-src data:; \
    form-action 'none'; base-uri 'none'";
const BASE_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RECORDING_BYTES: usize = 48 * 1024 * 1024;

/// Size and settle-delay options for a capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CaptureOptions {
    pub width: u32,
    pub height: u32,
    /// Milliseconds to let the page run (virtual time) before capturing.
    pub delay_ms: u32,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            delay_ms: 250,
        }
    }
}

impl CaptureOptions {
    fn validate(&self) -> Result<()> {
        if self.width == 0 || self.width > MAX_CAPTURE_DIMENSION {
            bail!(
                "width must be between 1 and {} pixels",
                MAX_CAPTURE_DIMENSION
            );
        }
        if self.height == 0 || self.height > MAX_CAPTURE_DIMENSION {
            bail!(
                "height must be between 1 and {} pixels",
                MAX_CAPTURE_DIMENSION
            );
        }
        if self.delay_ms > MAX_DELAY_MS {
            bail!("delay_ms must be at most {} ms", MAX_DELAY_MS);
        }
        Ok(())
    }
}

/// Container format of a [`Recording`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum RecordingFormat {
    /// Independent PNG frames in timestamp order, with no muxing.
    #[default]
    PngSequence,
}

impl RecordingFormat {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            RecordingFormat::PngSequence => "png-sequence",
        }
    }
}

/// One captured frame of a [`Recording`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingFrame {
    /// Frame time relative to the start of the recording, in milliseconds.
    pub timestamp_ms: u32,
    /// PNG-encoded frame bytes.
    pub png: Vec<u8>,
}

/// A bounded recording: PNG frames captured at
/// [`RECORDING_FRAME_INTERVAL_MS`] intervals over the requested duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recording {
    pub format: RecordingFormat,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub frame_interval_ms: u32,
    pub frames: Vec<RecordingFrame>,
}

impl Recording {
    pub(crate) fn frame_count(&self) -> usize {
        self.frames.len()
    }

    pub(crate) fn total_png_bytes(&self) -> usize {
        self.frames.iter().map(|frame| frame.png.len()).sum()
    }
}

/// Resolve the browser binary to launch: `$WORKBENCH_BROWSER_BIN` when set,
/// otherwise the first known Chrome/Chromium command found on `PATH`.
pub(crate) fn browser_binary() -> Result<PathBuf> {
    resolve_browser_binary(
        std::env::var(BROWSER_BIN_ENV).ok().as_deref(),
        std::env::var_os("PATH").as_deref(),
    )
}

/// Capture a single PNG screenshot of `html` at `options` size after
/// `options.delay_ms` of virtual time. Returns the PNG bytes.
pub(crate) async fn screenshot(html: &str, options: CaptureOptions) -> Result<Vec<u8>> {
    let binary = browser_binary()?;
    screenshot_with_binary(html, options, &binary).await
}

/// Capture `html` as a bounded sequence of PNG frames over `duration_ms`
/// (at most [`MAX_RECORDING_DURATION_MS`]), starting after
/// `options.delay_ms` of virtual time.
pub(crate) async fn record(
    html: &str,
    options: CaptureOptions,
    duration_ms: u32,
) -> Result<Recording> {
    let binary = browser_binary()?;
    record_with_binary(html, options, duration_ms, &binary).await
}

async fn screenshot_with_binary(
    html: &str,
    options: CaptureOptions,
    binary: &Path,
) -> Result<Vec<u8>> {
    options.validate()?;
    validate_html(html)?;
    let prepared = PreparedDocument::prepare(html, binary).await?;
    capture_frame(
        &prepared,
        binary,
        options,
        options.delay_ms,
        Path::new("capture"),
    )
    .await
}

async fn record_with_binary(
    html: &str,
    options: CaptureOptions,
    duration_ms: u32,
    binary: &Path,
) -> Result<Recording> {
    options.validate()?;
    validate_html(html)?;
    if duration_ms == 0 || duration_ms > MAX_RECORDING_DURATION_MS {
        bail!(
            "duration_ms must be between 1 and {} ms",
            MAX_RECORDING_DURATION_MS
        );
    }
    let prepared = PreparedDocument::prepare(html, binary).await?;
    let timestamps = frame_timestamps(duration_ms, RECORDING_FRAME_INTERVAL_MS);
    let mut frames = Vec::with_capacity(timestamps.len());
    let mut total = 0;
    for (index, timestamp_ms) in timestamps.iter().enumerate() {
        let budget_ms = options
            .delay_ms
            .checked_add(*timestamp_ms)
            .ok_or_else(|| anyhow!("delay_ms + timestamp_ms overflow"))?;
        let frame_dir = PathBuf::from(format!("frame-{index}"));
        let png = capture_frame(&prepared, binary, options, budget_ms, &frame_dir)
            .await
            .with_context(|| format!("failed to capture recording frame at {timestamp_ms} ms"))?;
        total += png.len();
        if total > MAX_RECORDING_BYTES {
            bail!(
                "Recording exceeds the {} MiB PNG limit",
                MAX_RECORDING_BYTES / (1024 * 1024)
            );
        }
        frames.push(RecordingFrame {
            timestamp_ms: *timestamp_ms,
            png,
        });
    }
    Ok(Recording {
        format: RecordingFormat::PngSequence,
        width: options.width,
        height: options.height,
        duration_ms,
        frame_interval_ms: RECORDING_FRAME_INTERVAL_MS,
        frames,
    })
}

fn validate_html(html: &str) -> Result<()> {
    if html.len() > MAX_HTML_BYTES {
        bail!("html document exceeds {} bytes", MAX_HTML_BYTES);
    }
    Ok(())
}

struct PreparedDocument {
    dir: tempfile::TempDir,
    document_url: String,
}

impl PreparedDocument {
    async fn prepare(html: &str, binary: &Path) -> Result<Self> {
        let parent = capture_temp_parent(binary);
        let dir = tempfile::Builder::new()
            .prefix("workbench-browser-")
            .tempdir_in(&parent)
            .context("failed to create isolated browser temp directory")?;
        restrict_dir(dir.path());
        let document_path = dir.path().join("document.html");
        tokio::fs::write(&document_path, sandbox_document(html))
            .await
            .context("failed to write temporary HTML document")?;
        Ok(Self {
            document_url: file_url(&document_path)?,
            dir,
        })
    }
}

/// Run one browser launch for one frame and return its PNG bytes.
async fn capture_frame(
    prepared: &PreparedDocument,
    binary: &Path,
    options: CaptureOptions,
    virtual_budget_ms: u32,
    relative_dir: &Path,
) -> Result<Vec<u8>> {
    if !is_executable(binary) {
        bail!("browser binary {:?} is not an executable file", binary);
    }
    let out_dir = prepared.dir.path().join(relative_dir);
    let profile_dir = out_dir.join("profile");
    let home_dir = out_dir.join("home");
    let config_dir = out_dir.join("xdg-config");
    let cache_dir = out_dir.join("xdg-cache");
    let screenshot_path = out_dir.join("screenshot.png");
    for dir in [&profile_dir, &home_dir, &config_dir, &cache_dir] {
        tokio::fs::create_dir_all(dir)
            .await
            .with_context(|| format!("failed to create {:?}", dir))?;
        restrict_dir(dir);
    }

    let args = build_launch_args(
        options,
        virtual_budget_ms,
        &profile_dir,
        &screenshot_path,
        &prepared.document_url,
    );
    let dead_end = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let proxy = dead_end.local_addr()?;
    let _reject = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((stream, _)) = dead_end.accept().await {
            drop(stream);
        }
    }));
    let mut command = Command::new(binary);
    command
        .arg(format!("--proxy-server=http://{proxy}"))
        .args(&args)
        .env("HOME", &home_dir)
        .env("XDG_CONFIG_HOME", &config_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("TMPDIR", &out_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to launch browser {:?}", binary))?;

    let run_timeout = launch_timeout(virtual_budget_ms);
    let mut group = CaptureGroup(child.id());
    let stderr = child.stderr.take().context("Missing browser error pipe")?;
    let (status, stderr_tail) = match timeout(run_timeout, async {
        tokio::try_join!(child.wait(), stderr_tail(stderr))
    })
    .await
    {
        Err(_) => bail!(
            "browser capture timed out after {:?} (virtual-time-budget={} ms)",
            run_timeout,
            virtual_budget_ms
        ),
        Ok(result) => result.context("failed to wait for browser")?,
    };
    group.0 = None;
    if !status.success() {
        bail!(
            "browser exited with {} while capturing preview \
             (virtual-time-budget={} ms): {}",
            status,
            virtual_budget_ms,
            stderr_tail
        );
    }
    let mut png = Vec::new();
    tokio::fs::File::open(&screenshot_path)
        .await
        .with_context(|| {
            format!("browser produced no screenshot ({virtual_budget_ms} ms): {stderr_tail}")
        })?
        .take((MAX_SCREENSHOT_BYTES + 1) as u64)
        .read_to_end(&mut png)
        .await?;
    if png.len() > MAX_SCREENSHOT_BYTES {
        bail!("browser screenshot exceeds {} bytes", MAX_SCREENSHOT_BYTES);
    }
    if !png.starts_with(PNG_SIGNATURE) {
        bail!(
            "browser screenshot is not a PNG (virtual-time-budget={} ms): {}",
            virtual_budget_ms,
            stderr_tail
        );
    }
    Ok(png)
}

struct CaptureGroup(Option<u32>);

impl Drop for CaptureGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.and_then(|id| i32::try_from(id).ok()) {
            // This guard belongs to the child launched in its own group.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
        }
    }
}

async fn stderr_tail(mut stderr: tokio::process::ChildStderr) -> std::io::Result<String> {
    let mut tail = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let read = stderr.read(&mut buffer).await?;
        if read == 0 {
            return Ok(String::from_utf8_lossy(&tail).into_owned());
        }
        let discard = (tail.len() + read).saturating_sub(buffer.len());
        tail.drain(..discard);
        tail.extend_from_slice(&buffer[..read]);
    }
}

fn launch_timeout(virtual_budget_ms: u32) -> Duration {
    BASE_LAUNCH_TIMEOUT + Duration::from_millis(u64::from(virtual_budget_ms))
}

/// Arguments for one isolated capture launch. Deliberately contains no
/// remote-debugging flag (no listening debug port), no `--no-sandbox`, and
/// no flag that loosens file or web security. The document URL is always
/// the `file://` URL of the temporary document prepared by this module.
fn build_launch_args(
    options: CaptureOptions,
    virtual_budget_ms: u32,
    profile_dir: &Path,
    screenshot_path: &Path,
    document_url: &str,
) -> Vec<String> {
    vec![
        "--headless=new".to_owned(),
        "--disable-gpu".to_owned(),
        "--hide-scrollbars".to_owned(),
        "--force-device-scale-factor=1".to_owned(),
        format!("--window-size={},{}", options.width, options.height),
        format!("--virtual-time-budget={virtual_budget_ms}"),
        format!("--user-data-dir={}", profile_dir.display()),
        format!("--screenshot={}", screenshot_path.display()),
        "--no-first-run".to_owned(),
        "--no-default-browser-check".to_owned(),
        "--disable-extensions".to_owned(),
        "--disable-background-networking".to_owned(),
        "--disable-quic".to_owned(),
        "--proxy-bypass-list=<-loopback>".to_owned(),
        "--host-resolver-rules=MAP * ~NOTFOUND".to_owned(),
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_owned(),
        "--disable-dev-shm-usage".to_owned(),
        "--disable-sync".to_owned(),
        "--disable-translate".to_owned(),
        "--mute-audio".to_owned(),
        document_url.to_owned(),
    ]
}

fn sandbox_document(html: &str) -> String {
    let document = crate::web::esc(&format!(
        "<!doctype html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{DEFAULT_DENY_CSP}\">{html}"
    ));
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data: blob:; font-src data:; frame-src about:; base-uri 'none'; form-action 'none'">
<style>html,body,iframe{{width:100%;height:100%;margin:0;border:0;display:block;overflow:hidden}}</style>
</head><body><iframe sandbox="allow-scripts" title="Workspace preview" srcdoc="{document}"></iframe></body></html>"#
    )
}

fn file_url(path: &Path) -> Result<String> {
    let absolute = std::path::absolute(path)?;
    reqwest::Url::from_file_path(absolute)
        .map(Into::into)
        .map_err(|()| anyhow!("Could not make a file URL for the temporary preview"))
}

fn frame_timestamps(duration_ms: u32, interval_ms: u32) -> Vec<u32> {
    if interval_ms == 0 {
        return vec![0];
    }
    let mut timestamps = Vec::new();
    let mut current: u32 = 0;
    loop {
        timestamps.push(current);
        match current.checked_add(interval_ms) {
            Some(next) if next < duration_ms => current = next,
            _ => break,
        }
    }
    timestamps
}

fn resolve_browser_binary(env_value: Option<&str>, path_value: Option<&OsStr>) -> Result<PathBuf> {
    if let Some(value) = env_value.map(str::trim).filter(|value| !value.is_empty()) {
        let candidate = PathBuf::from(value);
        if candidate
            .parent()
            .is_none_or(|parent| parent.as_os_str().is_empty())
        {
            // Bare command name: resolve it on PATH.
            return find_on_path(value, path_value)
                .ok_or_else(|| anyhow!("{}={:?} was not found on PATH", BROWSER_BIN_ENV, value));
        }
        if is_executable(&candidate) {
            return Ok(candidate);
        }
        bail!("{}={:?} is not an executable file", BROWSER_BIN_ENV, value);
    }
    for name in BROWSER_CANDIDATES {
        if let Some(path) = find_on_path(name, path_value) {
            return Ok(path);
        }
    }
    bail!(
        "no headless Chrome/Chromium found on PATH (looked for {}); \
         set {} to the browser binary path",
        BROWSER_CANDIDATES.join(", "),
        BROWSER_BIN_ENV
    )
}

fn find_on_path(name: &str, path_value: Option<&OsStr>) -> Option<PathBuf> {
    let path_value = path_value?;
    std::env::split_paths(path_value)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Parent directory for the isolated temp directory. Snap-packaged Chromium
/// sees a private `/tmp` and cannot access hidden `$HOME` entries, so a
/// snap binary gets a non-hidden temp directory directly under `$HOME`.
pub(crate) fn capture_temp_parent(binary: &Path) -> PathBuf {
    capture_temp_parent_with(
        binary,
        std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from),
        std::env::temp_dir(),
    )
}

fn capture_temp_parent_with(binary: &Path, home: Option<PathBuf>, system_temp: PathBuf) -> PathBuf {
    if is_snap_binary(binary)
        && let Some(home) = home.filter(|home| !home.as_os_str().is_empty())
    {
        return home;
    }
    system_temp
}

fn is_snap_binary(path: &Path) -> bool {
    path_has_snap_component(path)
        || std::fs::canonicalize(path).is_ok_and(|resolved| path_has_snap_component(&resolved))
}

fn path_has_snap_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::Normal(name) if name == "snap"))
}

#[cfg(unix)]
fn restrict_dir(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_bad_dimensions_and_delay() {
        assert!(
            CaptureOptions {
                width: 0,
                height: 720,
                delay_ms: 0
            }
            .validate()
            .is_err()
        );
        assert!(
            CaptureOptions {
                width: 1280,
                height: MAX_CAPTURE_DIMENSION + 1,
                delay_ms: 0
            }
            .validate()
            .is_err()
        );
        assert!(
            CaptureOptions {
                width: 1280,
                height: 720,
                delay_ms: MAX_DELAY_MS + 1
            }
            .validate()
            .is_err()
        );
        assert!(CaptureOptions::default().validate().is_ok());
        assert!(validate_html(&"x".repeat(MAX_HTML_BYTES + 1)).is_err());
    }

    #[test]
    fn installs_policy_and_preserves_the_document_in_srcdoc() {
        let html =
            "<!doctype html><html><head lang=\"en\"><title>t</title></head><body>hi</body></html>";
        let out = sandbox_document(html);
        let meta = out.find("Content-Security-Policy").unwrap();
        let head_close = out.find("</head>").unwrap();
        assert!(meta < head_close, "{out}");
        assert!(out.contains("default-src 'none'"), "{out}");
        assert!(out.contains("form-action 'none'"), "{out}");
        assert!(out.contains("&lt;title&gt;t&lt;/title&gt;"), "{out}");
        assert!(out.contains(r#"sandbox="allow-scripts""#), "{out}");
        assert!(!out.contains("allow-same-origin"), "{out}");
    }

    #[test]
    fn untrusted_markup_cannot_escape_the_sandboxed_frame() {
        let out = sandbox_document(
            r#"<p title="'&amp;">fragment</p></iframe><script>open('/')</script>"#,
        );
        assert_eq!(out.matches("</iframe>").count(), 1);
        assert!(out.contains("&lt;script&gt;"), "{out}");
        assert!(!out.contains("<script>"), "{out}");
    }

    #[test]
    #[cfg(unix)]
    fn file_url_percent_encodes() {
        assert_eq!(
            file_url(Path::new("/tmp/a b/#x.html")).unwrap(),
            "file:///tmp/a%20b/%23x.html"
        );
        assert_eq!(
            file_url(Path::new("/tmp/plain-1.2/document.html")).unwrap(),
            "file:///tmp/plain-1.2/document.html"
        );
    }

    #[test]
    #[cfg(windows)]
    fn file_url_keeps_windows_drive_letter() {
        assert_eq!(
            file_url(Path::new(r"C:\temp\a b\#x.html")).unwrap(),
            "file:///C:/temp/a%20b/%23x.html"
        );
    }

    #[test]
    fn launch_args_are_isolated_and_local_only() {
        let args = build_launch_args(
            CaptureOptions {
                width: 800,
                height: 600,
                delay_ms: 0,
            },
            42,
            Path::new("/tmp/workbench-browser-1/profile"),
            Path::new("/tmp/workbench-browser-1/screenshot.png"),
            "file:///tmp/workbench-browser-1/document.html",
        );
        assert!(args.contains(&"--headless=new".to_owned()));
        assert!(args.contains(&"--window-size=800,600".to_owned()));
        assert!(args.contains(&"--virtual-time-budget=42".to_owned()));
        assert!(
            args.iter()
                .any(|arg| arg.starts_with("--user-data-dir=/tmp/workbench-browser-1/profile"))
        );
        assert_eq!(
            args.last().unwrap(),
            "file:///tmp/workbench-browser-1/document.html"
        );
        for forbidden in [
            "--no-sandbox",
            "--disable-web-security",
            "--allow-file-access-from-files",
        ] {
            assert!(!args.iter().any(|arg| arg == forbidden), "{forbidden}");
        }
        assert!(
            !args.iter().any(|arg| arg.starts_with("--remote-debugging")),
            "no listening debug port may be opened: {args:?}"
        );
    }

    #[test]
    fn frame_timestamps_cover_duration_without_endpoint() {
        assert_eq!(frame_timestamps(1200, 500), vec![0, 500, 1000]);
        assert_eq!(frame_timestamps(1000, 500), vec![0, 500]);
        assert_eq!(frame_timestamps(1, 500), vec![0]);
        assert_eq!(frame_timestamps(100, 0), vec![0]);
    }

    #[test]
    fn snap_binaries_use_home_temp_parent() {
        let home = Some(PathBuf::from("/home/user"));
        let system = PathBuf::from("/tmp");
        assert_eq!(
            capture_temp_parent_with(
                Path::new("/snap/bin/chromium"),
                home.clone(),
                system.clone()
            ),
            PathBuf::from("/home/user")
        );
        assert_eq!(
            capture_temp_parent_with(
                Path::new("/usr/bin/google-chrome"),
                home.clone(),
                system.clone()
            ),
            system
        );
        assert_eq!(
            capture_temp_parent_with(Path::new("/snap/bin/chromium"), None, system.clone()),
            system
        );
    }

    #[cfg(unix)]
    fn write_executable(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).unwrap();
        use std::io::Write;
        file.write_all(b"#!/bin/sh\nexit 0\n").unwrap();
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn resolve_prefers_env_then_path_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let env_bin = write_executable(dir.path(), "my-chrome");
        let path_dir = dir.path().join("bin");
        std::fs::create_dir(&path_dir).unwrap();
        let path_chromium = write_executable(&path_dir, "chromium");
        let empty: Option<&OsStr> = None;

        // Explicit env path wins over PATH candidates.
        assert_eq!(
            resolve_browser_binary(Some(env_bin.to_str().unwrap()), Some(path_dir.as_os_str()))
                .unwrap(),
            env_bin
        );
        // Bare env name is resolved on PATH.
        assert_eq!(
            resolve_browser_binary(Some("chromium"), Some(path_dir.as_os_str())).unwrap(),
            path_chromium
        );
        // No env: first PATH candidate wins.
        assert_eq!(
            resolve_browser_binary(None, Some(path_dir.as_os_str())).unwrap(),
            path_chromium
        );
        // Explicit but missing env path is an error, never a silent fallback.
        let missing = dir.path().join("nope");
        let error = resolve_browser_binary(Some(missing.to_str().unwrap()), empty).unwrap_err();
        assert!(error.to_string().contains(BROWSER_BIN_ENV), "{error}");
        // Nothing found anywhere is an error naming the env override.
        let error = resolve_browser_binary(None, empty).unwrap_err();
        assert!(error.to_string().contains(BROWSER_BIN_ENV), "{error}");
        // Empty env value behaves as unset.
        assert_eq!(
            resolve_browser_binary(Some("  "), Some(path_dir.as_os_str())).unwrap(),
            path_chromium
        );
    }

    #[cfg(unix)]
    fn write_stub_browser(dir: &Path, failing: bool) -> PathBuf {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("stub-browser");
        let tail = if failing {
            "printf 'stub boom\\n' >&2\nexit 7\n"
        } else {
            r##"out=""
budget=""
last=""
for a in "$@"; do
  last="$a"
  case "$a" in
    --screenshot=*) out=${a#--screenshot=} ;;
    --virtual-time-budget=*) budget=${a#--virtual-time-budget=} ;;
  esac
done
[ -n "$out" ] || exit 3
printf '\211PNG\r\n\032\nframe-%s' "$budget" > "$out"
case "$last" in
  file://*) doc=${last#file://}; cat "$doc" > "$stub_dir/last.doc" 2>/dev/null || true ;;
esac
exit 0
"##
        };
        let script = format!(
            "#!/bin/sh\nstub_dir=$(dirname \"$0\")\nprintf '%s\\n' \"$@\" > \"$stub_dir/last.args\"\n{tail}"
        );
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(script.as_bytes()).unwrap();
        drop(file);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn screenshot_with_stub_browser() {
        let dir = tempfile::tempdir().unwrap();
        let stub = write_stub_browser(dir.path(), false);
        let html = "<!doctype html><html><head><title>t</title></head>\
            <body><h1>hi</h1><script>fetch('https://example.invalid/')</script></body></html>";
        let png = screenshot_with_binary(
            html,
            CaptureOptions {
                width: 320,
                height: 240,
                delay_ms: 125,
            },
            &stub,
        )
        .await
        .unwrap();
        assert!(png.starts_with(PNG_SIGNATURE));
        assert!(png.windows(9).any(|window| window == b"frame-125"));

        let args = std::fs::read_to_string(dir.path().join("last.args")).unwrap();
        for expected in [
            "--headless=new",
            "--window-size=320,240",
            "--virtual-time-budget=125",
        ] {
            assert!(args.lines().any(|line| line == expected), "{args}");
        }
        assert!(
            args.lines()
                .any(|line| line.starts_with("--user-data-dir="))
        );
        let profile = args
            .lines()
            .find(|line| line.starts_with("--user-data-dir="))
            .unwrap();
        assert!(profile.contains("workbench-browser-"), "{profile}");
        assert!(!args.lines().any(|line| line == "--no-sandbox"), "{args}");
        assert!(
            !args
                .lines()
                .any(|line| line.starts_with("--remote-debugging")),
            "{args}"
        );
        let last_arg = args.lines().rfind(|line| !line.is_empty()).unwrap();
        assert!(last_arg.starts_with("file://"), "{last_arg}");
        assert!(last_arg.ends_with("/document.html"), "{last_arg}");

        let document = std::fs::read_to_string(dir.path().join("last.doc")).unwrap();
        let meta = document.find("Content-Security-Policy").unwrap();
        let head_close = document.find("</head>").unwrap();
        assert!(meta < head_close, "{document}");
        assert!(document.contains("default-src 'none'"), "{document}");
        assert!(document.contains("&lt;h1&gt;hi&lt;/h1&gt;"), "{document}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn record_with_stub_browser() {
        let dir = tempfile::tempdir().unwrap();
        let stub = write_stub_browser(dir.path(), false);
        let recording = record_with_binary(
            "<html><body>anim</body></html>",
            CaptureOptions {
                width: 160,
                height: 120,
                delay_ms: 100,
            },
            1200,
            &stub,
        )
        .await
        .unwrap();
        assert_eq!(recording.format, RecordingFormat::PngSequence);
        assert_eq!(recording.format.as_str(), "png-sequence");
        assert_eq!(recording.width, 160);
        assert_eq!(recording.height, 120);
        assert_eq!(recording.duration_ms, 1200);
        assert_eq!(recording.frame_interval_ms, RECORDING_FRAME_INTERVAL_MS);
        assert_eq!(recording.frame_count(), 3);
        let timestamps: Vec<u32> = recording
            .frames
            .iter()
            .map(|frame| frame.timestamp_ms)
            .collect();
        assert_eq!(timestamps, vec![0, 500, 1000]);
        for (frame, expected_budget) in
            recording
                .frames
                .iter()
                .zip(["frame-100", "frame-600", "frame-1100"])
        {
            assert!(frame.png.starts_with(PNG_SIGNATURE));
            assert!(
                frame
                    .png
                    .windows(expected_budget.len())
                    .any(|window| window == expected_budget.as_bytes()),
                "frame at {} ms should carry budget {expected_budget}",
                frame.timestamp_ms
            );
        }
        assert!(recording.total_png_bytes() > 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stub_failure_surfaces_browser_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let stub = write_stub_browser(dir.path(), true);
        let error = screenshot_with_binary(
            "<html><body>x</body></html>",
            CaptureOptions::default(),
            &stub,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("stub boom"), "{error}");
    }

    #[tokio::test]
    async fn missing_binary_is_an_error() {
        let error = screenshot_with_binary(
            "<html><body>x</body></html>",
            CaptureOptions::default(),
            Path::new("/definitely/not/a/browser"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("not an executable"), "{error}");
    }

    #[tokio::test]
    #[ignore = "requires an installed Chrome/Chromium; run with --ignored"]
    async fn screenshot_with_installed_chromium() {
        let png = screenshot(
            "<!doctype html><html><head><style>body{background:#123456}</style></head><body><h1>ok</h1></body></html>",
            CaptureOptions {
                width: 320,
                height: 240,
                delay_ms: 250,
            },
        )
        .await
        .unwrap();
        assert!(png.starts_with(PNG_SIGNATURE));
        assert!(png.len() > PNG_SIGNATURE.len());
    }

    #[tokio::test]
    #[ignore = "requires an installed Chrome/Chromium; run with --ignored"]
    async fn record_with_installed_chromium() {
        let recording = record(
            r##"<!doctype html><body style="background:#123456"><h1>Ready</h1>
            <script>setTimeout(() => {
                document.body.style.background = "#f62560";
                document.querySelector("h1").textContent = "Finished";
            }, 400);</script>"##,
            CaptureOptions {
                width: 320,
                height: 240,
                delay_ms: 100,
            },
            1000,
        )
        .await
        .unwrap();
        assert_eq!(recording.frame_count(), 2);
        for frame in &recording.frames {
            assert!(frame.png.starts_with(PNG_SIGNATURE));
        }
        assert_ne!(
            recording.frames[0].png, recording.frames[1].png,
            "the sandboxed document should render the scheduled update"
        );
    }
}
