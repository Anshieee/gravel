//! Managed local server for the native desktop client.
//!
//! The desktop can spawn the `workbench serve` child itself (the analogue
//! of upstream's `ipc/methods/localEnvironment.ts` + `backend/*` managed
//! pool).
//!
//! * Loopback plain-HTTP origins with an explicit port only. Remote and
//!   HTTPS servers are never spawned for; the existing Connect flow is
//!   untouched.
//! * If something already answers the Workbench health probe at the
//!   origin, it is reported as an external server: nothing is spawned and
//!   the desktop never owns or stops it.
//! * The spawned child is started with `--require-token`, so the usual
//!   token contract applies (the server creates/reuses
//!   `<data-dir>/access-token`, mode 0600, and the desktop reads that same
//!   file). No token is ever passed on the command line.
//! * Ownership is the child process handle: only a child this process
//!   spawned is ever signalled, and only while that handle is held.
//!   Stop is SIGTERM with a grace period, then SIGKILL (Unix); other
//!   platforms use the stdlib terminate/kill equivalents. Dropping the
//!   handle SIGTERMs a still-running child so quitting the desktop does
//!   not silently orphan it.
//!
//! Explicit gaps versus upstream: no multi-instance pool, SSH/WSL/
//! Tailscale backends, fd bootstrap token or per-launch readiness secret
//! (readiness uses the child's own listener announcement and a health probe), no
//! persisted `localEnvironmentEnabled` setting or relaunch-on-toggle
//! (the flag is per-session / a CLI flag), and no automatic crash restart
//! (an unexpected exit is reported with the server's captured log tail
//! for a manual restart; the server itself still recovers interrupted
//! runs when it next starts).

use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use reqwest::Url;

pub const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_secs(20);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const KILL_GRACE: Duration = Duration::from_secs(2);
const MAX_LOG_LINES: usize = 80;
const MAX_LOG_LINE_CHARS: usize = 500;

/// Validate and normalize a loopback plain-HTTP origin for managed
/// startup. An explicit port is required so a managed server never
/// silently targets a privileged or well-known port.
pub fn loopback_http_origin(raw: &str) -> Result<Url, String> {
    let raw = raw.trim();
    let mut url =
        Url::parse(raw).map_err(|error| format!("Invalid server URL {raw:?}: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "Server URL cannot contain credentials. Use the token field or token file instead."
                .into(),
        );
    }
    match url.scheme() {
        "http" => {}
        "https" => {
            return Err(
                "Managed local startup requires a plain-HTTP loopback URL. HTTPS and remote \
                 servers are external-only: use Connect instead."
                    .into(),
            );
        }
        other => {
            return Err(format!(
                "Managed local startup requires http on loopback; got scheme {other:?}."
            ));
        }
    }
    let host = url.host_str().unwrap_or_default();
    if !is_loopback_host(host) {
        return Err(format!(
            "Managed local startup is only for loopback hosts (localhost, 127.0.0.0/8, ::1); \
             {host:?} is remote, so use Connect instead."
        ));
    }
    if url.port().is_none() {
        return Err(
            "Managed local startup requires an explicit port in the server URL, \
             e.g. http://127.0.0.1:7878."
                .into(),
        );
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The listen address for a loopback origin (`localhost` binds IPv4
/// loopback, matching the server's own default).
pub fn listen_addr_for_origin(origin: &Url) -> Result<SocketAddr, String> {
    let host = origin.host_str().unwrap_or_default();
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        host.trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .map_err(|_| format!("Server URL host {host:?} is not a loopback address."))?
    };
    if !ip.is_loopback() {
        return Err(format!(
            "Managed local startup is only for loopback hosts; {host:?} is remote."
        ));
    }
    let port = origin
        .port()
        .ok_or_else(|| "Managed local startup requires an explicit port.".to_owned())?;
    Ok(SocketAddr::new(ip, port))
}

/// Configuration for one managed startup attempt.
#[derive(Debug, Clone)]
pub struct LocalServerConfig {
    server_bin: Option<PathBuf>,
    data_dir: PathBuf,
    origin: Url,
}

impl LocalServerConfig {
    pub fn new(
        server_bin: Option<PathBuf>,
        data_dir: PathBuf,
        origin: &Url,
    ) -> Result<Self, String> {
        let origin = loopback_http_origin(origin.as_str())?;
        Ok(Self {
            server_bin,
            data_dir: absolutize_path(&data_dir)?,
            origin,
        })
    }

    pub fn origin(&self) -> &Url {
        &self.origin
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The access-token file the server will create/reuse in the data
    /// directory: the desktop's existing token contract.
    pub fn token_path(&self) -> PathBuf {
        self.data_dir.join("access-token")
    }

    pub fn listen_addr(&self) -> Result<SocketAddr, String> {
        listen_addr_for_origin(&self.origin)
    }
}

fn absolutize_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    let cwd = std::env::current_dir()
        .map_err(|error| format!("Could not determine the current directory: {error}"))?;
    Ok(cwd.join(path))
}

fn server_binary_name() -> &'static str {
    if cfg!(windows) {
        "workbench.exe"
    } else {
        "workbench"
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve the server binary: an explicit path (which must exist), else a
/// sibling of the current executable, else `workbench` on `PATH`.
pub fn resolve_server_bin(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let current_exe = std::env::current_exe()
        .map_err(|error| format!("Could not determine the desktop executable path: {error}"))?;
    resolve_server_bin_from(explicit, &current_exe, std::env::var_os("PATH").as_deref())
}

pub fn resolve_server_bin_from(
    explicit: Option<&Path>,
    current_exe: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Result<PathBuf, String> {
    if let Some(path) = explicit {
        let path = absolutize_path(path)?;
        if is_executable_file(&path) {
            return Ok(path);
        }
        return Err(format!(
            "Server binary {} does not exist or is not executable. \
             Pass --server-bin / WORKBENCH_SERVER_BIN pointing at a built `workbench` binary.",
            path.display()
        ));
    }
    let name = server_binary_name();
    if let Some(dir) = current_exe.parent() {
        let sibling = dir.join(name);
        if is_executable_file(&sibling) {
            return Ok(sibling);
        }
    }
    if let Some(path_var) = path_var {
        for dir in std::env::split_paths(path_var) {
            let candidate = dir.join(name);
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(format!(
        "Could not find the `workbench` server binary next to {} or on PATH. \
         Build it (cargo build --bin workbench) or pass --server-bin / WORKBENCH_SERVER_BIN.",
        current_exe.display()
    ))
}

fn server_args(data_dir: &Path, listen: SocketAddr) -> Vec<OsString> {
    vec![
        OsString::from("--data-dir"),
        data_dir.as_os_str().to_owned(),
        OsString::from("serve"),
        OsString::from("--listen"),
        OsString::from(listen.to_string()),
        OsString::from("--require-token"),
    ]
}

/// Probe `GET /healthz` for the `200 ok` answer every Workbench server
/// gives without authentication. This proves only that *a* Workbench
/// server is listening; identity of a spawned child rests on owning its
/// process handle, never on this probe alone.
pub fn probe_ready(origin: &Url) -> bool {
    listen_addr_for_origin(origin).is_ok_and(probe_ready_at)
}

fn probe_ready_at(addr: SocketAddr) -> bool {
    let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
        Ok(stream) => stream,
        Err(_) => return false,
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let host_header = if addr.is_ipv6() {
        format!("[{}]:{}", addr.ip(), addr.port())
    } else {
        format!("{}:{}", addr.ip(), addr.port())
    };
    if stream
        .write_all(
            format!("GET /healthz HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .is_err()
    {
        return false;
    }
    let mut response = Vec::new();
    let mut chunk = [0_u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                response.extend_from_slice(&chunk[..count]);
                if response.len() >= 4096 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&response);
    let mut parts = text.splitn(2, "\r\n\r\n");
    let status_line = parts.next().unwrap_or_default();
    let body = parts.next().unwrap_or_default().trim();
    status_line.starts_with("HTTP/1.")
        && status_line
            .split_whitespace()
            .nth(1)
            .is_some_and(|code| code == "200")
        && body == "ok"
}

/// Result of a startup attempt: either a child this process owns, or an
/// already-running external server that was left completely alone.
pub enum LocalStartOutcome {
    Managed(ManagedLocalServer),
    External { origin: Url },
}

/// A `workbench serve` child spawned and owned by this process.
pub struct ManagedLocalServer {
    child: Option<Child>,
    pid: u32,
    origin: Url,
    server_bin: PathBuf,
    data_dir: PathBuf,
    log: Arc<Mutex<VecDeque<String>>>,
}

impl ManagedLocalServer {
    pub fn start(config: &LocalServerConfig) -> Result<LocalStartOutcome, String> {
        Self::start_with_timeout(config, DEFAULT_READINESS_TIMEOUT)
    }

    pub fn start_with_timeout(
        config: &LocalServerConfig,
        readiness_timeout: Duration,
    ) -> Result<LocalStartOutcome, String> {
        let origin = config.origin.clone();
        let addr = config.listen_addr()?;
        if probe_ready_at(addr) {
            return Ok(LocalStartOutcome::External { origin });
        }
        let bin = resolve_server_bin(config.server_bin.as_deref())?;
        let log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let mut command = Command::new(&bin);
        command
            .args(server_args(&config.data_dir, addr))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Pin the child's configuration to this managed instance; the
            // desktop's own environment must not redirect its data dir,
            // token file, listen address, or auth mode.
            .env("WORKBENCH_DATA_DIR", &config.data_dir)
            // The server watches this pid and exits with it, so a client that
            // dies without stopping it does not leave it running.
            .env("WORKBENCH_PARENT_PID", std::process::id().to_string())
            .env(
                "WORKBENCH_PARENT_COMM",
                std::env::current_exe()
                    .ok()
                    .and_then(|path| {
                        path.file_name().map(|name| name.to_string_lossy().into_owned())
                    })
                    .unwrap_or_default(),
            )
            .env("WORKBENCH_TOKEN_FILE", config.token_path())
            .env_remove("WORKBENCH_LISTEN")
            .env_remove("WORKBENCH_PUBLIC_ORIGIN")
            .env_remove("WORKBENCH_REQUIRE_TOKEN")
            .env_remove("WORKBENCH_MCP_DELEGATION");
        let mut child = command.spawn().map_err(|error| {
            format!(
                "Could not start the local Workbench server {}: {error}",
                bin.display()
            )
        })?;
        let pid = child.id();
        let listener_bound = Arc::new(AtomicBool::new(false));
        if let Some(stdout) = child.stdout.take() {
            let listener_bound = listener_bound.clone();
            let announcement = format!("Workbench is listening at http://{addr}");
            spawn_drain(stdout, "stdout", log.clone(), move |line| {
                if line == announcement {
                    listener_bound.store(true, Ordering::Relaxed);
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_drain(stderr, "stderr", log.clone(), |_| {});
        }
        let mut server = Self {
            child: Some(child),
            pid,
            origin: origin.clone(),
            server_bin: bin,
            data_dir: config.data_dir.clone(),
            log,
        };
        let deadline = Instant::now() + readiness_timeout;
        loop {
            if let Some(exit) = server.poll_exit() {
                // The drain threads may lag the exit notice by a beat.
                thread::sleep(Duration::from_millis(250));
                let tail = log_tail(&server.logs());
                return Err(format!(
                    "Local Workbench server exited before becoming ready ({exit}).\n{tail}"
                ));
            }
            if listener_bound.load(Ordering::Relaxed) && probe_ready_at(addr) {
                return Ok(LocalStartOutcome::Managed(server));
            }
            if Instant::now() >= deadline {
                let _ = server.stop();
                thread::sleep(Duration::from_millis(250));
                let tail = log_tail(&server.logs());
                return Err(format!(
                    "Timed out after {readiness_timeout:?} waiting for the local Workbench \
                     server at {origin} to become ready; the attempted child was stopped.\n{tail}"
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn origin(&self) -> &Url {
        &self.origin
    }

    pub fn server_bin(&self) -> &Path {
        &self.server_bin
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn token_path(&self) -> PathBuf {
        self.data_dir.join("access-token")
    }

    /// Captured server output, oldest first, bounded to the last lines.
    pub fn logs(&self) -> Vec<String> {
        self.log
            .lock()
            .map(|lines| lines.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn is_running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    /// Reap the child if it exited; returns a description exactly once.
    pub fn poll_exit(&mut self) -> Option<String> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child.take();
                Some(format!(
                    "pid {} exited: {}",
                    self.pid,
                    exit_description(&status)
                ))
            }
            Ok(None) => None,
            Err(error) => {
                self.child.take();
                Some(format!("pid {} could not be waited on: {error}", self.pid))
            }
        }
    }

    /// Stop the owned child (SIGTERM, grace, then SIGKILL on Unix).
    /// Idempotent; never signals anything after the child was reaped.
    pub fn stop(&mut self) -> Result<String, String> {
        let Some(mut child) = self.child.take() else {
            return Ok(format!(
                "Local server (pid {}) is already stopped",
                self.pid
            ));
        };
        let status = terminate_child(&mut child)?;
        Ok(format!(
            "Local server (pid {}) stopped: {}",
            self.pid,
            exit_description(&status)
        ))
    }
}

impl Drop for ManagedLocalServer {
    /// Best-effort termination so a still-running child is not orphaned
    /// when the handle goes away without an explicit stop (app quit,
    /// panic). No waiting here: graceful stop is `stop()` / app exit.
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take()
            && matches!(child.try_wait(), Ok(None))
        {
            signal_terminate(child.id());
            #[cfg(not(unix))]
            let _ = child.kill();
        }
    }
}

fn spawn_drain(
    reader: impl Read + Send + 'static,
    label: &'static str,
    log: Arc<Mutex<VecDeque<String>>>,
    observe_line: impl Fn(&str) + Send + 'static,
) {
    thread::spawn(move || {
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            observe_line(&line);
            let truncated: String = line.chars().take(MAX_LOG_LINE_CHARS).collect();
            if let Ok(mut lines) = log.lock() {
                if lines.len() >= MAX_LOG_LINES {
                    lines.pop_front();
                }
                lines.push_back(format!("{label}: {truncated}"));
            }
        }
    });
}

fn log_tail(lines: &[String]) -> String {
    if lines.is_empty() {
        return "(no server output captured)".to_owned();
    }
    let start = lines.len().saturating_sub(10);
    format!("Last server output:\n{}", lines[start..].join("\n"))
}

fn exit_description(status: &ExitStatus) -> String {
    if let Some(code) = status.code() {
        format!("exit code {code}")
    } else {
        format!("terminated by signal ({status})")
    }
}

fn terminate_child(child: &mut Child) -> Result<ExitStatus, String> {
    if let Some(status) = child
        .try_wait()
        .map_err(|error| format!("Could not wait on the local server child: {error}"))?
    {
        return Ok(status);
    }
    signal_terminate(child.id());
    #[cfg(not(unix))]
    let _ = child.kill();
    if let Some(status) = wait_poll(child, TERMINATE_GRACE)? {
        return Ok(status);
    }
    signal_kill(child.id());
    #[cfg(not(unix))]
    let _ = child.kill();
    if let Some(status) = wait_poll(child, KILL_GRACE)? {
        return Ok(status);
    }
    child
        .wait()
        .map_err(|error| format!("Could not reap the local server child: {error}"))
}

fn wait_poll(child: &mut Child, grace: Duration) -> Result<Option<ExitStatus>, String> {
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("Could not wait on the local server child: {error}"))?
        {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn signal_terminate(pid: u32) {
    // SAFETY: pid comes from a live Child handle owned by this process;
    // signalling it is the intended ownership action and the handle is
    // only used while the child has not been reaped.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(unix)]
fn signal_kill(pid: u32) {
    // SAFETY: see signal_terminate.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn signal_terminate(_pid: u32) {}

#[cfg(not(unix))]
fn signal_kill(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .expect("bind ephemeral port")
            .local_addr()
            .expect("local addr")
            .port()
    }

    fn tempdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "workbench-desktop-local-{tag}-{}-{}",
            std::process::id(),
            free_port()
        ));
        std::fs::create_dir_all(&dir).expect("create tempdir");
        dir
    }

    #[test]
    fn loopback_http_origins_are_accepted() {
        for raw in [
            "http://127.0.0.1:7878",
            "http://localhost:7878",
            "http://[::1]:7878",
            "http://127.0.0.2:7878/path?x=1#frag",
        ] {
            let url = loopback_http_origin(raw).unwrap();
            assert_eq!(url.scheme(), "http");
            assert!(url.port().is_some(), "{raw}");
        }
    }

    #[test]
    fn remote_https_and_portless_origins_are_refused_for_managed_start() {
        for raw in [
            "https://127.0.0.1:7878",
            "https://workbench.example",
            "http://workbench.example:7878",
            "http://192.168.1.20:7878",
            "http://127.0.0.1",
            "http://127.0.0.1:7878@evil.example",
            "ftp://127.0.0.1:7878",
            "",
        ] {
            assert!(loopback_http_origin(raw).is_err(), "{raw} must be refused");
        }
    }

    #[test]
    fn listen_addresses_map_localhost_and_ipv6() {
        let v4 = loopback_http_origin("http://localhost:7879").unwrap();
        assert_eq!(
            listen_addr_for_origin(&v4).unwrap().to_string(),
            "127.0.0.1:7879"
        );
        let v6 = loopback_http_origin("http://[::1]:7879").unwrap();
        assert_eq!(
            listen_addr_for_origin(&v6).unwrap().to_string(),
            "[::1]:7879"
        );
    }

    #[test]
    fn server_args_pin_data_dir_listen_and_require_token() {
        let data = Path::new("/tmp/wb-data");
        let addr: SocketAddr = "127.0.0.1:7878".parse().unwrap();
        let args = server_args(data, addr);
        let rendered: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rendered,
            [
                "--data-dir",
                "/tmp/wb-data",
                "serve",
                "--listen",
                "127.0.0.1:7878",
                "--require-token"
            ]
        );
    }

    #[test]
    fn config_token_path_lives_in_the_data_dir() {
        let origin = loopback_http_origin("http://127.0.0.1:7878").unwrap();
        let config = LocalServerConfig::new(None, PathBuf::from("/tmp/wb-data"), &origin).unwrap();
        assert_eq!(
            config.token_path(),
            PathBuf::from("/tmp/wb-data/access-token")
        );
    }

    #[test]
    fn explicit_server_bin_must_exist() {
        let exe = Path::new("/tmp/wb-desktop/workbench-desktop");
        let missing = Path::new("/tmp/wb-desktop/no-such-workbench");
        let error = resolve_server_bin_from(Some(missing), exe, None).unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
    }

    #[test]
    fn sibling_then_path_server_bin_resolution() {
        let dir = tempdir("resolve");
        let exe = dir.join("workbench-desktop");
        std::fs::write(&exe, b"desktop").unwrap();
        let sibling = dir.join(server_binary_name());
        std::fs::write(&sibling, b"server").unwrap();
        make_executable(&sibling);
        assert_eq!(resolve_server_bin_from(None, &exe, None).unwrap(), sibling);

        let other_exe = dir.join("elsewhere/workbench-desktop");
        let path_dir = dir.join("bin");
        std::fs::create_dir_all(&path_dir).unwrap();
        let on_path = path_dir.join(server_binary_name());
        std::fs::write(&on_path, b"server").unwrap();
        make_executable(&on_path);
        assert_eq!(
            resolve_server_bin_from(None, &other_exe, Some(path_dir.as_os_str())).unwrap(),
            on_path
        );

        let none_exe = dir.join("nowhere/workbench-desktop");
        let empty = dir.join("empty-path");
        std::fs::create_dir_all(&empty).unwrap();
        let error = resolve_server_bin_from(None, &none_exe, Some(empty.as_os_str())).unwrap_err();
        assert!(error.contains("next to"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_exits_immediately_reports_its_log_tail() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir("early-exit");
        let bin = dir.join("fake-workbench");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho fixture-starting >&2\necho fixture boom >&2\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        let origin = loopback_http_origin(&format!("http://127.0.0.1:{}", free_port())).unwrap();
        let config = LocalServerConfig::new(Some(bin), dir.join("data"), &origin).unwrap();
        let error = match ManagedLocalServer::start_with_timeout(&config, Duration::from_secs(10)) {
            Ok(LocalStartOutcome::Managed(_)) => panic!("exiting fixture must not start"),
            Ok(LocalStartOutcome::External { .. }) => panic!("nothing is listening"),
            Err(error) => error,
        };
        assert!(error.contains("exited before becoming ready"), "{error}");
        assert!(error.contains("fixture boom"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_is_false_when_nothing_listens() {
        let origin = loopback_http_origin(&format!("http://127.0.0.1:{}", free_port())).unwrap();
        assert!(!probe_ready(&origin));
    }

    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .expect("chmod fixture");
        }
        let _ = path;
    }
}
