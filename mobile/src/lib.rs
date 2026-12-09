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

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as WebSocketError, Message as SocketMessage,
        client::IntoClientRequest,
        handshake::client::Request as WebSocketRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::WebSocketConfig,
    },
};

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
// New-task flow: project / provider+model / branch destination (PARITY §3)
// ---------------------------------------------------------------------------
//
// Mirrors upstream `NewTaskRouteScreen` (project picker) and
// `NewTaskContextPickerScreens` (environment/branch/repositories pickers) as
// far as this server's real APIs go:
//
// * project: `GET /api/v1/projects` (already used for the project list);
// * provider: `GET /api/v1/providers` (id/label/available — the host reports
//   no model catalogue there, and the WS `server.refreshProviders` /
//   `server.listTextGeneratorModels` answers carry empty `models`, so the
//   model is an optional free-text override plus suggestions harvested from
//   existing threads, exactly like the web draft composer);
// * branch list: WS `vcs.listRefs` over `/ws?orchestrationProtocol=2`;
// * creation: `POST /api/v1/threads` with `{project_id, branch?, title,
//   provider, model?, writable}` — on this server `branch: None` runs in the
//   project folder itself and `branch: Some(name)` creates a fresh worktree
//   on that branch (creating the branch from HEAD when it does not exist).
//   That is deliberately *not* upstream's local-mode "check out the branch
//   in the project folder" semantics; the UI labels it as a worktree.
// * environment: this client holds exactly one server connection, so the
//   upstream environment picker has nothing to switch between (see app.rs).

/// One row of a WS `vcs.listRefs` answer (`VcsRef`-shaped).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BranchRef {
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "isRemote")]
    pub is_remote: bool,
    #[serde(default, rename = "remoteName")]
    pub remote_name: Option<String>,
    #[serde(default)]
    pub current: bool,
    #[serde(default, rename = "isDefault")]
    pub is_default: bool,
    #[serde(default, rename = "worktreePath")]
    pub worktree_path: Option<String>,
}

/// Where a new task runs, in this server's terms (see the section comment).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchDestination {
    /// `branch` omitted: the thread shares the project folder as-is.
    ProjectFolder,
    /// `branch: Some(name)`: the server creates a worktree on `name`.
    Worktree(String),
}

impl BranchDestination {
    pub fn branch_param(&self) -> Option<String> {
        match self {
            BranchDestination::ProjectFolder => None,
            BranchDestination::Worktree(name) => Some(name.clone()),
        }
    }

    pub fn label(&self, project_path: &str, current_branch: Option<&str>) -> String {
        match self {
            BranchDestination::ProjectFolder => match current_branch {
                Some(branch) if !branch.is_empty() => {
                    format!("Current checkout · {branch} — {project_path}")
                }
                _ => format!("Project folder · {project_path}"),
            },
            BranchDestination::Worktree(name) => format!("New worktree on “{name}”"),
        }
    }
}

/// `POST /api/v1/threads` body. Field-for-field the server's `NewThread`
/// (flattened `Settings`); `None` fields are omitted, never sent as null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewThreadRequest {
    pub project_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub title: String,
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub writable: bool,
}

/// Outcome of [`create_task`]: the created thread plus the first prompt's
/// fate. A prompt failure does not un-create the thread.
#[derive(Debug, Clone)]
pub struct CreatedTask {
    pub thread: Thread,
    pub run: Option<AcceptedRun>,
    pub prompt_error: Option<String>,
}

/// `GET /api/v1/threads/{id}/git` payload (status/diff/log text).
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadGitView {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub diff: String,
    #[serde(default)]
    pub log: String,
}

/// Result of [`fetch_project_branches`]. `refs` is empty (with `note` set)
/// when no live list could be obtained; the typed-branch path stays usable.
/// `is_repo: None` means "unknown" (no source answered), distinct from a
/// confirmed non-repository (`Some(false)`), so the UI never tells a user
/// their project is not a repo merely because the listing failed.
#[derive(Debug, Clone)]
pub struct ProjectBranches {
    pub refs: Vec<BranchRef>,
    pub is_repo: Option<bool>,
    pub current_branch: Option<String>,
    pub note: Option<String>,
}

/// Branch-name rules mirroring the server's `workspace::validate_branch_name`
/// (which `POST /threads` reaches via `worktree()`), so invalid names are
/// refused in the UI instead of round-tripping a server error.
pub fn validate_branch_name(branch: &str) -> Result<String, String> {
    let invalid = |reason: &str| format!("Invalid branch name {branch:?}: {reason}");
    if branch.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if branch != branch.trim() {
        return Err(invalid("must not have surrounding whitespace"));
    }
    if branch.starts_with('-') {
        return Err(invalid("must not start with '-'"));
    }
    if branch.starts_with('/') || branch.starts_with('.') {
        return Err(invalid("must not start with '/' or '.'"));
    }
    if branch.ends_with('/') || branch.ends_with('.') || branch.ends_with(".lock") {
        return Err(invalid("must not end with '/', '.', or '.lock'"));
    }
    if branch == "@" || branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return Err(invalid("contains a forbidden sequence"));
    }
    for ch in branch.chars() {
        if ch.is_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\') {
            return Err(invalid("contains a forbidden character"));
        }
    }
    for component in branch.split('/') {
        if component.starts_with('.') || component.ends_with(".lock") {
            return Err(invalid("a component starts with '.' or ends with '.lock'"));
        }
    }
    Ok(branch.to_owned())
}

/// Upstream `sanitizeNewRefName`: trim ASCII whitespace and collapse inner
/// ASCII-whitespace runs to single `-`s, so a search box cannot inject
/// whitespace into a ref query. Used for branch-picker searches only —
/// validating a destination branch goes through [`validate_branch_name`].
pub fn sanitize_branch_query(raw: &str) -> String {
    let is_ws = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c' | '\x0b');
    let mut out = String::with_capacity(raw.len());
    let mut pending_dash = false;
    for c in raw.trim_matches(|c| is_ws(c)).chars() {
        if is_ws(c) {
            pending_dash = true;
        } else {
            if pending_dash {
                out.push('-');
                pending_dash = false;
            }
            out.push(c);
        }
    }
    out
}

/// Case-insensitive substring filter over branch names (upstream
/// `filterNewTaskBranches`); an empty sanitized query keeps every branch.
pub fn filter_branches(branches: &[BranchRef], query: &str) -> Vec<BranchRef> {
    let needle = sanitize_branch_query(query).to_lowercase();
    if needle.is_empty() {
        return branches.to_vec();
    }
    branches
        .iter()
        .filter(|b| b.name.to_lowercase().contains(&needle))
        .cloned()
        .collect()
}

/// Case-insensitive substring filter over project names and paths
/// (upstream `filterProjectScopes` notion, single-environment edition).
pub fn filter_projects(projects: &[Project], query: &str) -> Vec<Project> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return projects.to_vec();
    }
    projects
        .iter()
        .filter(|p| {
            p.name.to_lowercase().contains(&needle) || p.path.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// Distinct, sorted model names already used with `provider` by threads on
/// this host. The server publishes no model catalogue, so these real, host-
/// proven identifiers are the only honest suggestions; anything else is
/// free text the caller types (and the provider CLI judges).
pub fn models_for_provider(threads: &[Thread], provider: &str) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for thread in threads {
        if thread.provider != provider {
            continue;
        }
        if let Some(model) = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            && !models.iter().any(|m| m == model)
        {
            models.push(model.to_owned());
        }
    }
    models.sort();
    models
}

/// Title fallback mirroring the server's draft form: the prompt's first
/// non-blank line, capped at 120 chars, or `"New task"`.
pub fn default_title_from_prompt(prompt: &str) -> String {
    for line in prompt.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(120).collect();
        }
    }
    "New task".to_owned()
}

/// Clean an optional model override with the server's `Settings::validate`
/// model rules (≤256 bytes, no leading `-`, no whitespace/control). Blank
/// means "provider default" (`None`).
pub fn clean_model(raw: &str) -> Result<Option<String>, String> {
    let model = raw.trim();
    if model.is_empty() {
        return Ok(None);
    }
    if model.len() > 256
        || model.starts_with('-')
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(
            "Model must be a single identifier without whitespace (the host passes it to the \
             provider CLI verbatim). Leave it blank for the provider default."
                .into(),
        );
    }
    Ok(Some(model.to_owned()))
}

fn validate_title(title: &str) -> Result<String, String> {
    let title = title.trim();
    if title.is_empty() || title.len() > 240 || title.chars().any(char::is_control) {
        return Err("Title must be 1 to 240 bytes on one line.".into());
    }
    Ok(title.to_owned())
}

/// Build (and locally validate, mirroring the server) a new-thread request.
/// `known_providers`, when supplied, must contain `provider` as an available
/// entry — the same catalogue `GET /api/v1/providers` returned.
#[allow(clippy::too_many_arguments)]
pub fn build_new_thread_request(
    project_id: Option<i64>,
    destination: &BranchDestination,
    title: &str,
    prompt: &str,
    provider: &str,
    model: &str,
    writable: bool,
    known_providers: Option<&[ProviderInfo]>,
) -> Result<NewThreadRequest, String> {
    let project_id = project_id.ok_or_else(|| "Choose a project first.".to_owned())?;
    let title = if title.trim().is_empty() {
        validate_title(&default_title_from_prompt(prompt))?
    } else {
        validate_title(title)?
    };
    let provider = provider.trim();
    if provider.is_empty() {
        return Err("Choose a provider.".into());
    }
    if provider
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("Provider id contains whitespace or control characters.".into());
    }
    if let Some(known) = known_providers {
        match known.iter().find(|p| p.id == provider) {
            Some(info) if info.available => {}
            Some(_) => {
                return Err(format!(
                    "Provider “{}” ({provider}) is not available on the host \
                     (its command was not found there).",
                    known
                        .iter()
                        .find(|p| p.id == provider)
                        .map(|p| p.label.as_str())
                        .unwrap_or(provider)
                ));
            }
            None => return Err(format!("Unknown provider {provider:?} for this host.")),
        }
    }
    let branch = match destination {
        BranchDestination::ProjectFolder => None,
        BranchDestination::Worktree(name) => Some(validate_branch_name(name.trim())?),
    };
    Ok(NewThreadRequest {
        project_id,
        branch,
        title,
        provider: provider.to_owned(),
        model: clean_model(model)?,
        writable,
    })
}

/// `POST /api/v1/threads`, then (when `prompt` is a non-blank message)
/// `POST /api/v1/threads/{id}/send` for the first turn. The prompt is
/// validated before anything is created.
pub async fn create_task(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    request: &NewThreadRequest,
    prompt: Option<&str>,
) -> Result<CreatedTask, ApiError> {
    let prompt = match prompt {
        Some(text) if !text.trim().is_empty() => Some(validate_prompt(text).map_err(api_err)?),
        _ => None,
    };
    let body = serde_json::to_value(request)
        .map_err(|e| api_err(format!("Could not encode the new task: {e}")))?;
    let thread: Thread =
        request_json(client, Method::POST, origin, token, "/threads", Some(body)).await?;
    let mut created = CreatedTask {
        thread,
        run: None,
        prompt_error: None,
    };
    if let Some(text) = prompt {
        match send_prompt(client, origin, token, created.thread.id, &text).await {
            Ok(run) => created.run = Some(run),
            Err(error) => created.prompt_error = Some(error.message),
        }
    }
    Ok(created)
}

/// `GET /api/v1/threads/{id}/git` (`{status, diff, log}` text view).
pub async fn fetch_thread_git(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<ThreadGitView, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/git"),
        None,
    )
    .await
}

/// Current branch from `git status --porcelain=v1 --branch` text (the first
/// `## …` header): `## main...origin/main [ahead 1]` → `main`;
/// `## No commits yet on main` → `main`; detached HEAD → `None`.
pub fn current_branch_from_status(status: &str) -> Option<String> {
    let header = status.lines().next()?.trim().strip_prefix("## ")?;
    if let Some(rest) = header.strip_prefix("No commits yet on ") {
        let name = rest.split_whitespace().next()?;
        return (!name.is_empty()).then(|| name.to_owned());
    }
    if header == "HEAD (no branch)" || header.starts_with("HEAD ") {
        return None;
    }
    let branch = header.split("...").next()?.trim();
    let name = branch.split_whitespace().next()?;
    (!name.is_empty() && name != "HEAD").then(|| name.to_owned())
}

/// Branches for the new-task picker for `project_path`.
///
/// The primary source is `vcs.listRefs` over a loopback or TLS connection.
/// Fall back to the current branch of an existing thread in the project via
/// `GET /threads/{id}/git`, then an honest `note` with an empty list (the
/// typed-branch destination remains available). 401s are returned as errors
/// so the UI can drop the dead session instead of masking it as "no branches".
pub async fn fetch_project_branches(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    project_path: &str,
    fallback_thread_id: Option<i64>,
) -> Result<ProjectBranches, ApiError> {
    let mut note = match fetch_branches_ws(origin, token, project_path, "").await {
        Ok((refs, is_repo)) => {
            let current_branch = refs.iter().find(|r| r.current).map(|r| r.name.clone());
            return Ok(ProjectBranches {
                refs,
                is_repo: Some(is_repo),
                current_branch,
                note: None,
            });
        }
        Err(error) if error.unauthorized => return Err(error),
        Err(error) => Some(error.message),
    };
    // HTTP fallback: current branch of an existing thread sitting in the
    // project folder, from its git status header.
    if let Some(thread_id) = fallback_thread_id {
        match fetch_thread_git(client, origin, token, thread_id).await {
            Ok(view) => {
                let current = current_branch_from_status(&view.status);
                let refs = match &current {
                    Some(name) => vec![BranchRef {
                        name: name.clone(),
                        current: true,
                        ..BranchRef::default()
                    }],
                    None => Vec::new(),
                };
                // `git status` answered, so this is a repository (the
                // current branch is just unparseable when detached).
                return Ok(ProjectBranches {
                    is_repo: Some(true),
                    refs,
                    current_branch: current,
                    note,
                });
            }
            Err(error) if error.unauthorized => return Err(error),
            Err(error) => {
                if let Some(existing) = &note {
                    note = Some(format!(
                        "{existing} (Current-branch lookup also failed: {})",
                        error.message
                    ));
                } else {
                    note = Some(format!(
                        "Could not determine the current branch: {}",
                        error.message
                    ));
                }
            }
        }
    }
    Ok(ProjectBranches {
        refs: Vec::new(),
        is_repo: None,
        current_branch: None,
        note,
    })
}

// ---------------------------------------------------------------------------
// Effect RPC branch listing
// ---------------------------------------------------------------------------

const WS_OVERALL_TIMEOUT: Duration = Duration::from_secs(20);

fn branch_socket_request(origin: &Url, token: Option<&str>) -> Result<WebSocketRequest, ApiError> {
    let origin = validate_server_url(origin.as_str()).map_err(api_err)?;
    let mut url = origin
        .join("/ws?orchestrationProtocol=2")
        .map_err(|error| api_err(format!("Could not resolve the branch list URL: {error}")))?;
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme)
        .map_err(|()| api_err("Could not set the branch list scheme."))?;
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|error| api_err(format!("Could not build the branch list request: {error}")))?;
    if let Some(raw) = token.filter(|raw| !raw.trim().is_empty()) {
        let token = clean_credential(raw, "Access token").map_err(api_err)?;
        let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| api_err("Access token contains invalid characters."))?;
        value.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    Ok(request)
}

fn find_defect(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(defect) = map.get("defect").and_then(Value::as_str) {
                return Some(defect.to_owned());
            }
            map.values().find_map(find_defect)
        }
        Value::Array(items) => items.iter().find_map(find_defect),
        _ => None,
    }
}

fn parse_list_refs_response(value: Value) -> Result<(Vec<BranchRef>, bool), ApiError> {
    let payload = match value.get("exit") {
        Some(exit) => match exit.get("_tag").and_then(Value::as_str) {
            Some("Success") => exit
                .get("value")
                .cloned()
                .ok_or_else(|| api_err("Server branch-list reply had no value."))?,
            _ => {
                let defect =
                    find_defect(&value).unwrap_or_else(|| "unknown server error".to_owned());
                return Err(api_err(format!("Server refused the branch list: {defect}")));
            }
        },
        None => value,
    };
    let refs: Vec<BranchRef> = serde_json::from_value(
        payload
            .get("refs")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    )
    .map_err(|e| api_err(format!("Server returned an unreadable branch list: {e}")))?;
    let is_repo = payload
        .get("isRepo")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| !refs.is_empty());
    Ok((refs, is_repo))
}

/// Fetch one page of branch refs over the environment WebSocket.
pub async fn fetch_branches_ws(
    origin: &Url,
    token: Option<&str>,
    cwd: &str,
    query: &str,
) -> Result<(Vec<BranchRef>, bool), ApiError> {
    let cwd = cwd.trim();
    if cwd.is_empty() {
        return Err(api_err("Choose a project first."));
    }
    let request = branch_socket_request(origin, token)?;
    let payload = serde_json::json!({
        "_tag": "Request",
        "id": 1,
        "tag": "vcs.listRefs",
        "payload": {
            "cwd": cwd,
            "query": sanitize_branch_query(query),
            "refKind": "all",
            "includeMatchingRemoteRefs": true,
            "limit": 500,
        },
        "headers": [],
    });
    let work = async {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_RESPONSE_BYTES))
            .max_frame_size(Some(MAX_RESPONSE_BYTES));
        let (mut socket, _) = connect_async_with_config(request, Some(config), false)
            .await
            .map_err(|error| ApiError {
                unauthorized: matches!(&error, WebSocketError::Http(response) if response.status().as_u16() == 401),
                message: format!("Could not open the branch list connection: {error}"),
            })?;
        socket
            .send(SocketMessage::Text(payload.to_string().into()))
            .await
            .map_err(|error| api_err(format!("Could not request branches: {error}")))?;
        while let Some(message) = socket.next().await {
            match message.map_err(|error| api_err(format!("Could not read branches: {error}")))? {
                SocketMessage::Text(text) => {
                    let value = serde_json::from_str::<Value>(&text)
                        .map_err(|error| api_err(format!("Invalid branch list reply: {error}")))?;
                    if value["_tag"] == "Ping" {
                        socket
                            .send(SocketMessage::Text(r#"{"_tag":"Pong"}"#.into()))
                            .await
                            .map_err(|error| {
                                api_err(format!("Could not acknowledge the server: {error}"))
                            })?;
                        continue;
                    }
                    if value["_tag"] == "Exit"
                        && (value["requestId"] == 1 || value["requestId"] == "1")
                    {
                        let result = parse_list_refs_response(value);
                        let _ = socket.close(None).await;
                        return result;
                    }
                }
                SocketMessage::Close(_) => break,
                _ => {}
            }
        }
        Err(api_err("Server closed the branch list connection."))
    };
    tokio::time::timeout(WS_OVERALL_TIMEOUT, work)
        .await
        .map_err(|_| api_err("Branch list timed out."))?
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
// android-activity resolves this symbol using the Rust ABI.
#[unsafe(no_mangle)]
pub fn android_main(app: winit::platform::android::activity::AndroidApp) {
    let config = MobileConfig::from_env(app.internal_data_path()).session_dir_or_default();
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
pub fn workbench_ios_main() {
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

    // -- new-task flow (PARITY §3) -------------------------------------------

    fn sample_project(id: i64, name: &str, path: &str) -> Project {
        Project {
            id,
            name: name.to_owned(),
            path: path.to_owned(),
        }
    }

    fn sample_provider(id: &str, available: bool) -> ProviderInfo {
        ProviderInfo {
            id: id.to_owned(),
            label: id.to_owned(),
            command: id.to_owned(),
            available,
        }
    }

    #[test]
    fn branch_socket_enforces_loopback_or_tls_and_sets_authorization() {
        let origin = validate_server_url("https://example.com").unwrap();
        let request = branch_socket_request(&origin, Some("tok_test123")).unwrap();
        assert_eq!(
            request.uri().to_string(),
            "wss://example.com/ws?orchestrationProtocol=2"
        );
        assert_eq!(request.headers()[AUTHORIZATION], "Bearer tok_test123");
        let public_http = Url::parse("http://example.com").unwrap();
        assert!(branch_socket_request(&public_http, None).is_err());
    }

    #[test]
    fn branch_name_rules_mirror_server() {
        assert_eq!(validate_branch_name("main").unwrap(), "main");
        assert_eq!(
            validate_branch_name("fix/new-task").unwrap(),
            "fix/new-task"
        );
        for bad in [
            "",
            " main",
            "main ",
            "-main",
            "/main",
            ".main",
            "main/",
            "main.",
            "main.lock",
            "a..b",
            "a//b",
            "a@{b}",
            "@",
            "a b",
            "a:b",
            "a[b",
            "a\\b",
            "a/.hidden",
            "a/b.lock",
        ] {
            assert!(validate_branch_name(bad).is_err(), "expected err: {bad:?}");
        }
    }

    #[test]
    fn branch_query_sanitize_and_filter() {
        assert_eq!(
            sanitize_branch_query("  fix  now\t please "),
            "fix-now-please"
        );
        assert_eq!(sanitize_branch_query("   "), "");
        let branches = vec![
            BranchRef {
                name: "Main".into(),
                ..BranchRef::default()
            },
            BranchRef {
                name: "fix/new-task".into(),
                current: true,
                ..BranchRef::default()
            },
        ];
        assert_eq!(filter_branches(&branches, "").len(), 2);
        let hits = filter_branches(&branches, "NEW  task");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "fix/new-task");
        assert!(filter_branches(&branches, "nope").is_empty());
    }

    #[test]
    fn project_filter_and_model_suggestions() {
        let projects = vec![
            sample_project(1, "Alpha", "/repos/alpha"),
            sample_project(2, "Beta", "/srv/beta"),
        ];
        assert_eq!(filter_projects(&projects, "ALP").len(), 1);
        assert_eq!(filter_projects(&projects, "srv").len(), 1);
        assert_eq!(filter_projects(&projects, " ").len(), 2);

        let thread = |id, provider: &str, model: Option<&str>| Thread {
            id,
            project_id: 1,
            title: format!("t{id}"),
            provider: provider.to_owned(),
            model: model.map(str::to_owned),
            status: "idle".into(),
            writable: true,
            cwd: "/repos/alpha".into(),
            archived: false,
            pinned: false,
        };
        let threads = vec![
            thread(1, "codex", Some("gpt-x")),
            thread(2, "codex", Some("gpt-x")),
            thread(3, "codex", Some("gpt-a")),
            thread(4, "codex", None),
            thread(5, "claude", Some("sonnet")),
        ];
        assert_eq!(
            models_for_provider(&threads, "codex"),
            vec!["gpt-a".to_owned(), "gpt-x".to_owned()]
        );
        assert!(models_for_provider(&threads, "opencode").is_empty());
    }

    #[test]
    fn current_branch_parsing_from_git_status() {
        assert_eq!(
            current_branch_from_status("## main...origin/main [ahead 1]\n M f.rs").as_deref(),
            Some("main")
        );
        assert_eq!(
            current_branch_from_status("## No commits yet on dev").as_deref(),
            Some("dev")
        );
        assert_eq!(current_branch_from_status("## HEAD (no branch)"), None);
        assert_eq!(current_branch_from_status(""), None);
        assert_eq!(current_branch_from_status(" M unstaged.rs"), None);
    }

    #[test]
    fn new_thread_request_shape_and_validation() {
        let providers = vec![
            sample_provider("codex", true),
            sample_provider("claude", false),
        ];
        let current = BranchDestination::ProjectFolder;
        let request = build_new_thread_request(
            Some(3),
            &current,
            "  ",
            "Fix the parser\nplease",
            "codex",
            "  ",
            true,
            Some(&providers),
        )
        .unwrap();
        assert_eq!(request.project_id, 3);
        assert_eq!(request.branch, None);
        assert_eq!(request.title, "Fix the parser");
        assert_eq!(request.model, None);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "project_id": 3,
                "title": "Fix the parser",
                "provider": "codex",
                "writable": true,
            })
        );

        let worktree = BranchDestination::Worktree("feat/x".into());
        let request = build_new_thread_request(
            Some(3),
            &worktree,
            "T",
            "prompt",
            "codex",
            "gpt-x",
            false,
            Some(&providers),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "project_id": 3,
                "branch": "feat/x",
                "title": "T",
                "provider": "codex",
                "model": "gpt-x",
                "writable": false,
            })
        );
        assert_eq!(
            worktree.label("/repo", Some("main")),
            "New worktree on “feat/x”"
        );
        assert_eq!(
            current.label("/repo", Some("main")),
            "Current checkout · main — /repo"
        );
        assert_eq!(current.label("/repo", None), "Project folder · /repo");

        let base = |project: Option<i64>, dest: &BranchDestination, provider: &str, model: &str| {
            build_new_thread_request(
                project,
                dest,
                "T",
                "p",
                provider,
                model,
                false,
                Some(&providers),
            )
        };
        assert!(
            base(None, &current, "codex", "")
                .unwrap_err()
                .contains("project")
        );
        assert!(
            base(Some(1), &current, "claude", "")
                .unwrap_err()
                .contains("not available")
        );
        assert!(
            base(Some(1), &current, "nope", "")
                .unwrap_err()
                .contains("Unknown provider")
        );
        assert!(base(Some(1), &current, "codex", "has space").is_err());
        assert!(base(Some(1), &current, "codex", "-flag").is_err());
        assert!(
            base(
                Some(1),
                &BranchDestination::Worktree("-bad".into()),
                "codex",
                ""
            )
            .is_err()
        );
        assert_eq!(
            default_title_from_prompt("  \n\n  hello world  \n"),
            "hello world"
        );
        assert_eq!(default_title_from_prompt(""), "New task");
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> (String, String) {
        use tokio::io::AsyncReadExt as _;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
                .await
                .expect("stub read timed out")
                .unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf).into_owned();
            if let Some(pos) = text.find("\r\n\r\n") {
                let len = text[..pos]
                    .lines()
                    .filter_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                    })
                    .flatten()
                    .next()
                    .unwrap_or(0);
                if buf.len() >= pos + 4 + len {
                    break;
                }
            }
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        (head.to_owned(), body.to_owned())
    }

    async fn write_http(stream: &mut tokio::net::TcpStream, status: &str, body: &str) {
        use tokio::io::AsyncWriteExt as _;
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    }

    #[tokio::test]
    async fn create_task_posts_thread_then_first_prompt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut seen: Vec<(String, String, String)> = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) =
                    tokio::time::timeout(Duration::from_secs(10), listener.accept())
                        .await
                        .expect("stub accept timed out")
                        .unwrap();
                let (head, body) = read_http_request(&mut stream).await;
                let first = head.lines().next().unwrap_or("").to_owned();
                seen.push((first, head, body));
                if seen.len() == 1 {
                    write_http(
                        &mut stream,
                        "201 Created",
                        r#"{"id":42,"project_id":3,"title":"T","provider":"codex","model":null,"status":"idle","writable":true,"cwd":"/repo","archived":false,"pinned":false}"#,
                    )
                    .await;
                } else {
                    write_http(
                        &mut stream,
                        "202 Accepted",
                        r#"{"thread_id":42,"run_id":5,"queued_id":null}"#,
                    )
                    .await;
                }
            }
            seen
        });

        let origin = validate_server_url(&format!("http://127.0.0.1:{port}")).unwrap();
        let client = http_client().unwrap();
        let request = NewThreadRequest {
            project_id: 3,
            branch: Some("feat/x".into()),
            title: "T".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        };
        let created = tokio::time::timeout(
            Duration::from_secs(10),
            create_task(
                &client,
                &origin,
                Some("tok_test123"),
                &request,
                Some("hello agent"),
            ),
        )
        .await
        .expect("create_task timed out")
        .unwrap();
        assert_eq!(created.thread.id, 42);
        assert_eq!(created.run.as_ref().unwrap().run_id, Some(5));
        assert_eq!(created.prompt_error, None);

        let seen = server.await.unwrap();
        assert!(
            seen[0].0.starts_with("POST /api/v1/threads "),
            "{}",
            seen[0].0
        );
        assert!(
            seen[0]
                .1
                .to_lowercase()
                .contains("authorization: bearer tok_test123"),
            "{}",
            seen[0].1
        );
        let body: Value = serde_json::from_str(&seen[0].2).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "project_id": 3,
                "branch": "feat/x",
                "title": "T",
                "provider": "codex",
                "writable": true,
            })
        );
        assert!(
            seen[1].0.starts_with("POST /api/v1/threads/42/send "),
            "{}",
            seen[1].0
        );
    }

    #[tokio::test]
    async fn fetch_branches_ws_handshakes_and_parses_list_refs() {
        use tokio_tungstenite::{
            accept_hdr_async,
            tungstenite::handshake::server::{Request, Response},
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
                assert_eq!(request.headers()[AUTHORIZATION], "Bearer tok_test123");
                assert_eq!(
                    request.uri().path_and_query().unwrap().as_str(),
                    "/ws?orchestrationProtocol=2"
                );
                Ok(response)
            })
            .await
            .unwrap();
            let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(request["tag"], "vcs.listRefs");
            assert_eq!(request["payload"]["cwd"], "/repo");
            let reply = r#"{"_tag":"Exit","requestId":1,"exit":{"_tag":"Success","value":{"refs":[{"name":"main","isRemote":false,"remoteName":null,"current":true,"isDefault":true,"worktreePath":"/repo"},{"name":"feat/x","isRemote":false,"remoteName":null,"current":false,"isDefault":false,"worktreePath":null}],"isRepo":true,"hasPrimaryRemote":true,"nextCursor":null,"totalCount":2}}}"#;
            socket.send(SocketMessage::Text(reply.into())).await.unwrap();
            let _ = socket.next().await;
        });

        let origin = validate_server_url(&format!("http://127.0.0.1:{port}")).unwrap();
        let (refs, is_repo) = fetch_branches_ws(&origin, Some("tok_test123"), "/repo", "")
            .await
            .unwrap();
        assert!(is_repo);
        assert_eq!(refs.len(), 2);
        assert_eq!(refs[0].name, "main");
        assert!(refs[0].current && refs[0].is_default);
        assert_eq!(refs[1].name, "feat/x");
        server.await.unwrap();
    }
}
