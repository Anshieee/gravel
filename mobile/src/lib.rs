//! Touch-first native Workbench client (portable core).
//!
//! This library is the entire application: connection/profile handling,
//! pairing, session storage, the HTTP transport, and the `eframe`/`egui`
//! touch UI (in [`app`]). Platform entry points live here too:
//!
//! * host desktop (Linux/macOS/Windows): [`run_desktop`], used by
//!   `src/main.rs` — this is also the compile/behaviour harness on a
//!   development machine.
//! * Android: `android_main` (a `NativeActivity` entry point exported for
//!   `android-activity` via winit's re-export, so no Java/Kotlin is needed).
//! * iOS: [`workbench_ios_main`], called directly from the Rust binary
//!   entry in `src/main.rs` (winit invokes `UIApplicationMain`). Building
//!   the `.app` requires a Mac with the Apple SDKs; that part is
//!   documented in `README.md` and is *not* claimed as verified here.
//!
//! # Security model (mirrors the desktop client and CLI)
//!
//! * Only `https://` origins, or plain `http://` to a loopback host
//!   (`localhost`, `127.0.0.0/8`, `::1`), are accepted.
//! * Credentials in the server URL are rejected; tokens/codes are entered
//!   in password fields and sent as an `Authorization: Bearer` header or a
//!   JSON body field — never in a URL.
//! * Redirects are never followed (`Policy::none()`), so a bearer token
//!   cannot leak to a redirect target.
//! * Response bodies are read streaming with a hard size cap.
//! * The paired/manual bearer token is persisted only in an app-private
//!   file (`0600`, directory `0700` where the platform supports it),
//!   never logged, and is cleared on Forget or when the server rejects a
//!   saved session with 401. This is app-private file storage, *not*
//!   Android Keystore / iOS Keychain — see `README.md`.

pub mod app;

use std::{
    fmt,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use app::MobileApp;
use reqwest::{Client, Method, Url};

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:7878";
/// Mirrors the server's prompt size limit (`MAX_PROMPT` in `server.rs`).
pub const MAX_PROMPT_BYTES: usize = 60_000;
/// Upper bound on a single API response body this client will parse.
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CREDENTIAL_BYTES: usize = 512;
const MAX_PAIR_CODE_BYTES: usize = 128;

// ---------------------------------------------------------------------------
// Validation (pure; unit-tested below)
// ---------------------------------------------------------------------------

/// True for `localhost` and loopback IP hosts. Mirrors
/// `workbench::server::local_url` in the host server exactly.
pub fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Validate and normalize a server URL to its origin: no credentials,
/// HTTPS everywhere except plain HTTP to a loopback host. Any path,
/// query, or fragment is dropped so stored profiles stay origin-only.
pub fn validate_server_url(raw: &str) -> Result<Url, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(
            "Server URL is empty. Enter e.g. https://your-server.example or http://127.0.0.1:7878"
                .into(),
        );
    }
    let mut url = Url::parse(raw).map_err(|e| format!("Invalid server URL {raw:?}: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(
            "Server URL cannot contain credentials. Use the token or pairing field instead.".into(),
        );
    }
    let host = url.host_str().unwrap_or_default();
    if host.is_empty() {
        return Err("Server URL must contain a host.".into());
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_host(host) => {}
        "http" => {
            return Err(
                "Remote server URLs must use HTTPS. Plain HTTP is only allowed for \
                 loopback hosts (localhost, 127.0.0.0/8, ::1) — e.g. via `adb reverse` \
                 or an SSH tunnel to this device."
                    .into(),
            );
        }
        other => {
            return Err(format!(
                "Unsupported server URL scheme {other:?}; use http (loopback only) or https."
            ));
        }
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Trim a credential (bearer token or pairing code) and reject anything
/// that cannot safely appear in a header/body (whitespace inside,
/// controls, non-ASCII). Empty is an error.
pub fn clean_credential(raw: &str, what: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(format!("{what} is empty."));
    }
    if value.len() > MAX_CREDENTIAL_BYTES {
        return Err(format!("{what} is too long ({} bytes).", value.len()));
    }
    if !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!(
            "{what} contains whitespace, control, or non-ASCII characters."
        ));
    }
    Ok(value.to_owned())
}

pub fn clean_pair_code(raw: &str) -> Result<String, String> {
    let code = clean_credential(raw, "Pairing code")?;
    if code.len() > MAX_PAIR_CODE_BYTES {
        return Err("Pairing code is too long.".into());
    }
    Ok(code)
}

/// Validate a token returned by pairing: `wbd_` + 64 hex chars (mirrors
/// `redeem_pairing` in the host CLI).
pub fn is_valid_device_token(token: &str) -> bool {
    token
        .strip_prefix("wbd_")
        .is_some_and(|suffix| suffix.len() == 64 && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Validate a composer prompt. Returns the prompt unchanged (formatting
/// preserved) when it is non-blank and within the server's size limit.
pub fn validate_prompt(text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Err("Type a message first.".into());
    }
    if text.len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "Message is too large ({} bytes; limit is {MAX_PROMPT_BYTES}).",
            text.len()
        ));
    }
    Ok(text.to_owned())
}

/// Whether this session's access level permits mutations. Unknown/manual
/// admin tokens (`None`) are allowed through to the server, which remains
/// the authority and answers 403 for read-only principals.
pub fn access_allows_mutation(access: Option<&str>) -> bool {
    access != Some("read-only")
}

// ---------------------------------------------------------------------------
// API data types (mirror the server's JSON; see host `store.rs`/`devices.rs`)
// Only the endpoints in README.md are used.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Thread {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    pub status: String,
    pub writable: bool,
    pub cwd: String,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub pinned: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub id: i64,
    #[serde(default)]
    pub thread_id: i64,
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub id: i64,
    #[serde(default)]
    pub thread_id: i64,
    pub status: String,
    #[serde(default)]
    pub started_at: i64,
    #[serde(default)]
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueuedPrompt {
    pub id: i64,
    pub prompt: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PendingApproval {
    pub request_id: String,
    pub title: String,
    pub details: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderInfo {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub command: String,
    pub available: bool,
}

/// `GET /api/v1/threads/{id}` payload.
#[derive(Debug, Clone, Deserialize)]
pub struct Snapshot {
    pub thread: Thread,
    #[serde(default)]
    pub messages: Vec<Message>,
    #[serde(default)]
    pub runs: Vec<Run>,
    #[serde(default)]
    pub queue: Vec<QueuedPrompt>,
    #[serde(default)]
    pub approvals: Vec<PendingApproval>,
}

/// `POST /api/v1/threads/{id}/send` response.
#[derive(Debug, Clone, Deserialize)]
pub struct AcceptedRun {
    pub thread_id: i64,
    pub run_id: Option<i64>,
    pub queued_id: Option<i64>,
}

/// `POST /api/v1/auth/pair/redeem` response (`{token, id, access}`).
#[derive(Debug, Clone, Deserialize)]
pub struct PairResponse {
    pub token: String,
    pub id: i64,
    pub access: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PairRequest {
    pub code: String,
    /// Omitted when `None` (server then grants the code's issued access).
    /// `Some("read-only")` downgrades an operator code; the server refuses
    /// upgrades, so asking for more than issued simply fails pairing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalDecision {
    pub request_id: String,
    pub approved: bool,
}

#[derive(Debug, Clone)]
pub struct ListsData {
    pub providers: Vec<ProviderInfo>,
    pub projects: Vec<Project>,
    pub threads: Vec<Thread>,
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ApiError {
    pub message: String,
    pub unauthorized: bool,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

fn api_err(message: impl Into<String>) -> ApiError {
    ApiError {
        message: message.into(),
        unauthorized: false,
    }
}

/// HTTP client with the mobile security defaults: no redirects (a token
/// must never follow one to another origin), bounded timeouts.
pub fn http_client() -> Result<Client, ApiError> {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-mobile/0.1")
        .build()
        .map_err(|e| api_err(format!("Could not build the HTTP client: {e}")))
}

fn api_url(origin: &Url, route: &str) -> Url {
    let mut url = origin.clone();
    url.set_path(&format!("/api/v1{route}"));
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// Human-readable detail for a non-success response, with 401/403 hints.
fn server_error_detail(status: reqwest::StatusCode, body: &[u8]) -> ApiError {
    let detail = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(body);
            let excerpt: String = text.trim().chars().take(300).collect();
            if excerpt.is_empty() {
                "empty response body".to_owned()
            } else {
                excerpt
            }
        });
    let mut message = format!("Server returned {status}: {detail}");
    let unauthorized = match status.as_u16() {
        401 => {
            message.push_str(" — check the token or pairing code (it may be expired or revoked)");
            true
        }
        403 => {
            message.push_str(
                " — this device may have read-only access, or the server rejected the request",
            );
            false
        }
        421 => {
            message.push_str(" — the server expects a different host for its public origin");
            false
        }
        _ => false,
    };
    ApiError {
        message,
        unauthorized,
    }
}

/// Read a response body streaming, with a hard cap so a hostile or broken
/// server cannot exhaust memory. Non-2xx (including 3xx, since redirects
/// are never followed) becomes an [`ApiError`].
async fn read_body_capped(
    mut response: reqwest::Response,
) -> Result<(reqwest::StatusCode, Vec<u8>), ApiError> {
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| api_err(format!("Could not read the server response: {e}")))?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(api_err(format!(
                "Server response is too large (limit is {MAX_RESPONSE_BYTES} bytes)"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

async fn request_bytes(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    route: &str,
    body: Option<Value>,
) -> Result<Vec<u8>, ApiError> {
    // Defence in depth: never put an un-sanitised credential in a header.
    let clean_token = match token {
        Some(raw) if !raw.trim().is_empty() => {
            Some(clean_credential(raw, "Access token").map_err(api_err)?)
        }
        _ => None,
    };
    let mut request = client.request(method, api_url(origin, route));
    if let Some(token) = &clean_token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|e| {
        api_err(format!(
            "Could not reach the Workbench server at {origin}: {e}"
        ))
    })?;
    let (status, bytes) = read_body_capped(response).await?;
    if !status.is_success() {
        return Err(server_error_detail(status, &bytes));
    }
    Ok(bytes)
}

async fn request_json<T: serde::de::DeserializeOwned>(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    route: &str,
    body: Option<Value>,
) -> Result<T, ApiError> {
    let bytes = request_bytes(client, method, origin, token, route, body).await?;
    serde_json::from_slice(&bytes).map_err(|e| {
        api_err(format!(
            "Server returned a body that is not valid JSON: {e}"
        ))
    })
}

/// `GET /api/v1/providers` + `GET /api/v1/projects` + `GET /api/v1/threads`
/// concurrently (plain GET; the server defaults `archived=false`).
pub async fn fetch_lists(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<ListsData, ApiError> {
    let providers =
        request_json::<Vec<ProviderInfo>>(client, Method::GET, origin, token, "/providers", None);
    let projects =
        request_json::<Vec<Project>>(client, Method::GET, origin, token, "/projects", None);
    let threads = request_json::<Vec<Thread>>(client, Method::GET, origin, token, "/threads", None);
    let (providers, projects, threads) = tokio::join!(providers, projects, threads);
    Ok(ListsData {
        providers: providers?,
        projects: projects?,
        threads: threads?,
    })
}

pub async fn fetch_threads(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<Thread>, ApiError> {
    request_json(client, Method::GET, origin, token, "/threads", None).await
}

pub async fn fetch_snapshot(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Snapshot, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}"),
        None,
    )
    .await
}

/// `POST /api/v1/auth/pair/redeem` with `{code, access?}`. The returned
/// device token is validated (`wbd_` + 64 hex) before it can be stored.
pub async fn redeem_pairing(
    client: &Client,
    origin: &Url,
    code: &str,
    access_request: Option<&str>,
) -> Result<PairResponse, ApiError> {
    let code = clean_pair_code(code).map_err(api_err)?;
    let body = serde_json::to_value(PairRequest {
        code,
        access: access_request.map(str::to_owned),
    })
    .map_err(|e| api_err(format!("Could not encode the pairing request: {e}")))?;
    // Pairing is unauthenticated by design; never send an existing token.
    let paired: PairResponse = request_json(
        client,
        Method::POST,
        origin,
        None,
        "/auth/pair/redeem",
        Some(body),
    )
    .await?;
    if !is_valid_device_token(&paired.token) {
        return Err(api_err(
            "Pairing response contained an invalid device token; nothing was saved.",
        ));
    }
    Ok(paired)
}

pub async fn send_prompt(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    prompt: &str,
) -> Result<AcceptedRun, ApiError> {
    let prompt = validate_prompt(prompt).map_err(api_err)?;
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/send"),
        Some(serde_json::json!({ "prompt": prompt })),
    )
    .await
}

pub async fn cancel_thread(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<(), ApiError> {
    request_bytes(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/cancel"),
        None,
    )
    .await
    .map(|_| ())
}

/// `POST /api/v1/threads/{id}/approval` with `{request_id, approved}`.
pub async fn decide_approval(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    request_id: &str,
    approved: bool,
) -> Result<(), ApiError> {
    let decision = ApprovalDecision {
        request_id: request_id.to_owned(),
        approved,
    };
    let body = serde_json::to_value(&decision)
        .map_err(|e| api_err(format!("Could not encode the approval: {e}")))?;
    request_bytes(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/approval"),
        Some(body),
    )
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------------------
// Session storage (app-private; see module docs for honest limits)
// ---------------------------------------------------------------------------

/// Non-secret profile data persisted alongside the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProfile {
    pub server_url: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub device_id: Option<i64>,
    #[serde(default)]
    pub access: Option<String>,
}

/// Synchronous, tiny-file session store. The UI thread only touches it for
/// sub-kilobyte profile/token writes on connect/pair/forget; all network
/// work stays off-thread.
pub trait SessionStore: Send {
    fn profile(&self) -> Option<&StoredProfile>;
    fn token(&self) -> Option<&str>;
    /// Persist profile and (if `Some`) token. A `None` token leaves any
    /// previously stored token untouched; use [`SessionStore::clear_token`]
    /// to drop it.
    fn save(&mut self, profile: StoredProfile, token: Option<&str>) -> std::io::Result<()>;
    fn clear_token(&mut self) -> std::io::Result<()>;
    fn clear_all(&mut self) -> std::io::Result<()>;
}

/// In-memory store (tests, and platforms with no writable private dir).
#[derive(Default)]
pub struct MemorySessionStore {
    profile: Option<StoredProfile>,
    token: Option<String>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionStore for MemorySessionStore {
    fn profile(&self) -> Option<&StoredProfile> {
        self.profile.as_ref()
    }
    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
    fn save(&mut self, profile: StoredProfile, token: Option<&str>) -> std::io::Result<()> {
        self.profile = Some(profile);
        if let Some(token) = token {
            self.token = Some(token.to_owned());
        }
        Ok(())
    }
    fn clear_token(&mut self) -> std::io::Result<()> {
        self.token = None;
        Ok(())
    }
    fn clear_all(&mut self) -> std::io::Result<()> {
        self.profile = None;
        self.token = None;
        Ok(())
    }
}

/// File-backed store in an app-private directory:
/// `profile.json` (non-secret) + `access-token` (`0600`).
pub struct FileSessionStore {
    dir: Option<PathBuf>,
    profile: Option<StoredProfile>,
    token: Option<String>,
}

impl FileSessionStore {
    /// Load any existing profile/token from `dir` (`None` = memory-only).
    pub fn load(dir: Option<PathBuf>) -> Self {
        let mut store = Self {
            dir,
            profile: None,
            token: None,
        };
        if let Some(dir) = &store.dir {
            if let Ok(raw) = fs::read_to_string(dir.join("profile.json"))
                && let Ok(profile) = serde_json::from_str::<StoredProfile>(&raw)
                && validate_server_url(&profile.server_url).is_ok()
            {
                store.profile = Some(profile);
            }
            if let Ok(raw) = fs::read_to_string(dir.join("access-token"))
                && let Ok(token) = clean_credential(&raw, "Access token")
            {
                store.token = Some(token);
            }
        }
        store
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    fn ensure_dir(&self) -> std::io::Result<Option<PathBuf>> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        Ok(Some(dir.clone()))
    }

    fn write_private(dir: &Path, name: &str, contents: &str) -> std::io::Result<()> {
        // Write to a private temp file, fsync, then rename over the target
        // so a crash cannot leave a half-written credential.
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        {
            let mut file = options.open(&tmp)?;
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, dir.join(name))
    }
}

impl SessionStore for FileSessionStore {
    fn profile(&self) -> Option<&StoredProfile> {
        self.profile.as_ref()
    }
    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
    fn save(&mut self, profile: StoredProfile, token: Option<&str>) -> std::io::Result<()> {
        self.profile = Some(profile.clone());
        if let Some(token) = token {
            self.token = Some(token.to_owned());
        }
        if let Some(dir) = self.ensure_dir()? {
            let json = serde_json::to_string_pretty(&profile)
                .map_err(|e| std::io::Error::other(e.to_string()))?;
            Self::write_private(&dir, "profile.json", &json)?;
            if let Some(token) = &self.token {
                Self::write_private(&dir, "access-token", token)?;
            }
        }
        Ok(())
    }
    fn clear_token(&mut self) -> std::io::Result<()> {
        self.token = None;
        if let Some(dir) = self.ensure_dir()? {
            let _ = fs::remove_file(dir.join("access-token"));
        }
        Ok(())
    }
    fn clear_all(&mut self) -> std::io::Result<()> {
        self.profile = None;
        self.token = None;
        if let Some(dir) = self.ensure_dir()? {
            let _ = fs::remove_file(dir.join("access-token"));
            let _ = fs::remove_file(dir.join("profile.json"));
        }
        Ok(())
    }
}

/// Where a host/iOS build keeps its session. Override with
/// `WORKBENCH_MOBILE_HOME`. Android passes its own internal-data path.
pub fn default_session_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("WORKBENCH_MOBILE_HOME")
        && !dir.trim().is_empty()
    {
        return Some(PathBuf::from(dir.trim()));
    }
    #[cfg(not(target_os = "android"))]
    {
        directories::ProjectDirs::from("codes", "workbench", "WorkbenchMobile")
            .map(|dirs| dirs.data_dir().to_path_buf())
    }
    #[cfg(target_os = "android")]
    {
        None
    }
}

/// App construction configuration shared by every platform entry point.
#[derive(Debug, Clone)]
pub struct MobileConfig {
    pub session_dir: Option<PathBuf>,
    /// Initial server URL (env `WORKBENCH_URL` on host builds).
    pub initial_url: Option<String>,
}

impl MobileConfig {
    pub fn from_env(session_dir: Option<PathBuf>) -> Self {
        Self {
            session_dir,
            initial_url: std::env::var("WORKBENCH_URL")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        }
    }
    pub fn session_dir_or_default(self) -> Self {
        Self {
            session_dir: self.session_dir.or_else(default_session_dir),
            ..self
        }
    }
}

pub fn mobile_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Could not start the background network runtime: {e}"))
}

// ---------------------------------------------------------------------------
// Platform entry points
// ---------------------------------------------------------------------------

fn mobile_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Workbench")
            .with_app_id("workbench-mobile"),
        ..Default::default()
    }
}

fn build_app(
    cc: &eframe::CreationContext<'_>,
    config: MobileConfig,
) -> Result<Box<dyn eframe::App>, Box<dyn std::error::Error + Send + Sync>> {
    let runtime = mobile_runtime().map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::other(e))
    })?;
    let client = http_client().map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::other(e.message))
    })?;
    Ok(Box::new(MobileApp::new(
        config,
        runtime,
        client,
        cc.egui_ctx.clone(),
    )))
}

/// Host desktop entry (also the verification harness: the same UI binary
/// runs on Linux with Wayland/X11 for compile + smoke checks).
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn run_desktop() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = MobileConfig::from_env(None).session_dir_or_default();
    let mut options = mobile_options();
    options.viewport = options
        .viewport
        .with_inner_size(eframe::egui::Vec2::new(430.0, 860.0))
        .with_min_inner_size(eframe::egui::Vec2::new(360.0, 560.0));
    eframe::run_native(
        "Workbench",
        options,
        Box::new(move |cc| build_app(cc, config.clone())),
    )
    .map_err(|error| -> Box<dyn std::error::Error + Send + Sync> {
        Box::new(std::io::Error::other(format!("{error}")))
    })
}

/// Android `NativeActivity` entry point. `android-activity` (via winit's
/// re-export) calls this once the activity is created; the app-private
/// internal-data path becomes the session directory.
#[cfg(target_os = "android")]
#[no_mangle]
pub unsafe extern "C" fn android_main(app: winit::platform::android::activity::AndroidApp) {
    let config = MobileConfig::from_env(Some(app.internal_data_path().to_path_buf()))
        .session_dir_or_default();
    let mut options = mobile_options();
    options.android_app = Some(app);
    if let Err(error) = eframe::run_native(
        "Workbench",
        options,
        Box::new(move |cc| build_app(cc, config.clone())),
    ) {
        // No UI to report into yet; a panic surfaces in logcat.
        panic!("Workbench mobile failed to start: {error}");
    }
}

/// iOS entry point, called directly from the Rust binary entry in
/// `src/main.rs`. `run_native` drives winit's `UIApplicationMain`
/// internally on iOS; package the resulting executable with
/// `ios/Info.plist` as the app bundle's executable. Packaging/signing a
/// `.app` requires a Mac with the Apple SDKs — see `README.md`.
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn workbench_ios_main() {
    let config = MobileConfig::from_env(None).session_dir_or_default();
    if let Err(error) = eframe::run_native(
        "Workbench",
        mobile_options(),
        Box::new(move |cc| build_app(cc, config.clone())),
    ) {
        panic!("Workbench mobile failed to start: {error}");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rules() {
        assert!(validate_server_url("https://example.com").is_ok());
        assert!(validate_server_url("http://127.0.0.1:7878").is_ok());
        assert!(validate_server_url("http://127.0.0.2:7878").is_ok());
        assert!(validate_server_url("http://[::1]:7878").is_ok());
        assert!(validate_server_url("http://localhost:7878").is_ok());
        assert!(validate_server_url("http://192.168.1.10:7878").is_err());
        assert!(validate_server_url("http://example.com").is_err());
        assert!(validate_server_url("ftp://127.0.0.1").is_err());
        assert!(validate_server_url("").is_err());
        assert!(validate_server_url("   ").is_err());
        assert!(validate_server_url("https://user:pass@example.com").is_err());
        assert!(validate_server_url("https://user@example.com").is_err());
        // Path/query/fragment are stripped to the origin.
        let url = validate_server_url("https://example.com/some/path?q=1#frag").unwrap();
        assert_eq!(url.as_str(), "https://example.com/");
    }

    #[test]
    fn credential_rules() {
        assert_eq!(
            clean_credential("  abc123  ", "Access token").unwrap(),
            "abc123"
        );
        assert!(clean_credential("", "Access token").is_err());
        assert!(clean_credential("a b", "Access token").is_err());
        assert!(clean_credential("a\tb", "Access token").is_err());
        assert!(clean_credential("åbc", "Access token").is_err());
        assert_eq!(clean_pair_code(" wbp_abc ").unwrap(), "wbp_abc");
        assert!(is_valid_device_token(&format!("wbd_{}", "a".repeat(64))));
        assert!(!is_valid_device_token(&format!("wbd_{}", "a".repeat(63))));
        assert!(!is_valid_device_token(&format!("wbd_{}", "g".repeat(64))));
        assert!(!is_valid_device_token("wbp_abc"));
    }

    #[test]
    fn pair_request_omits_access_when_none() {
        let none = serde_json::to_value(PairRequest {
            code: "wbp_x".into(),
            access: None,
        })
        .unwrap();
        assert_eq!(none, serde_json::json!({ "code": "wbp_x" }));
        let downgrade = serde_json::to_value(PairRequest {
            code: "wbp_x".into(),
            access: Some("read-only".into()),
        })
        .unwrap();
        assert_eq!(
            downgrade,
            serde_json::json!({ "code": "wbp_x", "access": "read-only" })
        );
    }

    #[test]
    fn prompt_and_access_rules() {
        assert!(validate_prompt("  ").is_err());
        assert!(validate_prompt("hello").is_ok());
        assert!(validate_prompt(&"x".repeat(MAX_PROMPT_BYTES + 1)).is_err());
        assert!(access_allows_mutation(None));
        assert!(access_allows_mutation(Some("operator")));
        assert!(access_allows_mutation(Some("admin")));
        assert!(!access_allows_mutation(Some("read-only")));
    }

    #[test]
    fn approval_body_shape() {
        let body = serde_json::to_value(ApprovalDecision {
            request_id: "item-5".into(),
            approved: false,
        })
        .unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "request_id": "item-5", "approved": false })
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "workbench-mobile-test-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn file_store_roundtrip_and_clear() {
        let dir = temp_dir("store");
        let profile = StoredProfile {
            server_url: "http://127.0.0.1:7878/".into(),
            label: "Phone".into(),
            device_id: Some(7),
            access: Some("operator".into()),
        };
        let mut store = FileSessionStore::load(Some(dir.clone()));
        store.save(profile.clone(), Some("wbd_secret")).unwrap();
        assert_eq!(store.token(), Some("wbd_secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join("access-token"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "token file must be 0600");
        }
        let reloaded = FileSessionStore::load(Some(dir.clone()));
        assert_eq!(reloaded.token(), Some("wbd_secret"));
        assert_eq!(reloaded.profile().unwrap().device_id, Some(7));
        let mut reloaded = reloaded;
        reloaded.clear_token().unwrap();
        assert_eq!(reloaded.token(), None);
        assert!(reloaded.profile().is_some());
        reloaded.clear_all().unwrap();
        assert!(reloaded.profile().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_ignore_bad_profile_but_keep_good_token() {
        let dir = temp_dir("badprofile");
        fs::write(dir.join("profile.json"), "not json").unwrap();
        fs::write(dir.join("access-token"), "tok123\n").unwrap();
        let store = FileSessionStore::load(Some(dir.clone()));
        assert!(store.profile().is_none());
        assert_eq!(store.token(), Some("tok123"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_store_roundtrip() {
        let mut store = MemorySessionStore::new();
        store
            .save(
                StoredProfile {
                    server_url: "https://example.com/".into(),
                    label: String::new(),
                    device_id: None,
                    access: None,
                },
                Some("t"),
            )
            .unwrap();
        assert_eq!(store.token(), Some("t"));
        store.clear_all().unwrap();
        assert!(store.profile().is_none() && store.token().is_none());
    }
}
