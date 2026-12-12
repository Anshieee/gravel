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

/// Shared locale negotiation/catalogs with the web and desktop clients
/// (`src/i18n.rs` in the server crate; self-contained so this standalone
/// crate can include it without depending on the server). Message
/// templates come from `assets/i18n/*.json` (upstream MIT notice there).
#[path = "../../src/i18n.rs"]
pub mod i18n;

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

/// Refuse inline image previews above this many pixels (the fetched bytes
/// are already capped at [`MAX_RESPONSE_BYTES`]; this guards decompression
/// bombs in small-but-wide files).
pub const MAX_IMAGE_PIXELS: u64 = 100_000_000;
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
    #[serde(default)]
    pub full_access: bool,
    pub cwd: String,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub pinned: bool,
}

impl Thread {
    /// Canonical host runtime mode (mirrors `thread_runtime_mode`):
    /// full-access beats writable beats approval-required.
    pub fn runtime_mode(&self) -> &'static str {
        if self.full_access {
            "full-access"
        } else if self.writable {
            "auto-accept-edits"
        } else {
            "approval-required"
        }
    }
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

/// `GET /api/v1/threads/{id}/runs/{run_id}/diff`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RunDiffView {
    #[serde(default, rename = "run_id")]
    pub run_id: i64,
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub after: Option<String>,
}

pub async fn fetch_run_diff(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    run_id: i64,
) -> Result<RunDiffView, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/runs/{run_id}/diff"),
        None,
    )
    .await
}

/// `POST /api/v1/threads/{id}/runs/{run_id}/restore`.
pub async fn restore_run_checkpoint(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    run_id: i64,
) -> Result<Value, ApiError> {
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/runs/{run_id}/restore"),
        Some(serde_json::json!({})),
    )
    .await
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
    // Routes may carry an already-percent-encoded query (`?state=open&q=…`);
    // it is split off here so `set_path` never encodes the `?` itself.
    let (path, query) = match route.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (route, None),
    };
    url.set_path(&format!("/api/v1{path}"));
    url.set_query(query);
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
    request_bytes_with_header(client, method, origin, token, route, body, None).await
}

async fn request_bytes_with_header(
    client: &Client,
    method: Method,
    origin: &Url,
    token: Option<&str>,
    route: &str,
    body: Option<Value>,
    header: Option<(&str, &str)>,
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
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.map_err(|e| {
        api_err(format!(
            "Could not reach the T3 Code server at {origin}: {e}"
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

/// Text-attachment limits mirroring the host composer's staging
/// (`src/attachments.rs`): at most 10 files, 32 KiB each, 48 KiB total.
/// Image attachments are not staged by this client: the host rejects
/// them at attachment staging (`SUPPORTS_IMAGE_ATTACHMENTS=false`),
/// and no send path carries image parts to providers today (the
/// prompt is the only provider input — see `send_prompt`).
pub const MAX_TEXT_ATTACHMENTS: usize = 10;
pub const MAX_TEXT_ATTACHMENT_BYTES: usize = 32 * 1024;
pub const MAX_TEXT_ATTACHMENT_TOTAL_BYTES: usize = 48 * 1024;

/// Validate one host text file for attachment and return its text.
/// The filename label is the path's final component with control
/// characters stripped (the host re-sanitizes server-side).
pub fn validate_text_attachment(path_label: &str, bytes: &[u8]) -> Result<(String, String), String> {
    let filename: String = path_label
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path_label)
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if filename.is_empty() {
        return Err("Attachment file has no name.".to_string());
    }
    if bytes.len() > MAX_TEXT_ATTACHMENT_BYTES {
        return Err(format!(
            "Attachment is too large ({} bytes; limit is {MAX_TEXT_ATTACHMENT_BYTES}).",
            bytes.len()
        ));
    }
    if bytes.contains(&0) {
        return Err("Attachment contains NUL bytes and is not plain text.".to_string());
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "Attachment is not UTF-8 text. Only text files can be attached.".to_string())?
        .to_string();
    Ok((filename, text))
}

/// Send a prompt with text attachments through the host's existing
/// composer form route (`POST /thread/{id}/send`, multipart): the
/// server stages the files and inlines them into the provider
/// prompt (`attachments::render_prompt`), so every driver receives
/// the attachment contents exactly as the web composer sends them.
/// No new server surface; image parts are not carried (see
/// `MAX_TEXT_ATTACHMENTS` docs).
pub async fn send_prompt_with_text_attachments(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    prompt: &str,
    attachments: &[(String, String)],
) -> Result<AcceptedRun, ApiError> {
    if attachments.is_empty() {
        return Err(api_err("No attachments to send."));
    }
    if attachments.len() > MAX_TEXT_ATTACHMENTS {
        return Err(api_err(format!(
            "Too many attachments (limit is {MAX_TEXT_ATTACHMENTS})."
        )));
    }
    let total: usize = attachments.iter().map(|(_, text)| text.len()).sum();
    if total > MAX_TEXT_ATTACHMENT_TOTAL_BYTES {
        return Err(api_err(format!(
            "Attachments are too large in total ({total} bytes; limit is {MAX_TEXT_ATTACHMENT_TOTAL_BYTES})."
        )));
    }
    if prompt.trim().is_empty() && total == 0 {
        return Err(api_err("Type a message or attach a text file.".to_string()));
    }
    let mut form = reqwest::multipart::Form::new().text("prompt", prompt.to_string());
    for (filename, text) in attachments {
        let part = reqwest::multipart::Part::bytes(text.clone().into_bytes())
            .file_name(filename.clone())
            .mime_str("text/plain")
            .map_err(|e| api_err(format!("Could not prepare the attachment: {e}")))?;
        form = form.part("attachments", part);
    }
    let mut url = origin.clone();
    url.set_path(&format!("/thread/{thread_id}/send"));
    let clean_token = match token {
        Some(raw) if !raw.trim().is_empty() => {
            Some(clean_credential(raw, "Access token").map_err(api_err)?)
        }
        _ => None,
    };
    let mut request = client.post(url).multipart(form);
    if let Some(token) = &clean_token {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.map_err(|e| {
        api_err(format!(
            "Could not reach the T3 Code server at {origin}: {e}"
        ))
    })?;
    let status = response.status();
    // The form route answers an accepted send with a redirect to the
    // thread page; this client refuses to follow redirects (see
    // `http_client`), so a 3xx here is the success signal. Errors come
    // back as 4xx HTML panels.
    if status.is_success() || status.is_redirection() {
        return Ok(AcceptedRun {
            thread_id,
            run_id: None,
            queued_id: None,
        });
    }
    let (_, bytes) = read_body_capped(response).await?;
    Err(server_error_detail(status, &bytes))
}

/// `POST /api/v1/threads/{id}/queue/start` — start the next queued
/// prompt (`202` with the accepted run; conflicts when the thread is
/// running or nothing is queued, surfaced verbatim).
pub async fn start_queued_prompt(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<AcceptedRun, ApiError> {
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/queue/start"),
        Some(serde_json::json!({})),
    )
    .await
}

/// `POST /api/v1/threads/{id}/queue/{prompt_id}/remove` — drop one
/// queued prompt by id (`204`).
pub async fn remove_queued_prompt(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    prompt_id: i64,
) -> Result<(), ApiError> {
    request_bytes(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/queue/{prompt_id}/remove"),
        Some(serde_json::json!({})),
    )
    .await?;
    Ok(())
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
// Thread terminal (PARITY §3 — upstream `features/terminal`)
// ---------------------------------------------------------------------------
//
// Mirrors upstream `ThreadTerminalRouteScreen` as far as this server's
// real APIs go, for the one terminal per thread the host keeps:
//
// * state/output: `GET /api/v1/threads/{id}/terminal/session` returns
//   `null` (no terminal open) or `{text, running}` — the full scrollback
//   with ANSI escapes, exactly like the web terminal panel's snapshot.
//   The mobile client refreshes that snapshot on a timer (see app.rs)
//   instead of holding the SSE stream at
//   `/api/v1/threads/{id}/terminal/events` or a WS `terminal.observe`
//   stream open; both exist host-side, but a bounded snapshot refresh
//   fits this client's single-flight request model and survives being
//   backgrounded. Output is shown as plain text (ANSI stripped, see
//   [`terminal_display_text`]) — there is no terminal emulator rendering.
// * actions: `POST .../terminal/session` with `{operation}` — `open`
//   (starts the thread's shell in its cwd, or restarts an exited one),
//   `input` (typed command text; the host appends the newline, like its
//   web panel), `interrupt` (Ctrl+C), and `close` (ends the shell). Each
//   answers with the post-action snapshot (`null` after close).
// * capability: upstream splits `terminal:read` (observe) from
//   `terminal:operate` (open/type/close). This client's read-only
//   sessions (`access == Some("read-only")`) therefore get the GET
//   refresh but no mutations — the host enforces the same split (its
//   guard 403s every POST for read-only devices and allows the GET
//   read paths), so a stale UI can never operate a terminal it should
//   only watch. Archived threads are refused host-side for every
//   operation except `close`.

/// Mirrors the server's terminal input limit (`panels.rs` `TerminalAction`).
pub const MAX_TERMINAL_INPUT_BYTES: usize = 16_384;
/// Cap on the plain-text scrollback handed to the UI. The host retains up
/// to 256 KiB of raw PTY output per terminal; rendering all of it as one
/// egui label every frame is wasteful, so only the tail is shown.
pub const MAX_TERMINAL_DISPLAY_BYTES: usize = 64 * 1024;

/// The terminal every client gets when it names none (host
/// `pty::DEFAULT_TERMINAL_ID`); the web panel always uses this one.
pub const DEFAULT_TERMINAL_ID: &str = "default";

/// `GET /api/v1/threads/{id}/terminal/session` payload (host
/// `pty::TerminalSnapshot`): the full scrollback, ANSI escapes included.
/// Extra host fields (pid, sequence, cwd…) are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TerminalSessionView {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
}

impl TerminalSessionView {
    /// The id to address this session by (the view may omit it when the
    /// host answered for the default terminal).
    pub fn id_or_default(&self) -> String {
        normalize_terminal_id(&self.terminal_id).unwrap_or_else(|_| DEFAULT_TERMINAL_ID.to_string())
    }
}

/// Validate/resolve a client terminal id the way the host does
/// (`pty::normalize_terminal_id` via the session endpoints): trimmed,
/// ≤128 chars; blank names the default terminal.
pub fn normalize_terminal_id(raw: &str) -> Result<String, String> {
    let id = raw.trim();
    if id.is_empty() {
        return Ok(DEFAULT_TERMINAL_ID.to_string());
    }
    if id.chars().count() > 128 {
        return Err("terminalId exceeds 128 characters".to_string());
    }
    Ok(id.to_string())
}

/// One terminal mutation for `POST .../terminal/session`. `Input` carries
/// the typed command text (a trailing newline is added when sending,
/// mirroring the host web panel); `Interrupt` sends Ctrl+C.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalCommand {
    Open,
    Input(String),
    Interrupt,
    /// Set the PTY grid size (host accepts 1..=500 per dimension).
    Resize { rows: u16, columns: u16 },
    Close,
}

impl TerminalCommand {
    /// The host `operation` string for this command.
    pub fn operation(&self) -> &'static str {
        match self {
            TerminalCommand::Open => "open",
            TerminalCommand::Input(_) => "input",
            TerminalCommand::Interrupt => "interrupt",
            TerminalCommand::Resize { .. } => "resize",
            TerminalCommand::Close => "close",
        }
    }
}

/// Validate typed terminal input the way the host does before sending:
/// at most [`MAX_TERMINAL_INPUT_BYTES`] bytes, no NUL, and a trailing
/// newline appended when missing (an empty line is a bare Enter, which
/// shells answer with a fresh prompt). Idempotent on already-newlined
/// text, so callers may normalise for validation and again for sending.
pub fn normalize_terminal_input(raw: &str) -> Result<String, String> {
    if raw.len() > MAX_TERMINAL_INPUT_BYTES {
        return Err(format!(
            "Terminal input is too large ({} bytes; limit is {MAX_TERMINAL_INPUT_BYTES}).",
            raw.len()
        ));
    }
    if raw.contains('\0') {
        return Err("Terminal input cannot contain NUL bytes.".into());
    }
    let mut input = raw.to_owned();
    if !input.ends_with('\n') {
        input.push('\n');
    }
    Ok(input)
}

/// Whether this session's access level permits terminal operations
/// (upstream `terminal:operate`). Read-only sessions may observe output
/// (`terminal:read`) but never open/type/interrupt/close; the host
/// enforces the same split, this is only the local gate.
pub fn terminal_can_operate(access: Option<&str>) -> bool {
    access_allows_mutation(access)
}

/// Upstream `getTerminalStatusLabel` for the states this host reports:
/// no session yet, a live shell, or an exited shell whose scrollback is
/// still pinned. (The host snapshot carries no subprocess flag, so there
/// is no separate "Task running" state here.)
pub fn terminal_status_label(session: Option<&TerminalSessionView>) -> &'static str {
    match session {
        None => "Not started",
        Some(view) if view.running => "Running",
        Some(_) => "Exited",
    }
}

/// Strip ANSI/OSC escape sequences and other control bytes from raw PTY
/// scrollback, keeping newlines/tabs and folding carriage returns the
/// way a dumb terminal would: `\r\n` stays a line ending, a lone `\r`
/// (progress redraws, prompt rewrites) becomes a line ending too.
pub fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: ESC [ params/intermediates final-byte(@-~)
                Some('[') => {
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... terminated by BEL or ESC \
                Some(']') => {
                    let mut prev_was_esc = false;
                    for next in chars.by_ref() {
                        if next == '\u{07}' || (prev_was_esc && next == '\\') {
                            break;
                        }
                        prev_was_esc = next == '\u{1b}';
                    }
                }
                // Character-set designators take one extra byte.
                Some('(' | ')' | '*' | '+') => {
                    let _ = chars.next();
                }
                // Any other escape drops both bytes (ESC + final).
                Some(_) | None => {}
            },
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            c if c == '\n' || c == '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Plain-text scrollback for display: ANSI-stripped, and when the shell
/// has produced more than [`MAX_TERMINAL_DISPLAY_BYTES`] the tail only,
/// marked with an omission note (the host keeps the full history; this
/// client just does not render megabytes of it in one label).
pub fn terminal_display_text(raw: &str) -> String {
    let plain = strip_ansi_escapes(raw);
    if plain.len() <= MAX_TERMINAL_DISPLAY_BYTES {
        return plain;
    }
    let mut start = plain.len() - MAX_TERMINAL_DISPLAY_BYTES;
    while start < plain.len() && !plain.is_char_boundary(start) {
        start += 1;
    }
    // Prefer starting at a line boundary so the tail is not mid-word.
    let tail = match plain[start..].find('\n') {
        Some(offset) if offset < 4096 => &plain[start + offset + 1..],
        _ => &plain[start..],
    };
    format!("… earlier terminal output omitted …\n{tail}")
}

/// One styled run of terminal text (an SGR-styled span).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnsiSpan {
    pub text: String,
    pub fg: Option<(u8, u8, u8)>,
    pub bg: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub dim: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct AnsiStyle {
    fg: Option<(u8, u8, u8)>,
    bg: Option<(u8, u8, u8)>,
    bold: bool,
    dim: bool,
}

/// xterm 16-color palette (standard + bright), RGB triples.
const ANSI16: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (170, 0, 0),
    (0, 170, 0),
    (170, 85, 0),
    (0, 0, 170),
    (170, 0, 170),
    (0, 170, 170),
    (170, 170, 170),
    (85, 85, 85),
    (255, 85, 85),
    (85, 255, 85),
    (255, 255, 85),
    (85, 85, 255),
    (255, 85, 255),
    (85, 255, 255),
    (255, 255, 255),
];

fn ansi_256_color(index: u32) -> Option<(u8, u8, u8)> {
    match index {
        0..=15 => Some(ANSI16[index as usize]),
        16..=231 => {
            let n = index - 16;
            let levels = [0u8, 95, 135, 175, 215, 255];
            Some((
                levels[(n / 36) as usize],
                levels[((n / 6) % 6) as usize],
                levels[(n % 6) as usize],
            ))
        }
        232..=255 => {
            let v = (8 + (index - 232) * 10) as u8;
            Some((v, v, v))
        }
        _ => None,
    }
}

fn ansi_apply_sgr(style: &mut AnsiStyle, params: &[Option<u32>]) {
    let get = |at: usize| params.get(at).copied().flatten().unwrap_or(0);
    let mut i = 0;
    if params.is_empty() {
        *style = AnsiStyle::default();
        return;
    }
    while i < params.len() {
        match get(i) {
            0 => *style = AnsiStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            30..=37 => style.fg = Some(ANSI16[(get(i) - 30) as usize]),
            39 => style.fg = None,
            40..=47 => style.bg = Some(ANSI16[(get(i) - 40) as usize]),
            49 => style.bg = None,
            90..=97 => style.fg = Some(ANSI16[(get(i) - 90 + 8) as usize]),
            100..=107 => style.bg = Some(ANSI16[(get(i) - 100 + 8) as usize]),
            38 | 48 => {
                let is_fg = get(i) == 38;
                let color = match params.get(i + 1).copied().flatten() {
                    Some(5) => ansi_256_color(get(i + 2)),
                    Some(2) => Some((
                        get(i + 2) as u8,
                        get(i + 3) as u8,
                        get(i + 4) as u8,
                    )),
                    _ => None,
                };
                if is_fg {
                    style.fg = color;
                } else {
                    style.bg = color;
                }
                i += match params.get(i + 1).copied().flatten() {
                    Some(2) => 5,
                    _ => 3,
                };
                continue;
            }
            _ => {}
        }
        i += 1;
    }
}

/// Render raw PTY scrollback into lines of styled spans: SGR colors
/// (16/256/truecolor), bold and dim are honoured; `\r` overwrites from
/// the line start and tabs pad to 8-column stops like a dumb terminal.
/// Other escape sequences (cursor addressing, erase, OSC hyperlinks)
/// are dropped — alternate-screen programs will look approximate in
/// scrollback form, which is the honest limit of a snapshot renderer.
pub fn ansi_spans(text: &str) -> Vec<Vec<AnsiSpan>> {
    let mut lines: Vec<Vec<AnsiSpan>> = Vec::new();
    let mut cells: Vec<(char, AnsiStyle)> = Vec::new();
    let mut cursor = 0usize;
    let mut style = AnsiStyle::default();
    let flush = |cells: &mut Vec<(char, AnsiStyle)>, lines: &mut Vec<Vec<AnsiSpan>>| {
        let mut spans: Vec<AnsiSpan> = Vec::new();
        for (ch, span_style) in cells.drain(..) {
            match spans.last_mut() {
                Some(last)
                    if last.fg == span_style.fg
                        && last.bg == span_style.bg
                        && last.bold == span_style.bold
                        && last.dim == span_style.dim =>
                {
                    last.text.push(ch);
                }
                _ => spans.push(AnsiSpan {
                    text: ch.to_string(),
                    fg: span_style.fg,
                    bg: span_style.bg,
                    bold: span_style.bold,
                    dim: span_style.dim,
                }),
            }
        }
        lines.push(spans);
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut final_byte = None;
                    for next in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&next) {
                            final_byte = Some(next);
                            break;
                        }
                        params.push(next);
                    }
                    if final_byte == Some('m') {
                        let parsed: Vec<Option<u32>> = params
                            .split(';')
                            .map(|part| part.parse::<u32>().ok())
                            .collect();
                        ansi_apply_sgr(&mut style, &parsed);
                    }
                }
                Some(']') => {
                    let mut prev_was_esc = false;
                    for next in chars.by_ref() {
                        if next == '\u{07}' || (prev_was_esc && next == '\\') {
                            break;
                        }
                        prev_was_esc = next == '\u{1b}';
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    let _ = chars.next();
                }
                Some(_) | None => {}
            },
            '\r' => cursor = 0,
            '\n' => {
                flush(&mut cells, &mut lines);
                cursor = 0;
            }
            '\t' => {
                let stop = (cursor / 8 + 1) * 8;
                while cursor < stop {
                    if cursor < cells.len() {
                        cells[cursor] = (' ', style);
                    } else {
                        cells.push((' ', style));
                    }
                    cursor += 1;
                }
            }
            c if !c.is_control() => {
                if cursor < cells.len() {
                    cells[cursor] = (c, style);
                } else {
                    cells.push((c, style));
                }
                cursor += 1;
            }
            _ => {}
        }
    }
    flush(&mut cells, &mut lines);
    lines
}

/// Display-ready styled lines: the raw scrollback tail-capped exactly
/// like [`terminal_display_text`], then ANSI-rendered.
pub fn terminal_display_lines(raw: &str) -> Vec<Vec<AnsiSpan>> {
    if raw.len() <= MAX_TERMINAL_DISPLAY_BYTES {
        return ansi_spans(raw);
    }
    let mut start = raw.len() - MAX_TERMINAL_DISPLAY_BYTES;
    while start < raw.len() && !raw.is_char_boundary(start) {
        start += 1;
    }
    let tail = match raw[start..].find('\n') {
        Some(offset) if offset < 4096 => &raw[start + offset + 1..],
        _ => &raw[start..],
    };
    let mut lines = vec![vec![AnsiSpan {
        text: "… earlier terminal output omitted …".to_string(),
        ..AnsiSpan::default()
    }]];
    lines.extend(ansi_spans(tail));
    lines
}

/// One event from `GET /api/v1/threads/{id}/terminal/events` (SSE).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalStreamEvent {
    /// Full scrollback snapshot (on connect, and after a `reset`).
    Snapshot(TerminalSessionView),
    /// Raw output bytes appended since the snapshot.
    Output(Vec<u8>),
    /// Scrollback was cleared host-side.
    Cleared,
    /// The host asks the client to resync from a fresh snapshot.
    Lagged,
}

/// Parse complete SSE blocks out of `buffer`, leaving any partial tail
/// in place for the next chunk. Malformed payloads are skipped, never
/// fatal — the next snapshot/resync heals state.
pub fn parse_terminal_sse(buffer: &mut String) -> Vec<TerminalStreamEvent> {
    let mut events = Vec::new();
    loop {
        let Some(end) = buffer.find("\n\n") else {
            break;
        };
        let block: String = buffer.drain(..end + 2).collect();
        let mut event_name = "";
        let mut data = String::new();
        for line in block.lines() {
            if let Some((key, value)) = line.split_once(':') {
                let value = value.strip_prefix(' ').unwrap_or(value);
                match key {
                    "event" => event_name = value,
                    "data" => {
                        if !data.is_empty() {
                            data.push('\n');
                        }
                        data.push_str(value);
                    }
                    _ => {}
                }
            }
        }
        match event_name {
            "snapshot" => {
                if let Ok(view) = serde_json::from_str::<TerminalSessionView>(&data) {
                    events.push(TerminalStreamEvent::Snapshot(view));
                }
            }
            "output" => {
                if let Ok(bytes) = serde_json::from_str::<Vec<u8>>(&data) {
                    events.push(TerminalStreamEvent::Output(bytes));
                }
            }
            "cleared" => events.push(TerminalStreamEvent::Cleared),
            "reset" => events.push(TerminalStreamEvent::Lagged),
            _ => {}
        }
    }
    events
}

/// Stream one terminal's SSE events until the host closes the stream or
/// `cancel` is set. Each event is handed to `on_event` as it arrives;
/// the caller owns reconnect policy (a fresh stream starts with a
/// snapshot, so restarting is always safe).
pub async fn stream_terminal_events<F>(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    terminal_id: Option<&str>,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_event: F,
) -> Result<(), ApiError>
where
    F: FnMut(TerminalStreamEvent),
{
    use futures_util::StreamExt;
    use std::sync::atomic::Ordering;
    let mut url = origin.clone();
    url.set_path(&format!("/api/v1/threads/{thread_id}/terminal/events"));
    if let Some(id) = terminal_id.filter(|id| !id.trim().is_empty()) {
        url.set_query(Some(&format!(
            "terminal_id={}",
            encode_query_value(id.trim())
        )));
    }
    let mut request = client.get(url);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .map_err(|e| api_err(format!("Could not open the terminal stream: {e}")))?;
    if !response.status().is_success() {
        let status = response.status();
        let (_, bytes) = read_body_capped(response).await?;
        return Err(server_error_detail(status, &bytes));
    }
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Ok(());
        }
        match tokio::time::timeout(std::time::Duration::from_millis(200), stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                for event in parse_terminal_sse(&mut buffer) {
                    on_event(event);
                }
                if buffer.len() > 1_048_576 {
                    // A snapshot is at most the host's 256 KiB scrollback;
                    // anything bigger means the sender is not speaking SSE.
                    return Err(api_err("Terminal stream sent oversized data."));
                }
            }
            Ok(Some(Err(error))) => {
                return Err(api_err(format!(
                    "Terminal stream read failed: {error}"
                )));
            }
            Ok(None) => return Ok(()),
            Err(_) => continue,
        }
    }
}

/// `GET /api/v1/threads/{id}/terminal/session`: `Ok(None)` when no
/// terminal is open for the thread (never opened, closed, or the host
/// restarted).
pub async fn fetch_terminal_session(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Option<TerminalSessionView>, ApiError> {
    fetch_terminal_session_for(client, origin, token, thread_id, None).await
}

/// One terminal's snapshot by id (`?terminal_id=`); `None` names the
/// default terminal. `Ok(None)` when that terminal is not open.
pub async fn fetch_terminal_session_for(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    terminal_id: Option<&str>,
) -> Result<Option<TerminalSessionView>, ApiError> {
    let route = match terminal_id {
        Some(id) if !id.trim().is_empty() => format!(
            "/threads/{thread_id}/terminal/session?terminal_id={}",
            encode_query_value(id.trim())
        ),
        _ => format!("/threads/{thread_id}/terminal/session"),
    };
    request_json(client, Method::GET, origin, token, &route, None).await
}

/// Every open terminal on a thread (`?list=1`), in host order. Views
/// carry full scrollback; callers that only need the tab list should
/// still expect that cost (terminals per thread are few).
pub async fn fetch_terminal_sessions(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Vec<TerminalSessionView>, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/terminal/session?list=1"),
        None,
    )
    .await
}

/// `POST /api/v1/threads/{id}/terminal/session` with one
/// [`TerminalCommand`]; answers with the post-action snapshot (`null`
/// after close). Input is validated/normalised before any request, so
/// oversized or NUL-bearing text fails locally with no round-trip.
pub async fn terminal_action(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    command: &TerminalCommand,
) -> Result<Option<TerminalSessionView>, ApiError> {
    terminal_action_for(client, origin, token, thread_id, None, command).await
}

/// [`terminal_action`] addressed at one terminal (`terminal_id` in the
/// body; `None` leaves the host's default in charge). The answer is the
/// addressed terminal's post-action snapshot (`null` after close).
pub async fn terminal_action_for(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    terminal_id: Option<&str>,
    command: &TerminalCommand,
) -> Result<Option<TerminalSessionView>, ApiError> {
    let mut body = match command {
        TerminalCommand::Input(text) => {
            let input = normalize_terminal_input(text).map_err(api_err)?;
            serde_json::json!({ "operation": "input", "input": input })
        }
        TerminalCommand::Resize { rows, columns } => {
            serde_json::json!({ "operation": "resize", "rows": rows, "columns": columns })
        }
        other => serde_json::json!({ "operation": other.operation() }),
    };
    if let Some(id) = terminal_id.filter(|id| !id.trim().is_empty()) {
        body["terminal_id"] = Value::String(id.trim().to_string());
    }
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/terminal/session"),
        Some(body),
    )
    .await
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
    fetch_thread_git_with_whitespace(client, origin, token, thread_id, true).await
}

/// The host's diff-whitespace preference cookie (`src/settings_ui.rs`
/// `DIFF_IGNORE_WS_COOKIE`): the panels endpoints run `git diff -w`
/// unless the cookie value is exactly `"0"`. Mirrored here so the
/// mobile Diffs toggle reuses the existing server mechanism instead
/// of filtering lines client-side (which would corrupt hunk shape).
pub const DIFF_IGNORE_WS_COOKIE: &str = "workbench_diff_ignore_ws";

/// `GET /api/v1/threads/{id}/git` with an explicit whitespace mode:
/// `ignore_whitespace=true` sends cookie `=1` (host runs `git diff
/// -w`), `false` sends `=0` (whitespace-only changes shown).
pub async fn fetch_thread_git_with_whitespace(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    ignore_whitespace: bool,
) -> Result<ThreadGitView, ApiError> {
    let cookie = format!(
        "{DIFF_IGNORE_WS_COOKIE}={}",
        if ignore_whitespace { "1" } else { "0" }
    );
    let bytes = request_bytes_with_header(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/git"),
        None,
        Some(("cookie", &cookie)),
    )
    .await?;
    serde_json::from_slice(&bytes).map_err(|e| {
        api_err(format!(
            "Server returned a body that is not valid JSON: {e}"
        ))
    })
}

/// One file's section of a unified diff, split from the whole-diff blob
/// the git transport returns (`ThreadGitView.diff`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFileView {
    /// Repo-relative path (`b/` side; the `a/` side for deletions).
    pub path: String,
    /// Previous path when the file was renamed/copied.
    pub old_path: Option<String>,
    pub added: usize,
    pub removed: usize,
    pub is_binary: bool,
    /// Body lines (hunk headers and +/-/context lines, prefix kept).
    pub lines: Vec<String>,
}

/// Unquote a git path token (`"a/…"` C-style quoting for special
/// characters); unquoted tokens pass through (a trailing tab split
/// for the `--- a/x\t<timestamp>` form is the caller's job).
fn diff_unquote_path(token: &str) -> String {
    let token = token.trim();
    let quoted = token.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    let Some(inner) = quoted else {
        return token.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'0'..=b'7' => {
                    let mut value: u32 = 0;
                    let mut j = i + 1;
                    let mut digits = 0;
                    while j < bytes.len() && digits < 3 && (b'0'..=b'7').contains(&bytes[j]) {
                        value = value * 8 + u32::from(bytes[j] - b'0');
                        j += 1;
                        digits += 1;
                    }
                    out.push(value as u8);
                    i = j;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn diff_side_path(line: &str, prefix: &str) -> Option<String> {
    let rest = line.strip_prefix("--- ")?.trim_end_matches(|c| c == '\r');
    // `--- a/path\t<timestamp>` in non-git unified output: tab-split.
    let token = rest.split('\t').next().unwrap_or(rest);
    let unquoted = diff_unquote_path(token);
    Some(
        unquoted
            .strip_prefix(prefix)
            .unwrap_or(&unquoted)
            .to_string(),
    )
}

/// Split a unified diff into per-file sections with +/- counts. Pure
/// rendering work over the blob the git transport already returns:
/// file order follows the diff and counts cover body lines only.
/// Input without `diff --git` headers yields no sections (callers
/// fall back to the raw blob).
pub fn split_unified_diff(diff: &str) -> Vec<DiffFileView> {
    let mut files: Vec<DiffFileView> = Vec::new();
    let mut current: Option<DiffFileView> = None;
    let mut in_body = false;
    let flush = |current: &mut Option<DiffFileView>, files: &mut Vec<DiffFileView>| {
        if let Some(done) = current.take() {
            files.push(done);
        }
    };
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush(&mut current, &mut files);
            // `diff --git a/<old> b/<new>` (paths may be quoted).
            let mut path = String::new();
            if !rest.starts_with('"') {
                if let Some((_, new)) = rest.rsplit_once(" b/") {
                    path = new.split('\t').next().unwrap_or(new).to_string();
                }
            }
            current = Some(DiffFileView {
                path,
                old_path: None,
                added: 0,
                removed: 0,
                is_binary: false,
                lines: Vec::new(),
            });
            in_body = false;
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if let Some(old) = diff_side_path(line, "a/") {
            if old != "/dev/null" {
                file.old_path = Some(old);
            }
            continue;
        }
        if let Some(new) = line
            .strip_prefix("+++ ")
            .map(|rest| {
                let token = rest.split('\t').next().unwrap_or(rest);
                let unquoted = diff_unquote_path(token.trim_end_matches('\r'));
                unquoted
                    .strip_prefix("b/")
                    .unwrap_or(&unquoted)
                    .to_string()
            })
        {
            if new != "/dev/null" {
                if file.path.is_empty() {
                    file.path = new;
                } else if file.old_path.as_deref() == Some(new.as_str()) {
                    file.old_path = None;
                } else {
                    // Rename: b/ side wins; remember the a/ side.
                    if let Some(old) = file.old_path.take() {
                        if old != new {
                            file.old_path = Some(old);
                        }
                    }
                    file.path = new;
                }
            } else if let Some(old) = file.old_path.clone() {
                file.path = old;
            }
            in_body = true;
            continue;
        }
        if line.starts_with("Binary files ") && line.ends_with(" differ") {
            file.is_binary = true;
            continue;
        }
        if !in_body {
            // index/mode/similarity/rename-from/to headers: rename
            // bookkeeping is already carried by ---/+++ above.
            continue;
        }
        if line.starts_with('+') {
            file.added += 1;
        } else if line.starts_with('-') {
            file.removed += 1;
        }
        file.lines.push(line.to_string());
    }
    flush(&mut current, &mut files);
    files
}

/// One inline run of a markdown line (bold/italic/code/link styling).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MarkdownSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkdownLineKind {
    Paragraph,
    Heading(u8),
    CodeBlock,
    ListItem,
    Quote,
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownLine {
    pub kind: MarkdownLineKind,
    pub spans: Vec<MarkdownSpan>,
}

fn md_push(spans: &mut Vec<MarkdownSpan>, text: &str, style: MarkdownSpan) {
    if text.is_empty() {
        return;
    }
    match spans.last_mut() {
        Some(last)
            if last.bold == style.bold
                && last.italic == style.italic
                && last.code == style.code
                && last.url == style.url =>
        {
            last.text.push_str(text);
        }
        _ => spans.push(MarkdownSpan {
            text: text.to_string(),
            ..style
        }),
    }
}

/// Parse inline markdown (code spans, bold, italic, links) with the
/// given inherited style. Unclosed markers render literally. Links
/// keep their URL on the span; the visible text is the label.
fn md_inline(text: &str, inherited: MarkdownSpan, out: &mut Vec<MarkdownSpan>) {
    let plain = MarkdownSpan {
        bold: inherited.bold,
        italic: inherited.italic,
        url: inherited.url.clone(),
        ..MarkdownSpan::default()
    };
    let mut rest = text;
    while !rest.is_empty() {
        let bytes = rest.as_bytes();
        // Code span: `...` (single backtick, same line).
        if bytes[0] == b'`' {
            if let Some(end) = rest[1..].find('`') {
                md_push(
                    out,
                    &rest[1..1 + end],
                    MarkdownSpan {
                        code: true,
                        ..plain.clone()
                    },
                );
                rest = &rest[1 + end + 1..];
                continue;
            }
        }
        // Bold: **...** or __...__
        let bold_marker = if rest.starts_with("**") {
            Some("**")
        } else if rest.starts_with("__") {
            Some("__")
        } else {
            None
        };
        if let Some(marker) = bold_marker {
            let after = &rest[marker.len()..];
            if let Some(end) = after.find(marker) {
                let mut inner_style = plain.clone();
                inner_style.bold = true;
                md_inline(&after[..end], inner_style, out);
                rest = &after[end + marker.len()..];
                continue;
            }
        }
        // Italic: *...* or _..._ (single marker, not empty).
        if (bytes[0] == b'*' || bytes[0] == b'_') && !rest.starts_with("**") && !rest.starts_with("__") {
            let marker = &rest[..1];
            let after = &rest[1..];
            if let Some(end) = after.find(marker) {
                if end > 0 {
                    let mut inner_style = plain.clone();
                    inner_style.italic = true;
                    md_inline(&after[..end], inner_style, out);
                    rest = &after[end + 1..];
                    continue;
                }
            }
        }
        // Link: [label](url)
        if bytes[0] == b'[' {
            if let Some(close) = rest.find("](") {
                if let Some(end) = rest[close + 2..].find(')') {
                    let label = &rest[1..close];
                    let url = &rest[close + 2..close + 2 + end];
                    if !label.is_empty() && !url.is_empty() && !url.contains(char::is_whitespace) {
                        let mut inner_style = plain.clone();
                        inner_style.url = Some(url.to_string());
                        md_inline(label, inner_style, out);
                        rest = &rest[close + 2 + end + 1..];
                        continue;
                    }
                }
            }
        }
        // Ordinary character (one UTF-8 char, merged into the run).
        let ch_len = rest.chars().next().map(char::len_utf8).unwrap_or(1);
        md_push(out, &rest[..ch_len], plain.clone());
        rest = &rest[ch_len..];
    }
}

fn md_spans(text: &str) -> Vec<MarkdownSpan> {
    let mut spans = Vec::new();
    md_inline(text, MarkdownSpan::default(), &mut spans);
    spans
}

/// Parse a chat message into markdown-lite lines for rich rendering:
/// ATX headings, fenced code blocks, thematic breaks, blockquotes,
/// list items (markers normalized to `• `/`N. `), and inline
/// code/bold/italic/links. Anything else — including unclosed
/// markers — renders literally, so plain text round-trips unchanged.
fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    t.contains('|')
        && t.contains('-')
        && t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
        && t.split('|')
            .filter(|c| !c.trim().is_empty())
            .all(|c| {
                let c = c.trim().trim_matches(':');
                !c.is_empty() && c.chars().all(|ch| ch == '-')
            })
}

fn table_cells(line: &str) -> Vec<String> {
    let mut cells: Vec<String> = line.split('|').map(|c| c.trim().to_string()).collect();
    if cells.first().is_some_and(|c| c.is_empty()) {
        cells.remove(0);
    }
    if cells.last().is_some_and(|c| c.is_empty()) {
        cells.pop();
    }
    cells
}

fn table_row_line(line: &str, header: bool) -> MarkdownLine {
    let mut spans = Vec::new();
    for (idx, cell) in table_cells(line).iter().enumerate() {
        if idx > 0 {
            spans.push(MarkdownSpan {
                text: " · ".to_string(),
                ..MarkdownSpan::default()
            });
        }
        if header {
            spans.push(MarkdownSpan {
                text: cell.clone(),
                bold: true,
                ..MarkdownSpan::default()
            });
        } else {
            md_inline(cell, MarkdownSpan::default(), &mut spans);
        }
    }
    MarkdownLine {
        kind: MarkdownLineKind::Paragraph,
        spans,
    }
}

pub fn parse_markdown(text: &str) -> Vec<MarkdownLine> {
    let raw_lines: Vec<&str> = text.lines().collect();
    let mut lines = Vec::new();
    let mut in_fence = false;
    let mut i = 0;
    while i < raw_lines.len() {
        let raw = raw_lines[i];
        i += 1;
        if raw.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::CodeBlock,
                spans: vec![MarkdownSpan {
                    text: raw.to_string(),
                    code: true,
                    ..MarkdownSpan::default()
                }],
            });
            continue;
        }
        let trimmed = raw.trim_end();
        let stripped = trimmed.trim_start();
        // Setext heading: === / --- underline converts the previous
        // paragraph line (checked before the thematic-break rule).
        let setext_level = if !stripped.is_empty() && stripped.chars().all(|c| c == '=') {
            Some(1)
        } else if stripped.len() >= 2 && stripped.chars().all(|c| c == '-') {
            Some(2)
        } else {
            None
        };
        if let Some(level) = setext_level {
            if let Some(last) = lines.last_mut() {
                if last.kind == MarkdownLineKind::Paragraph {
                    last.kind = MarkdownLineKind::Heading(level);
                    continue;
                }
            }
        }
        // Thematic break: 3+ of -, *, _ (spaces allowed between).
        let break_chars: String = stripped.chars().filter(|c| !c.is_whitespace()).collect();
        if break_chars.len() >= 3
            && (break_chars.chars().all(|c| c == '-')
                || break_chars.chars().all(|c| c == '*')
                || break_chars.chars().all(|c| c == '_'))
        {
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::Rule,
                spans: Vec::new(),
            });
            continue;
        }
        // ATX heading: 1-6 leading '#', then space or end of line.
        let hashes = stripped.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes)
            && (stripped.len() == hashes || stripped.as_bytes()[hashes] == b' ')
        {
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::Heading(hashes as u8),
                spans: md_spans(stripped[hashes..].trim_start()),
            });
            continue;
        }
        // Blockquote: strip one '>' level.
        if let Some(quoted) = stripped.strip_prefix('>') {
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::Quote,
                spans: md_spans(quoted.strip_prefix(' ').unwrap_or(quoted)),
            });
            continue;
        }
        // List items: - /*/+space or N./N) space. Leading indent keeps
        // a coarse nesting prefix; - [ ] / - [x] render as ☐/☑ glyphs.
        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        let indent_prefix = "  ".repeat((indent / 2).min(4));
        let list_rest = stripped
            .strip_prefix("- ")
            .or_else(|| stripped.strip_prefix("* "))
            .or_else(|| stripped.strip_prefix("+ "));
        if let Some(rest) = list_rest {
            let (marker, body) = if let Some(body) = rest.strip_prefix("[ ] ") {
                ("☐ ", body)
            } else if let Some(body) = rest
                .strip_prefix("[x] ")
                .or_else(|| rest.strip_prefix("[X] "))
            {
                ("☑ ", body)
            } else {
                ("• ", rest)
            };
            let mut spans = vec![MarkdownSpan {
                text: format!("{indent_prefix}{marker}"),
                ..MarkdownSpan::default()
            }];
            md_inline(body, MarkdownSpan::default(), &mut spans);
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::ListItem,
                spans,
            });
            continue;
        }
        let indent_len = stripped.len() - stripped.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if indent_len > 0
            && stripped.len() > indent_len + 1
            && (stripped.as_bytes()[indent_len] == b'.' || stripped.as_bytes()[indent_len] == b')')
            && stripped.as_bytes()[indent_len + 1] == b' '
        {
            let marker = &stripped[..indent_len + 1];
            let mut spans = vec![MarkdownSpan {
                text: format!("{indent_prefix}{marker} "),
                ..MarkdownSpan::default()
            }];
            md_inline(&stripped[indent_len + 2..], MarkdownSpan::default(), &mut spans);
            lines.push(MarkdownLine {
                kind: MarkdownLineKind::ListItem,
                spans,
            });
            continue;
        }
        // Pipe table: header row + separator row, then body rows
        // while lines keep a '|'. Renders as joined text rows
        // (header bold); no grid layout in this client.
        if stripped.contains('|')
            && i < raw_lines.len()
            && is_table_separator(raw_lines[i])
        {
            lines.push(table_row_line(stripped, true));
            i += 1; // consume the separator row
            while i < raw_lines.len() {
                let row = raw_lines[i].trim();
                if row.is_empty() || !row.contains('|') {
                    break;
                }
                lines.push(table_row_line(row, false));
                i += 1;
            }
            continue;
        }
        lines.push(MarkdownLine {
            kind: MarkdownLineKind::Paragraph,
            spans: md_spans(trimmed),
        });
    }
    lines
}

/// `GET /api/v1/threads?archived=true` — the archived-threads screen's
/// listing (the server defaults to active threads only).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ScheduleView {
    pub id: i64,
    pub thread_id: i64,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub next_at: i64,
    #[serde(default)]
    pub interval_seconds: i64,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub thread_title: String,
    #[serde(default)]
    pub project_id: i64,
    #[serde(default)]
    pub project_name: String,
}

pub async fn fetch_schedules(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<ScheduleView>, ApiError> {
    request_json(client, Method::GET, origin, token, "/schedules", None).await
}

pub async fn stop_schedule(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    schedule_id: i64,
) -> Result<(), ApiError> {
    request_bytes(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/schedules/{schedule_id}/stop"),
        None,
    )
    .await
    .map(|_| ())
}

pub async fn fetch_archived_threads(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<Thread>, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        "/threads?archived=true",
        None,
    )
    .await
}

/// `POST /api/v1/threads/{id}/archive` with `{archived}` (restore when
/// false), returning the updated thread.
pub async fn set_thread_archived(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    archived: bool,
) -> Result<Thread, ApiError> {
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/archive"),
        Some(serde_json::json!({ "archived": archived })),
    )
    .await
}

/// `POST /api/v1/threads/{id}` — title/provider/model/writable thread
/// settings, the same contract the web inspector edits.
pub async fn update_thread_settings(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    title: &str,
    provider: &str,
    model: &str,
    writable: bool,
) -> Result<Thread, ApiError> {
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}"),
        Some(serde_json::json!({
            "title": title,
            "provider": provider,
            "model": if model.trim().is_empty() { None } else { Some(model.trim()) },
            "writable": writable,
        })),
    )
    .await
}

/// One `server.getProviderRuntimeModeLimits` entry: a runtime mode the
/// provider accepts in Settings, with the host's reason string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeModeLimit {
    pub mode: String,
    pub reason: String,
}

pub fn parse_runtime_mode_limits(value: &Value) -> Vec<RuntimeModeLimit> {
    let Some(limits) = value.get("limits").and_then(Value::as_array) else {
        return Vec::new();
    };
    limits
        .iter()
        .filter_map(|entry| {
            let mode = entry.get("mode")?.as_str()?.trim().to_string();
            if mode.is_empty() {
                return None;
            }
            Some(RuntimeModeLimit {
                mode,
                reason: entry
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            })
        })
        .collect()
}

/// Fetch the provider's runtime-mode limits over the environment WS
/// (`server.getProviderRuntimeModeLimits`, READ tier host-side).
pub async fn fetch_runtime_mode_limits(
    origin: &Url,
    token: Option<&str>,
    instance_id: &str,
) -> Result<Vec<RuntimeModeLimit>, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getProviderRuntimeModeLimits",
        serde_json::json!({"instanceId": instance_id}),
        Duration::from_secs(20),
    )
    .await?;
    Ok(parse_runtime_mode_limits(&value))
}

/// Thread-update writable derivation for a runtime mode (mirrors the
/// host: `approval-required` is the only read-only mode; full-access
/// threads keep their level host-side while writable stays on).
pub fn writable_for_runtime_mode(mode: &str) -> bool {
    mode != "approval-required"
}

#[derive(Debug, Deserialize)]
struct SearchHitView {
    thread_id: i64,
    #[serde(default)]
    archived: bool,
}

/// Server-side thread search (`GET /api/v1/search?q=…`): matches thread
/// titles AND message content host-side. Returns non-archived hit
/// thread ids for the Threads screen to union with its local
/// title/provider/model predicate (upstream's `useThreadListSearchMatches`
/// split: server matches + client filtering).
pub async fn search_thread_ids(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    query: &str,
) -> Result<Vec<i64>, ApiError> {
    let mut encoded = String::with_capacity(query.len());
    for byte in query.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            other => encoded.push_str(&format!("%{other:02X}")),
        }
    }
    let hits: Vec<SearchHitView> = request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/search?q={encoded}"),
        None,
    )
    .await?;
    Ok(hits
        .into_iter()
        .filter(|hit| !hit.archived)
        .map(|hit| hit.thread_id)
        .collect())
}

/// Local usage counts derived from the lists the client already caches
/// (providers/projects/threads), mirroring the web Usage panel's local
/// counts. The server records no token usage, so this never estimates
/// provider billing — it counts what the host actually stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageCounts {
    pub projects: usize,
    pub threads: usize,
    pub running: usize,
    pub providers_total: usize,
    pub providers_available: usize,
    /// `(provider id, thread count)` sorted by provider id.
    pub by_provider: Vec<(String, usize)>,
}

/// Recorded token usage summed per provider from
/// `server.getUsageSummary` buckets (last ~92 days, the server's
/// retention window). Input folds uncached + cached + cache-creation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub providers: Vec<(String, i64, i64, i64)>,
    pub total_input: i64,
    pub total_output: i64,
}

/// Fold a `server.getUsageSummary` value into per-provider totals.
pub fn parse_usage_summary(value: &Value) -> UsageTotals {
    let mut totals: UsageTotals = UsageTotals::default();
    let Some(buckets) = value.get("buckets").and_then(Value::as_array) else {
        return totals;
    };
    for bucket in buckets {
        let provider = bucket
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let tokens = bucket.get("totals").cloned().unwrap_or(Value::Null);
        let input = ["uncachedInputTokens", "cachedInputTokens", "cacheCreationTokens"]
            .iter()
            .filter_map(|key| tokens.get(key).and_then(Value::as_i64))
            .sum::<i64>();
        let output = tokens
            .get("outputTokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let records = bucket.get("records").and_then(Value::as_i64).unwrap_or(0);
        totals.total_input += input;
        totals.total_output += output;
        match totals
            .providers
            .iter_mut()
            .find(|(name, ..)| name == &provider)
        {
            Some((_, i, o, r)) => {
                *i += input;
                *o += output;
                *r += records;
            }
            None => totals.providers.push((provider, input, output, records)),
        }
    }
    totals.providers.sort_by(|a, b| a.0.cmp(&b.0));
    totals
}

fn usage_day_string(days_since_epoch: i64) -> String {
    // civil-from-days (Howard Hinnant's algorithm).
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

/// `server.getUsageSummary` over WS for the trailing 92-day window
/// (the server's default retention), folded into per-provider totals.
pub async fn fetch_usage_summary(
    origin: &Url,
    token: Option<&str>,
) -> Result<UsageTotals, ApiError> {
    let today_days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| (d.as_secs() / 86_400) as i64);
    let value = ws_rpc_call(
        origin,
        token,
        "server.getUsageSummary",
        serde_json::json!({
            "sinceDay": usage_day_string(today_days - 91),
            "untilDay": usage_day_string(today_days),
            "timeZone": "UTC",
        }),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(parse_usage_summary(&value))
}

pub fn usage_counts(
    providers: &[ProviderInfo],
    projects: &[Project],
    threads: &[Thread],
) -> UsageCounts {
    let mut by_provider: Vec<(String, usize)> = Vec::new();
    let mut running = 0usize;
    for thread in threads {
        if thread.status == "running" {
            running += 1;
        }
        match by_provider.iter_mut().find(|(id, _)| id == &thread.provider) {
            Some((_, count)) => *count += 1,
            None => by_provider.push((thread.provider.clone(), 1)),
        }
    }
    by_provider.sort_by(|a, b| a.0.cmp(&b.0));
    UsageCounts {
        projects: projects.len(),
        threads: threads.len(),
        running,
        providers_total: providers.len(),
        providers_available: providers.iter().filter(|p| p.available).count(),
        by_provider,
    }
}

/// One entry of a thread directory listing (`GET …/files`).
#[derive(Debug, Clone, Deserialize)]
pub struct FileEntryView {
    pub name: String,
    pub path: String,
    pub directory: bool,
}

/// `GET /api/v1/threads/{id}/files` payload: either a directory listing
/// or one text file's contents (read-only on mobile for now).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ThreadFilesView {
    Directory { entries: Vec<FileEntryView> },
    File { text: String, revision: String },
}

/// List `path` in a thread's checkout, or read `file` when `file` is set.
pub async fn fetch_thread_files(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
    file: bool,
) -> Result<ThreadFilesView, ApiError> {
    let route = format!(
        "/threads/{thread_id}/files?path={}&file={}",
        encode_query_value(path),
        file
    );
    request_json(client, Method::GET, origin, token, &route, None).await
}

/// Whether the file browser can render this file as an inline PNG.
pub fn is_png_path(path: &str) -> bool {
    matches!(image_kind_for_path(path), Some(ImageKind::Png))
}

/// Image formats the mobile file browser previews inline (GIF shows its
/// first frame). PDF/video/audio are not embedded in this client; see
/// [`unsupported_preview_note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Png,
    Jpeg,
    WebP,
    Gif,
}

/// The inline image kind for a workspace path, by extension.
pub fn image_kind_for_path(path: &str) -> Option<ImageKind> {
    let extension = path.rsplit_once('.')?.1;
    if extension.eq_ignore_ascii_case("png") {
        Some(ImageKind::Png)
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        Some(ImageKind::Jpeg)
    } else if extension.eq_ignore_ascii_case("webp") {
        Some(ImageKind::WebP)
    } else if extension.eq_ignore_ascii_case("gif") {
        Some(ImageKind::Gif)
    } else {
        None
    }
}

/// Whether the path names a ZIP archive the browser can list/preview.
pub fn is_zip_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("zip"))
}

/// Whether the path names an EPUB book the browser can read as text.
pub fn is_epub_path(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("epub"))
}

/// Honest in-client notes for media kinds this client does not embed
/// (PDF/video/audio are shown by the web app's media preview instead).
pub fn unsupported_preview_note(path: &str) -> Option<&'static str> {
    let extension = path.rsplit_once('.')?.1;
    if extension.eq_ignore_ascii_case("pdf") {
        Some("PDF preview isn't available in this client yet — open the file in the web app to view it.")
    } else if ["mp4", "mov", "webm", "mkv", "avi", "m4v", "3gp"]
        .iter()
        .any(|kind| extension.eq_ignore_ascii_case(kind))
    {
        Some("Video preview isn't available in this client yet — open the file in the web app to play it.")
    } else if ["mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus"]
        .iter()
        .any(|kind| extension.eq_ignore_ascii_case(kind))
    {
        Some("Audio preview isn't available in this client yet — open the file in the web app to listen to it.")
    } else {
        None
    }
}

/// Fetch raw bytes from the workspace file endpoint (bearer clients mint
/// the same single-use media ticket as device screenshots). Responses are
/// capped at [`MAX_RESPONSE_BYTES`].
pub async fn fetch_file_bytes(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
) -> Result<Vec<u8>, ApiError> {
    let mut url = origin.clone();
    url.set_path(&format!("/api/v1/threads/{thread_id}/file"));
    url.set_query(Some(&format!("path={}", encode_query_value(path))));
    if let Some(token) = token {
        let mut ticket_url = origin.clone();
        ticket_url.set_path("/api/auth/websocket-ticket/media");
        let response = client
            .post(ticket_url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| api_err(format!("Could not mint a media ticket: {e}")))?;
        let (status, bytes) = read_body_capped(response).await?;
        if !status.is_success() {
            return Err(server_error_detail(status, &bytes));
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|e| api_err(format!("Media ticket response was not JSON: {e}")))?;
        let ticket = body
            .get("ticket")
            .and_then(Value::as_str)
            .ok_or_else(|| api_err("The server returned no media ticket."))?;
        let mut pairs = url.query_pairs_mut();
        pairs.append_pair("ticket", ticket);
    }
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| api_err(format!("Could not fetch the file: {e}")))?;
    let (status, bytes) = read_body_capped(response).await?;
    if !status.is_success() {
        return Err(server_error_detail(status, &bytes));
    }
    Ok(bytes)
}

/// Fetch a PNG from the workspace file endpoint and decode it.
pub async fn fetch_thread_png(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
) -> Result<(usize, usize, Vec<u8>), ApiError> {
    let bytes = fetch_file_bytes(client, origin, token, thread_id, path).await?;
    decode_png_rgba(&bytes)
}

/// Fetch an image file (PNG/JPEG/WebP/GIF) and decode it to RGBA8. GIFs
/// decode to their first frame.
pub async fn fetch_thread_image(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    path: &str,
) -> Result<(usize, usize, Vec<u8>), ApiError> {
    let bytes = fetch_file_bytes(client, origin, token, thread_id, path).await?;
    decode_image_rgba(&bytes)
}

/// Decode image bytes (PNG/JPEG/WebP/GIF, sniffed by magic) into
/// dimensions + RGBA8 for egui textures. Oversized images are refused.
pub fn decode_image_rgba(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), ApiError> {
    let decoded = image::load_from_memory(bytes)
        .map_err(|error| api_err(format!("Could not decode the image: {error}")))?;
    let (width, height) = (u64::from(decoded.width()), u64::from(decoded.height()));
    if width.saturating_mul(height) > MAX_IMAGE_PIXELS {
        return Err(api_err(format!(
            "Image is too large to preview ({width}x{height})"
        )));
    }
    Ok((
        width as usize,
        height as usize,
        decoded.into_rgba8().into_raw(),
    ))
}

/// Largest single ZIP entry this client will inflate for preview.
pub const MAX_ZIP_ENTRY_BYTES: usize = 32 * 1024 * 1024;
/// Largest number of ZIP entries listed for one archive.
pub const MAX_ZIP_ENTRIES: usize = 4096;

/// One entry of a ZIP archive listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntryView {
    pub name: String,
    pub directory: bool,
    /// ZIP compression method (0 = stored, 8 = deflate).
    pub method: u16,
    pub compressed_size: usize,
    pub uncompressed_size: usize,
}

#[derive(Debug, Clone)]
struct ZipEntryRaw {
    name: String,
    directory: bool,
    method: u16,
    crc32: u32,
    compressed_size: usize,
    uncompressed_size: usize,
    local_offset: usize,
}

fn zip_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    bytes
        .get(offset..offset + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn zip_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn zip_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    bytes
        .get(offset..offset + 8)
        .map(|s| u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

/// Parse a ZIP64 extra field's values (original size, compressed size,
/// local header offset — present only for fields sentinel-marked in the
/// fixed-size record).
fn zip64_extra_values(extra: &[u8]) -> Vec<u64> {
    let mut values = Vec::new();
    let mut cursor = 0;
    while cursor + 4 <= extra.len() {
        let tag = u16::from_le_bytes([extra[cursor], extra[cursor + 1]]);
        let size = u16::from_le_bytes([extra[cursor + 2], extra[cursor + 3]]) as usize;
        let data_start = cursor + 4;
        let data_end = (data_start + size).min(extra.len());
        if tag == 0x0001 {
            let mut at = data_start;
            while at + 8 <= data_end {
                values.push(u64::from_le_bytes([
                    extra[at],
                    extra[at + 1],
                    extra[at + 2],
                    extra[at + 3],
                    extra[at + 4],
                    extra[at + 5],
                    extra[at + 6],
                    extra[at + 7],
                ]));
                at += 8;
            }
            return values;
        }
        cursor = data_start + size;
    }
    values
}

fn parse_zip_central_directory(
    bytes: &[u8],
    mut offset: usize,
    count: usize,
) -> Result<Vec<ZipEntryRaw>, ApiError> {
    let corrupt = || api_err("The archive is corrupt or truncated.");
    let mut entries = Vec::new();
    for _ in 0..count {
        if entries.len() >= MAX_ZIP_ENTRIES {
            return Err(api_err(format!(
                "Archive has too many entries (limit is {MAX_ZIP_ENTRIES})"
            )));
        }
        if bytes.get(offset..offset + 4) != Some(b"PK\x01\x02") {
            return Err(corrupt());
        }
        let method = zip_u16(bytes, offset + 10).ok_or_else(corrupt)?;
        let crc32 = zip_u32(bytes, offset + 16).ok_or_else(corrupt)?;
        let mut compressed = u64::from(zip_u32(bytes, offset + 20).ok_or_else(corrupt)?);
        let mut uncompressed = u64::from(zip_u32(bytes, offset + 24).ok_or_else(corrupt)?);
        let name_len = zip_u16(bytes, offset + 28).ok_or_else(corrupt)? as usize;
        let extra_len = zip_u16(bytes, offset + 30).ok_or_else(corrupt)? as usize;
        let comment_len = zip_u16(bytes, offset + 32).ok_or_else(corrupt)? as usize;
        let mut local_offset = u64::from(zip_u32(bytes, offset + 42).ok_or_else(corrupt)?);
        let name_start = offset + 46;
        let name_end = name_start + name_len;
        let extra_end = name_end + extra_len;
        let name_bytes = bytes.get(name_start..name_end).ok_or_else(corrupt)?;
        let extra = bytes.get(name_end..extra_end).ok_or_else(corrupt)?;
        if compressed == u64::from(u32::MAX)
            || uncompressed == u64::from(u32::MAX)
            || local_offset == u64::from(u32::MAX)
        {
            let values = zip64_extra_values(extra);
            let mut at = 0;
            if uncompressed == u64::from(u32::MAX) {
                uncompressed = *values.get(at).ok_or_else(corrupt)?;
                at += 1;
            }
            if compressed == u64::from(u32::MAX) {
                compressed = *values.get(at).ok_or_else(corrupt)?;
                at += 1;
            }
            if local_offset == u64::from(u32::MAX) {
                local_offset = *values.get(at).ok_or_else(corrupt)?;
            }
        }
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let directory = name.ends_with('/');
        entries.push(ZipEntryRaw {
            name,
            directory,
            method,
            crc32,
            compressed_size: usize::try_from(compressed).map_err(|_| corrupt())?,
            uncompressed_size: usize::try_from(uncompressed).map_err(|_| corrupt())?,
            local_offset: usize::try_from(local_offset).map_err(|_| corrupt())?,
        });
        offset = extra_end + comment_len;
    }
    Ok(entries)
}

/// Sequential local-header scan, used only when no central directory can
/// be located. Streaming entries (sizes in a trailing data descriptor)
/// are refused honestly.
fn parse_zip_local_headers(bytes: &[u8]) -> Result<Vec<ZipEntryRaw>, ApiError> {
    let corrupt = || api_err("The archive is corrupt or truncated.");
    let mut entries = Vec::new();
    let mut offset = 0usize;
    while bytes.get(offset..offset + 4) == Some(b"PK\x03\x04") {
        if entries.len() >= MAX_ZIP_ENTRIES {
            return Err(api_err(format!(
                "Archive has too many entries (limit is {MAX_ZIP_ENTRIES})"
            )));
        }
        let flags = zip_u16(bytes, offset + 6).ok_or_else(corrupt)?;
        if flags & 0x08 != 0 {
            return Err(api_err(
                "This archive uses streaming entry sizes, which can't be listed here. Re-pack it with a standard ZIP writer.",
            ));
        }
        let method = zip_u16(bytes, offset + 8).ok_or_else(corrupt)?;
        let crc32 = zip_u32(bytes, offset + 14).ok_or_else(corrupt)?;
        let compressed_size = zip_u32(bytes, offset + 18).ok_or_else(corrupt)? as usize;
        let uncompressed_size = zip_u32(bytes, offset + 22).ok_or_else(corrupt)? as usize;
        let name_len = zip_u16(bytes, offset + 26).ok_or_else(corrupt)? as usize;
        let extra_len = zip_u16(bytes, offset + 28).ok_or_else(corrupt)? as usize;
        let name_start = offset + 30;
        let name_end = name_start + name_len;
        let name_bytes = bytes.get(name_start..name_end).ok_or_else(corrupt)?;
        let name = String::from_utf8_lossy(name_bytes).into_owned();
        let directory = name.ends_with('/');
        entries.push(ZipEntryRaw {
            name,
            directory,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_offset: offset,
        });
        offset = name_end + extra_len + compressed_size;
    }
    if entries.is_empty() {
        return Err(api_err("Not a ZIP archive."));
    }
    Ok(entries)
}

fn parse_zip_raw(bytes: &[u8]) -> Result<Vec<ZipEntryRaw>, ApiError> {
    let corrupt = || api_err("The archive is corrupt or truncated.");
    // Locate the end-of-central-directory record (within the last 64KiB + 22).
    let window_start = bytes.len().saturating_sub(65_557);
    let mut eocd: Option<usize> = None;
    let mut at = bytes.len().saturating_sub(22);
    loop {
        if bytes.get(at..at + 4) == Some(b"PK\x05\x06") {
            eocd = Some(at);
            break;
        }
        if at == window_start {
            break;
        }
        at -= 1;
    }
    let Some(eocd) = eocd else {
        return parse_zip_local_headers(bytes);
    };
    let mut count = zip_u16(bytes, eocd + 10).ok_or_else(corrupt)? as usize;
    let mut cd_offset = zip_u32(bytes, eocd + 16).ok_or_else(corrupt)? as usize;
    // ZIP64: sentinel counts/offsets defer to the ZIP64 EOCD via its locator.
    let needs64 = count == usize::from(u16::MAX)
        || cd_offset as u64 == u64::from(u32::MAX);
    if needs64 && eocd >= 20 && bytes.get(eocd - 20..eocd - 16) == Some(b"PK\x06\x07") {
        let zip64_offset = zip_u64(bytes, eocd - 20 + 8)
            .ok_or_else(corrupt)?
            .usize_try()
            .ok_or_else(corrupt)?;
        if bytes.get(zip64_offset..zip64_offset + 4) == Some(b"PK\x06\x06") {
            count = zip_u64(bytes, zip64_offset + 32)
                .ok_or_else(corrupt)?
                .usize_try()
                .ok_or_else(corrupt)?;
            cd_offset = zip_u64(bytes, zip64_offset + 48)
                .ok_or_else(corrupt)?
                .usize_try()
                .ok_or_else(corrupt)?;
        }
    }
    parse_zip_central_directory(bytes, cd_offset, count)
}

trait UsizeTry {
    fn usize_try(self) -> Option<usize>;
}

impl UsizeTry for u64 {
    fn usize_try(self) -> Option<usize> {
        usize::try_from(self).ok()
    }
}

/// List a ZIP archive's entries (central directory, ZIP64-aware).
pub fn parse_zip_entries(bytes: &[u8]) -> Result<Vec<ZipEntryView>, ApiError> {
    parse_zip_raw(bytes).map(|entries| {
        entries
            .into_iter()
            .map(|entry| ZipEntryView {
                name: entry.name,
                directory: entry.directory,
                method: entry.method,
                compressed_size: entry.compressed_size,
                uncompressed_size: entry.uncompressed_size,
            })
            .collect()
    })
}

/// Extract one entry from in-memory ZIP bytes. Stored and deflated
/// entries are supported; other methods, entries over
/// [`MAX_ZIP_ENTRY_BYTES`], and CRC mismatches are refused.
pub fn extract_zip_entry(bytes: &[u8], name: &str) -> Result<Vec<u8>, ApiError> {
    use std::io::Read;
    let corrupt = || api_err("The archive is corrupt or truncated.");
    let entries = parse_zip_raw(bytes)?;
    let Some(entry) = entries.iter().find(|candidate| candidate.name == name) else {
        return Err(api_err(format!("Entry not found in archive: {name}")));
    };
    if entry.directory {
        return Err(api_err(format!("{name} is a folder, not a file.")));
    }
    if entry.uncompressed_size > MAX_ZIP_ENTRY_BYTES {
        return Err(api_err(format!(
            "Entry is too large to preview ({} bytes; limit is {MAX_ZIP_ENTRY_BYTES})",
            entry.uncompressed_size
        )));
    }
    let offset = entry.local_offset;
    if bytes.get(offset..offset + 4) != Some(b"PK\x03\x04") {
        return Err(corrupt());
    }
    let name_len = zip_u16(bytes, offset + 26).ok_or_else(corrupt)? as usize;
    let extra_len = zip_u16(bytes, offset + 28).ok_or_else(corrupt)? as usize;
    let data_start = offset + 30 + name_len + extra_len;
    let data_end = data_start + entry.compressed_size;
    let data = bytes.get(data_start..data_end).ok_or_else(corrupt)?;
    let extracted = match entry.method {
        0 => data.to_vec(),
        8 => {
            let decoder = flate2::read::DeflateDecoder::new(data);
            let mut out = Vec::with_capacity(entry.uncompressed_size);
            decoder
                .take((MAX_ZIP_ENTRY_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|error| api_err(format!("Could not inflate the entry: {error}")))?;
            out
        }
        other => {
            return Err(api_err(format!(
                "This entry uses compression method {other}, which isn't supported here (stored and deflate are)."
            )));
        }
    };
    if extracted.len() != entry.uncompressed_size {
        return Err(api_err(
            "The archive entry is corrupt (size mismatch).".to_string(),
        ));
    }
    if crc32fast::hash(&extracted) != entry.crc32 {
        return Err(api_err(
            "The archive entry is corrupt (CRC mismatch).".to_string(),
        ));
    }
    Ok(extracted)
}

/// One EPUB chapter rendered to plain text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpubChapterView {
    pub title: String,
    pub text: String,
}

/// Largest extracted XHTML chapter read for text conversion.
pub const MAX_EPUB_CHAPTER_BYTES: usize = 512 * 1024;
/// Largest total EPUB text kept for the reader.
pub const MAX_EPUB_TOTAL_BYTES: usize = 4 * 1024 * 1024;

fn epub_attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!(" {name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    Some(tag[start..end].to_string())
}

fn epub_tags<'a>(xml: &'a str, tag_prefix: &str) -> Vec<&'a str> {
    let mut tags = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(tag_prefix) {
        match rest[start..].find('>') {
            Some(end) => {
                tags.push(&rest[start..=start + end]);
                rest = &rest[start + end + 1..];
            }
            None => break,
        }
    }
    tags
}

fn epub_percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' && at + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[at + 1..at + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                at += 3;
                continue;
            }
        }
        out.push(bytes[at]);
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Resolve an OPF href against the package file's directory.
fn epub_resolve(opf_path: &str, href: &str) -> String {
    let decoded = epub_percent_decode(href);
    let base = match opf_path.rfind('/') {
        Some(slash) => &opf_path[..slash],
        None => "",
    };
    let joined = if decoded.starts_with('/') {
        decoded.trim_start_matches('/').to_string()
    } else if base.is_empty() {
        decoded
    } else {
        format!("{base}/{decoded}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in joined.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn epub_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        let Some(semi) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = tail;
            continue;
        };
        let entity = &tail[..semi];
        let replacement: Option<String> = match entity {
            "amp" => Some("&".to_string()),
            "lt" => Some("<".to_string()),
            "gt" => Some(">".to_string()),
            "quot" => Some("\"".to_string()),
            "apos" => Some("'".to_string()),
            "nbsp" => Some(" ".to_string()),
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse::<u32>().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32).map(|ch| ch.to_string())
            }
        };
        match replacement {
            Some(value) => {
                out.push_str(&value);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

fn epub_strip_block(xml: &str, tag: &str) -> String {
    let lower = xml.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    let mut rest_lower = lower.as_str();
    loop {
        let Some(at) = rest_lower.find(&open) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..at]);
        let Some(end) = rest_lower[at..].find(&close) else {
            break;
        };
        let skip_to = at + end + close.len();
        rest = &rest[skip_to..];
        rest_lower = &rest_lower[skip_to..];
    }
    out
}

fn epub_tag_inner(xml: &str, tag: &str) -> Option<String> {
    let lower = xml.to_ascii_lowercase();
    let open_at = lower.find(&format!("<{tag}"))?;
    let content_start = lower[open_at..].find('>')? + open_at + 1;
    let close_at = lower[content_start..].find(&format!("</{tag}>"))? + content_start;
    Some(epub_unescape(&strip_html_tags(&xml[content_start..close_at], false)).trim().to_string())
}

/// Strip tags; block-level tags become newlines when `blocks` is set.
fn strip_html_tags(xml: &str, blocks: bool) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        let Some(end) = rest[at..].find('>') else {
            out.push_str(&rest[at..]);
            break;
        };
        if blocks {
            let raw = &rest[at + 1..at + end];
            let name = raw
                .trim_start_matches('/')
                .split(|ch: char| ch.is_whitespace() || ch == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "p" | "div" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "tr"
                    | "blockquote" | "section" | "article" | "br" | "hr"
            ) {
                // Opening <p> after text also breaks; both sides collapse later.
                out.push('\n');
            }
        }
        rest = &rest[at + end + 1..];
    }
    out.push_str(rest);
    out
}

fn epub_chapter_text(xhtml: &str) -> String {
    let cleaned = epub_strip_block(xhtml, "script");
    let cleaned = epub_strip_block(&cleaned, "style");
    let raw = strip_html_tags(&cleaned, true);
    let unescaped = epub_unescape(&raw);
    let mut lines: Vec<String> = Vec::new();
    for line in unescaped.lines() {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !lines.is_empty() && lines.last().is_some_and(|last| !last.is_empty()) {
                lines.push(String::new());
            }
        } else {
            lines.push(collapsed);
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Read an EPUB (a ZIP of XHTML) into ordered plain-text chapters. Spine
/// order from the package document is honoured when present; otherwise
/// chapters follow archive order. Images/layout are not rendered.
pub fn parse_epub(bytes: &[u8]) -> Result<Vec<EpubChapterView>, ApiError> {
    let entries = parse_zip_entries(bytes).map_err(|error| {
        api_err(format!("{} (EPUB files are ZIP archives)", error.message))
    })?;
    let names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();

    // Locate the package document: container.xml rootfile, else first .opf.
    let mut opf_path: Option<String> = None;
    if names.iter().any(|name| name == "META-INF/container.xml") {
        if let Ok(container) = extract_zip_entry(bytes, "META-INF/container.xml") {
            let xml = String::from_utf8_lossy(&container);
            if let Some(at) = xml.find("full-path=\"") {
                let tail = &xml[at + "full-path=\"".len()..];
                if let Some(end) = tail.find('"') {
                    opf_path = Some(tail[..end].to_string());
                }
            }
        }
    }
    if opf_path.is_none() {
        opf_path = names
            .iter()
            .find(|name| name.to_ascii_lowercase().ends_with(".opf"))
            .cloned();
    }

    // Spine order via the OPF manifest, when available.
    let mut ordered: Vec<String> = Vec::new();
    if let Some(opf) = &opf_path {
        if let Ok(opf_bytes) = extract_zip_entry(bytes, opf) {
            let xml = String::from_utf8_lossy(&opf_bytes);
            let mut manifest: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for tag in epub_tags(&xml, "<item ") {
                if let (Some(id), Some(href)) = (epub_attr(tag, "id"), epub_attr(tag, "href")) {
                    manifest.insert(id, epub_resolve(opf, &href));
                }
            }
            let mut spine_names = Vec::new();
            for tag in epub_tags(&xml, "<itemref") {
                if let Some(idref) = epub_attr(tag, "idref") {
                    if let Some(href) = manifest.get(&idref) {
                        spine_names.push(href.clone());
                    }
                }
            }
            if !spine_names.is_empty() {
                ordered = spine_names;
            }
        }
    }
    if ordered.is_empty() {
        ordered = names
            .iter()
            .filter(|name| {
                let lower = name.to_ascii_lowercase();
                (lower.ends_with(".xhtml") || lower.ends_with(".html") || lower.ends_with(".htm"))
                    && !name.starts_with("META-INF/")
            })
            .cloned()
            .collect();
    }

    let mut chapters = Vec::new();
    let mut total = 0usize;
    for name in &ordered {
        if chapters.len() >= MAX_ZIP_ENTRIES {
            break;
        }
        let Ok(raw) = extract_zip_entry(bytes, name) else {
            continue;
        };
        let truncated = raw.len() > MAX_EPUB_CHAPTER_BYTES;
        let slice = &raw[..raw.len().min(MAX_EPUB_CHAPTER_BYTES)];
        let xhtml = String::from_utf8_lossy(slice);
        let title = epub_tag_inner(&xhtml, "title")
            .filter(|value| !value.is_empty())
            .or_else(|| epub_tag_inner(&xhtml, "h1").filter(|value| !value.is_empty()))
            .unwrap_or_else(|| {
                name.rsplit('/')
                    .next()
                    .unwrap_or(name.as_str())
                    .rsplit_once('.')
                    .map(|(stem, _)| stem.to_string())
                    .unwrap_or_else(|| name.clone())
            });
        let mut text = epub_chapter_text(&xhtml);
        if truncated {
            text.push_str("\n[Chapter truncated for preview]");
        }
        total += text.len();
        if total > MAX_EPUB_TOTAL_BYTES {
            text.push_str("\n[Book preview truncated]");
            chapters.push(EpubChapterView { title, text });
            break;
        }
        chapters.push(EpubChapterView { title, text });
    }
    if chapters.is_empty() {
        return Err(api_err("No readable chapters were found in this EPUB."));
    }
    Ok(chapters)
}

/// One workflow definition problem (`{message, file?, line?}`).
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowProblemView {
    pub message: String,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub line: Option<i64>,
}

/// One workflow definition file in the definitions listing.
/// `workflows` carries the server's `name@version` ref strings.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowFileView {
    pub name: String,
    #[serde(default)]
    pub workflows: Vec<String>,
    #[serde(default)]
    pub problems: Vec<WorkflowProblemView>,
}

impl WorkflowFileView {
    /// Workflow names this file exports (version suffix stripped).
    pub fn workflow_names(&self) -> Vec<String> {
        self.workflows
            .iter()
            .map(|reference| {
                reference
                    .split('@')
                    .next()
                    .unwrap_or(reference)
                    .to_string()
            })
            .collect()
    }
}

/// `GET /api/v1/workflows/definitions` payload: definition files,
/// the workflows each exports, and their static-check problems.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkflowDefinitionsView {
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub single: bool,
    #[serde(default)]
    pub files: Vec<WorkflowFileView>,
    #[serde(default)]
    pub problems: Vec<WorkflowProblemView>,
}

pub async fn fetch_workflow_definitions(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<WorkflowDefinitionsView, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        "/workflows/definitions",
        None,
    )
    .await
}

/// One workflow run row (`run_to_json` summary shape).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunSummaryView {
    pub run_id: String,
    pub workflow: String,
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub title: Option<String>,
    pub status: String,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub progress: Option<Value>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One step row of a run detail.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowStepView {
    pub name: String,
    pub kind: String,
    pub status: String,
    #[serde(default)]
    pub attempts: i64,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub said: Option<String>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
}

/// One open question on a run (`questions_for_runs` row): the ask
/// `request` carries `{title, choices: [{value, description?,
/// requireReason?}] | [string], links?}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowQuestionView {
    pub run_id: String,
    pub name: String,
    #[serde(default)]
    pub request: Value,
    #[serde(default)]
    pub asked_at: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
}

impl WorkflowQuestionView {
    /// Display title: the ask title when present, else the step name.
    pub fn title(&self) -> String {
        self.request
            .get("title")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.name.clone())
    }

    /// `(value, description, requireReason)` per offered choice.
    pub fn choices(&self) -> Vec<(String, Option<String>, bool)> {
        let Some(choices) = self.request.get("choices").and_then(Value::as_array) else {
            return Vec::new();
        };
        choices
            .iter()
            .filter_map(|choice| match choice {
                Value::String(value) => Some((value.clone(), None, false)),
                Value::Object(_) => {
                    let value = choice.get("value")?.as_str()?.to_string();
                    let description = choice
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let require_reason = choice
                        .get("requireReason")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    Some((value, description, require_reason))
                }
                _ => None,
            })
            .collect()
    }
}

/// `GET /api/v1/workflows/runs/{id}` payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRunDetailView {
    pub run: WorkflowRunSummaryView,
    #[serde(default)]
    pub steps: Vec<WorkflowStepView>,
    #[serde(default)]
    pub references: Vec<Value>,
    #[serde(default)]
    pub questions: Vec<WorkflowQuestionView>,
    #[serde(default)]
    pub children: Vec<WorkflowRunSummaryView>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRunsEnvelope {
    #[serde(default)]
    runs: Vec<WorkflowRunSummaryView>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowQuestionsEnvelope {
    #[serde(default)]
    questions: Vec<WorkflowQuestionView>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowRunIdEnvelope {
    run_id: String,
}

/// `GET /api/v1/workflows/runs` — recent runs across definitions.
pub async fn fetch_workflow_runs(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<WorkflowRunSummaryView>, ApiError> {
    let envelope: WorkflowRunsEnvelope = request_json(
        client,
        Method::GET,
        origin,
        token,
        "/workflows/runs",
        None,
    )
    .await?;
    Ok(envelope.runs)
}

/// `GET /api/v1/workflows/questions` — open questions (Needs you).
pub async fn fetch_workflow_questions(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<WorkflowQuestionView>, ApiError> {
    let envelope: WorkflowQuestionsEnvelope = request_json(
        client,
        Method::GET,
        origin,
        token,
        "/workflows/questions",
        None,
    )
    .await?;
    Ok(envelope.questions)
}

/// `GET /api/v1/workflows/runs/{id}` — run detail with steps,
/// references, open questions and child runs.
pub async fn fetch_workflow_run(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    run_id: &str,
) -> Result<WorkflowRunDetailView, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/workflows/runs/{}", encode_path_segment(run_id)),
        None,
    )
    .await
}

/// `POST /api/v1/workflows/runs` — start a run of `workflow`.
pub async fn start_workflow_run(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    workflow: &str,
    input: Option<Value>,
) -> Result<String, ApiError> {
    let mut body = serde_json::json!({ "workflow": workflow });
    if let Some(input) = input {
        body["input"] = input;
    }
    let envelope: WorkflowRunIdEnvelope = request_json(
        client,
        Method::POST,
        origin,
        token,
        "/workflows/runs",
        Some(body),
    )
    .await?;
    Ok(envelope.run_id)
}

/// `POST /api/v1/workflows/runs/{id}/answer` — answer an open ask.
pub async fn answer_workflow_question(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    run_id: &str,
    name: &str,
    choice: &str,
    reason: Option<&str>,
) -> Result<(), ApiError> {
    let mut body = serde_json::json!({ "name": name, "choice": choice });
    if let Some(reason) = reason.filter(|text| !text.trim().is_empty()) {
        body["reason"] = Value::String(reason.to_string());
    }
    let _: WorkflowRunIdEnvelope = request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!(
            "/workflows/runs/{}/answer",
            encode_path_segment(run_id)
        ),
        Some(body),
    )
    .await?;
    Ok(())
}

/// `POST /api/v1/workflows/runs/{id}/resume` — resume a paused run.
pub async fn resume_workflow_run(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    run_id: &str,
) -> Result<(), ApiError> {
    let _: WorkflowRunIdEnvelope = request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!(
            "/workflows/runs/{}/resume",
            encode_path_segment(run_id)
        ),
        Some(serde_json::json!({})),
    )
    .await?;
    Ok(())
}

/// `POST /api/v1/workflows/runs/{id}/cancel` — cancel a run.
pub async fn cancel_workflow_run(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    run_id: &str,
) -> Result<(), ApiError> {
    let _: WorkflowRunIdEnvelope = request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!(
            "/workflows/runs/{}/cancel",
            encode_path_segment(run_id)
        ),
        Some(serde_json::json!({})),
    )
    .await?;
    Ok(())
}

/// Client-side mirror of the server's one-shot terminal command rules
/// (`POST /api/v1/threads/{id}/terminal`): 1–16,384 bytes, no NUL.
pub fn validate_terminal_command(command: &str) -> Result<(), String> {
    if command.is_empty() || command.len() > 16_384 || command.contains('\0') {
        return Err("Command must contain 1 to 16,384 bytes of text".to_string());
    }
    Ok(())
}

/// Result of a one-shot terminal command (`{output}`).
#[derive(Debug, Clone, Deserialize)]
pub struct TerminalRunView {
    #[serde(default)]
    pub output: String,
}

/// Run one command in a thread's checkout (one-shot, not a TTY session).
pub async fn run_terminal_command(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    command: &str,
) -> Result<TerminalRunView, ApiError> {
    validate_terminal_command(command).map_err(api_err)?;
    request_json(
        client,
        Method::POST,
        origin,
        token,
        &format!("/threads/{thread_id}/terminal"),
        Some(serde_json::json!({ "command": command })),
    )
    .await
}

/// Forge identity of a thread's checkout (`GET …/forge`).
#[derive(Debug, Clone, Deserialize)]
pub struct ForgeInfoView {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
}

/// One pull/merge request row (`GET …/forge/pull-requests`). Fields
/// mirror the server's forge `PullRequest` shape; absent ones stay
/// empty/default rather than being guessed.
#[derive(Debug, Clone, Deserialize)]
pub struct PullRequestView {
    pub number: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "isDraft")]
    pub is_draft: bool,
    #[serde(default, rename = "headRefName")]
    pub head_ref_name: Option<String>,
    #[serde(default, rename = "baseRefName")]
    pub base_ref_name: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, rename = "reviewDecision")]
    pub review_decision: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
}

pub async fn fetch_thread_forge(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<ForgeInfoView, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/forge"),
        None,
    )
    .await
}

pub async fn fetch_thread_pull_requests(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
) -> Result<Vec<PullRequestView>, ApiError> {
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/threads/{thread_id}/forge/pull-requests"),
        None,
    )
    .await
}

/// Reference to one pull/merge request, in the shape the `pullRequests.*`
/// WS methods resolve (`resolve_ref`): project + repository + number
/// (+ optional host). `projectId` travels as a string, like the web UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestRefView {
    pub project_id: i64,
    pub repository: String,
    pub number: i64,
    pub host: Option<String>,
}

impl PullRequestRefView {
    pub fn payload(&self) -> Value {
        let mut payload = serde_json::json!({
            "projectId": self.project_id.to_string(),
            "number": self.number,
            "repository": self.repository,
        });
        if let Some(host) = self.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
            payload["host"] = Value::String(host.to_string());
        }
        payload
    }
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PrActorView {
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub name: String,
}

/// One label on a PR detail (`pullRequests.detail` → `labels[]`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PrLabelView {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

/// One status check on a PR detail (`pullRequests.detail` → `checks[]`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct PrCheckView {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
}

/// `pullRequests.detail` (GitHub-shaped; other forges answer the same
/// field names): the fields the mobile detail screen renders.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestDetailView {
    pub number: i64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub author: Option<PrActorView>,
    #[serde(default)]
    pub additions: i64,
    #[serde(default)]
    pub deletions: i64,
    #[serde(default)]
    pub changed_files: i64,
    #[serde(default)]
    pub head_branch: String,
    #[serde(default)]
    pub base_branch: String,
    #[serde(default)]
    pub labels: Vec<PrLabelView>,
    #[serde(default)]
    pub reviewers: Vec<PrActorView>,
    #[serde(default)]
    pub checks: Vec<PrCheckView>,
    #[serde(default)]
    pub viewer_permissions: PrViewerPermissionsView,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrViewerPermissionsView {
    #[serde(default)]
    pub verdicts: Vec<String>,
    #[serde(default)]
    pub labels: bool,
    #[serde(default)]
    pub request_reviewers: bool,
    #[serde(default)]
    pub comment: bool,
    #[serde(default)]
    pub resolve: bool,
}

/// One top-level comment/review from `pullRequests.activity` → `comments[]`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrIssueCommentView {
    #[serde(default)]
    pub id: String,
    /// `issue-comment` or `review` (the server's activity kinds).
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub author: Option<PrActorView>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    /// The server emits explicit `null` when a comment has no URL.
    #[serde(default)]
    pub url: Option<String>,
}

impl PrIssueCommentView {
    /// The `kind` string `pullRequests.updateComment` expects.
    pub fn update_kind(&self) -> &'static str {
        if self.kind == "review" {
            "review-comment"
        } else {
            "issue-comment"
        }
    }
}

/// One comment inside a review thread (activity `reviewThreads[].comments[]`).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrThreadCommentView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub author: Option<PrActorView>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub can_edit: Option<bool>,
}

/// One review thread from `pullRequests.activity` → `reviewThreads[]`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewThreadView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub line: Option<i64>,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub is_resolved: bool,
    #[serde(default)]
    pub is_outdated: bool,
    #[serde(default)]
    pub comments: Vec<PrThreadCommentView>,
}

/// One commit from `pullRequests.activity` → `commits[]`.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrCommitView {
    #[serde(default)]
    pub oid: String,
    #[serde(default)]
    pub message_headline: String,
}

/// `pullRequests.activity`: comments, review threads, and commits.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrActivityView {
    #[serde(default)]
    pub comments: Vec<PrIssueCommentView>,
    #[serde(default)]
    pub review_threads: Vec<PrReviewThreadView>,
    #[serde(default)]
    pub commits: Vec<PrCommitView>,
    #[serde(default)]
    pub comments_truncated: bool,
    #[serde(default)]
    pub review_threads_truncated: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrLabelCandidateView {
    #[serde(default)]
    pub name: String,
    /// The host emits explicit `null` for fewer-than-known colors/text.
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_applied: bool,
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PrReviewerCandidateView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub is_requested: bool,
}

/// Derive `(repository, host)` from a pull-request URL. The forge-info
/// endpoint carries no repository for GitHub, but every list row has
/// its canonical URL (`https://github.com/<owner>/<repo>/pull/<n>`,
/// GitLab `…/<group>/…/<repo>/-/merge_requests/<n>`), which resolves
/// the same `owner/repo` the host's `resolve_ref` expects (it
/// case-insensitively re-derives it from the git remote anyway).
pub fn pr_repository_from_url(url: &str) -> Option<(String, String)> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_string();
    let segments: Vec<&str> = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    let repository = if segments.len() >= 3 && segments[segments.len() - 3] == "-" {
        segments[..segments.len() - 3].join("/")
    } else if segments.len() >= 3
        && matches!(
            segments[2],
            "pull" | "pulls" | "merge_requests" | "merge-requests"
        )
    {
        format!("{}/{}", segments[0], segments[1])
    } else {
        format!("{}/{}", segments[0], segments[1])
    };
    if repository.is_empty() || repository.contains('/') == false {
        return None;
    }
    Some((repository, host))
}

/// The host emits explicit JSON `null` for absent optional strings
/// (author names, urls, …) where the views above declare plain
/// `String` with `#[serde(default)]` (which handles missing keys,
/// not nulls). Strip null-valued object entries before parsing;
/// every `Option<…>` view field treats absent and null identically.
fn strip_pr_nulls(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|_, entry| !entry.is_null());
            for entry in map.values_mut() {
                strip_pr_nulls(entry);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_pr_nulls(item);
            }
        }
        _ => {}
    }
}

fn parse_pr_value<T: serde::de::DeserializeOwned>(mut value: Value, what: &str) -> Result<T, ApiError> {
    strip_pr_nulls(&mut value);
    serde_json::from_value(value).map_err(|e| api_err(format!("Could not parse {what}: {e}")))
}

/// `pullRequests.detail` over WS.
pub async fn fetch_pull_request_detail(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
) -> Result<PullRequestDetailView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "pullRequests.detail",
        reference.payload(),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_pr_value(value, "the pull request detail")
}

/// `pullRequests.activity` over WS (comments + review threads + commits).
pub async fn fetch_pull_request_activity(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
) -> Result<PrActivityView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "pullRequests.activity",
        reference.payload(),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_pr_value(value, "the pull request activity")
}

fn pr_comment_body_checked(body: &str) -> Result<String, ApiError> {
    let body = body.trim();
    if body.is_empty() {
        return Err(api_err("Comment text is empty."));
    }
    Ok(body.to_string())
}

fn pr_ref_body_payload(reference: &PullRequestRefView, body: &str) -> Value {
    let mut payload = reference.payload();
    payload["body"] = Value::String(body.to_string());
    payload
}

/// Post a top-level PR comment (`pullRequests.comment`).
pub async fn post_pull_request_comment(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    body: &str,
) -> Result<(), ApiError> {
    let body = pr_comment_body_checked(body)?;
    ws_rpc_call(
        origin,
        token,
        "pullRequests.comment",
        pr_ref_body_payload(reference, &body),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Edit a comment (`pullRequests.updateComment`); `kind` is
/// `issue-comment` or `review-comment` (see `PrIssueCommentView::update_kind`).
pub async fn update_pull_request_comment(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    comment_id: &str,
    kind: &str,
    body: &str,
) -> Result<(), ApiError> {
    let body = pr_comment_body_checked(body)?;
    let mut payload = pr_ref_body_payload(reference, &body);
    payload["commentId"] = Value::String(comment_id.to_string());
    payload["kind"] = Value::String(kind.to_string());
    ws_rpc_call(
        origin,
        token,
        "pullRequests.updateComment",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Reply inside a review thread (`pullRequests.replyToThread`).
pub async fn reply_pull_request_thread(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    thread_id: &str,
    body: &str,
) -> Result<(), ApiError> {
    let body = pr_comment_body_checked(body)?;
    let mut payload = pr_ref_body_payload(reference, &body);
    payload["threadId"] = Value::String(thread_id.to_string());
    ws_rpc_call(
        origin,
        token,
        "pullRequests.replyToThread",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// Submit a review verdict (`pullRequests.submitReview`): `comment`,
/// `approve`, or `request-changes`, with an optional body (required
/// unless approving — mirrored locally from the host's own rule).
pub async fn submit_pull_request_review(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    verdict: &str,
    body: &str,
) -> Result<(), ApiError> {
    if !matches!(verdict, "comment" | "approve" | "request-changes") {
        return Err(api_err(format!("Unknown review verdict: {verdict}")));
    }
    if verdict != "approve" && body.trim().is_empty() {
        return Err(api_err(
            "A comment or request-changes review needs text."
                .to_string(),
        ));
    }
    let mut payload = pr_ref_body_payload(reference, body.trim());
    payload["verdict"] = Value::String(verdict.to_string());
    ws_rpc_call(
        origin,
        token,
        "pullRequests.submitReview",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// `pullRequests.labelCandidates` over WS.
pub async fn fetch_pull_request_label_candidates(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
) -> Result<Vec<PrLabelCandidateView>, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "pullRequests.labelCandidates",
        reference.payload(),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(parse_pr_value::<Value>(value, "the label candidates")?
        .get("candidates")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Add/remove labels (`pullRequests.setLabels`): `applied=true` adds,
/// `false` removes.
pub async fn set_pull_request_labels(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    labels: &[String],
    applied: bool,
) -> Result<(), ApiError> {
    if labels.is_empty() {
        return Err(api_err("No labels selected."));
    }
    let mut payload = reference.payload();
    payload["labels"] = Value::Array(
        labels
            .iter()
            .map(|label| Value::String(label.clone()))
            .collect(),
    );
    payload["applied"] = Value::Bool(applied);
    ws_rpc_call(
        origin,
        token,
        "pullRequests.setLabels",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// `pullRequests.reviewerCandidates` over WS (unfiltered list).
pub async fn fetch_pull_request_reviewer_candidates(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
) -> Result<Vec<PrReviewerCandidateView>, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "pullRequests.reviewerCandidates",
        reference.payload(),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(parse_pr_value::<Value>(value, "the reviewer candidates")?
        .get("candidates")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Request/remove reviewers (`pullRequests.requestReviewers`):
/// `reviewers` are candidate ids; `requested=true` requests.
pub async fn request_pull_request_reviewers(
    origin: &Url,
    token: Option<&str>,
    reference: &PullRequestRefView,
    reviewers: &[String],
    requested: bool,
) -> Result<(), ApiError> {
    if reviewers.is_empty() {
        return Err(api_err("No reviewers selected."));
    }
    let mut payload = reference.payload();
    payload["reviewers"] = Value::Array(
        reviewers
            .iter()
            .map(|reviewer| serde_json::json!({ "id": reviewer }))
            .collect(),
    );
    payload["requested"] = Value::Bool(requested);
    ws_rpc_call(
        origin,
        token,
        "pullRequests.requestReviewers",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(())
}

/// One device row from `device.list`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceView {
    #[serde(default)]
    pub host_id: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub booted: bool,
    #[serde(default)]
    pub physical: bool,
}

/// One open thread↔device session from `device.list`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSessionView {
    #[serde(default)]
    pub thread_id: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub opened_at: String,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeviceListingView {
    #[serde(default)]
    pub host_status: String,
    #[serde(default)]
    pub host_status_detail: Option<String>,
    #[serde(default)]
    pub devices: Vec<DeviceView>,
    #[serde(default)]
    pub sessions: Vec<DeviceSessionView>,
    #[serde(default)]
    pub hub_base_path: Option<String>,
}

/// `device.list` over the WS RPC transport. Never boots anything; the
/// server discovers adb devices and reports its host status honestly.
pub async fn fetch_devices(
    origin: &Url,
    token: Option<&str>,
) -> Result<DeviceListingView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "device.list",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|e| api_err(format!("Server returned devices in an unexpected shape: {e}")))
}

pub async fn open_device(
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    device_id: &str,
    platform: &str,
) -> Result<Value, ApiError> {
    ws_rpc_call(
        origin,
        token,
        "device.open",
        serde_json::json!({
            "threadId": thread_id.to_string(),
            "deviceId": device_id,
            "platform": platform,
            "boot": true,
        }),
        WS_OVERALL_TIMEOUT,
    )
    .await
}

pub async fn close_device(
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    device_id: Option<&str>,
) -> Result<Value, ApiError> {
    ws_rpc_call(
        origin,
        token,
        "device.close",
        serde_json::json!({
            "threadId": thread_id.to_string(),
            "deviceId": device_id,
        }),
        WS_OVERALL_TIMEOUT,
    )
    .await
}

/// Send one `device.action` (tap/swipe/key/text/...) for an open session.
pub async fn device_action(
    origin: &Url,
    token: Option<&str>,
    thread_id: i64,
    device_id: &str,
    action: Value,
) -> Result<Value, ApiError> {
    let mut payload = action;
    if let Some(object) = payload.as_object_mut() {
        object.insert("threadId".into(), serde_json::json!(thread_id.to_string()));
        object.insert("deviceId".into(), serde_json::json!(device_id));
    }
    ws_rpc_call(
        origin,
        token,
        "device.action",
        payload,
        WS_OVERALL_TIMEOUT,
    )
    .await
}

/// Fetch one PNG frame of an open device. Bearer clients mint a single-use
/// media ticket, because `<img>`-style media requests cannot carry headers.
pub async fn device_screenshot(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    device_id: &str,
) -> Result<Vec<u8>, ApiError> {
    let mut url = origin.clone();
    url.set_path(&format!("/api/v1/devices/{device_id}/screenshot"));
    if let Some(token) = token {
        let mut ticket_url = origin.clone();
        ticket_url.set_path("/api/auth/websocket-ticket/media");
        let response = client
            .post(ticket_url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| api_err(format!("Could not mint a media ticket: {e}")))?;
        let (status, bytes) = read_body_capped(response).await?;
        if !status.is_success() {
            return Err(server_error_detail(status, &bytes));
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|e| api_err(format!("Media ticket response was not JSON: {e}")))?;
        let ticket = body
            .get("ticket")
            .and_then(Value::as_str)
            .ok_or_else(|| api_err("The server returned no media ticket."))?;
        url.set_query(Some(&format!("ticket={ticket}")));
    }
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| api_err(format!("Could not fetch the device screen: {e}")))?;
    let (status, bytes) = read_body_capped(response).await?;
    if !status.is_success() {
        return Err(server_error_detail(status, &bytes));
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err(api_err("The device screen was not a PNG image."));
    }
    Ok(bytes)
}

/// Decode a PNG frame into dimensions + RGBA8 for egui textures.
pub fn decode_png_rgba(bytes: &[u8]) -> Result<(usize, usize, Vec<u8>), ApiError> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder
        .read_info()
        .map_err(|e| api_err(format!("Device frame is not a readable PNG: {e}")))?;
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| api_err("Device frame is too large to decode."))?;
    let mut buffer = vec![0; buffer_size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|e| api_err(format!("Device frame PNG is corrupt: {e}")))?;
    let width = info.width as usize;
    let height = info.height as usize;
    let pixels = &buffer[..info.buffer_size()];
    let mut rgba = Vec::with_capacity(width * height * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(pixels),
        png::ColorType::Rgb => {
            for pixel in pixels.chunks_exact(3) {
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for value in pixels {
                rgba.extend_from_slice(&[*value, *value, *value, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for pixel in pixels.chunks_exact(2) {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
        }
        png::ColorType::Indexed => {
            return Err(api_err(
                "Device frame uses an indexed PNG palette, which is not supported yet.",
            ));
        }
    }
    Ok((width, height, rgba))
}

/// Tap at device pixel coordinates (the server forwards to adb).
pub fn tap_payload(x: u32, y: u32) -> Value {
    serde_json::json!({ "type": "tap", "x": x, "y": y })
}

/// Swipe between two device pixel coordinates.
pub fn swipe_payload(x1: u32, y1: u32, x2: u32, y2: u32, duration_ms: u64) -> Value {
    serde_json::json!({
        "type": "swipe", "x1": x1, "y1": y1, "x2": x2, "y2": y2,
        "durationMs": duration_ms,
    })
}

/// Android navigation key (`home`, `back`, `recents`, ...).
pub fn key_payload(key: &str) -> Value {
    serde_json::json!({ "type": "key", "key": key })
}

/// Type text into the focused field.
pub fn text_payload(text: &str) -> Value {
    serde_json::json!({ "type": "text", "text": text })
}

/// Minimal server-config summary for the mobile Settings screen,
/// parsed from the `server.getConfig` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfigSummary {
    pub environment_id: String,
    pub label: String,
    pub server_version: String,
    pub workflows_enabled: bool,
    pub keybindings_count: usize,
    /// Server-settings `language` (merged default `"en"` when unset).
    pub language: String,
}

pub fn parse_server_config_summary(value: &Value) -> ServerConfigSummary {
    let environment = value.get("environment").cloned().unwrap_or(Value::Null);
    let text = |source: &Value, field: &str| {
        source
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    ServerConfigSummary {
        environment_id: text(&environment, "environmentId").unwrap_or_else(|| "local".into()),
        label: text(&environment, "label").unwrap_or_else(|| "Local".into()),
        server_version: text(&environment, "serverVersion").unwrap_or_default(),
        workflows_enabled: value
            .pointer("/settings/workflowsEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        keybindings_count: value
            .get("keybindings")
            .and_then(Value::as_array)
            .map_or(0, Vec::len),
        language: text(&value.pointer("/settings").cloned().unwrap_or(Value::Null), "language")
            .unwrap_or_else(|| i18n::DEFAULT_LOCALE.to_string()),
    }
}

/// `server.getConfig` over the WS RPC transport, reduced to the
/// summary the Settings screen shows.
pub async fn fetch_server_config_summary(
    origin: &Url,
    token: Option<&str>,
) -> Result<ServerConfigSummary, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getConfig",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(parse_server_config_summary(&value))
}

/// `server.updateSettings` payload carrying a language choice (the
/// existing WS settings contract shared with the web client).
pub fn language_settings_payload(language: &str) -> Value {
    serde_json::json!({ "patch": { "language": language } })
}

/// Persist a language choice to the server's settings store over WS.
pub async fn update_language_setting(
    origin: &Url,
    token: Option<&str>,
    language: &str,
) -> Result<Value, ApiError> {
    ws_rpc_call(
        origin,
        token,
        "server.updateSettings",
        language_settings_payload(language),
        WS_OVERALL_TIMEOUT,
    )
    .await
}

/// Resolve the catalog locale for a device-local language setting
/// (`"system"`/unknown follow the host locales).
pub fn resolve_mobile_locale(language_setting: &str) -> &'static str {
    i18n::resolve_setting(
        Some(language_setting),
        &i18n::host_locales_from_env(),
    )
}

/// One live process row from `server.getProcessDiagnostics`.
#[derive(Debug, Clone, Deserialize)]
pub struct ProcessView {
    pub pid: u32,
    #[serde(default, rename = "startTimeMs")]
    pub start_time_ms: u64,
    pub ppid: u32,
    #[serde(default)]
    pub status: String,
    #[serde(default, rename = "cpuPercent")]
    pub cpu_percent: f64,
    #[serde(default, rename = "rssBytes")]
    pub rss_bytes: u64,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub depth: usize,
    #[serde(default, rename = "childPids")]
    pub child_pids: Vec<u32>,
}

/// `server.getProcessDiagnostics` payload (server + live descendants).
#[derive(Debug, Clone, Deserialize)]
pub struct ProcessDiagnosticsView {
    #[serde(default, rename = "serverPid")]
    pub server_pid: u32,
    #[serde(default, rename = "readAt")]
    pub read_at: String,
    #[serde(default, rename = "processCount")]
    pub process_count: usize,
    #[serde(default, rename = "totalRssBytes")]
    pub total_rss_bytes: u64,
    #[serde(default, rename = "totalCpuPercent")]
    pub total_cpu_percent: f64,
    #[serde(default)]
    pub processes: Vec<ProcessView>,
    #[serde(default)]
    pub error: Option<DiagnosticErrorView>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiagnosticErrorView {
    #[serde(default)]
    pub message: String,
}

/// `server.getHostResources` payload.
#[derive(Debug, Clone, Deserialize)]
pub struct HostResourcesView {
    #[serde(default, rename = "sampledAt")]
    pub sampled_at: u64,
    #[serde(default, rename = "cpuUtilization")]
    pub cpu_utilization: Option<f64>,
    #[serde(default, rename = "cpuCount")]
    pub cpu_count: usize,
    #[serde(default, rename = "availableMemoryBytes")]
    pub available_memory_bytes: u64,
    #[serde(default, rename = "totalMemoryBytes")]
    pub total_memory_bytes: u64,
}

/// `server.getProcessDiagnostics` over the WS RPC transport.
pub async fn fetch_process_diagnostics(
    origin: &Url,
    token: Option<&str>,
) -> Result<ProcessDiagnosticsView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getProcessDiagnostics",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|e| api_err(format!("Server returned diagnostics in an unexpected shape: {e}")))
}

/// `server.getHostResources` over the WS RPC transport.
/// One resource-history bucket (`server.getResourceTelemetryHistory`
/// → `buckets[]`): averages/maxima over one time slice of the host's
/// 1-second process sampler ring.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryBucketView {
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub avg_cpu_percent: f64,
    #[serde(default)]
    pub max_cpu_percent: f64,
    #[serde(default)]
    pub max_rss_bytes: i64,
    #[serde(default)]
    pub max_process_count: i64,
}

/// `server.getResourceTelemetryHistory` answer (bucketed history over
/// the host sampler ring; the sampler starts on first use).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryHistoryView {
    #[serde(default)]
    pub buckets: Vec<TelemetryBucketView>,
    #[serde(default)]
    pub retained_sample_count: i64,
    #[serde(default)]
    pub sample_interval_ms: i64,
}

/// One-shot bucketed resource history over WS. `window_ms`/`bucket_ms`
/// are clamped host-side (1s..1h window, bucket ≤ window).
pub async fn fetch_resource_telemetry_history(
    origin: &Url,
    token: Option<&str>,
    window_ms: i64,
    bucket_ms: i64,
) -> Result<TelemetryHistoryView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getResourceTelemetryHistory",
        serde_json::json!({ "windowMs": window_ms, "bucketMs": bucket_ms }),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_pr_value(value, "the resource telemetry history")
}

pub async fn fetch_host_resources(
    origin: &Url,
    token: Option<&str>,
) -> Result<HostResourcesView, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getHostResources",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    serde_json::from_value(value)
        .map_err(|e| api_err(format!("Server returned host resources in an unexpected shape: {e}")))
}

// ---------------------------------------------------------------------------
// Agent awareness (local registration/delivery consumer)
//
// Upstream spec: `apps/mobile/src/features/agent-awareness/*` +
// `packages/contracts/src/relay.ts`. This client has no APNs/FCM
// provisioning, no iOS ActivityKit extension and no T3 Connect/DPoP
// enrolment, so it registers as the local `web` platform and consumes
// the server's persisted inbox (`GET /agent-awareness/deliveries`)
// instead of OS push. The deep-link helpers are a direct port of
// upstream `notificationPayload.ts`.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAwarenessPreferences {
    pub live_activities_enabled: bool,
    pub notifications_enabled: bool,
    pub notify_on_approval: bool,
    pub notify_on_input: bool,
    pub notify_on_completion: bool,
    pub notify_on_failure: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AwarenessNotificationPrefs {
    pub enabled: bool,
    pub notify_on_approval: bool,
    pub notify_on_input: bool,
    pub notify_on_completion: bool,
    pub notify_on_failure: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AwarenessLivePrefs {
    pub enabled: bool,
}

/// `RelayClientDeviceRecord` local edition returned by the server
/// (push tokens are never echoed; only presence flags).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AwarenessDeviceRecord {
    pub device_id: String,
    pub label: String,
    pub platform: String,
    #[serde(default, deserialize_with = "null_or_i64")]
    pub ios_major_version: Option<i64>,
    #[serde(default, deserialize_with = "null_or_i64")]
    pub android_api_level: Option<i64>,
    #[serde(default)]
    pub app_version: Option<String>,
    #[serde(default)]
    pub has_push_token: bool,
    #[serde(default)]
    pub endpoint_url: Option<String>,
    pub notifications: AwarenessNotificationPrefs,
    pub live_activities: AwarenessLivePrefs,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn null_or_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i64>::deserialize(deserializer)?)
}

/// One persisted agent-awareness alert for a registered device.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AwarenessDeliveryView {
    pub id: i64,
    pub device_id: String,
    pub thread_id: String,
    pub phase: String,
    pub headline: String,
    #[serde(default)]
    pub detail: Option<String>,
    pub deep_link: String,
    pub channel: String,
    pub status: String,
    #[serde(default)]
    pub provider_detail: Option<String>,
    #[serde(default)]
    pub http_status: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub created_at: String,
}

/// One row of `RelayAgentActivityAggregateState`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentActivityRowView {
    pub environment_id: String,
    pub thread_id: String,
    pub project_title: String,
    pub thread_title: String,
    pub model_title: String,
    pub phase: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub updated_at: String,
    pub deep_link: String,
}

/// `RelayAgentActivityAggregateState` local edition.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentActivityAggregateView {
    pub title: String,
    pub subtitle: String,
    pub active_count: i64,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub activities: Vec<AgentActivityRowView>,
}

#[derive(Debug, Deserialize)]
struct DevicesResponse {
    devices: Vec<AwarenessDeviceRecord>,
}

#[derive(Debug, Deserialize)]
struct DeliveriesResponse {
    deliveries: Vec<AwarenessDeliveryView>,
}

#[derive(Debug, Deserialize)]
struct ActivityResponse {
    aggregate: Option<AgentActivityAggregateView>,
}

/// Stable per-server device id for this client. Upstream persists a
/// random device id in secure storage; this eframe client has no
/// device-key store, so the id is derived deterministically from the
/// server origin (same install + same server re-register the same row).
pub fn agent_awareness_device_id(origin: &Url) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    origin.as_str().hash(&mut hasher);
    format!("eframe-mobile-{:016x}", hasher.finish())
}

/// Registration body for this device: the relay-shaped request with the
/// local `web` platform. Live Activities stay off (no ActivityKit
/// surface exists in this client); every alert kind is opted in, and
/// the user can turn the whole registration off by unregistering.
pub fn build_agent_awareness_registration(
    device_id: &str,
    label: &str,
    endpoint_url: Option<&str>,
) -> Value {
    serde_json::json!({
        "deviceId": device_id,
        "label": label,
        "platform": "web",
        "appVersion": env!("CARGO_PKG_VERSION"),
        "endpointUrl": endpoint_url,
        "preferences": {
            "liveActivitiesEnabled": false,
            "notificationsEnabled": true,
            "notifyOnApproval": true,
            "notifyOnInput": true,
            "notifyOnCompletion": true,
            "notifyOnFailure": true
        }
    })
}

/// `POST /agent-awareness/devices` — opt this device in.
pub async fn register_agent_awareness_device(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    registration: &Value,
) -> Result<AwarenessDeviceRecord, ApiError> {
    request_json(
        client,
        Method::POST,
        origin,
        token,
        "/agent-awareness/devices",
        Some(registration.clone()),
    )
    .await
}

/// `GET /agent-awareness/devices` — registered devices on this server.
pub async fn fetch_agent_awareness_devices(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<AwarenessDeviceRecord>, ApiError> {
    let response: DevicesResponse = request_json(
        client,
        Method::GET,
        origin,
        token,
        "/agent-awareness/devices",
        None,
    )
    .await?;
    Ok(response.devices)
}

/// `DELETE /agent-awareness/devices/{id}` — opt this device out.
pub async fn unregister_agent_awareness_device(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    device_id: &str,
) -> Result<bool, ApiError> {
    if device_id.is_empty() || device_id.contains('/') {
        return Err(api_err("device id is empty or contains a path separator"));
    }
    let bytes = request_bytes(
        client,
        Method::DELETE,
        origin,
        token,
        &format!("/agent-awareness/devices/{device_id}"),
        None,
    )
    .await?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| api_err(format!("Server returned an unreadable unregister reply: {e}")))?;
    Ok(value.get("ok").and_then(Value::as_bool).unwrap_or(false))
}

/// `GET /agent-awareness/deliveries?limit={n}` — the persisted inbox
/// this client consumes in place of OS push.
pub async fn fetch_agent_awareness_deliveries(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    limit: usize,
) -> Result<Vec<AwarenessDeliveryView>, ApiError> {
    let limit = limit.clamp(1, 200);
    let response: DeliveriesResponse = request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/agent-awareness/deliveries?limit={limit}"),
        None,
    )
    .await?;
    Ok(response.deliveries)
}

/// `GET /agent-awareness/activity` — current aggregate agent activity.
pub async fn fetch_agent_awareness_activity(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Option<AgentActivityAggregateView>, ApiError> {
    let response: ActivityResponse = request_json(
        client,
        Method::GET,
        origin,
        token,
        "/agent-awareness/activity",
        None,
    )
    .await?;
    Ok(response.aggregate)
}

// --- notification deep links (port of upstream notificationPayload.ts) ---

fn percent_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// `/threads/{environmentId}/{threadId}` with both segments encoded, or
/// `None` for an empty id (upstream `encodeThreadDeepLink`).
pub fn encode_thread_deep_link(environment_id: &str, thread_id: &str) -> Option<String> {
    if environment_id.is_empty() || thread_id.is_empty() {
        return None;
    }
    Some(format!(
        "/threads/{}/{}",
        percent_encode_component(environment_id),
        percent_encode_component(thread_id)
    ))
}

/// Validate + normalize an explicit deep link (upstream
/// `normalizeThreadDeepLink`): only `/threads/{env}/{thread}` paths
/// survive; external, query-bearing, or padded values are rejected.
pub fn normalize_thread_deep_link(value: &str) -> Option<String> {
    if value.trim() != value || value.starts_with("//") || value.contains('?') || value.contains('#')
    {
        return None;
    }
    let parts: Vec<&str> = value.split('/').collect();
    if parts.len() != 4 || !parts[0].is_empty() || parts[1] != "threads" {
        return None;
    }
    encode_thread_deep_link(&percent_decode(parts[2])?, &percent_decode(parts[3])?)
}

/// Extract the thread deep link from notification payload `data`
/// (upstream `extractAgentNotificationDeepLink` on the response's data).
pub fn extract_agent_notification_deep_link(data: &Value) -> Option<String> {
    if let Some(deep_link) = data.get("deepLink").and_then(Value::as_str)
        && let Some(normalized) = normalize_thread_deep_link(deep_link)
    {
        return Some(normalized);
    }
    let environment_id = data.get("environmentId").and_then(Value::as_str)?;
    let thread_id = data.get("threadId").and_then(Value::as_str)?;
    encode_thread_deep_link(environment_id, thread_id)
}

/// The local thread id a deep link points at, when it parses numeric
/// (this single-environment client only resolves its own threads).
pub fn thread_id_from_deep_link(deep_link: &str) -> Option<i64> {
    let normalized = normalize_thread_deep_link(deep_link)?;
    let thread_segment = normalized.rsplit('/').next()?;
    percent_decode(thread_segment)?.parse().ok()
}

/// The thread deep link for a workspace pathname, if one is on screen
/// (upstream `threadDeepLinkOnScreen`).
pub fn thread_deep_link_on_screen(pathname: &str) -> Option<String> {
    let rest = pathname.strip_prefix("/threads/")?;
    let mut segments = rest.split('/');
    let environment_id = segments.next().filter(|s| !s.is_empty())?;
    let thread_id = segments.next().filter(|s| !s.is_empty())?;
    Some(format!("/threads/{environment_id}/{thread_id}"))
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

/// Parse a `vcs.listRefs` success value (already unwrapped from its Exit
/// envelope by [`ws_rpc_call`]).
fn parse_list_refs_response(payload: Value) -> Result<(Vec<BranchRef>, bool), ApiError> {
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

/// Unwrap an Effect-RPC `Exit` envelope to its success value. A reply with
/// no `exit` field is taken as the value itself (plain-object servers).
fn exit_success_value(value: Value, what: &str) -> Result<Value, ApiError> {
    match value.get("exit") {
        Some(exit) => match exit.get("_tag").and_then(Value::as_str) {
            Some("Success") => exit
                .get("value")
                .cloned()
                .ok_or_else(|| api_err(format!("Server {what} reply had no value."))),
            _ => {
                let defect =
                    find_defect(&value).unwrap_or_else(|| "unknown server error".to_owned());
                Err(api_err(format!("Server refused {what}: {defect}")))
            }
        },
        None => Ok(value),
    }
}

/// One Effect-RPC request/response over a fresh `/ws` connection (the server
/// answers each request with an `Exit` frame; `Ping` is acked with `Pong`).
/// Used by the branch list and every Add-project call below.
async fn ws_rpc_call(
    origin: &Url,
    token: Option<&str>,
    tag: &str,
    payload: Value,
    timeout: Duration,
) -> Result<Value, ApiError> {
    let request = branch_socket_request(origin, token)?;
    let envelope = serde_json::json!({
        "_tag": "Request",
        "id": 1,
        "tag": tag,
        "payload": payload,
        "headers": [],
    });
    let what = format!("the {tag} request");
    let work = async {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_RESPONSE_BYTES))
            .max_frame_size(Some(MAX_RESPONSE_BYTES));
        let (mut socket, _) = connect_async_with_config(request, Some(config), false)
            .await
            .map_err(|error| ApiError {
                unauthorized: matches!(&error, WebSocketError::Http(response) if response.status().as_u16() == 401),
                message: format!("Could not open the {tag} connection: {error}"),
            })?;
        socket
            .send(SocketMessage::Text(envelope.to_string().into()))
            .await
            .map_err(|error| api_err(format!("Could not send the {tag} request: {error}")))?;
        while let Some(message) = socket.next().await {
            match message
                .map_err(|error| api_err(format!("Could not read the {tag} reply: {error}")))?
            {
                SocketMessage::Text(text) => {
                    let value = serde_json::from_str::<Value>(&text)
                        .map_err(|error| api_err(format!("Invalid {tag} reply: {error}")))?;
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
                        let result = exit_success_value(value, &what);
                        let _ = socket.close(None).await;
                        return result;
                    }
                }
                SocketMessage::Close(_) => break,
                _ => {}
            }
        }
        Err(api_err(format!("Server closed the {tag} connection.")))
    };
    tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| api_err(format!("The {tag} request timed out.")))?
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
    let value = ws_rpc_call(
        origin,
        token,
        "vcs.listRefs",
        serde_json::json!({
            "cwd": cwd,
            "query": sanitize_branch_query(query),
            "refKind": "all",
            "includeMatchingRemoteRefs": true,
            "limit": 500,
        }),
        WS_OVERALL_TIMEOUT,
    )
    .await
    .map_err(|error| {
        if error.unauthorized {
            error
        } else {
            // Preserve the branch-list wording this error carried before
            // the shared WS helper: "Server refused the branch list: …".
            let defect = error
                .message
                .strip_prefix("Server refused the vcs.listRefs request: ")
                .unwrap_or(&error.message);
            api_err(format!("Server refused the branch list: {defect}"))
        }
    })?;
    parse_list_refs_response(value)
}

// ---------------------------------------------------------------------------
// Add-project flow (PARITY §3 — upstream `AddProject*` screens)
// ---------------------------------------------------------------------------
//
// Mirrors upstream `AddProjectSourceScreen` / `AddProjectNewScreen` /
// `AddProjectLocalFolderScreen` / `AddProjectRepositoryScreen` /
// `AddProjectDestinationScreen` as far as this server's real APIs go, for
// the one environment this client is connected to:
//
// * New project: WS `projects.createNew` (host creates + git-inits a folder
//   under its new-projects root);
// * Local folder: typed/`filesystem.browse`+`filesystem.getMetadata`
//   picking, then HTTP `POST /api/v1/projects` (host canonicalises and
//   upserts by path, so re-adding a folder returns the existing project);
// * Git URL / provider repository: WS `sourceControl.lookupRepository`
//   for `owner/repo` inputs, then WS `sourceControl.cloneRepository`
//   (synchronous host `git clone`) followed by the same HTTP register.
//   There is no clone-progress/background-clone model on this server, so
//   the clone call simply waits for the host (its git timeout is 120s).
// * Provider rows: WS `server.discoverSourceControl`.
//
// Paths are host paths in POSIX form (`/abs/...` or `~/...`); a leading
// `~` is resolved against the host home via `filesystem.browse` before any
// mutating call, because the register/clone endpoints do not expand it.
// Windows-style paths on a Windows host are not specially handled here.

/// Timeout for a clone RPC: the host caps `git clone` at 120s server-side.
const WS_CLONE_TIMEOUT: Duration = Duration::from_secs(180);

/// Upstream `inferProjectTitleFromPath`, POSIX edition: the last non-empty
/// path segment, or `"Project"` when there is none.
pub fn infer_project_title(path: &str) -> String {
    let segments: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|segment| !segment.trim().is_empty() && *segment != ".")
        .collect();
    segments
        .last()
        .map(|segment| (*segment).to_owned())
        .unwrap_or_else(|| "Project".to_owned())
}

/// Validate a typed host path for Add-project (upstream
/// `resolveAddProjectPath`, single-environment edition): absolute POSIX or
/// `~/…` only; relative paths have no active project to anchor to here.
pub fn resolve_add_project_path(raw: &str) -> Result<String, String> {
    let path = raw.trim();
    if path.is_empty() {
        return Err("Enter a project path.".into());
    }
    if path.chars().any(char::is_control) {
        return Err("Project path contains control characters.".into());
    }
    if path == "~" || path.starts_with("~/") || path.starts_with('/') {
        // Strip trailing slashes (except the root / "~/" itself) so the
        // same folder typed two ways compares and registers identically.
        let trimmed = path.trim_end_matches('/');
        return Ok(if trimmed.is_empty() {
            "/".to_owned()
        } else if path == "~/" {
            "~/".to_owned()
        } else {
            trimmed.to_owned()
        });
    }
    Err(
        "Relative paths are not supported here. Enter an absolute path on \
         the host (e.g. /home/you/projects/my-app) or ~/projects/my-app."
            .into(),
    )
}

/// Normalise a host path for equality checks: collapse repeated separators
/// and `.` segments, drop trailing separators. `..` segments are kept
/// verbatim (only the host can fold them against symlinks).
pub fn normalize_path_for_compare(path: &str) -> String {
    let path = path.trim();
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        segments.push(segment);
    }
    let joined = segments.join("/");
    if absolute {
        format!("/{joined}")
    } else {
        joined
    }
}

/// The already-registered project at `path`, if any (upstream
/// `findExistingAddProject`).
pub fn find_existing_project<'a>(projects: &'a [Project], path: &str) -> Option<&'a Project> {
    let needle = normalize_path_for_compare(path);
    projects
        .iter()
        .find(|project| normalize_path_for_compare(&project.path) == needle)
}

/// Clean a new-project name (upstream name field feeding folder creation).
pub fn clean_new_project_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("Enter a project name.".into());
    }
    if name.len() > 120 {
        return Err("Project name is too long (120 bytes maximum).".into());
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return Err("Project name cannot contain path separators or control characters.".into());
    }
    Ok(name.to_owned())
}

/// Folder slug the host derives from a new-project name (mirrors the
/// server's `projects.createNew` slug so the UI preview matches).
pub fn new_project_slug(name: &str) -> String {
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        "project".to_owned()
    } else {
        slug.to_owned()
    }
}

/// Upstream `REPOSITORY_SHORTHAND`: `owner/repo` (optional `.git`) with the
/// owner's shape restricted to GitHub-style logins.
fn is_repository_shorthand(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    if repo.contains('/') {
        return false;
    }
    let owner_ok = !owner.is_empty()
        && owner.len() <= 39
        && owner
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    let repo_name = repo.strip_suffix(".git").unwrap_or(repo);
    let repo_ok = !repo_name.is_empty()
        && repo_name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && repo_name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    owner_ok && repo_ok
}

/// Validate/normalise a pasted clone URL (upstream
/// `normalizePastedCloneUrl`): `owner/repo` shorthand expands to the
/// default GitHub clone URL; anything else is passed to host `git clone`
/// verbatim (it judges scheme/host/auth and errors honestly).
pub fn normalize_clone_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("Enter a repository URL (or owner/repository).".into());
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("That does not look like a clone URL (it contains whitespace).".into());
    }
    if is_repository_shorthand(url) {
        let path = if url.ends_with(".git") {
            url.to_owned()
        } else {
            format!("{url}.git")
        };
        return Ok(format!("https://github.com/{path}"));
    }
    Ok(url.to_owned())
}

/// Upstream `getCloneDirectoryName`, simplified to the shapes this client
/// accepts: the last path segment of the URL/repository, minus a `.git`
/// suffix; empty when a host URL has no repository segment.
pub fn get_clone_directory_name(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Local paths keep both delimiters; URLs drop query/fragment.
    let is_local = !trimmed.contains("://")
        && (trimmed.starts_with('/')
            || trimmed.starts_with('~')
            || trimmed.starts_with("./")
            || trimmed.starts_with("../"));
    let without_query: &str = if is_local {
        trimmed
    } else if trimmed.contains('@') && !trimmed.contains("://") {
        // scp-like `git@host:owner/repo` — drop a query if present.
        trimmed.split('?').next().unwrap_or(trimmed)
    } else {
        trimmed.split(['?', '#']).next().unwrap_or(trimmed)
    };
    let scheme_index = without_query.find("://");
    let has_host = scheme_index
        .is_some_and(|idx| !without_query[..idx].eq_ignore_ascii_case("file"))
        || (without_query.contains('@')
            && without_query
                .find(':')
                .is_some_and(|idx| !without_query[..idx].contains('/')));
    let path_part = match scheme_index {
        Some(idx) => &without_query[idx + 3..],
        None => without_query,
    };
    let segments: Vec<&str> = path_part
        .split(['/', '\\', ':'])
        .filter(|segment| !segment.trim().is_empty())
        .collect();
    if has_host && segments.len() < 2 {
        return String::new();
    }
    let last = segments.last().copied().unwrap_or("").trim();
    if has_host && segments.len() == 2 && last.chars().all(|c| c.is_ascii_digit()) {
        return String::new();
    }
    let name = last.strip_suffix(".git").unwrap_or(last);
    if name == "." || name == ".." {
        String::new()
    } else {
        name.to_owned()
    }
}

/// Join a clone directory name under a base path with a single `/`
/// (upstream `getCloneDestinationPath`, POSIX edition).
pub fn clone_destination_path(base: &str, directory_name: &str) -> String {
    let name = directory_name.trim();
    let base = base.trim();
    if name.is_empty() {
        return base.to_owned();
    }
    if base.is_empty() {
        return name.to_owned();
    }
    format!("{}/{}", base.trim_end_matches('/'), name)
}

/// Validate a provider repository input (`owner/repo`) for
/// `sourceControl.lookupRepository`; returns the normalised `owner/repo`.
/// `source == "url"` is not handled here (see [`normalize_clone_url`]).
pub fn validate_repository_input(source: &str, raw: &str) -> Result<String, String> {
    let input = raw.trim();
    if input.is_empty() {
        return Err("Enter the repository as owner/repository.".into());
    }
    // Upstream's GitHub-specific "owner/ only" hint, applied to every
    // provider because the host lookup needs the same shape.
    let owner_only = !input.contains("://")
        && input.ends_with('/')
        && !input.trim_end_matches('/').contains('/');
    if owner_only {
        return Err("Enter the full owner/repository name.".into());
    }
    if input.chars().any(|c| c.is_whitespace() || c.is_control())
        || input.contains("://")
        || input.starts_with('/')
        || input.starts_with('@')
    {
        return Err(format!(
            "Enter the {} repository as owner/repository (no URL, host, or spaces).",
            if source.is_empty() {
                "provider"
            } else {
                source
            }
        ));
    }
    let Some((owner, repo)) = input.split_once('/') else {
        return Err("Enter the full owner/repository name.".into());
    };
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return Err("Enter the full owner/repository name.".into());
    }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() {
        return Err("Enter the full owner/repository name.".into());
    }
    Ok(format!("{owner}/{repo}"))
}

/// Parent of a POSIX/`~/` path (`"/a/b"` → `"/a"`, `"~"` → `None`).
pub fn path_parent(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "~" {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some((parent, _leaf)) if !parent.is_empty() => Some(parent.to_owned()),
        Some(_) => Some("/".to_owned()),
        None => None,
    }
}

/// The directory a folder browse should list for a typed path: the path
/// itself when it ends in `/` (or is empty/`~/`), otherwise its parent —
/// the server then prefix-filters that listing by the typed leaf.
pub fn browse_directory_path(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return "~/".to_owned();
    }
    if trimmed.ends_with('/') {
        return trimmed.to_owned();
    }
    path_parent(trimmed).unwrap_or_else(|| trimmed.to_owned())
}

/// Leaf filter for the current browse (empty when the typed path ends in
/// `/`, i.e. the whole directory is being listed).
pub fn browse_filter_for_path(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return String::new();
    }
    trimmed.rsplit('/').next().unwrap_or("").to_owned()
}

/// One entry of a `filesystem.browse` listing. `kind` comes from a
/// best-effort `filesystem.getMetadata` batch call (`"directory"`,
/// `"file"`, …) and is `None` when that call was unavailable.
#[derive(Debug, Clone, Default)]
pub struct BrowseEntry {
    pub name: String,
    pub full_path: String,
    pub kind: Option<String>,
}

/// Result of [`fetch_folder_browse`].
#[derive(Debug, Clone, Default)]
pub struct FolderBrowse {
    pub parent_path: String,
    pub entries: Vec<BrowseEntry>,
}

/// Parse a `filesystem.browse` success value.
pub fn parse_folder_browse(value: &Value) -> Result<FolderBrowse, ApiError> {
    let parent_path = value
        .get("parentPath")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut entries = Vec::new();
    if let Some(list) = value.get("entries").and_then(Value::as_array) {
        for entry in list {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            entries.push(BrowseEntry {
                name: name.to_owned(),
                full_path: entry
                    .get("fullPath")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_owned(),
                kind: entry.get("kind").and_then(Value::as_str).map(str::to_owned),
            });
        }
    }
    Ok(FolderBrowse {
        parent_path,
        entries,
    })
}

/// Entries a folder picker should show (upstream
/// `filterFilesystemBrowseEntries`, folder edition): known-non-directory
/// entries are hidden, dotfiles are hidden unless the typed filter starts
/// with `.`, and a non-empty filter narrows by case-insensitive substring
/// (the server already prefix-filters partial paths, so this is a no-op in
/// that case and only bites on whole-directory listings typed mid-name).
pub fn visible_folder_entries(entries: &[BrowseEntry], filter_query: &str) -> Vec<BrowseEntry> {
    let show_hidden = filter_query.starts_with('.');
    let needle = filter_query.to_lowercase();
    entries
        .iter()
        .filter(|entry| {
            if entry
                .kind
                .as_deref()
                .is_some_and(|kind| kind != "directory")
            {
                return false;
            }
            if !show_hidden && entry.name.starts_with('.') {
                return false;
            }
            needle.is_empty() || entry.name.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// Raw `filesystem.browse` with no metadata round-trip.
async fn browse_raw_ws(
    origin: &Url,
    token: Option<&str>,
    partial_path: &str,
) -> Result<FolderBrowse, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "filesystem.browse",
        serde_json::json!({ "partialPath": partial_path }),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_folder_browse(&value)
}

/// List a host directory for the folder picker, tagging each entry with
/// its kind via one batched `filesystem.getMetadata` call (best-effort:
/// if that fails, entries keep `kind: None` and all are shown).
pub async fn fetch_folder_browse(
    origin: &Url,
    token: Option<&str>,
    partial_path: &str,
) -> Result<FolderBrowse, ApiError> {
    let mut browse = browse_raw_ws(origin, token, partial_path).await?;
    if !browse.entries.is_empty() {
        let paths: Vec<Value> = browse
            .entries
            .iter()
            .take(64)
            .map(|entry| Value::String(entry.full_path.clone()))
            .collect();
        if let Ok(meta) = ws_rpc_call(
            origin,
            token,
            "filesystem.getMetadata",
            serde_json::json!({ "paths": paths }),
            WS_OVERALL_TIMEOUT,
        )
        .await
            && let Some(kinds) = meta.get("entries").and_then(Value::as_array)
        {
            for (entry, kind) in browse.entries.iter_mut().zip(kinds.iter()) {
                entry.kind = kind.get("kind").and_then(Value::as_str).map(str::to_owned);
            }
        }
    }
    Ok(browse)
}

/// Resolve a leading `~` against the host home (via `filesystem.browse`
/// on `"~/"`, whose `parentPath` is the home directory). Non-`~` paths are
/// returned unchanged. The register/clone endpoints do not expand `~`,
/// so every mutating Add-project call goes through here first.
pub async fn resolve_host_home_path(
    origin: &Url,
    token: Option<&str>,
    path: &str,
) -> Result<String, ApiError> {
    if path != "~" && !path.starts_with("~/") {
        return Ok(path.to_owned());
    }
    let browse = browse_raw_ws(origin, token, "~/").await.map_err(|error| {
        api_err(format!(
            "Could not resolve {} against the host home directory: {}",
            path, error.message
        ))
    })?;
    if browse.parent_path.is_empty() {
        return Err(api_err(format!(
            "Could not resolve {path} against the host home directory."
        )));
    }
    if path == "~" {
        return Ok(browse.parent_path);
    }
    Ok(format!(
        "{}{}",
        browse.parent_path.trim_end_matches('/'),
        &path[1..]
    ))
}

/// `POST /api/v1/projects` with `{path, name}` — the host canonicalises
/// the path, requires an existing directory, and upserts by path.
pub async fn register_project(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    path: &str,
) -> Result<Project, ApiError> {
    let body = serde_json::json!({
        "path": path,
        "name": infer_project_title(path),
    });
    request_json(client, Method::POST, origin, token, "/projects", Some(body)).await
}

/// Outcome of [`add_local_project`].
#[derive(Debug, Clone)]
pub struct AddedProject {
    pub project: Project,
    /// True when the folder was already registered (locally known, or the
    /// host upsert returned a project that was already in `known`).
    pub already_existed: bool,
}

/// Add an existing host folder as a project (upstream
/// `AddProjectLocalFolderScreen` submit): validate, resolve `~`, open the
/// already-registered project at that path instead of re-registering, or
/// register it over HTTP.
pub async fn add_local_project(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    raw_path: &str,
    known: &[Project],
) -> Result<AddedProject, ApiError> {
    let validated = resolve_add_project_path(raw_path).map_err(api_err)?;
    let resolved = resolve_host_home_path(origin, token, &validated).await?;
    if let Some(existing) = find_existing_project(known, &resolved) {
        return Ok(AddedProject {
            project: existing.clone(),
            already_existed: true,
        });
    }
    let project = register_project(client, origin, token, &resolved).await?;
    let already_existed = known.iter().any(|known_project| {
        known_project.id == project.id
            || normalize_path_for_compare(&known_project.path)
                == normalize_path_for_compare(&project.path)
    });
    Ok(AddedProject {
        project,
        already_existed,
    })
}

/// A host provider row from `server.discoverSourceControl`.
#[derive(Debug, Clone)]
pub struct SourceProviderInfo {
    pub kind: String,
    pub label: String,
    pub available: bool,
    pub detail: Option<String>,
}

/// Parse a `server.discoverSourceControl` success value.
pub fn parse_source_providers(value: &Value) -> Vec<SourceProviderInfo> {
    let mut providers = Vec::new();
    if let Some(list) = value
        .get("sourceControlProviders")
        .and_then(Value::as_array)
    {
        for item in list {
            let kind = item.get("kind").and_then(Value::as_str).unwrap_or_default();
            if kind.is_empty() {
                continue;
            }
            let detail = item
                .get("detail")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    item.get("installHint")
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned)
                });
            providers.push(SourceProviderInfo {
                label: item
                    .get("label")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or(kind)
                    .to_owned(),
                kind: kind.to_owned(),
                available: item.get("status").and_then(Value::as_str) == Some("available"),
                detail,
            });
        }
    }
    providers
}

/// `server.discoverSourceControl` — which forge providers the host can
/// look repositories up on (GitHub needs `gh` on the host).
pub async fn discover_source_control(
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<SourceProviderInfo>, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.discoverSourceControl",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(parse_source_providers(&value))
}

/// `server.getConfig` → `newProjectsRoot` (where `projects.createNew`
/// puts new projects), for the New-project screen preview.
pub async fn fetch_new_projects_root(
    origin: &Url,
    token: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let value = ws_rpc_call(
        origin,
        token,
        "server.getConfig",
        serde_json::json!({}),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    Ok(value
        .get("newProjectsRoot")
        .and_then(Value::as_str)
        .filter(|root| !root.trim().is_empty())
        .map(str::to_owned))
}

/// Outcome of `projects.createNew` as a mobile [`Project`].
#[derive(Debug, Clone)]
pub struct CreatedNewProject {
    pub project: Project,
    pub commit_error: Option<String>,
}

/// Parse a `projects.createNew` success value for a project named `name`
/// (`{projectId, workspaceRoot, commitError?}`; id may be string or number).
pub fn parse_created_new_project(name: &str, value: &Value) -> Result<CreatedNewProject, ApiError> {
    let workspace_root = value
        .get("workspaceRoot")
        .and_then(Value::as_str)
        .filter(|root| !root.trim().is_empty())
        .ok_or_else(|| api_err("Server created the project but returned no workspace root."))?;
    let id = parse_id_value(value.get("projectId"))
        .ok_or_else(|| api_err("Server created the project but returned no project id."))?;
    Ok(CreatedNewProject {
        project: Project {
            id,
            name: name.to_owned(),
            path: workspace_root.to_owned(),
        },
        commit_error: value
            .get("commitError")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned),
    })
}

fn parse_id_value(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Create a brand-new git project on the host by name (upstream
/// `AddProjectNewScreen` submit → WS `projects.createNew`).
pub async fn create_new_project(
    origin: &Url,
    token: Option<&str>,
    raw_name: &str,
) -> Result<CreatedNewProject, ApiError> {
    let name = clean_new_project_name(raw_name).map_err(api_err)?;
    let value = ws_rpc_call(
        origin,
        token,
        "projects.createNew",
        serde_json::json!({ "name": name }),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_created_new_project(&name, &value)
}

/// Result of `sourceControl.lookupRepository`.
#[derive(Debug, Clone)]
pub struct RepositoryLookup {
    pub name_with_owner: String,
    /// Clone URL to offer at the destination step (`url`, else `sshUrl`).
    pub clone_url: String,
}

/// Parse a `sourceControl.lookupRepository` success value. Note this
/// server synthesises the clone URL from the provider host table (with a
/// `cwd`-based detection shortcut); it does not verify that the repository
/// exists or that the host is authenticated — the subsequent host
/// `git clone` is what fails honestly for a bad/private repository.
pub fn parse_repository_lookup(value: &Value) -> Result<RepositoryLookup, ApiError> {
    let clone_url = value
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .or_else(|| value.get("sshUrl").and_then(Value::as_str))
        .filter(|url| !url.trim().is_empty())
        .ok_or_else(|| api_err("Server lookup returned no clone URL for that repository."))?;
    Ok(RepositoryLookup {
        name_with_owner: value
            .get("nameWithOwner")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(clone_url)
            .to_owned(),
        clone_url: clone_url.to_owned(),
    })
}

/// `sourceControl.lookupRepository` for an `owner/repo` input.
pub async fn lookup_repository(
    origin: &Url,
    token: Option<&str>,
    provider: &str,
    repository: &str,
) -> Result<RepositoryLookup, ApiError> {
    let repository = validate_repository_input(provider, repository).map_err(api_err)?;
    let value = ws_rpc_call(
        origin,
        token,
        "sourceControl.lookupRepository",
        serde_json::json!({ "provider": provider, "repository": repository }),
        WS_OVERALL_TIMEOUT,
    )
    .await?;
    parse_repository_lookup(&value)
}

/// Clone `remote_url` into `raw_destination` on the host and register the
/// result as a project (upstream `AddProjectDestinationScreen` submit).
/// Refuses to clone over a folder that is already a registered project
/// (this client cannot verify the existing project's remote matches, so —
/// unlike upstream — it never silently opens it as "the" clone).
pub async fn clone_and_register_project(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    remote_url: &str,
    raw_destination: &str,
    known: &[Project],
) -> Result<Project, ApiError> {
    let remote_url = normalize_clone_url(remote_url).map_err(api_err)?;
    let validated = resolve_add_project_path(raw_destination).map_err(api_err)?;
    let resolved = resolve_host_home_path(origin, token, &validated).await?;
    if find_existing_project(known, &resolved).is_some() {
        return Err(api_err(format!(
            "A project already exists at {resolved}. Open it from Projects \
             instead of cloning over it — pick a different destination here."
        )));
    }
    ws_rpc_call(
        origin,
        token,
        "sourceControl.cloneRepository",
        serde_json::json!({
            "destinationPath": resolved,
            "remoteUrl": remote_url,
        }),
        WS_CLONE_TIMEOUT,
    )
    .await?;
    match register_project(client, origin, token, &resolved).await {
        Ok(project) => Ok(project),
        Err(error) => {
            let message = format!(
                "Cloned into {resolved}, but registering it as a project failed: {}. \
                 The clone is on the host disk — fix the problem, then add the \
                 folder again from “Local folder”.",
                error.message
            );
            Err(ApiError {
                unauthorized: error.unauthorized,
                message,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Issues inbox + read-only detail (PARITY §3 — upstream `features/issues`)
// ---------------------------------------------------------------------------
//
// Mirrors upstream `IssuesScreen` + `IssueRouteScreen` as far as this
// server's real APIs go, for the one environment this client is connected
// to. The host exposes tracker reads over plain HTTP (upstream uses WS
// `issues.*` RPCs, which this client only uses for branch/git calls):
//
// * discovery: `GET /api/v1/issue-trackers` (`TrackerAvailability` rows:
//   `linear`/`jira`, `configured`, and a `detail` naming what is missing);
// * scopes: `GET /api/v1/issue-trackers/{kind}` (`TrackerProbe`: account,
//   workspace host, and the team/project keys the credential can reach);
// * listing: `GET /api/v1/issue-trackers/{kind}/scopes/{scope}/issues`
//   with `state` (`open` default, mirroring upstream), `q`, `cursor`, and
//   `limit` — the server's `Search` shape;
// * detail: `GET /api/v1/issue-trackers/{kind}/issues/{key}` (flattened
//   summary + body, comments first page, events, linked PRs, viewer
//   permissions/capabilities) and `…/issues/{key}/comments?cursor=` for
//   older comment pages.
//
// This client is *read-only* for issues: it never calls the host's
// comment/create/update/state/reaction endpoints. Detail surfaces state
// the permissions/capabilities the host reported and says commenting and
// editing are not offered here, rather than pretending they worked.
// Upstream groups an inbox across environments/projects by each project's
// tracker; this single-connection client groups by the host-discovered
// tracker scopes instead (no project→tracker mapping exists on this host).

/// Human label for a tracker kind (`linear` → `Linear`).
pub fn tracker_label(kind: &str) -> String {
    match kind.trim().to_ascii_lowercase().as_str() {
        "linear" => "Linear".to_owned(),
        "jira" => "Jira".to_owned(),
        other => other.to_owned(),
    }
}

/// Validate/normalise a tracker kind to its URL spelling (`linear`/`jira`).
pub fn clean_tracker_kind(raw: &str) -> Result<String, String> {
    let kind = raw.trim().to_ascii_lowercase();
    match kind.as_str() {
        "linear" | "jira" => Ok(kind),
        "" => Err("No issue tracker selected.".into()),
        other => Err(format!(
            "Unknown issue tracker {other:?}. This host only exposes Linear and Jira trackers."
        )),
    }
}

/// Validate a tracker scope (a Linear team key or a Jira project key).
pub fn clean_issue_scope(raw: &str) -> Result<String, String> {
    let scope = raw.trim();
    if scope.is_empty() {
        return Err("Enter a team or project key first (for example ENG).".into());
    }
    if scope.len() > 120 || scope.chars().any(char::is_control) {
        return Err("Team/project key is too long or contains control characters.".into());
    }
    if scope.contains(['/', '\\', '?', '#']) {
        return Err("Team/project key cannot contain `/`, `\\`, `?`, or `#`.".into());
    }
    Ok(scope.to_owned())
}

/// Validate an issue key (`ENG-123`, `OPS-42`, …).
pub fn clean_issue_key(raw: &str) -> Result<String, String> {
    let key = raw.trim();
    if key.is_empty() {
        return Err("No issue selected.".into());
    }
    if key.len() > 120 || key.chars().any(char::is_control) || key.contains(['/', '\\', '?', '#']) {
        return Err("Issue key is malformed.".into());
    }
    Ok(key.to_owned())
}

/// Percent-encode one path segment (RFC 3986 unreserved characters kept).
pub fn encode_path_segment(value: &str) -> String {
    encode_component(value)
}

/// Percent-encode one query value (same unreserved set; spaces become
/// `%20`, never `+`, so a cursor round-trips byte-for-byte).
pub fn encode_query_value(value: &str) -> String {
    encode_component(value)
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Normalise a listing state filter to `open`/`closed`/`all` (default
/// `open`, upstream `DEFAULT_ISSUE_LIST_INPUT`).
pub fn clean_issue_state_filter(raw: &str) -> Result<String, String> {
    let state = raw.trim().to_ascii_lowercase();
    match state.as_str() {
        "" | "open" => Ok("open".to_owned()),
        "closed" | "all" => Ok(state),
        other => Err(format!(
            "Unknown issue state filter {other:?}; use open, closed, or all."
        )),
    }
}

/// Display label for a state filter value.
pub fn issue_state_filter_label(state: &str) -> &'static str {
    match state {
        "closed" => "Closed",
        "all" => "All states",
        _ => "Open",
    }
}

const ISSUES_DEFAULT_LIMIT: usize = 50;

/// Route (path + encoded query) for one scope listing page.
pub fn issue_list_route(
    kind: &str,
    scope: &str,
    state: &str,
    query: Option<&str>,
    cursor: Option<&str>,
    limit: Option<usize>,
) -> Result<String, String> {
    let kind = clean_tracker_kind(kind)?;
    let scope = clean_issue_scope(scope)?;
    let state = clean_issue_state_filter(state)?;
    let limit = limit.unwrap_or(ISSUES_DEFAULT_LIMIT).clamp(1, 100);
    let mut route = format!(
        "/issue-trackers/{kind}/scopes/{}/issues?state={}&limit={limit}",
        encode_path_segment(&scope),
        encode_query_value(&state),
    );
    if let Some(query) = query.filter(|q| !q.trim().is_empty()) {
        route.push_str(&format!("&q={}", encode_query_value(query.trim())));
    }
    if let Some(cursor) = cursor.filter(|c| !c.is_empty()) {
        route.push_str(&format!("&cursor={}", encode_query_value(cursor)));
    }
    Ok(route)
}

/// One row of `GET /api/v1/issue-trackers` (`TrackerAvailability`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrackerAvailability {
    #[serde(default)]
    pub tracker: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub configured: bool,
    #[serde(default)]
    pub detail: Option<String>,
}

impl TrackerAvailability {
    pub fn label(&self) -> String {
        tracker_label(&self.tracker)
    }
}

/// One scope from a tracker probe (a team/project the credential sees).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrackerScope {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub name: String,
}

/// `GET /api/v1/issue-trackers/{kind}` (`TrackerProbe`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerProbe {
    #[serde(default)]
    pub tracker: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub account: String,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub scopes: Vec<TrackerScope>,
}

/// A workflow state as the tracker names it, plus its open/closed category.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueStateView {
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub close_reason: Option<String>,
}

/// A person/bot as a tracker names them.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueActorView {
    #[serde(default)]
    pub login: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
}

impl IssueActorView {
    /// Login with the display name appended when present and different.
    pub fn display(&self) -> String {
        match &self.name {
            Some(name) if !name.trim().is_empty() && name.trim() != self.login => {
                format!("{} ({})", self.login, name.trim())
            }
            _ => {
                if self.login.trim().is_empty() {
                    "Unknown".to_owned()
                } else {
                    self.login.clone()
                }
            }
        }
    }
}

/// A label name with its tracker colour, where reported.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct IssueLabelView {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

/// One issue row (`IssueSummary`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummaryView {
    #[serde(default)]
    pub tracker: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub display_key: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub author: Option<IssueActorView>,
    #[serde(default)]
    pub state: IssueStateView,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub assignees: Vec<IssueActorView>,
    #[serde(default)]
    pub labels: Vec<IssueLabelView>,
    #[serde(default)]
    pub comment_count: u64,
}

/// One page of a scope listing (`IssuePage`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuePageView {
    #[serde(default)]
    pub items: Vec<IssueSummaryView>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// A grouped reaction (`IssueReaction`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueReactionView {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub actors: Vec<String>,
    #[serde(default)]
    pub viewer_has_reacted: bool,
}

/// One comment on an issue detail (`IssueComment`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCommentView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub author: Option<IssueActorView>,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub reactions: Vec<IssueReactionView>,
    #[serde(default)]
    pub internal: bool,
}

/// One timeline event (`IssueEvent`): a raw kind + optional detail. The
/// upstream sentence rendering (`issueEventSentence`) is not reproduced;
/// the kind/detail text is shown verbatim instead of inventing prose.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct IssueEventView {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub actor: Option<IssueActorView>,
    #[serde(default, rename = "createdAt")]
    pub created_at: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// A pull/merge request an issue links to (`IssueLinkedPullRequest`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLinkedPullRequestView {
    #[serde(default)]
    pub repository: String,
    #[serde(default)]
    pub number: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub closes_issue: bool,
}

/// What the signed-in tracker account may do with one issue.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerPermissionsView {
    #[serde(default)]
    pub set_state: bool,
    #[serde(default)]
    pub comment: bool,
    #[serde(default)]
    pub edit: bool,
    #[serde(default)]
    pub labels: bool,
    #[serde(default)]
    pub assignees: bool,
}

/// What a tracker adapter can do at all (reported on every detail).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCapabilitiesView {
    #[serde(default)]
    pub create: bool,
    #[serde(default)]
    pub edit: bool,
    #[serde(default)]
    pub comment: bool,
    #[serde(default)]
    pub labels: bool,
    #[serde(default)]
    pub assignees: bool,
    #[serde(default)]
    pub reactions: bool,
    #[serde(default)]
    pub templates: bool,
    #[serde(default)]
    pub linked_pull_requests: bool,
    #[serde(default)]
    pub events: bool,
    #[serde(default)]
    pub search: bool,
    #[serde(default)]
    pub internal_comments: bool,
}

/// A full issue read (`IssueDetail`): the summary fields are flattened
/// beside `body`, so this nests [`IssueSummaryView`] with `#[serde(flatten)]`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct IssueDetailView {
    #[serde(flatten)]
    pub summary: IssueSummaryView,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub viewer: Option<String>,
    #[serde(default, rename = "viewerPermissions")]
    pub viewer_permissions: ViewerPermissionsView,
    #[serde(default)]
    pub capabilities: IssueCapabilitiesView,
    #[serde(default)]
    pub states: Vec<IssueStateView>,
    #[serde(default)]
    pub reactions: Vec<IssueReactionView>,
    #[serde(default)]
    pub comments: Vec<IssueCommentView>,
    #[serde(default, rename = "commentsCursor")]
    pub comments_cursor: Option<String>,
    #[serde(default, rename = "commentAudiences")]
    pub comment_audiences: bool,
    #[serde(default)]
    pub events: Vec<IssueEventView>,
    #[serde(default, rename = "linkedPullRequests")]
    pub linked_pull_requests: Vec<IssueLinkedPullRequestView>,
}

/// One page of older comments (`CommentsPage`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentsPageView {
    #[serde(default)]
    pub comments: Vec<IssueCommentView>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

/// `GET /api/v1/issue-trackers` — which trackers the host has configured,
/// without probing any of them. Unconfigured rows carry the honest reason.
pub async fn fetch_issue_trackers(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<TrackerAvailability>, ApiError> {
    request_json(client, Method::GET, origin, token, "/issue-trackers", None).await
}

/// `GET /api/v1/issue-trackers/{kind}` — who the credential signs in as and
/// which scopes (teams/projects) it can reach.
pub async fn fetch_tracker_probe(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: &str,
) -> Result<TrackerProbe, ApiError> {
    let kind = clean_tracker_kind(kind).map_err(api_err)?;
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!("/issue-trackers/{kind}"),
        None,
    )
    .await
}

/// One page of issues in a tracker scope. `state` defaults to `open`
/// (upstream's default listing); an empty/blank `query` is omitted.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_scope_issues(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    state: &str,
    query: Option<&str>,
    cursor: Option<&str>,
) -> Result<IssuePageView, ApiError> {
    let route = issue_list_route(kind, scope, state, query, cursor, None).map_err(api_err)?;
    request_json(client, Method::GET, origin, token, &route, None).await
}

/// `GET /api/v1/issue-trackers/{kind}/issues/{key}` — the full read-only
/// detail (body, first comment page, events, linked PRs, permissions).
pub async fn fetch_issue_detail(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    key: &str,
) -> Result<IssueDetailView, ApiError> {
    let kind = clean_tracker_kind(kind).map_err(api_err)?;
    let key = clean_issue_key(key).map_err(api_err)?;
    request_json(
        client,
        Method::GET,
        origin,
        token,
        &format!(
            "/issue-trackers/{kind}/issues/{}",
            encode_path_segment(&key)
        ),
        None,
    )
    .await
}

/// What `issues.create` answers (`CreatedIssue`): the new issue's key.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreatedIssueView {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub display_key: String,
    #[serde(default)]
    pub url: String,
}

/// Base payload for the `issues.*` WS mutations: tracker kind only.
/// (The host resolves credentials stored-account → env; `projectId` is
/// optional there and mobile issue screens are host-scoped, matching
/// the single-environment simplification used across this client.)
fn issue_mutation_payload(kind: &str) -> Result<Value, ApiError> {
    let kind = clean_tracker_kind(kind).map_err(api_err)?;
    Ok(serde_json::json!({ "tracker": kind }))
}

fn issue_text_checked(text: &str, what: &str) -> Result<String, ApiError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(api_err(format!("{what} is empty.")));
    }
    Ok(text.to_string())
}

/// Split a comma-separated editor field into trimmed non-empty entries.
pub fn split_issue_list_field(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

/// `issues.create` over WS (`{scope, title, body, labels, assignees}`).
pub async fn create_issue(
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> Result<CreatedIssueView, ApiError> {
    let title = issue_text_checked(title, "Title")?;
    let mut payload = issue_mutation_payload(kind)?;
    payload["scope"] = Value::String(scope.trim().to_string());
    payload["title"] = Value::String(title);
    payload["body"] = Value::String(body.trim().to_string());
    payload["labels"] = Value::Array(
        labels.iter().map(|l| Value::String(l.clone())).collect(),
    );
    payload["assignees"] = Value::Array(
        assignees.iter().map(|a| Value::String(a.clone())).collect(),
    );
    let value = ws_rpc_call(origin, token, "issues.create", payload, WS_OVERALL_TIMEOUT).await?;
    parse_pr_value(value, "the created issue")
}

/// `issues.comment` over WS (top-level comment; no audience selection,
/// mirroring the host default).
pub async fn comment_issue(
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    key: &str,
    body: &str,
) -> Result<(), ApiError> {
    let body = issue_text_checked(body, "Comment text")?;
    let mut payload = issue_mutation_payload(kind)?;
    payload["scope"] = Value::String(scope.trim().to_string());
    payload["key"] = Value::String(key.trim().to_string());
    payload["body"] = Value::String(body);
    ws_rpc_call(origin, token, "issues.comment", payload, WS_OVERALL_TIMEOUT).await?;
    Ok(())
}

/// `issues.update` over WS: fields passed as `Some` replace the
/// server-side values (`labels`/`assignees` are full replacements).
pub async fn update_issue(
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    key: &str,
    title: Option<&str>,
    body: Option<&str>,
    labels: Option<&[String]>,
    assignees: Option<&[String]>,
) -> Result<(), ApiError> {
    let mut payload = issue_mutation_payload(kind)?;
    payload["scope"] = Value::String(scope.trim().to_string());
    payload["key"] = Value::String(key.trim().to_string());
    if let Some(title) = title {
        payload["title"] = Value::String(issue_text_checked(title, "Title")?);
    }
    if let Some(body) = body {
        payload["body"] = Value::String(body.trim().to_string());
    }
    if let Some(labels) = labels {
        payload["labels"] =
            Value::Array(labels.iter().map(|l| Value::String(l.clone())).collect());
    }
    if let Some(assignees) = assignees {
        payload["assignees"] =
            Value::Array(assignees.iter().map(|a| Value::String(a.clone())).collect());
    }
    if payload.get("title").is_none()
        && payload.get("body").is_none()
        && payload.get("labels").is_none()
        && payload.get("assignees").is_none()
    {
        return Err(api_err("Nothing to update."));
    }
    ws_rpc_call(origin, token, "issues.update", payload, WS_OVERALL_TIMEOUT).await?;
    Ok(())
}

/// `issues.setState` over WS (state by workflow-state name).
pub async fn set_issue_state(
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    scope: &str,
    key: &str,
    state: &str,
) -> Result<(), ApiError> {
    let state = issue_text_checked(state, "State")?;
    let mut payload = issue_mutation_payload(kind)?;
    payload["scope"] = Value::String(scope.trim().to_string());
    payload["key"] = Value::String(key.trim().to_string());
    payload["state"] = Value::String(state);
    ws_rpc_call(origin, token, "issues.setState", payload, WS_OVERALL_TIMEOUT).await?;
    Ok(())
}

/// One resolved shortcut (`GET /api/v1/keybindings` → `shortcut`):
/// the host's chord decomposition (`mod` kept separate so clients
/// apply their platform meaning, exactly like the web palette).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ShortcutView {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub meta_key: bool,
    #[serde(default)]
    pub ctrl_key: bool,
    #[serde(default)]
    pub shift_key: bool,
    #[serde(default)]
    pub alt_key: bool,
    #[serde(default)]
    pub mod_key: bool,
}

/// One effective keybinding (`GET /api/v1/keybindings` row): upstream
/// defaults merged with this host's stored overrides, so a command's
/// rows here replace any hardcoded fallback wholesale (the web
/// palette's consumption rule).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct KeybindingView {
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub shortcut: ShortcutView,
}

/// Human-readable chord label for a resolved shortcut, e.g.
/// `Ctrl+Shift+K`. `mod` renders as the platform primary modifier
/// (Cmd on macOS, Ctrl elsewhere), mirroring the web palette.
pub fn shortcut_label(shortcut: &ShortcutView) -> String {
    let mut parts: Vec<String> = Vec::new();
    if shortcut.mod_key {
        parts.push(if cfg!(target_os = "macos") { "Cmd".into() } else { "Ctrl".into() });
    }
    if shortcut.ctrl_key && !shortcut.mod_key {
        parts.push("Ctrl".into());
    }
    if shortcut.meta_key && !shortcut.mod_key {
        parts.push("Meta".into());
    }
    if shortcut.shift_key {
        parts.push("Shift".into());
    }
    if shortcut.alt_key {
        parts.push("Alt".into());
    }
    let key = shortcut.key.trim();
    if !key.is_empty() {
        parts.push(key.to_ascii_uppercase());
    }
    parts.join("+")
}

/// `GET /api/v1/keybindings` — the effective (merged) binding list.
pub async fn fetch_keybindings(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
) -> Result<Vec<KeybindingView>, ApiError> {
    let value: Value = request_json(client, Method::GET, origin, token, "/keybindings", None).await?;
    parse_pr_value(value, "the keybindings")
}

/// `GET …/issues/{key}/comments?cursor=` — the next older comment page.
pub async fn fetch_older_issue_comments(
    client: &Client,
    origin: &Url,
    token: Option<&str>,
    kind: &str,
    key: &str,
    cursor: &str,
) -> Result<CommentsPageView, ApiError> {
    let kind = clean_tracker_kind(kind).map_err(api_err)?;
    let key = clean_issue_key(key).map_err(api_err)?;
    let route = format!(
        "/issue-trackers/{kind}/issues/{}/comments?cursor={}",
        encode_path_segment(&key),
        encode_query_value(cursor),
    );
    request_json(client, Method::GET, origin, token, &route, None).await
}

// ---------------------------------------------------------------------------
// Session storage (app-private; see module docs for honest limits)
// ---------------------------------------------------------------------------

/// Default device-local language setting: follow the host locale.
fn default_language_setting() -> String {
    i18n::SYSTEM_LANGUAGE.to_string()
}

fn default_theme_setting() -> String {
    "system".to_string()
}

/// Non-secret profile data persisted alongside the token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProfile {
    pub server_url: String,
    /// Device-local UI language setting (`system` or a supported locale;
    /// absent in older profile files, defaults to `system`).
    #[serde(default = "default_language_setting")]
    pub language: String,
    /// Device-local appearance (`system`, `light`, `dark`; absent in older
    /// profiles means `system`).
    #[serde(default = "default_theme_setting")]
    pub theme: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub device_id: Option<i64>,
    #[serde(default)]
    pub access: Option<String>,
    /// Named Threads-list filter presets (device-local).
    #[serde(default)]
    pub saved_views: Vec<SavedThreadView>,
    /// Persisted Threads-list project scope (upstream's saved
    /// `{environmentId, projectKey}` scope, single-environment edition).
    #[serde(default)]
    pub threads_scope_project_id: Option<i64>,
}

/// A named preset of Threads-list filters, persisted in the profile.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedThreadView {
    pub name: String,
    #[serde(default)]
    pub query: String,
    /// Exact thread status, or empty for any.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub newest_first: bool,
}

/// Client-side Threads-list filtering: case-insensitive substring over
/// title/provider/model plus an exact status match (empty = any),
/// ordered by id (the mobile Thread shape carries no timestamps, so
/// id is the recency proxy — same convention as the Archived screen).
/// Local (client-side) search match over title/provider/model fields.
/// Message-content matching is the server search's job (see
/// `search_thread_ids`); the Threads screen unions the two.
pub fn thread_matches_query(thread: &Thread, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty()
        || thread.title.to_lowercase().contains(&query)
        || thread.provider.to_lowercase().contains(&query)
        || thread
            .model
            .as_deref()
            .is_some_and(|model| model.to_lowercase().contains(&query))
}

pub fn filter_threads(
    threads: &[Thread],
    query: &str,
    status: &str,
    newest_first: bool,
) -> Vec<Thread> {
    let mut out: Vec<Thread> = threads
        .iter()
        .filter(|thread| {
            thread_matches_query(thread, query)
                && (status.is_empty() || thread.status == status)
        })
        .cloned()
        .collect();
    out.sort_by(|left, right| {
        if newest_first {
            right.id.cmp(&left.id)
        } else {
            left.id.cmp(&right.id)
        }
    });
    out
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
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/t3-code-icon.png"))
        .expect("bundled T3 Code icon");
    eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("T3 Code")
            .with_icon(icon)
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
        "T3 Code",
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
        "T3 Code",
        options,
        Box::new(move |cc| build_app(cc, config.clone())),
    ) {
        // No UI to report into yet; a panic surfaces in logcat.
        panic!("T3 Code mobile failed to start: {error}");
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
        "T3 Code",
        mobile_options(),
        Box::new(move |cc| build_app(cc, config.clone())),
    ) {
        panic!("T3 Code mobile failed to start: {error}");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
    fn terminal_input_status_and_capability_rules() {
        // Newline is appended exactly once; empty input is a bare Enter.
        assert_eq!(normalize_terminal_input("pwd").unwrap(), "pwd\n");
        assert_eq!(normalize_terminal_input("pwd\n").unwrap(), "pwd\n");
        assert_eq!(normalize_terminal_input("").unwrap(), "\n");
        assert_eq!(
            normalize_terminal_input(&"x".repeat(MAX_TERMINAL_INPUT_BYTES))
                .unwrap()
                .len(),
            MAX_TERMINAL_INPUT_BYTES + 1
        );
        assert!(normalize_terminal_input(&"x".repeat(MAX_TERMINAL_INPUT_BYTES + 1)).is_err());
        assert!(normalize_terminal_input("a\0b").is_err());

        // Read-only may observe but not operate (upstream terminal:read
        // vs terminal:operate); unknown/manual tokens pass through to
        // the host, which stays the authority (403 for read-only).
        assert!(terminal_can_operate(None));
        assert!(terminal_can_operate(Some("operator")));
        assert!(!terminal_can_operate(Some("read-only")));

        assert_eq!(terminal_status_label(None), "Not started");
        assert_eq!(
            terminal_status_label(Some(&TerminalSessionView {
                text: String::new(),
                running: true,
                ..TerminalSessionView::default()
            })),
            "Running"
        );
        assert_eq!(
            terminal_status_label(Some(&TerminalSessionView {
                text: "bye".into(),
                running: false,
                ..TerminalSessionView::default()
            })),
            "Exited"
        );

        assert_eq!(TerminalCommand::Open.operation(), "open");
        assert_eq!(TerminalCommand::Input("x".into()).operation(), "input");
        assert_eq!(TerminalCommand::Interrupt.operation(), "interrupt");
        assert_eq!(TerminalCommand::Close.operation(), "close");
    }

    #[test]
    fn terminal_output_is_stripped_and_tail_capped() {
        // CSI colour/cursor codes and a hyperlinked OSC vanish; the
        // printable text and line structure survive.
        let raw = "\u{1b}[1m$ \u{1b}[32mecho hi\u{1b}[0m\r\n\u{1b}]8;;https://example.com\u{07}hi\u{1b}]8;;\u{07}\r\n\
                   \u{1b}[2Kprogress 50%\rprogress 100%\n\u{07}done\t!\u{1b}[?25l";
        assert_eq!(
            strip_ansi_escapes(raw),
            "$ echo hi\nhi\nprogress 50%\nprogress 100%\ndone\t!"
        );
        // A lone trailing ESC and partial sequences never panic or leak.
        assert_eq!(strip_ansi_escapes("a\u{1b}"), "a");
        assert_eq!(strip_ansi_escapes("a\u{1b}["), "a");

        // Short output passes through untouched (stderr marker absent).
        assert_eq!(terminal_display_text("one\ntwo"), "one\ntwo");
        // Long output is tail-capped with an omission note.
        let long = "x".repeat(MAX_TERMINAL_DISPLAY_BYTES + 5000);
        let shown = terminal_display_text(&long);
        assert!(shown.starts_with("… earlier terminal output omitted …\n"));
        assert!(shown.len() <= MAX_TERMINAL_DISPLAY_BYTES + 64);
        assert!(shown.ends_with("xxxx"));
    }

    #[test]
    fn ansi_spans_render_sgr_colors_bold_and_overwrites() {
        let lines = ansi_spans("\u{1b}[1;31mRED\u{1b}[0m plain \u{1b}[38;5;46mMINT\u{1b}[48;2;1;2;3mBG\u{1b}[m end");
        assert_eq!(lines.len(), 1);
        let spans = &lines[0];
        assert_eq!(spans[0].text, "RED");
        assert!(spans[0].bold);
        assert_eq!(spans[0].fg, Some(ANSI16[1]));
        assert_eq!(spans[1].text, " plain ");
        assert_eq!(spans[1].fg, None);
        assert!(!spans[1].bold);
        assert_eq!(spans[2].text, "MINT");
        assert_eq!(spans[2].fg, ansi_256_color(46));
        assert_eq!(spans[3].text, "BG");
        assert_eq!(spans[3].bg, Some((1, 2, 3)));
        assert_eq!(spans[4].text, " end");
        assert_eq!(spans[4].fg, None);
        assert_eq!(spans[4].bg, None);

        // Carriage-return overwrites from line start; tabs pad to 8.
        let lines = ansi_spans("progress 50%\rprogress 100%\na\tb");
        let joined: Vec<String> = lines
            .iter()
            .map(|line| line.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(joined, ["progress 100%", "a       b"]);

        // Non-SGR sequences are dropped, text survives.
        let lines = ansi_spans("\u{1b}[2K\u{1b}]8;;https://x\u{07}hi\u{1b}[?25l");
        assert_eq!(lines[0][0].text, "hi");

        // Truecolor foreground + dim + 22 reset of bold/dim only.
        let lines = ansi_spans("\u{1b}[2;38;2;9;8;7mDIM\u{1b}[22mNORM");
        assert!(lines[0][0].dim);
        assert_eq!(lines[0][0].fg, Some((9, 8, 7)));
        assert!(!lines[0][1].dim);
        assert_eq!(lines[0][1].fg, Some((9, 8, 7)));
    }

    #[test]
    fn unified_diff_splits_into_per_file_sections_with_counts() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
index 111..222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    old();
+    new();
+    extra();
 }
diff --git a/old/name.txt b/new/name.txt
similarity index 90%
rename from old/name.txt
rename to new/name.txt
--- a/old/name.txt
+++ b/new/name.txt
@@ -1 +1 @@
-body
+body2
diff --git a/gone.txt b/gone.txt
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/fresh.txt b/fresh.txt
new file mode 100644
--- /dev/null
+++ b/fresh.txt
@@ -0,0 +1 @@
+hello
diff --git a/pic.png b/pic.png
index 333..444 100644
Binary files a/pic.png and b/pic.png differ
";
        let files = split_unified_diff(diff);
        assert_eq!(files.len(), 5);
        assert_eq!(files[0].path, "src/main.rs");
        assert_eq!(files[0].old_path, None);
        assert_eq!((files[0].added, files[0].removed), (2, 1));
        assert!(files[0].lines.iter().any(|l| l == "+    new();"));
        assert!(files[0].lines.iter().any(|l| l.starts_with("@@")));
        assert_eq!(files[1].path, "new/name.txt");
        assert_eq!(files[1].old_path.as_deref(), Some("old/name.txt"));
        assert_eq!((files[1].added, files[1].removed), (1, 1));
        assert_eq!(files[2].path, "gone.txt");
        assert_eq!((files[2].added, files[2].removed), (0, 1));
        assert_eq!(files[3].path, "fresh.txt");
        assert_eq!(files[3].old_path, None);
        assert_eq!((files[3].added, files[3].removed), (1, 0));
        assert!(files[4].is_binary);
        assert_eq!(files[4].path, "pic.png");
        assert!(files[4].lines.is_empty());

        // No git headers / empty input: no sections (blob fallback).
        assert!(split_unified_diff("").is_empty());
        assert!(split_unified_diff("just text\nmore text").is_empty());
        // Header-looking lines inside a body are content, not counts.
        let tricky = split_unified_diff(
            "diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n++++ not a header\n---- also content\n",
        );
        assert_eq!(tricky.len(), 1);
        assert_eq!((tricky[0].added, tricky[0].removed), (1, 1));
    }

    #[test]
    fn terminal_ids_normalize_like_the_host() {
        assert_eq!(normalize_terminal_id("").unwrap(), "default");
        assert_eq!(normalize_terminal_id("  ").unwrap(), "default");
        assert_eq!(normalize_terminal_id(" work-2 ").unwrap(), "work-2");
        assert!(normalize_terminal_id(&"x".repeat(129)).is_err());
        let view: TerminalSessionView =
            serde_json::from_str(r#"{"text":"x","running":true,"terminal_id":"work-2","cols":111,"rows":33}"#)
                .unwrap();
        assert_eq!(view.id_or_default(), "work-2");
        assert_eq!((view.cols, view.rows), (111, 33));
    }

    #[test]
    fn sse_parser_extracts_events_and_keeps_partial_tail() {
        let mut buffer = String::from(
            "event: snapshot\ndata: {\"text\":\"hi\",\"running\":true,\"terminal_id\":\"work-2\"}\n\n\
             event: output\ndata: [104,105]\n\n\
             event: cleared\ndata: scrollback cleared\n\n\
             event: reset\ndata: Reconnect\n\n\
             event: output\ndata: [10",
        );
        let events = parse_terminal_sse(&mut buffer);
        assert_eq!(events.len(), 4);
        match &events[0] {
            TerminalStreamEvent::Snapshot(view) => {
                assert_eq!(view.text, "hi");
                assert_eq!(view.id_or_default(), "work-2");
            }
            other => panic!("expected snapshot, got {other:?}"),
        }
        assert_eq!(events[1], TerminalStreamEvent::Output(vec![104, 105]));
        assert_eq!(events[2], TerminalStreamEvent::Cleared);
        assert_eq!(events[3], TerminalStreamEvent::Lagged);
        // The partial tail stays buffered until its blank line arrives.
        assert!(buffer.contains("[10"), "{buffer}");
        buffer.push_str(",106]\n\n");
        let events = parse_terminal_sse(&mut buffer);
        assert_eq!(events, [TerminalStreamEvent::Output(vec![10, 106])]);
        assert!(buffer.is_empty());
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
            language: "system".into(),
            theme: "dark".into(),
            server_url: "http://127.0.0.1:7878/".into(),
            label: "Phone".into(),
            device_id: Some(7),
            access: Some("operator".into()),
            threads_scope_project_id: Some(2),
            saved_views: vec![SavedThreadView {
                name: "Mine".into(),
                query: "alp".into(),
                status: "idle".into(),
                newest_first: true,
            }],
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
                    language: "system".into(),
                    theme: "system".into(),
                    server_url: "https://example.com/".into(),
                    label: String::new(),
                    device_id: None,
                    access: None,
                    saved_views: Vec::new(),
                    threads_scope_project_id: None,
                },
                Some("t"),
            )
            .unwrap();
        assert_eq!(store.token(), Some("t"));
        store.clear_all().unwrap();
        assert!(store.profile().is_none() && store.token().is_none());
    }

    #[test]
    fn saved_views_default_and_roundtrip() {
        // Legacy profile JSON without the field parses with no views.
        let legacy: StoredProfile = serde_json::from_value(serde_json::json!({
            "server_url": "http://127.0.0.1:7878/",
            "language": "system",
            "theme": "system"
        }))
        .unwrap();
        assert!(legacy.saved_views.is_empty());
        // Views survive a store round-trip.
        let mut store = MemorySessionStore::new();
        store
            .save(
                StoredProfile {
                    language: "system".into(),
                    theme: "system".into(),
                    server_url: "http://127.0.0.1:7878/".into(),
                    label: String::new(),
                    device_id: None,
                    access: None,
                    saved_views: vec![SavedThreadView {
                        name: "WIP".into(),
                        query: "alp".into(),
                        status: "running".into(),
                        newest_first: false,
                    }],
                    threads_scope_project_id: Some(3),
                },
                Some("t"),
            )
            .unwrap();
        assert_eq!(store.profile().unwrap().saved_views.len(), 1);
        assert_eq!(store.profile().unwrap().saved_views[0].name, "WIP");
        assert_eq!(store.profile().unwrap().saved_views[0].status, "running");
    }

    #[test]
    fn filter_threads_matches_query_status_and_sort() {
        let thread =
            |id: i64, title: &str, provider: &str, model: Option<&str>, status: &str| Thread {
                id,
                project_id: 1,
                title: title.into(),
                provider: provider.into(),
                model: model.map(str::to_owned),
                status: status.into(),
                writable: true,
                full_access: false,
                cwd: "/r".into(),
                archived: false,
                pinned: false,
            };
        let threads = vec![
            thread(1, "Alpha work", "codex", Some("gpt-x"), "idle"),
            thread(2, "Beta", "claude", None, "running"),
            thread(3, "Alphabet soup", "codex", Some("gpt-y"), "completed"),
        ];
        let ids = |v: Vec<Thread>| v.iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(ids(filter_threads(&threads, "", "", true)), [3, 2, 1]);
        assert_eq!(ids(filter_threads(&threads, "alp", "", false)), [1, 3]);
        assert_eq!(ids(filter_threads(&threads, "GPT-Y", "", false)), [3]);
        assert_eq!(ids(filter_threads(&threads, "", "running", false)), [2]);
        assert_eq!(ids(filter_threads(&threads, "alp", "completed", false)), [3]);
        assert!(filter_threads(&threads, "zzz", "", false).is_empty());
        // The local predicate unions with server search hits in the UI.
        assert!(thread_matches_query(&threads[0], "alp"));
        assert!(thread_matches_query(&threads[1], "CLAUDE"));
        assert!(thread_matches_query(&threads[2], "gpt-y"));
        assert!(!thread_matches_query(&threads[1], "alp"));
        assert!(thread_matches_query(&threads[1], ""));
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
            full_access: false,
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
            socket
                .send(SocketMessage::Text(reply.into()))
                .await
                .unwrap();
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

    // -- add-project flow (PARITY §3) ----------------------------------------

    #[test]
    fn add_project_path_and_title_rules() {
        assert_eq!(
            resolve_add_project_path("  /home/u/my-app/ ").unwrap(),
            "/home/u/my-app"
        );
        assert_eq!(resolve_add_project_path("~").unwrap(), "~");
        assert_eq!(resolve_add_project_path("~/").unwrap(), "~/");
        assert_eq!(
            resolve_add_project_path("~/projects/x/").unwrap(),
            "~/projects/x"
        );
        assert_eq!(resolve_add_project_path("/").unwrap(), "/");
        assert!(resolve_add_project_path("").is_err());
        assert!(resolve_add_project_path("   ").is_err());
        assert!(resolve_add_project_path("relative/path").is_err());
        assert!(resolve_add_project_path("./x").is_err());
        assert!(resolve_add_project_path("../x").is_err());
        assert!(resolve_add_project_path("/ok\n/bad").is_err());

        assert_eq!(infer_project_title("/home/u/my-app"), "my-app");
        assert_eq!(infer_project_title("/home/u/my-app/"), "my-app");
        assert_eq!(infer_project_title("~/projects/x.git"), "x.git");
        assert_eq!(infer_project_title("/"), "Project");
        assert_eq!(infer_project_title(""), "Project");

        assert_eq!(
            normalize_path_for_compare("/home//u/./my-app/"),
            "/home/u/my-app"
        );
        assert_eq!(normalize_path_for_compare("~/projects/x"), "~/projects/x");
        let projects = vec![
            sample_project(1, "Alpha", "/srv/alpha"),
            sample_project(2, "Beta", "/srv/beta"),
        ];
        assert_eq!(
            find_existing_project(&projects, "/srv/alpha/").map(|p| p.id),
            Some(1)
        );
        assert!(find_existing_project(&projects, "/srv/nope").is_none());
        assert!(find_existing_project(&projects, "~/srv/alpha").is_none());
    }

    #[test]
    fn add_project_name_slug_and_browse_helpers() {
        assert_eq!(clean_new_project_name("  My App ").unwrap(), "My App");
        assert!(clean_new_project_name("").is_err());
        assert!(clean_new_project_name("a/b").is_err());
        assert!(clean_new_project_name("a\\b").is_err());
        assert!(clean_new_project_name(&"x".repeat(121)).is_err());
        assert_eq!(new_project_slug("My App!"), "my-app");
        assert_eq!(new_project_slug("---"), "project");
        assert_eq!(new_project_slug("Already-Slug_2"), "already-slug-2");

        assert_eq!(path_parent("/a/b"), Some("/a".to_owned()));
        assert_eq!(path_parent("/a"), Some("/".to_owned()));
        assert_eq!(path_parent("/"), None);
        assert_eq!(path_parent("~/projects"), Some("~".to_owned()));
        assert_eq!(path_parent("~"), None);

        assert_eq!(browse_directory_path(""), "~/");
        assert_eq!(browse_directory_path("~/projects/"), "~/projects/");
        assert_eq!(browse_directory_path("/home/u/pro"), "/home/u");
        assert_eq!(browse_filter_for_path("/home/u/pro"), "pro");
        assert_eq!(browse_filter_for_path("/home/u/"), "");

        let entries = vec![
            BrowseEntry {
                name: "repo".into(),
                full_path: "/h/repo".into(),
                kind: Some("directory".into()),
            },
            BrowseEntry {
                name: "file.txt".into(),
                full_path: "/h/file.txt".into(),
                kind: Some("file".into()),
            },
            BrowseEntry {
                name: ".hidden".into(),
                full_path: "/h/.hidden".into(),
                kind: Some("directory".into()),
            },
            BrowseEntry {
                name: "unknown".into(),
                full_path: "/h/unknown".into(),
                kind: None,
            },
        ];
        let names: Vec<String> = visible_folder_entries(&entries, "")
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec!["repo".to_owned(), "unknown".to_owned()]);
        let names: Vec<String> = visible_folder_entries(&entries, ".h")
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec![".hidden".to_owned()]);
        let names: Vec<String> = visible_folder_entries(&entries, "REP")
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec!["repo".to_owned()]);
    }

    #[test]
    fn add_project_clone_url_and_repository_rules() {
        assert_eq!(
            normalize_clone_url("octo/hello").unwrap(),
            "https://github.com/octo/hello.git"
        );
        assert_eq!(
            normalize_clone_url("https://github.com/octo/hello").unwrap(),
            "https://github.com/octo/hello"
        );
        assert_eq!(
            normalize_clone_url("git@github.com:octo/hello.git").unwrap(),
            "git@github.com:octo/hello.git"
        );
        assert!(normalize_clone_url("").is_err());
        assert!(normalize_clone_url("two words").is_err());

        assert_eq!(
            validate_repository_input("github", " octo/hello ").unwrap(),
            "octo/hello"
        );
        assert_eq!(
            validate_repository_input("github", "octo/hello.git").unwrap(),
            "octo/hello"
        );
        assert!(validate_repository_input("github", "octo/").is_err());
        assert!(validate_repository_input("github", "octo").is_err());
        assert!(validate_repository_input("github", "a/b/c").is_err());
        assert!(validate_repository_input("github", "https://github.com/a/b").is_err());
        assert!(validate_repository_input("gitlab", "has space/repo").is_err());

        assert_eq!(
            get_clone_directory_name("https://github.com/octo/hello.git"),
            "hello"
        );
        assert_eq!(
            get_clone_directory_name("git@github.com:octo/hello.git"),
            "hello"
        );
        assert_eq!(get_clone_directory_name("octo/hello"), "hello");
        assert_eq!(get_clone_directory_name("/local/path/my-repo/"), "my-repo");
        assert_eq!(get_clone_directory_name("https://github.com/octo"), "octo");
        assert_eq!(get_clone_directory_name("https://github.com/123"), "");
        assert_eq!(get_clone_directory_name(""), "");

        assert_eq!(clone_destination_path("~/", "hello"), "~/hello");
        assert_eq!(
            clone_destination_path("/srv/repos/", "hello"),
            "/srv/repos/hello"
        );
        assert_eq!(clone_destination_path("/srv/repos", ""), "/srv/repos");
    }

    #[test]
    fn add_project_response_parsing() {
        let browse = parse_folder_browse(&serde_json::json!({
            "parentPath": "/home/u",
            "entries": [
                {"name": "a", "fullPath": "/home/u/a"},
                {"name": "", "fullPath": "/x"},
                {"name": "b", "fullPath": "/home/u/b", "kind": "directory"},
            ],
        }))
        .unwrap();
        assert_eq!(browse.parent_path, "/home/u");
        assert_eq!(browse.entries.len(), 2);
        assert_eq!(browse.entries[1].kind.as_deref(), Some("directory"));

        let providers = parse_source_providers(&serde_json::json!({
            "sourceControlProviders": [
                {"kind": "github", "label": "GitHub", "status": "missing", "installHint": "install gh"},
                {"kind": "gitlab", "status": "available"},
                {"kind": "", "status": "available"},
            ],
        }));
        assert_eq!(providers.len(), 2);
        assert!(!providers[0].available);
        assert_eq!(providers[0].detail.as_deref(), Some("install gh"));
        assert!(providers[1].available);
        assert_eq!(providers[1].label, "gitlab");

        let created = parse_created_new_project(
            "My App",
            &serde_json::json!({"projectId": "42", "workspaceRoot": "/data/new-projects/my-app-ab12"}),
        )
        .unwrap();
        assert_eq!(created.project.id, 42);
        assert_eq!(created.project.path, "/data/new-projects/my-app-ab12");
        assert_eq!(created.commit_error, None);
        let created = parse_created_new_project(
            "My App",
            &serde_json::json!({"projectId": 7, "workspaceRoot": "/x", "commitError": "no git user"}),
        )
        .unwrap();
        assert_eq!(created.commit_error.as_deref(), Some("no git user"));
        assert!(parse_created_new_project("N", &serde_json::json!({"projectId": "1"})).is_err());

        let lookup = parse_repository_lookup(&serde_json::json!({
            "nameWithOwner": "octo/hello",
            "url": "https://github.com/octo/hello",
            "sshUrl": "git@github.com:octo/hello.git",
        }))
        .unwrap();
        assert_eq!(lookup.name_with_owner, "octo/hello");
        assert_eq!(lookup.clone_url, "https://github.com/octo/hello");
        assert!(parse_repository_lookup(&serde_json::json!({"nameWithOwner": "a/b"})).is_err());
    }

    /// One-connection WS stub that records the request envelope and replies
    /// with `reply` as the Exit success value.
    async fn ws_stub_reply(reply: Value) -> (Url, tokio::task::JoinHandle<(Value, String)>) {
        use tokio_tungstenite::accept_async;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
            let request: Value = serde_json::from_str(&text).unwrap();
            let tag = request["tag"].as_str().unwrap_or_default().to_owned();
            socket
                .send(SocketMessage::Text(
                    serde_json::json!({
                        "_tag": "Exit",
                        "requestId": 1,
                        "exit": {"_tag": "Success", "value": reply},
                    })
                    .to_string()
                    .into(),
                ))
                .await
                .unwrap();
            let _ = socket.next().await;
            (request, tag)
        });
        (
            validate_server_url(&format!("http://127.0.0.1:{port}")).unwrap(),
            server,
        )
    }

    #[test]
    fn pr_repository_derives_from_pull_url_shapes() {
        assert_eq!(
            pr_repository_from_url("https://github.com/example/repo/pull/42"),
            Some(("example/repo".to_string(), "github.com".to_string()))
        );
        assert_eq!(
            pr_repository_from_url("https://gitlab.example.com/group/sub/repo/-/merge_requests/9"),
            Some((
                "group/sub/repo".to_string(),
                "gitlab.example.com".to_string()
            ))
        );
        assert_eq!(pr_repository_from_url("not a url"), None);
        assert_eq!(pr_repository_from_url("https://github.com/onlyowner"), None);
        assert_eq!(pr_repository_from_url(""), None);
    }

    #[tokio::test]
    async fn issue_create_posts_scope_title_labels_and_parses_created() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "key": "ENG-13", "displayKey": "ENG-13", "url": "https://linear.app/acme/issue/ENG-13/x"
        }))
        .await;
        let created = tokio::time::timeout(
            Duration::from_secs(10),
            create_issue(
                &origin,
                Some("tok_test123"),
                "linear",
                "ENG",
                "  New bug  ",
                "body text",
                &["bug".to_string()],
                &["ada".to_string()],
            ),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "issues.create");
        assert_eq!(request["payload"]["tracker"], "linear");
        assert_eq!(request["payload"]["scope"], "ENG");
        assert_eq!(request["payload"]["title"], "New bug");
        assert_eq!(request["payload"]["labels"], serde_json::json!(["bug"]));
        assert_eq!(request["payload"]["assignees"], serde_json::json!(["ada"]));
        assert_eq!(created.key, "ENG-13");

        // Blank titles / empty updates fail locally with no round-trip.
        assert!(create_issue(&origin, Some("tok"), "linear", "ENG", "  ", "", &[], &[])
            .await
            .is_err());
        assert!(update_issue(
            &origin, Some("tok"), "linear", "ENG", "ENG-12", None, None, None, None
        )
        .await
        .is_err());
        assert_eq!(
            split_issue_list_field(" bug, urgent ,, docs "),
            ["bug", "urgent", "docs"]
        );
    }

    #[tokio::test]
    async fn issue_comment_and_state_post_documented_payloads() {
        let (origin, server) = ws_stub_reply(Value::Null).await;
        comment_issue(&origin, Some("tok_test123"), "jira", "ENG", "ENG-12", "  hi there ")
            .await
            .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "issues.comment");
        assert_eq!(request["payload"]["tracker"], "jira");
        assert_eq!(request["payload"]["key"], "ENG-12");
        assert_eq!(request["payload"]["body"], "hi there");

        let (origin, server) = ws_stub_reply(Value::Null).await;
        set_issue_state(&origin, Some("tok_test123"), "linear", "ENG", "ENG-12", "Done")
            .await
            .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "issues.setState");
        assert_eq!(request["payload"]["state"], "Done");

        let (origin, server) = ws_stub_reply(Value::Null).await;
        update_issue(
            &origin,
            Some("tok_test123"),
            "linear",
            "ENG",
            "ENG-12",
            Some("New title"),
            None,
            Some(&["bug".to_string()]),
            None,
        )
        .await
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "issues.update");
        assert_eq!(request["payload"]["title"], "New title");
        assert!(request["payload"].get("body").is_none());
        assert_eq!(request["payload"]["labels"], serde_json::json!(["bug"]));
    }

    #[test]
    fn text_attachment_validation_mirrors_host_limits() {
        let (name, text) = validate_text_attachment("/some/dir/notes.txt", b"hello\n").unwrap();
        assert_eq!(name, "notes.txt");
        assert_eq!(text, "hello\n");
        // Windows-style separators also reduce to the final component.
        assert_eq!(
            validate_text_attachment("C:\\docs\\a.txt", b"x").unwrap().0,
            "a.txt"
        );
        assert!(validate_text_attachment("bin.dat", &[0xff, 0xfe]).is_err());
        assert!(validate_text_attachment("nul.txt", b"a\0b").is_err());
        assert!(validate_text_attachment(
            "big.txt",
            &vec![b'x'; MAX_TEXT_ATTACHMENT_BYTES + 1]
        )
        .is_err());
        assert!(validate_text_attachment("  ", b"x").is_err());
    }

    #[test]
    fn keybindings_parse_effective_rows_with_null_tolerance() {
        let mut value = serde_json::json!([
            {"command": "commandPalette.toggle", "shortcut": {"key": "k", "modKey": true, "ctrlKey": false, "metaKey": false, "shiftKey": false, "altKey": false}},
            {"command": "chat.new", "shortcut": {"key": "n", "modKey": true}},
            {"command": "x.y", "shortcut": null}
        ]);
        strip_pr_nulls(&mut value);
        let rows: Vec<KeybindingView> = serde_json::from_value(value).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].command, "commandPalette.toggle");
        assert_eq!(rows[0].shortcut.key, "k");
        assert!(rows[0].shortcut.mod_key);
        assert_eq!(rows[2].shortcut.key, "");
    }

    #[test]
    fn shortcut_labels_render_platform_primaries() {
        let s = ShortcutView {
            key: "k".into(),
            mod_key: true,
            ..ShortcutView::default()
        };
        let label = shortcut_label(&s);
        assert!(label.ends_with("+K"), "{label}");
        assert_eq!(
            label.contains("Cmd+"),
            cfg!(target_os = "macos"),
            "{label}"
        );
        let shifted = ShortcutView {
            key: "k".into(),
            ctrl_key: true,
            shift_key: true,
            ..ShortcutView::default()
        };
        assert_eq!(shortcut_label(&shifted), "Ctrl+Shift+K");
    }

    #[test]
    fn markdown_lite_parses_blocks_and_inline_styles() {
        let lines = parse_markdown(
            "## Summary\nFixed the **frobnicate** with `parse()`:\n- first item\n2. second\n> quoted *note*\n---\nplain [link](https://example.com) tail\n```\ncode **not bold**\n```\n",
        );
        assert_eq!(lines.len(), 8);
        assert_eq!(lines[0].kind, MarkdownLineKind::Heading(2));
        assert_eq!(lines[0].spans[0].text, "Summary");
        // Bold + code inline spans.
        let kinds: Vec<(bool, bool, bool)> = lines[1]
            .spans
            .iter()
            .map(|s| (s.bold, s.italic, s.code))
            .collect();
        assert!(kinds.contains(&(true, false, false)), "{kinds:?}");
        assert!(kinds.contains(&(false, false, true)), "{kinds:?}");
        assert!(lines[1]
            .spans
            .iter()
            .any(|s| s.text.contains("frobnicate") && s.bold));
        // Lists carry normalized markers.
        assert_eq!(lines[2].kind, MarkdownLineKind::ListItem);
        assert!(lines[2].spans[0].text.starts_with('•'));
        assert!(lines[3].spans[0].text.starts_with("2."));
        // Quote strips the marker and keeps inline italic.
        assert_eq!(lines[4].kind, MarkdownLineKind::Quote);
        assert!(lines[4].spans.iter().any(|s| s.italic && s.text == "note"));
        assert_eq!(lines[5].kind, MarkdownLineKind::Rule);
        // Link span keeps its URL.
        let link = lines[6]
            .spans
            .iter()
            .find(|s| s.url.is_some())
            .expect("link span");
        assert_eq!(link.url.as_deref(), Some("https://example.com"));
        assert_eq!(link.text, "link");
        // Fenced code is literal (no inline parsing inside).
        assert_eq!(lines[7].kind, MarkdownLineKind::CodeBlock);
        assert_eq!(lines[7].spans[0].text, "code **not bold**");
        assert!(lines[7].spans[0].code);
    }

    #[test]
    fn markdown_lite_leaves_unclosed_markers_and_plain_text_literal() {
        let lines = parse_markdown("plain **unclosed and `open\nsecond _also open");
        assert_eq!(lines.len(), 2);
        let joined: String = lines[0].spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "plain **unclosed and `open");
        assert!(lines[0].spans.iter().all(|s| !s.bold && !s.code));
        // Empty input parses to no lines; plain prose is one paragraph.
        assert!(parse_markdown("").is_empty());
        let prose = parse_markdown("just some words");
        assert_eq!(prose.len(), 1);
        assert_eq!(prose[0].spans[0].text, "just some words");
    }

    #[test]
    fn markdown_lite_tables_tasks_setext_and_nesting() {
        let lines = parse_markdown(
            "Title\n===\nSub title\n---\n| A | B |\n|---|---|\n| 1 | **2** |\n| 3 | 4 |\nafter\n- [ ] todo\n- [x] done\n- plain\n- top\n  - nested\n",
        );
        assert_eq!(lines[0].kind, MarkdownLineKind::Heading(1));
        assert_eq!(lines[1].kind, MarkdownLineKind::Heading(2));
        let joined = |l: &MarkdownLine| l.spans.iter().map(|s| s.text.as_str()).collect::<String>();
        // Table: header bold-joined, body inline-styled, separator consumed.
        assert_eq!(lines[2].kind, MarkdownLineKind::Paragraph);
        assert_eq!(joined(&lines[2]), "A · B");
        let bold_cells: Vec<&str> = lines[2]
            .spans
            .iter()
            .filter(|s| s.bold)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(bold_cells, ["A", "B"]);
        assert_eq!(joined(&lines[3]), "1 · 2");
        assert!(lines[3].spans.iter().any(|s| s.bold && s.text == "2"));
        assert_eq!(joined(&lines[4]), "3 · 4");
        assert_eq!(joined(&lines[5]), "after");
        // Task lists render checkbox glyphs; plain items unchanged.
        assert!(lines[6].spans[0].text.starts_with('☐'), "{}", lines[6].spans[0].text);
        assert!(lines[7].spans[0].text.starts_with('☑'));
        assert!(lines[8].spans[0].text.starts_with('•'));
        // Nesting keeps a coarse indent prefix.
        assert_eq!(lines[9].spans[0].text, "• top");
        assert!(lines[10].spans[0].text.starts_with("  •"), "{}", lines[10].spans[0].text);
        // No separator row, no table.
        let not_table = parse_markdown("a | b\njust text");
        assert_eq!(not_table.len(), 2);
        assert_eq!(joined(&not_table[0]), "a | b");
    }

    #[tokio::test]
    async fn runtime_mode_limits_post_instance_and_parse() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "limits": [
                {"mode": "auto", "reason": "settings"},
                {"mode": "full-access", "reason": "settings"},
                {"mode": "  ", "reason": "settings"},
                {"reason": "no-mode"}
            ]
        }))
        .await;
        let limits = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_runtime_mode_limits(&origin, Some("tok_test123"), "codex"),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "server.getProviderRuntimeModeLimits");
        assert_eq!(request["payload"]["instanceId"], "codex");
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].mode, "auto");
        assert_eq!(limits[1].mode, "full-access");
        assert_eq!(limits[1].reason, "settings");
    }

    #[test]
    fn writable_for_runtime_mode_mirrors_host_mapping() {
        assert!(!writable_for_runtime_mode("approval-required"));
        assert!(writable_for_runtime_mode("auto-accept-edits"));
        assert!(writable_for_runtime_mode("full-access"));
        assert!(writable_for_runtime_mode("auto"));
    }

    #[tokio::test]
    async fn telemetry_history_posts_window_and_parses_buckets() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "windowMs": 300000,
            "bucketMs": 15000,
            "sampleIntervalMs": 1000,
            "retainedSampleCount": 42,
            "buckets": [
                {"startedAt": "2026-12-12T06:00:00Z", "endedAt": "2026-12-12T06:00:15Z", "avgCpuPercent": 12.5, "maxCpuPercent": 40.0, "maxRssBytes": 1048576, "maxProcessCount": 9},
                {"startedAt": "2026-12-12T06:00:15Z", "avgCpuPercent": null, "maxCpuPercent": 0.0, "maxRssBytes": 0, "maxProcessCount": 0}
            ]
        }))
        .await;
        let history = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_resource_telemetry_history(&origin, Some("tok_test123"), 300_000, 15_000),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "server.getResourceTelemetryHistory");
        assert_eq!(request["payload"]["windowMs"], 300_000);
        assert_eq!(request["payload"]["bucketMs"], 15_000);
        assert_eq!(history.retained_sample_count, 42);
        assert_eq!(history.buckets.len(), 2);
        assert_eq!(history.buckets[0].avg_cpu_percent, 12.5);
        assert_eq!(history.buckets[0].max_rss_bytes, 1048576);
        // Explicit nulls from the host parse as defaults, not errors.
        assert_eq!(history.buckets[1].avg_cpu_percent, 0.0);
    }

    fn pr_ref() -> PullRequestRefView {
        PullRequestRefView {
            project_id: 7,
            repository: "example/repo".to_string(),
            number: 42,
            host: Some("github.com".to_string()),
        }
    }

    #[tokio::test]
    async fn pull_request_detail_posts_ref_and_parses_permissions() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "provider": "github",
            "number": 42,
            "title": "Fix the frobnicate",
            "body": "Details here",
            "url": "https://github.com/example/repo/pull/42",
            "state": "open",
            "isDraft": false,
            "author": {"login": "octocat", "name": "Octo"},
            "additions": 120,
            "deletions": 30,
            "changedFiles": 4,
            "headBranch": "fix/frob",
            "baseBranch": "main",
            "labels": [{"name": "bug", "color": "d73a4a"}],
            "reviewers": [{"login": "mona"}],
            "checks": [{"name": "ci", "status": "success"}],
            "viewerPermissions": {"verdicts": ["comment", "approve"], "labels": true, "requestReviewers": false, "comment": true}
        }))
        .await;
        let detail = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_pull_request_detail(&origin, Some("tok_test123"), &pr_ref()),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "pullRequests.detail");
        assert_eq!(request["payload"]["projectId"], "7");
        assert_eq!(request["payload"]["number"], 42);
        assert_eq!(request["payload"]["repository"], "example/repo");
        assert_eq!(detail.title, "Fix the frobnicate");
        assert_eq!(detail.author.as_ref().unwrap().login, "octocat");
        assert_eq!((detail.additions, detail.changed_files), (120, 4));
        assert_eq!(detail.labels[0].name, "bug");
        assert_eq!(detail.checks[0].status, "success");
        assert_eq!(detail.viewer_permissions.verdicts, ["comment", "approve"]);
        assert!(detail.viewer_permissions.labels);
        assert!(!detail.viewer_permissions.request_reviewers);
    }

    #[tokio::test]
    async fn pull_request_activity_parses_comments_threads_and_commits() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "comments": [
                {"id": "IC_1", "kind": "issue-comment", "author": {"login": "mona", "name": null}, "body": "top level", "createdAt": "2026-12-01T10:00:00Z", "url": null},
                {"id": "PRR_1", "kind": "review", "author": {"login": "octocat"}, "body": "ship it", "createdAt": "2026-12-01T11:00:00Z", "reviewState": "APPROVED"}
            ],
            "reviewThreads": [
                {"id": "PRRT_1", "path": "src/main.rs", "line": 12, "side": "RIGHT", "isResolved": false, "isOutdated": true,
                 "comments": [{"id": "PRC_1", "author": {"login": "mona"}, "body": "nit", "createdAt": "2026-12-01T12:00:00Z", "canEdit": true}]}
            ],
            "commits": [{"oid": "abc123", "messageHeadline": "fix it"}],
            "commentsTruncated": false,
            "reviewThreadsTruncated": true
        }))
        .await;
        let activity = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_pull_request_activity(&origin, Some("tok_test123"), &pr_ref()),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (_, tag) = server.await.unwrap();
        assert_eq!(tag, "pullRequests.activity");
        assert_eq!(activity.comments[0].update_kind(), "issue-comment");
        assert_eq!(activity.comments[0].url, None);
        assert_eq!(activity.comments[1].update_kind(), "review-comment");
        assert_eq!(activity.comments[1].author.as_ref().unwrap().login, "octocat");
        let thread = &activity.review_threads[0];
        assert_eq!((thread.path.as_str(), thread.line), ("src/main.rs", Some(12)));
        assert!(thread.is_outdated);
        assert_eq!(thread.comments[0].can_edit, Some(true));
        assert_eq!(activity.commits[0].message_headline, "fix it");
        assert!(activity.review_threads_truncated);
    }

    #[tokio::test]
    async fn pull_request_comment_and_review_post_payloads() {
        let (origin, server) = ws_stub_reply(Value::Null).await;
        post_pull_request_comment(&origin, Some("tok_test123"), &pr_ref(), "  hello there  ")
            .await
            .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "pullRequests.comment");
        assert_eq!(request["payload"]["body"], "hello there");
        assert_eq!(request["payload"]["number"], 42);

        // Empty comment bodies and verdict-without-text fail locally.
        assert!(post_pull_request_comment(
            &origin,
            Some("tok_test123"),
            &pr_ref(),
            "   "
        )
        .await
        .is_err());
        assert!(submit_pull_request_review(
            &origin,
            Some("tok_test123"),
            &pr_ref(),
            "request-changes",
            "  "
        )
        .await
        .is_err());
        assert!(submit_pull_request_review(
            &origin,
            Some("tok_test123"),
            &pr_ref(),
            "bogus-verdict",
            "x"
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn pull_request_label_candidates_parse_and_toggle_payload() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "candidates": [
                {"name": "bug", "color": "d73a4a", "description": "Broken", "isApplied": true},
                {"name": "docs", "color": "0075ca", "description": "", "isApplied": false}
            ],
            "truncated": false
        }))
        .await;
        let candidates = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_pull_request_label_candidates(&origin, Some("tok_test123"), &pr_ref()),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (_, tag) = server.await.unwrap();
        assert_eq!(tag, "pullRequests.labelCandidates");
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].is_applied);
        assert!(!candidates[1].is_applied);
    }

    #[tokio::test]
    async fn fetch_usage_summary_posts_window_and_folds_totals() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "buckets": [
                { "provider": "codex", "totals": { "uncachedInputTokens": 100, "cachedInputTokens": 40, "cacheCreationTokens": 10, "outputTokens": 25 }, "records": 2 }
            ]
        }))
        .await;
        let totals = tokio::time::timeout(
            Duration::from_secs(10),
            fetch_usage_summary(&origin, Some("tok_test123")),
        )
        .await
        .expect("timed out")
        .unwrap();
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "server.getUsageSummary");
        let payload = &request["payload"];
        let since = payload["sinceDay"].as_str().unwrap();
        let until = payload["untilDay"].as_str().unwrap();
        assert_eq!(payload["timeZone"], "UTC");
        assert_eq!(since.len(), 10);
        assert_eq!(until.len(), 10);
        assert!(until > since, "{since}..{until}");
        assert_eq!(totals.total_input, 150);
        assert_eq!(totals.total_output, 25);
        assert_eq!(totals.providers, vec![("codex".to_string(), 150, 25, 2)]);
    }

    #[tokio::test]
    async fn create_new_project_posts_name_and_parses_reply() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "projectId": "9",
            "workspaceRoot": "/data/new-projects/demo-1234",
        }))
        .await;
        let created = tokio::time::timeout(
            Duration::from_secs(10),
            create_new_project(&origin, Some("tok_test123"), "  Demo "),
        )
        .await
        .expect("timed out")
        .unwrap();
        assert_eq!(created.project.id, 9);
        assert_eq!(created.project.name, "Demo");
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "projects.createNew");
        assert_eq!(request["payload"], serde_json::json!({ "name": "Demo" }));
    }

    #[tokio::test]
    async fn lookup_repository_validates_before_the_wire() {
        // Invalid input must fail locally without any connection attempt.
        let origin = validate_server_url("http://127.0.0.1:1").unwrap();
        let error = lookup_repository(&origin, None, "github", "octo/")
            .await
            .unwrap_err();
        assert!(
            error.message.contains("owner/repository"),
            "{}",
            error.message
        );
    }

    #[tokio::test]
    async fn discover_and_lookup_parse_stub_replies() {
        let (origin, server) = ws_stub_reply(serde_json::json!({
            "sourceControlProviders": [
                {"kind": "github", "label": "GitHub", "status": "available"},
            ],
        }))
        .await;
        let providers = tokio::time::timeout(
            Duration::from_secs(10),
            discover_source_control(&origin, Some("tok_test123")),
        )
        .await
        .expect("timed out")
        .unwrap();
        assert_eq!(providers.len(), 1);
        assert!(providers[0].available);
        let (_request, tag) = server.await.unwrap();
        assert_eq!(tag, "server.discoverSourceControl");

        let (origin, server) = ws_stub_reply(serde_json::json!({
            "nameWithOwner": "octo/hello",
            "url": "https://github.com/octo/hello",
            "sshUrl": "git@github.com:octo/hello.git",
        }))
        .await;
        let lookup = tokio::time::timeout(
            Duration::from_secs(10),
            lookup_repository(&origin, Some("tok_test123"), "github", "octo/hello"),
        )
        .await
        .expect("timed out")
        .unwrap();
        assert_eq!(lookup.clone_url, "https://github.com/octo/hello");
        let (request, tag) = server.await.unwrap();
        assert_eq!(tag, "sourceControl.lookupRepository");
        assert_eq!(
            request["payload"],
            serde_json::json!({ "provider": "github", "repository": "octo/hello" })
        );
    }

    #[tokio::test]
    async fn add_local_project_short_circuits_existing_and_registers_new() {
        let known = vec![sample_project(3, "Alpha", "/srv/alpha")];
        let client = http_client().unwrap();

        // Already registered: no network at all (origin port 1 refuses).
        let dead = validate_server_url("http://127.0.0.1:1").unwrap();
        let added = add_local_project(&client, &dead, None, "/srv/alpha/", &known)
            .await
            .unwrap();
        assert!(added.already_existed);
        assert_eq!(added.project.id, 3);

        // New folder: POST /api/v1/projects with the inferred title.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .expect("accept timed out")
                .unwrap();
            let (head, body) = read_http_request(&mut stream).await;
            write_http(
                &mut stream,
                "201 Created",
                r#"{"id":11,"name":"beta","path":"/srv/beta"}"#,
            )
            .await;
            (head, body)
        });
        let origin = validate_server_url(&format!("http://127.0.0.1:{port}")).unwrap();
        let added = tokio::time::timeout(
            Duration::from_secs(10),
            add_local_project(&client, &origin, Some("tok_test123"), "/srv/beta", &known),
        )
        .await
        .expect("timed out")
        .unwrap();
        assert!(!added.already_existed);
        assert_eq!(added.project.id, 11);
        let (head, body) = server.await.unwrap();
        assert!(head.starts_with("POST /api/v1/projects "), "{head}");
        assert!(
            head.to_lowercase()
                .contains("authorization: bearer tok_test123"),
            "{head}"
        );
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({ "path": "/srv/beta", "name": "beta" })
        );
    }

    #[tokio::test]
    async fn clone_refuses_a_registered_destination_without_network() {
        let known = vec![sample_project(3, "Alpha", "/srv/alpha")];
        let client = http_client().unwrap();
        let dead = validate_server_url("http://127.0.0.1:1").unwrap();
        let error = clone_and_register_project(
            &client,
            &dead,
            None,
            "https://github.com/octo/hello",
            "/srv/alpha",
            &known,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("already exists at /srv/alpha"),
            "{}",
            error.message
        );
    }

    // -- issues inbox/detail (PARITY §3) --------------------------------------

    #[test]
    fn issue_kind_scope_key_and_state_rules() {
        assert_eq!(clean_tracker_kind(" Linear ").unwrap(), "linear");
        assert_eq!(clean_tracker_kind("JIRA").unwrap(), "jira");
        assert!(clean_tracker_kind("github").is_err());
        assert!(clean_tracker_kind("").is_err());
        assert_eq!(tracker_label("linear"), "Linear");
        assert_eq!(tracker_label("jira"), "Jira");
        assert_eq!(tracker_label("other"), "other");

        assert_eq!(clean_issue_scope(" ENG ").unwrap(), "ENG");
        assert_eq!(clean_issue_scope("OPS").unwrap(), "OPS");
        assert!(clean_issue_scope("").is_err());
        assert!(clean_issue_scope("a/b").is_err());
        assert!(clean_issue_scope("a?b").is_err());
        assert_eq!(clean_issue_key("ENG-123").unwrap(), "ENG-123");
        assert!(clean_issue_key("").is_err());
        assert!(clean_issue_key("ENG/123").is_err());

        assert_eq!(clean_issue_state_filter("").unwrap(), "open");
        assert_eq!(clean_issue_state_filter("OPEN").unwrap(), "open");
        assert_eq!(clean_issue_state_filter("closed").unwrap(), "closed");
        assert_eq!(clean_issue_state_filter("All").unwrap(), "all");
        assert!(clean_issue_state_filter("done").is_err());
        assert_eq!(issue_state_filter_label("open"), "Open");
        assert_eq!(issue_state_filter_label("all"), "All states");
    }

    #[test]
    fn issue_list_route_encodes_query_and_cursor() {
        assert_eq!(
            issue_list_route("linear", "ENG", "open", None, None, None).unwrap(),
            "/issue-trackers/linear/scopes/ENG/issues?state=open&limit=50"
        );
        assert_eq!(
            issue_list_route(
                "jira",
                "OPS",
                "all",
                Some("  fix parser & co "),
                Some("cur/sor+1"),
                Some(500)
            )
            .unwrap(),
            "/issue-trackers/jira/scopes/OPS/issues?state=all&limit=100&q=fix%20parser%20%26%20co&cursor=cur%2Fsor%2B1"
        );
        assert_eq!(encode_path_segment("a b/c"), "a%20b%2Fc");
        assert_eq!(encode_query_value("a+b"), "a%2Bb");
        assert!(issue_list_route("github", "ENG", "open", None, None, None).is_err());
        assert!(issue_list_route("linear", " a/b ", "open", None, None, None).is_err());
        assert!(issue_list_route("linear", "ENG", "done", None, None, None).is_err());
    }

    #[test]
    fn diagnostics_payloads_parse_host_shapes() {
        let processes: ProcessDiagnosticsView = serde_json::from_str(
            r#"{"serverPid":42,"readAt":"2026-12-09T00:00:00Z","processCount":2,"totalRssBytes":1048576,"totalCpuPercent":3.5,"processes":[{"pid":42,"startTimeMs":1000,"ppid":1,"pgid":42,"status":"S","cpuPercent":1.5,"rssBytes":524288,"elapsed":"1d","command":"workbench","depth":0,"childPids":[43]},{"pid":43,"startTimeMs":2000,"ppid":42,"pgid":42,"status":"R","cpuPercent":2.0,"rssBytes":524288,"elapsed":"1h","command":"codex","depth":1,"childPids":[]}],"error":null}"#,
        )
        .unwrap();
        assert_eq!(processes.server_pid, 42);
        assert_eq!(processes.processes.len(), 2);
        assert_eq!(processes.processes[1].command, "codex");
        assert_eq!(processes.processes[0].child_pids, vec![43]);

        let host: HostResourcesView = serde_json::from_str(
            r#"{"sampledAt":1700000000000,"cpuUtilization":12.5,"cpuCount":8,"availableMemoryBytes":8000000,"totalMemoryBytes":16000000}"#,
        )
        .unwrap();
        assert_eq!(host.cpu_count, 8);
        assert_eq!(host.cpu_utilization, Some(12.5));
        assert_eq!(host.total_memory_bytes, 16_000_000);
    }

    #[test]
    fn usage_counts_tally_threads_by_provider_and_running() {
        let thread = |id: i64, provider: &str, status: &str| Thread {
            id,
            project_id: 1,
            title: format!("t{id}"),
            provider: provider.into(),
            model: None,
            status: status.into(),
            writable: true,
            full_access: false,
            cwd: "/repo".into(),
            archived: false,
            pinned: false,
        };
        let providers = vec![
            ProviderInfo {
                id: "codex".into(),
                label: "Codex".into(),
                command: "codex".into(),
                available: true,
            },
            ProviderInfo {
                id: "claude".into(),
                label: "Claude".into(),
                command: "claude".into(),
                available: false,
            },
        ];
        let projects = vec![Project {
            id: 1,
            name: "Repo".into(),
            path: "/repo".into(),
        }];
        let threads = vec![
            thread(1, "codex", "running"),
            thread(2, "codex", "idle"),
            thread(3, "claude", "idle"),
        ];
        let counts = usage_counts(&providers, &projects, &threads);
        assert_eq!(counts.projects, 1);
        assert_eq!(counts.threads, 3);
        assert_eq!(counts.running, 1);
        assert_eq!(counts.providers_total, 2);
        assert_eq!(counts.providers_available, 1);
        assert_eq!(
            counts.by_provider,
            vec![("claude".to_string(), 1), ("codex".to_string(), 2)]
        );
        assert_eq!(
            usage_counts(&[], &[], &[]),
            UsageCounts {
                projects: 0,
                threads: 0,
                running: 0,
                providers_total: 0,
                providers_available: 0,
                by_provider: Vec::new(),
            }
        );
    }

    #[test]
    fn usage_summary_folds_buckets_per_provider() {
        let value = serde_json::json!({
            "buckets": [
                { "provider": "codex", "totals": { "uncachedInputTokens": 100, "cachedInputTokens": 40, "cacheCreationTokens": 10, "outputTokens": 25 }, "records": 2 },
                { "provider": "codex", "totals": { "uncachedInputTokens": 50, "cachedInputTokens": 0, "cacheCreationTokens": 0, "outputTokens": 5 }, "records": 1 },
                { "provider": "claude", "totals": { "uncachedInputTokens": 200, "cachedInputTokens": 0, "cacheCreationTokens": 0, "outputTokens": 80 }, "records": 1 }
            ]
        });
        let totals = parse_usage_summary(&value);
        assert_eq!(totals.total_input, 400);
        assert_eq!(totals.total_output, 110);
        assert_eq!(
            totals.providers,
            vec![
                ("claude".to_string(), 200, 80, 1),
                ("codex".to_string(), 200, 30, 3),
            ]
        );
        assert_eq!(parse_usage_summary(&serde_json::json!({})), UsageTotals::default());
        // Day formatting round-trips the epoch day for 2026-12-13.
        assert_eq!(usage_day_string(20_800), "2026-12-13");
        assert_eq!(usage_day_string(0), "1970-01-01");
    }

    #[test]
    fn terminal_command_validation_mirrors_server_rules() {
        assert!(validate_terminal_command("echo hi").is_ok());
        assert!(validate_terminal_command("").is_err());
        assert!(validate_terminal_command(&"x".repeat(16_384)).is_ok());
        assert!(validate_terminal_command(&"x".repeat(16_385)).is_err());
        assert!(validate_terminal_command("echo \0 hi").is_err());
    }

    #[test]
    fn server_config_summary_parses_environment_and_settings() {
        let value = serde_json::json!({
            "environment": {
                "environmentId": "local",
                "label": "Bench",
                "serverVersion": "0.1.15",
                "capabilities": {},
            },
            "settings": { "workflowsEnabled": true },
            "keybindings": [{ "command": "a", "shortcut": {} }, { "command": "b", "shortcut": {} }],
        });
        let summary = parse_server_config_summary(&value);
        assert_eq!(summary.environment_id, "local");
        assert_eq!(summary.label, "Bench");
        assert_eq!(summary.server_version, "0.1.15");
        assert!(summary.workflows_enabled);
        assert_eq!(summary.keybindings_count, 2);
        assert_eq!(summary.language, "en");
        let empty = parse_server_config_summary(&serde_json::json!({}));
        assert_eq!(empty.environment_id, "local");
        assert!(!empty.workflows_enabled);
        assert_eq!(empty.keybindings_count, 0);
        assert_eq!(empty.language, "en");
        let fr = parse_server_config_summary(&serde_json::json!({
            "settings": { "language": "fr" }
        }));
        assert_eq!(fr.language, "fr");
    }

    #[test]
    fn language_payload_and_profile_default() {
        assert_eq!(
            language_settings_payload("pt-BR"),
            serde_json::json!({ "patch": { "language": "pt-BR" } })
        );
        let legacy: StoredProfile =
            serde_json::from_str(r#"{"server_url":"http://127.0.0.1:7878/"}"#).unwrap();
        assert_eq!(legacy.language, "system");
        assert_eq!(i18n::resolve_locale("system", &["fr-FR".to_string()]), "fr");
    }

    #[test]
    fn aux_payload_shapes_parse_host_responses() {
        let dir: ThreadFilesView = serde_json::from_str(
            r#"{"entries":[{"name":"src","path":"src","directory":true},{"name":"README.md","path":"README.md","directory":false}]}"#,
        )
        .unwrap();
        match dir {
            ThreadFilesView::Directory { entries } => {
                assert_eq!(entries.len(), 2);
                assert!(entries[0].directory);
                assert_eq!(entries[1].path, "README.md");
            }
            ThreadFilesView::File { .. } => panic!("expected directory"),
        }
        let file: ThreadFilesView =
            serde_json::from_str(r#"{"text":"hello\n","revision":"rev1"}"#).unwrap();
        match file {
            ThreadFilesView::File { text, revision } => {
                assert_eq!(text, "hello\n");
                assert_eq!(revision, "rev1");
            }
            ThreadFilesView::Directory { .. } => panic!("expected file"),
        }

        let definitions: WorkflowDefinitionsView = serde_json::from_str(
            r#"{"directory":"/data/workflows","single":false,"files":[{"name":"nightly.ts","source":"x","workflows":[],"problems":[]}],"problems":[{"message":"bad thing","file":"nightly.ts","line":3}],"revision":2,"problem":null}"#,
        )
        .unwrap();
        assert_eq!(definitions.directory, "/data/workflows");
        assert_eq!(definitions.files.len(), 1);
        assert_eq!(definitions.files[0].name, "nightly.ts");
        assert_eq!(definitions.problems[0].line, Some(3));

        let prs: Vec<PullRequestView> = serde_json::from_str(
            r#"[{"number":42,"title":"Fix","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":true,"author":{"login":"octocat"},"headRefName":"fix","baseRefName":"main","labels":["bug"],"mergeable":"MERGEABLE","reviewDecision":"REVIEW_REQUIRED","checkSummary":null,"body":"Body"}]"#,
        )
        .unwrap();
        assert_eq!(prs[0].number, 42);
        assert!(prs[0].is_draft);
        assert_eq!(prs[0].head_ref_name.as_deref(), Some("fix"));
        assert_eq!(prs[0].labels, vec!["bug".to_string()]);

        let forge: ForgeInfoView =
            serde_json::from_str(r#"{"kind":"gitlab","host":"gitlab.com","repository":"example/repo"}"#)
                .unwrap();
        assert_eq!(forge.kind, "gitlab");
        assert_eq!(forge.host.as_deref(), Some("gitlab.com"));
    }

    #[test]
    fn issue_json_shapes_parse_host_payloads() {
        let trackers: Vec<TrackerAvailability> = serde_json::from_str(
            r#"[{"tracker":"linear","host":"linear.app","configured":true,"detail":null},{"tracker":"jira","host":"atlassian.net","configured":false,"detail":"Jira is not configured; set WORKBENCH_JIRA_BASE_URL"}]"#,
        )
        .unwrap();
        assert!(trackers[0].configured);
        assert_eq!(trackers[0].label(), "Linear");
        assert!(!trackers[1].configured);
        assert!(
            trackers[1]
                .detail
                .as_deref()
                .unwrap()
                .contains("WORKBENCH_JIRA_BASE_URL")
        );

        let probe: TrackerProbe = serde_json::from_str(
            r#"{"tracker":"linear","host":"linear.app","account":"ada","workspace":"acme","scopes":[{"key":"ENG","name":"Engineering"}]}"#,
        )
        .unwrap();
        assert_eq!(probe.account, "ada");
        assert_eq!(probe.scopes[0].key, "ENG");

        let page: IssuePageView = serde_json::from_str(
            r#"{"items":[{"tracker":"linear","host":"linear.app","scope":"ENG","key":"ENG-1","displayKey":"ENG-1","title":"Fix parser","url":"https://linear.app/acme/issue/ENG-1","author":{"login":"ada","name":"Ada L"},"state":{"category":"open","name":"Todo"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","closedAt":null,"assignees":[{"login":"grace"}],"labels":[{"name":"bug","color":"red"}],"commentCount":3}],"nextCursor":"abc"}"#,
        )
        .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].display_key, "ENG-1");
        assert_eq!(page.items[0].state.name, "Todo");
        assert_eq!(
            page.items[0].author.as_ref().unwrap().display(),
            "ada (Ada L)"
        );
        assert_eq!(page.next_cursor.as_deref(), Some("abc"));

        let detail: IssueDetailView = serde_json::from_str(
            r#"{"tracker":"linear","host":"linear.app","scope":"ENG","key":"ENG-1","displayKey":"ENG-1","title":"Fix parser","url":"https://linear.app/acme/issue/ENG-1","author":null,"state":{"category":"open","name":"Todo"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","closedAt":null,"assignees":[],"labels":[],"commentCount":1,"body":"Body text","viewer":"ada","viewerPermissions":{"setState":true,"comment":true,"edit":false,"labels":true,"assignees":false},"capabilities":{"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,"reactions":true,"templates":false,"linkedPullRequests":true,"events":true,"search":true,"internalComments":false},"states":[{"category":"open","name":"Todo"}],"reactions":[{"content":"heart","count":2,"actors":["grace"],"viewerHasReacted":true}],"comments":[{"id":"c1","author":{"login":"ada"},"body":"hi","createdAt":"2026-01-03T00:00:00Z","url":null,"reactions":[],"internal":false}],"commentsCursor":"older-1","commentAudiences":false,"events":[{"id":"e1","kind":"created","actor":{"login":"ada"},"createdAt":"2026-01-01T00:00:00Z","detail":null}],"linkedPullRequests":[{"repository":"octo/repo","number":9,"title":"Fix it","url":"https://github.com/octo/repo/pull/9","state":"open","isDraft":true,"closesIssue":true}]}"#,
        )
        .unwrap();
        assert_eq!(detail.summary.key, "ENG-1");
        assert_eq!(detail.body, "Body text");
        assert!(detail.viewer_permissions.comment);
        assert!(!detail.viewer_permissions.edit);
        assert!(detail.capabilities.reactions);
        assert_eq!(detail.comments_cursor.as_deref(), Some("older-1"));
        assert_eq!(detail.comments[0].body, "hi");
        assert_eq!(detail.events[0].kind, "created");
        assert_eq!(detail.linked_pull_requests[0].number, 9);
        assert!(detail.linked_pull_requests[0].closes_issue);
        assert_eq!(detail.reactions[0].content, "heart");
    }

    #[test]
    fn device_listing_and_input_payloads_match_the_host_contract() {
        let listing: DeviceListingView = serde_json::from_str(
            r#"{"hostStatus":"ready","devices":[{"hostId":"local","id":"emulator-5554","platform":"android","name":"Pixel 8","version":"15","booted":true,"physical":false}],"sessions":[{"threadId":"7","deviceId":"emulator-5554","platform":"android","openedAt":"2026-12-09T00:00:00Z"}],"hubBasePath":"/api/v1/devices"}"#,
        )
        .unwrap();
        assert_eq!(listing.host_status, "ready");
        assert_eq!(listing.devices[0].id, "emulator-5554");
        assert!(listing.devices[0].booted);
        assert!(!listing.devices[0].physical);
        assert_eq!(listing.sessions[0].thread_id, "7");

        assert_eq!(tap_payload(12, 34), json!({"type":"tap","x":12,"y":34}));
        assert_eq!(
            swipe_payload(1, 2, 3, 4, 250),
            json!({"type":"swipe","x1":1,"y1":2,"x2":3,"y2":4,"durationMs":250})
        );
        assert_eq!(key_payload("home"), json!({"type":"key","key":"home"}));
        assert_eq!(text_payload("hi"), json!({"type":"text","text":"hi"}));
    }

    #[test]
    fn png_paths_are_detected_case_insensitively() {
        assert!(is_png_path("assets/icon.png"));
        assert!(is_png_path("ICON.PNG"));
        assert!(!is_png_path("photo.jpg"));
        assert!(!is_png_path("png"));
    }

    #[test]
    fn png_frames_decode_to_rgba_for_the_texture() {
        // 2x1 RGB PNG (red, green).
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[255, 0, 0, 0, 255, 0]).unwrap();
        }
        let (width, height, rgba) = decode_png_rgba(&bytes).unwrap();
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);

        let mut rgba_bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut rgba_bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[10, 20, 30, 128]).unwrap();
        }
        assert_eq!(
            decode_png_rgba(&rgba_bytes).unwrap(),
            (1, 1, vec![10, 20, 30, 128])
        );
        assert!(decode_png_rgba(b"not png").is_err());
    }

    #[test]
    fn image_kinds_and_unsupported_notes_cover_the_file_browser() {
        assert_eq!(image_kind_for_path("a/b.JPG"), Some(ImageKind::Jpeg));
        assert_eq!(image_kind_for_path("x.jpeg"), Some(ImageKind::Jpeg));
        assert_eq!(image_kind_for_path("x.WEBP"), Some(ImageKind::WebP));
        assert_eq!(image_kind_for_path("x.gif"), Some(ImageKind::Gif));
        assert_eq!(image_kind_for_path("x.png"), Some(ImageKind::Png));
        assert_eq!(image_kind_for_path("x.txt"), None);
        assert!(is_zip_path("archive.ZIP"));
        assert!(is_epub_path("book.epub"));
        assert!(unsupported_preview_note("paper.pdf").is_some());
        assert!(unsupported_preview_note("clip.mp4").is_some());
        assert!(unsupported_preview_note("song.mp3").is_some());
        assert!(unsupported_preview_note("notes.md").is_none());
    }

    #[test]
    fn jpeg_webp_gif_and_png_fixtures_decode_to_rgba() {
        for (fixture, _) in [
            ("tiny.jpg", ()),
            ("tiny.webp", ()),
            ("tiny.gif", ()),
            ("tiny.png", ()),
        ] {
            let bytes: &[u8] = match fixture {
                "tiny.jpg" => include_bytes!("../tests/fixtures/tiny.jpg"),
                "tiny.webp" => include_bytes!("../tests/fixtures/tiny.webp"),
                "tiny.gif" => include_bytes!("../tests/fixtures/tiny.gif"),
                _ => include_bytes!("../tests/fixtures/tiny.png"),
            };
            let (width, height, rgba) = decode_image_rgba(bytes).unwrap();
            assert_eq!((width, height), (16, 12), "{fixture}");
            assert_eq!(rgba.len(), 16 * 12 * 4, "{fixture}");
            // The fixture's red block sits at (3, 3) — JPEG is lossy, so
            // assert the neighbourhood rather than exact pixels.
            let at = (3 * 16 + 3) * 4;
            assert!(rgba[at] > 180, "{fixture} red channel {}", rgba[at]);
            assert!(rgba[at + 1] < 110, "{fixture} green channel {}", rgba[at + 1]);
        }
        assert!(decode_image_rgba(b"not an image").is_err());
    }

    /// Build a minimal ZIP (local headers + central directory + EOCD) in
    /// memory. Method 8 deflates; anything else stores the payload as-is
    /// (method 99 crafts the unsupported-method fixture).
    fn make_zip(entries: &[(&str, u16, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, method, payload) in entries {
            let stored: Vec<u8> = if *method == 8 {
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                encoder.write_all(payload).unwrap();
                encoder.finish().unwrap()
            } else {
                payload.to_vec()
            };
            let crc = crc32fast::hash(payload);
            let offset = out.len() as u32;
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&14u16.to_le_bytes()); // version needed
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // time
            out.extend_from_slice(&0u16.to_le_bytes()); // date
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&stored);
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes()); // version made by
            central.extend_from_slice(&14u16.to_le_bytes()); // version needed
            central.extend_from_slice(&0u16.to_le_bytes()); // flags
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes()); // extra
            central.extend_from_slice(&0u16.to_le_bytes()); // comment
            central.extend_from_slice(&0u16.to_le_bytes()); // disk
            central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        let cd_size = central.len() as u32;
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06");
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[test]
    fn zip_fixture_lists_and_extracts_entries() {
        let bytes: &[u8] = include_bytes!("../tests/fixtures/archive.zip");
        let entries = parse_zip_entries(bytes).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["docs/", "docs/readme.txt", "images/photo.jpg", "data.bin"]
        );
        assert!(entries[0].directory);
        assert_eq!(entries[1].method, 8);
        let readme = extract_zip_entry(bytes, "docs/readme.txt").unwrap();
        assert_eq!(
            String::from_utf8(readme).unwrap(),
            "Hello from inside the zip.\nSecond line.\n"
        );
        // Stored JPEG entry decodes through the image path.
        let photo = extract_zip_entry(bytes, "images/photo.jpg").unwrap();
        assert_eq!(decode_image_rgba(&photo).unwrap().0, 16);
        let data = extract_zip_entry(bytes, "data.bin").unwrap();
        assert_eq!(data.len(), 1024);
        assert!(extract_zip_entry(bytes, "nope.txt").is_err());
        assert!(extract_zip_entry(bytes, "docs/").is_err());
        assert!(parse_zip_entries(b"not a zip").is_err());
    }

    #[test]
    fn zip_unsupported_method_and_crc_damage_are_refused() {
        let odd = make_zip(&[("odd.bin", 99, b"payload")]);
        let entries = parse_zip_entries(&odd).unwrap();
        assert_eq!(entries[0].method, 99);
        let error = extract_zip_entry(&odd, "odd.bin").unwrap_err();
        assert!(error.message.contains("method 99"), "{}", error.message);

        let mut damaged = make_zip(&[("a.txt", 8, b"hello hello hello")]);
        // Flip a byte inside the compressed payload (past the local header).
        damaged[40] ^= 0xFF;
        assert!(extract_zip_entry(&damaged, "a.txt").is_err());
    }

    #[test]
    fn epub_fixture_reads_spine_order_as_text() {
        let bytes: &[u8] = include_bytes!("../tests/fixtures/book.epub");
        let chapters = parse_epub(bytes).unwrap();
        assert_eq!(chapters.len(), 2);
        // The OPF spine lists ch2 before ch1 — order must follow the spine.
        assert_eq!(chapters[0].title, "Chapter Two");
        assert!(chapters[0].text.contains("second chapter comes first"));
        assert_eq!(chapters[1].title, "Chapter One");
        assert!(chapters[1].text.contains("Fish & chips,"));
        assert!(chapters[1].text.contains("Second paragraph <here>."));
        assert!(!chapters[1].text.contains("var x"), "script must be stripped");
        assert!(!chapters[1].text.contains("color:red"), "style must be stripped");
    }

    #[test]
    fn epub_tag_inner_extracts_title_and_heading() {
        let xhtml = "<html><head><title>Chapter Two</title></head><body><h1>Heading</h1></body></html>";
        assert_eq!(epub_tag_inner(xhtml, "title").as_deref(), Some("Chapter Two"));
        assert_eq!(epub_tag_inner(xhtml, "h1").as_deref(), Some("Heading"));
        assert_eq!(epub_tag_inner("<p>x</p>", "title"), None);
    }

    #[test]
    fn epub_without_opf_falls_back_to_archive_order() {
        let bytes = make_zip(&[
            (
                "one.xhtml",
                8,
                b"<html><body><h1>One</h1><p>first file</p></body></html>",
            ),
            (
                "two.xhtml",
                0,
                b"<html><body><p>second &amp; last</p></body></html>",
            ),
        ]);
        let chapters = parse_epub(&bytes).unwrap();
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[0].title, "One");
        assert!(chapters[0].text.contains("first file"));
        assert!(chapters[1].text.contains("second & last"));
        assert!(parse_epub(b"not an epub").is_err());
    }

    #[test]
    fn notification_deep_links_match_upstream_payload_rules() {
        // Explicit deep links win (upstream notificationPayload.test.ts).
        let data = serde_json::json!({
            "deepLink": "/threads/env/thread",
            "environmentId": "ignored",
            "threadId": "ignored"
        });
        assert_eq!(
            extract_agent_notification_deep_link(&data).as_deref(),
            Some("/threads/env/thread")
        );
        // Fallback encodes both ids.
        let data = serde_json::json!({ "environmentId": "env 1", "threadId": "thread/2" });
        assert_eq!(
            extract_agent_notification_deep_link(&data).as_deref(),
            Some("/threads/env%201/thread%2F2")
        );
        // Malformed/external links are ignored.
        for bad in [
            "https://example.com",
            "/settings",
            "//example.com",
            "/threads/env/thread?x=1",
            " /threads/env/thread",
            "/threads/env",
            "/threads//thread",
        ] {
            let data = serde_json::json!({ "deepLink": bad });
            assert_eq!(extract_agent_notification_deep_link(&data), None, "{bad}");
        }
        assert_eq!(
            extract_agent_notification_deep_link(&serde_json::json!({})),
            None
        );
        // Numeric thread ids resolve for this single-environment client.
        assert_eq!(thread_id_from_deep_link("/threads/local/42"), Some(42));
        assert_eq!(thread_id_from_deep_link("/threads/local/abc"), None);
        assert_eq!(
            thread_deep_link_on_screen("/threads/local/42/files"),
            Some("/threads/local/42".into())
        );
        assert_eq!(thread_deep_link_on_screen("/settings"), None);
    }

    #[test]
    fn agent_awareness_registration_shape_and_device_id_are_stable() {
        let origin: Url = "http://127.0.0.1:7878".parse().unwrap();
        let device_id = agent_awareness_device_id(&origin);
        assert!(device_id.starts_with("eframe-mobile-"));
        assert_eq!(device_id, agent_awareness_device_id(&origin));
        let other: Url = "http://127.0.0.1:7879".parse().unwrap();
        assert_ne!(device_id, agent_awareness_device_id(&other));

        let body = build_agent_awareness_registration(&device_id, "Workbench mobile", None);
        assert_eq!(body["platform"], "web");
        assert_eq!(body["deviceId"], device_id);
        assert_eq!(body["preferences"]["notificationsEnabled"], true);
        assert_eq!(body["preferences"]["notifyOnApproval"], true);
        assert_eq!(body["preferences"]["notifyOnCompletion"], true);
        // No ActivityKit surface exists here, so Live Activities stay off.
        assert_eq!(body["preferences"]["liveActivitiesEnabled"], false);
        assert!(body["endpointUrl"].is_null());

        // The server record shape parses (presence flags, no tokens).
        let record: AwarenessDeviceRecord = serde_json::from_str(
            r#"{"deviceId":"d1","label":"Phone","platform":"web","iosMajorVersion":null,"androidApiLevel":null,"appVersion":"0.1.0","hasPushToken":true,"endpointUrl":null,"notifications":{"enabled":true,"notifyOnApproval":true,"notifyOnInput":false,"notifyOnCompletion":true,"notifyOnFailure":true},"liveActivities":{"enabled":false},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert!(record.has_push_token);
        assert!(record.notifications.enabled);
        assert!(!record.notifications.notify_on_input);
    }
}
