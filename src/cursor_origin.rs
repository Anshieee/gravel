//! Explicit Cursor Origin operations, modelled on the pinned upstream
//! `source-control-cursor-origin` package (T3 Code 0.1.15).
//!
//! Upstream shape this module follows:
//! - Requests borrow the `origin` CLI's session token (`origin auth token`)
//!   and go straight to `https://api.cursor.com/v1/origin` REST endpoints;
//!   the CLI is also spawned for `origin auth status --json` (viewer),
//!   avatar harvesting (`origin pr list/view --json … author`), and
//!   `origin pr checkout`.
//! - The git host is `origin.cursor.com`; browser pages live under
//!   `https://cursor.com/codebase/{owner}/{repo}/pull/{n}`. A cursor.com
//!   pull-request URL names its own repository (lowercased in upstream's
//!   parse), which need not be the checkout's.
//! - Capability contract (also via [`capabilities`]): pull-request list /
//!   detail / checks / activity / diff patch, create (draft honoured, and
//!   always sent because Origin creates drafts unless told otherwise),
//!   actions merge (merge commit or squash only — no rebase) / ready /
//!   draft / close / reopen, comment / edit PR / edit comment / submit
//!   review (verdicts comment/approve/request-changes, inline+reply+
//!   resolve) are supported. Reactions, reviewer candidates/requests and
//!   labels are *not* offered upstream, and there is no issue tracker, so
//!   those entry points fail explicitly instead of pretending.
//!
//! Safety model (mirrors `crate::extra_forges` / `crate::gitcafe`):
//! - Only ever invoked at a user's explicit request. Nothing polls,
//!   prompts, merges or pushes automatically: listing is read-only and
//!   mutations are the single explicit operation asked for.
//! - `create_review` never pushes: the current branch must already have
//!   an upstream on the matching Origin remote, otherwise it fails
//!   before any HTTP request. `checkout` is the one CLI spawn that
//!   changes the checkout, and only when explicitly requested.
//! - The session token is never read from files by this module: it comes
//!   from the one `origin auth token` invocation whose result upstream
//!   caches for five minutes (failures for ten seconds), is sent in the
//!   `Authorization` header only, is forgotten and re-read once when
//!   Origin answers 401, and is scrubbed from every error string.
//! - Redirects are never followed, responses are byte-capped, CLI runs
//!   are timeout- and output-bounded with stdin closed and `NO_COLOR=1`,
//!   and plaintext HTTP is only used for a loopback API override.
//!
//! Test overrides (locally controlled fixtures only; production callers
//! should not set them): `WORKBENCH_ORIGIN_BIN` replaces the `origin`
//! executable and `WORKBENCH_CURSOR_ORIGIN_API_BASE_URL` replaces
//! `https://api.cursor.com` (https anywhere, http on loopback only).

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Method, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::forge::{PrSummaryAuthor, PullRequest};
use crate::workspace;

pub(crate) const KIND: &str = "cursor-origin";
pub(crate) const LABEL: &str = "Cursor Origin";
pub(crate) const GIT_HOST: &str = "origin.cursor.com";
pub(crate) const WEB_BASE_URL: &str = "https://cursor.com/codebase";
pub(crate) const API_BASE_URL: &str = "https://api.cursor.com";
pub(crate) const INSTALL_HINT: &str = "Install the Origin CLI with `curl -fsSL https://downloads.cursor.com/origin/install.sh | sh`, then run `origin auth login`.";

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 8_000_000;
const MAX_CLI_OUTPUT_BYTES: usize = 8_000_000;
const MAX_TITLE_CHARS: usize = 1_000;
const MAX_BODY_BYTES: usize = 100_000;
const LIST_LIMIT: u32 = 50;
const PAGE_SIZE: u32 = 100;
const MAX_PAGES: usize = 10;
const SESSION_TTL: Duration = Duration::from_secs(5 * 60);
const MISSING_TTL: Duration = Duration::from_secs(10);
const UNKNOWN_TIME: &str = "1970-01-01T00:00:00.000Z";
const UNAUTHENTICATED_DETAIL: &str =
    "Cursor Origin CLI is not signed in. Run `origin auth login` and retry.";

/// A detected Cursor Origin repository: `owner/name` on Origin's git host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    pub host: String,
    pub repository: String,
    pub owner: String,
    pub name: String,
}

impl Repo {
    pub(crate) fn web_url(&self) -> String {
        format!("{WEB_BASE_URL}/{}", self.repository)
    }
    pub(crate) fn clone_url(&self) -> String {
        format!("https://{GIT_HOST}/{}.git", self.repository)
    }
}

/// Which operations this driver offers, mirroring upstream's capabilities.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Capabilities {
    pub kind: &'static str,
    pub list_reviews: bool,
    pub create_review: bool,
    pub create_draft_review: bool,
    pub actions: Vec<&'static str>,
    pub merge_methods: Vec<&'static str>,
    pub comment: bool,
    pub review: bool,
    pub reactions: bool,
    pub reviewer_candidates: bool,
    pub request_reviewers: bool,
    pub labels: bool,
    pub list_issues: bool,
    pub create_issue: bool,
    pub unavailable: Vec<String>,
}

pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        kind: KIND,
        list_reviews: true,
        create_review: true,
        create_draft_review: true,
        actions: vec!["merge", "ready", "draft", "close", "reopen"],
        merge_methods: vec!["merge", "squash"],
        comment: true,
        review: true,
        reactions: false,
        reviewer_candidates: false,
        request_reviewers: false,
        labels: false,
        list_issues: false,
        create_issue: false,
        unavailable: vec![
            "Reactions are not supported for Cursor Origin yet.".to_string(),
            "Cursor Origin does not list reviewer candidates, and requesting reviewers is not supported for Cursor Origin yet.".to_string(),
            "Cursor Origin offers no label operations in this driver.".to_string(),
            "Cursor Origin registers no issue tracker upstream (pull requests only), so issues are not offered for Cursor Origin repositories.".to_string(),
        ],
    }
}

/// The failure shape upstream carries (`OriginCliError`): a classified
/// reason plus a user-facing detail, never the token.
#[derive(Debug, Clone)]
pub(crate) struct OriginError {
    pub reason: &'static str,
    pub detail: String,
    pub http_status: Option<u16>,
    pub retry_at: Option<i64>,
}

impl std::fmt::Display for OriginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for OriginError {}

fn origin_error(reason: &'static str, detail: impl Into<String>) -> OriginError {
    OriginError {
        reason,
        detail: detail.into(),
        http_status: None,
        retry_at: None,
    }
}

// ---------------------------------------------------------------------------
// Repository / URL parsing (upstream `shared/definition.ts` + `OriginCli.ts`)
// ---------------------------------------------------------------------------

fn is_invalid_repo_segment(segment: &str) -> bool {
    segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, ':' | '@' | '?' | '#' | '\\'))
}

fn normalize_repository_path(path: &str) -> Option<String> {
    let path = path.trim().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() != 2 || segments.iter().any(|s| is_invalid_repo_segment(s)) {
        return None;
    }
    Some(segments.join("/"))
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Parse an Origin git remote (https, ssh://, or scp-like on
/// `origin.cursor.com`) into a [`Repo`], credentials discarded.
pub(crate) fn parse_origin_remote(url: &str) -> Option<Repo> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let (host, raw_path) = if let Some((scheme, _)) = url.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ssh" | "git"
        ) {
            return None;
        }
        let parsed = Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let segments = parsed
            .path()
            .split('/')
            .filter(|s| !s.is_empty())
            .map(percent_decode)
            .collect::<Option<Vec<_>>>()?;
        (host, segments.join("/"))
    } else {
        let (authority, path) = url.split_once(':')?;
        if path.is_empty() || path.starts_with("//") {
            return None;
        }
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .trim_matches(|c| c == '[' || c == ']')
            .to_ascii_lowercase();
        let segments = path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(percent_decode)
            .collect::<Option<Vec<_>>>()?;
        (host, segments.join("/"))
    };
    if host != GIT_HOST {
        return None;
    }
    let repository = normalize_repository_path(&raw_path)?;
    let (owner, name) = {
        let (owner, name) = repository.split_once('/')?;
        (owner.to_string(), name.to_string())
    };
    Some(Repo {
        host: GIT_HOST.to_string(),
        repository,
        owner,
        name,
    })
}

/// `owner/name` from a plain name, an Origin git URL, or a cursor.com web
/// URL (repository page, tree, or blob) — upstream `parseOriginRepository`.
pub(crate) fn parse_origin_repository(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(repo) = parse_origin_remote(trimmed) {
        return Some(repo.repository);
    }
    if let Ok(url) = Url::parse(trimmed) {
        let hostname = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if !matches!(url.scheme(), "https" | "http")
            || (hostname != "cursor.com" && hostname != "www.cursor.com")
        {
            return None;
        }
        // /codebase/{owner}/{repo} optionally followed by tree/blob/…
        let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        if segments.first() != Some(&"codebase") || segments.len() < 3 {
            return None;
        }
        if segments.len() > 3 && !matches!(segments[3], "tree" | "blob") {
            return None;
        }
        let joined = format!("{}/{}", segments[1], segments[2]);
        return normalize_repository_path(&joined);
    }
    normalize_repository_path(trimmed)
}

/// A cursor.com pull-request URL: `(repository lowercased, number)`.
/// Upstream `parseChangeRequestUrl` on the shared definition.
pub(crate) fn parse_change_request_url(raw: &str) -> Option<(String, i64)> {
    let url = Url::parse(raw.trim()).ok()?;
    let hostname = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !matches!(url.scheme(), "https" | "http")
        || (hostname != "cursor.com" && hostname != "www.cursor.com")
    {
        return None;
    }
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() < 5 || segments[0] != "codebase" || segments[3] != "pull" {
        return None;
    }
    let number: i64 = segments[4].parse().ok()?;
    if number <= 0 {
        return None;
    }
    let repository = format!("{}/{}", segments[1], segments[2]).to_ascii_lowercase();
    normalize_repository_path(&repository)?;
    Some((repository, number))
}

/// `42` / `#42` is a number, a cursor.com URL names its repository, and
/// anything else (a branch, another host's URL) is neither.
pub(crate) fn pull_reference(reference: &str) -> (Option<String>, Option<i64>) {
    let trimmed = reference.trim();
    if let Some(text) = trimmed.strip_prefix('#') {
        if let Ok(number) = text.parse::<i64>() {
            if number > 0 {
                return (None, Some(number));
            }
        }
        return (None, None);
    }
    if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(number) = trimmed.parse::<i64>() {
            if number > 0 {
                return (None, Some(number));
            }
        }
        return (None, None);
    }
    match parse_change_request_url(trimmed) {
        Some((repository, number)) => (Some(repository), Some(number)),
        None => (None, None),
    }
}

pub(crate) fn change_request_url(repository: &str, number: i64) -> String {
    format!("{WEB_BASE_URL}/{repository}/pull/{number}")
}

/// Percent-encode one REST path segment.
fn encode_segment(value: &str) -> String {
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

/// `owner/repo` for a REST path, each segment escaped.
fn repository_path(repository: &str) -> String {
    let encoded = repository
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("/v1/origin/repos/{encoded}")
}

fn pull_path(repository: &str, number: i64, suffix: &str) -> String {
    format!("{}/pulls/{number}{suffix}", repository_path(repository))
}

/// Detect the Cursor Origin repository the checkout at `cwd` belongs to,
/// from its `origin` remote alone (no network, no CLI spawn).
pub(crate) async fn detect(cwd: &Path) -> Result<Option<Repo>> {
    let origin = match workspace::remote_origin(cwd).await {
        Ok(origin) if !origin.is_empty() => origin,
        _ => return Ok(None),
    };
    Ok(parse_origin_remote(&origin))
}

// ---------------------------------------------------------------------------
// Configuration and the `origin` CLI session
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Cfg {
    api_base: String,
    origin_bin: PathBuf,
}

fn origin_bin_from(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    match env("WORKBENCH_ORIGIN_BIN") {
        Some(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
        _ => PathBuf::from("origin"),
    }
}

fn api_base_from(env: &dyn Fn(&str) -> Option<String>) -> String {
    let raw = match env("WORKBENCH_CURSOR_ORIGIN_API_BASE_URL") {
        Some(value) if !value.trim().is_empty() => value.trim().to_string(),
        _ => return API_BASE_URL.to_string(),
    };
    match Url::parse(&raw) {
        Ok(url) => {
            let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
            let loopback = host == "localhost"
                || host.ends_with(".localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
            if url.scheme() == "https" || (url.scheme() == "http" && loopback) {
                raw.trim_end_matches('/').to_string()
            } else {
                API_BASE_URL.to_string()
            }
        }
        Err(_) => API_BASE_URL.to_string(),
    }
}

fn cfg_from_env() -> Cfg {
    let env = |name: &str| std::env::var(name).ok();
    Cfg {
        api_base: api_base_from(&env),
        origin_bin: origin_bin_from(&env),
    }
}

type EnvFn<'a> = &'a (dyn Fn(&str) -> Option<String> + Send + Sync);

fn cfg_from_fn(env: EnvFn<'_>) -> Cfg {
    Cfg {
        api_base: api_base_from(env),
        origin_bin: origin_bin_from(env),
    }
}

#[derive(Debug)]
struct CliRun {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// Run `origin …args` bounded, stdin closed, prompts impossible. A spawn
/// `NotFound` is upstream's `missing-tool` reason with its exact detail.
async fn run_origin(
    cwd: &Path,
    bin: &Path,
    op: &str,
    args: &[String],
) -> Result<CliRun, OriginError> {
    let mut command = tokio::process::Command::new(bin);
    command
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            origin_error(
                "missing-tool",
                "Cursor Origin CLI (`origin`) is required but not available on PATH.",
            )
        } else {
            origin_error("failed", "Cursor Origin CLI could not be run.")
        }
    })?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    async fn read_capped(stream: Option<impl tokio::io::AsyncRead + Unpin + Send>) -> Vec<u8> {
        let mut bytes: Vec<u8> = Vec::new();
        if let Some(mut stream) = stream {
            let mut buf = vec![0; 8192];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        if bytes.len() + n <= MAX_CLI_OUTPUT_BYTES {
                            bytes.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        bytes
    }
    let (out, err, status) = tokio::select! {
        result = async {
            let (o, e) = tokio::join!(read_capped(stdout), read_capped(stderr));
            match child.wait().await {
                Ok(status) => Ok::<_, OriginError>((o, e, status)),
                Err(_) => Err(origin_error("failed", "Cursor Origin CLI could not be run.")),
            }
        } => result?,
        _ = tokio::time::sleep(CLI_TIMEOUT) => {
            let _ = child.kill().await;
            return Err(origin_error("failed", "Cursor Origin CLI command timed out."));
        }
    };
    let _ = op;
    Ok(CliRun {
        exit_code: status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out).into_owned(),
        stderr: String::from_utf8_lossy(&err).into_owned(),
    })
}

fn error_body_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        return Some(message.to_string());
    }
    match value.get("error") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(object) => object
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string),
        None => None,
    }
}

/// Upstream's failure classification for a failed CLI command, by the
/// words its output carries.
fn classify_cli_failure(op: &str, run: &CliRun) -> OriginError {
    let text = format!("{}\n{}", run.stderr, run.stdout).to_ascii_lowercase();
    let reason = if [
        "not authenticated",
        "not logged in",
        "not signed in",
        "origin auth login",
        "unauthenticated",
        "unauthorized",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        "unauthenticated"
    } else if text.contains("rate limit")
        || text.contains("rate-limit")
        || text.contains("too many requests")
        || text
            .split(|c: char| !c.is_ascii_digit())
            .any(|t| t == "429")
    {
        "rate-limited"
    } else if text.contains("not_found") || text.contains("not found") {
        "not-found"
    } else {
        "failed"
    };
    let detail = if reason == "unauthenticated" {
        UNAUTHENTICATED_DETAIL.to_string()
    } else if op == "authToken" {
        "Cursor Origin CLI could not hand over a session token. Check `origin auth status`."
            .to_string()
    } else if let Some(message) = error_body_message(&run.stdout) {
        message
    } else {
        run.stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| {
                line.strip_prefix("Error:")
                    .unwrap_or(line)
                    .trim()
                    .to_string()
            })
            .filter(|line| !line.is_empty())
            .unwrap_or_else(|| "Cursor Origin CLI command failed.".to_string())
    };
    origin_error(reason, detail)
}

async fn execute_origin(
    cwd: &Path,
    cfg: &Cfg,
    op: &str,
    args: &[String],
) -> Result<String, OriginError> {
    let run = run_origin(cwd, &cfg.origin_bin, op, args).await?;
    if run.exit_code != 0 {
        return Err(classify_cli_failure(op, &run));
    }
    Ok(run.stdout)
}

// Token cache: one read at a time, successes for five minutes, failures
// shared for ten seconds (upstream `OriginCli` session cache).
struct TokenCache {
    entries: HashMap<String, (Instant, Result<String, OriginError>)>,
}

fn token_cache() -> &'static Mutex<TokenCache> {
    static CACHE: OnceLock<Mutex<TokenCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(TokenCache {
            entries: HashMap::new(),
        })
    })
}

fn cache_key(cfg: &Cfg) -> String {
    format!("{}\n{}", cfg.origin_bin.to_string_lossy(), cfg.api_base)
}

async fn current_token(cwd: &Path, cfg: &Cfg) -> Result<String, OriginError> {
    let key = cache_key(cfg);
    {
        let cache = token_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, cached)) = cache.entries.get(&key) {
            if at.elapsed()
                < if cached.is_ok() {
                    SESSION_TTL
                } else {
                    MISSING_TTL
                }
            {
                return cached.clone();
            }
        }
    }
    let result = match execute_origin(cwd, cfg, "authToken", &["auth".into(), "token".into()]).await
    {
        Ok(stdout) => {
            let token = stdout.trim().to_string();
            if token.is_empty() {
                Err(origin_error("unauthenticated", UNAUTHENTICATED_DETAIL))
            } else {
                Ok(token)
            }
        }
        Err(error) => Err(error),
    };
    token_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entries
        .insert(key, (Instant::now(), result.clone()));
    result
}

fn forget_token(cfg: &Cfg, refused: &str) {
    let key = cache_key(cfg);
    let mut cache = token_cache().lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, Ok(token))) = cache.entries.get(&key) {
        if token == refused {
            cache.entries.remove(&key);
        }
    }
}

/// What `origin auth status --json` reports (only the fields read here).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AuthStatus {
    pub authenticated: bool,
    pub token_valid: Option<bool>,
    pub account_email: Option<String>,
}

pub(crate) fn parse_auth_status(raw: &str) -> Option<AuthStatus> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let authenticated = value.get("authenticated").and_then(Value::as_bool)?;
    let token_valid = value.get("tokenValid").and_then(Value::as_bool);
    let account_email = value
        .get("account")
        .and_then(|account| account.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    Some(AuthStatus {
        authenticated,
        token_valid,
        account_email,
    })
}

/// The signed-in account's email, or `None` when not authenticated.
pub(crate) fn origin_account(status: Option<&AuthStatus>) -> Option<String> {
    let status = status?;
    if !status.authenticated || status.token_valid == Some(false) {
        return None;
    }
    status.account_email.clone()
}

async fn auth_status(cwd: &Path, cfg: &Cfg) -> Result<AuthStatus, OriginError> {
    let run = run_origin(
        cwd,
        &cfg.origin_bin,
        "authStatus",
        &["auth".into(), "status".into(), "--json".into()],
    )
    .await?;
    if let Some(status) = parse_auth_status(&run.stdout) {
        return Ok(status);
    }
    if run.exit_code != 0 {
        Err(classify_cli_failure("authStatus", &run))
    } else {
        Err(origin_error(
            "invalid-response",
            "Cursor Origin returned an unreadable auth status.",
        ))
    }
}

// Viewer cache (upstream holds the viewer with the session TTL).
fn viewer_cache() -> &'static Mutex<HashMap<String, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The signed-in account email, cached with the session.
pub(crate) async fn viewer(cwd: &Path) -> Result<String, OriginError> {
    viewer_with(cwd, &cfg_from_env()).await
}

async fn viewer_with(cwd: &Path, cfg: &Cfg) -> Result<String, OriginError> {
    let key = cache_key(cfg);
    {
        let cache = viewer_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, account)) = cache.get(&key) {
            if at.elapsed() < SESSION_TTL {
                return Ok(account.clone());
            }
        }
    }
    let status = auth_status(cwd, cfg).await?;
    let account = origin_account(Some(&status))
        .ok_or_else(|| origin_error("unauthenticated", UNAUTHENTICATED_DETAIL))?;
    viewer_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(key, (Instant::now(), account.clone()));
    Ok(account)
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn http_client() -> Result<Client> {
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-cursor-origin/0.1")
        .build()
        .context("failed to build HTTP client")
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn retry_at_from(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let now = now_millis();
    if let Some(value) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        if let Ok(seconds) = value.trim().parse::<f64>() {
            if seconds.is_finite() && seconds >= 0.0 {
                return Some(now.saturating_add((seconds * 1000.0) as i64));
            }
        }
    }
    if let Some(value) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
        && let Ok(epoch_seconds) = value.trim().parse::<i64>()
    {
        let reset = epoch_seconds.saturating_mul(1000);
        if reset > now {
            return Some(reset);
        }
    }
    None
}

fn scrub(text: &str, token: &str) -> String {
    if token.is_empty() {
        text.to_string()
    } else {
        text.replace(token, "[redacted]")
    }
}

struct Exchange {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: String,
}

async fn send_once(
    client: &Client,
    cfg: &Cfg,
    method: Method,
    path: &str,
    body: Option<&Value>,
    token: &str,
    op: &str,
) -> Result<Exchange, OriginError> {
    let url = format!("{}{path}", cfg.api_base);
    let header_value = HeaderValue::from_str(token).map_err(|_| {
        origin_error(
            "failed",
            format!("{op} token is not a valid header value; run `origin auth login` again"),
        )
    })?;
    let mut request = client
        .request(method, &url)
        .header(
            AUTHORIZATION,
            format!("Bearer {}", header_value.to_str().unwrap_or_default()),
        )
        .header(ACCEPT, "application/json");
    if let Some(body) = body {
        request = request.json(body);
    }
    let mut response = request.send().await.map_err(|error| {
        origin_error(
            "failed",
            format!(
                "Could not reach Cursor Origin: {}",
                scrub(&format!("{error}"), token)
            ),
        )
    })?;
    let status = response.status();
    let headers = response.headers().clone();
    if status.is_redirection() {
        return Err(origin_error(
            "failed",
            format!(
                "{op} returned {status}; redirects are not followed, so no credential was sent to any redirect target"
            ),
        ));
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| origin_error("failed", "Could not reach Cursor Origin."))?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(origin_error(
                "failed",
                "Cursor Origin sent a response too large to read.",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Exchange {
        status: status.as_u16(),
        headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

fn classify_response(op: &str, exchange: &Exchange) -> OriginError {
    let status = exchange.status;
    let reason = match status {
        401 => "unauthenticated",
        429 => "rate-limited",
        404 => "not-found",
        _ => "failed",
    };
    let detail = if reason == "unauthenticated" {
        UNAUTHENTICATED_DETAIL.to_string()
    } else if reason == "rate-limited" {
        "Cursor Origin API rate limit exceeded.".to_string()
    } else {
        error_body_message(&exchange.body)
            .unwrap_or_else(|| format!("Cursor Origin request failed (HTTP {status})."))
    };
    let mut error = origin_error(reason, detail);
    error.http_status = Some(status);
    if reason == "rate-limited" {
        error.retry_at = retry_at_from(&exchange.headers);
    }
    let _ = op;
    error
}

/// One REST request returning the decoded JSON body (`{}` for an empty
/// 2xx body). A 401 forgets the cached token and retries exactly once
/// with a freshly-read one, upstream-style.
async fn api_json(
    cwd: &Path,
    cfg: &Cfg,
    op: &str,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, OriginError> {
    let client = http_client().map_err(|error| origin_error("failed", format!("{error:#}")))?;
    let mut token = current_token(cwd, cfg).await?;
    let mut exchange = send_once(&client, cfg, method.clone(), path, body, &token, op).await?;
    if exchange.status == 401 {
        forget_token(cfg, &token);
        token = current_token(cwd, cfg).await?;
        exchange = send_once(&client, cfg, method, path, body, &token, op).await?;
    }
    if !(200..300).contains(&exchange.status) {
        let mut error = classify_response(op, &exchange);
        error.detail = scrub(&error.detail, &token);
        return Err(error);
    }
    let text = if exchange.body.trim().is_empty() {
        "{}".to_string()
    } else {
        exchange.body.clone()
    };
    serde_json::from_str(&text).map_err(|_| {
        let mut error = origin_error(
            "invalid-response",
            "Cursor Origin returned a response this version cannot read.",
        );
        error.http_status = Some(exchange.status);
        error
    })
}

fn is_fatal(error: &OriginError) -> bool {
    matches!(error.reason, "rate-limited" | "unauthenticated")
}

/// Upstream `recover`: a failed dependent read falls back, except that
/// rate limits and refusals still fail the call (asking again spends quota).
async fn recover<T>(
    read: impl std::future::Future<Output = Result<T, OriginError>>,
    fallback: T,
) -> Result<T, OriginError> {
    match read.await {
        Ok(value) => Ok(value),
        Err(error) if is_fatal(&error) => Err(error),
        Err(_) => Ok(fallback),
    }
}

/// Read every page of a list endpoint (100/page, at most `MAX_PAGES`),
/// following `nextPageToken`; a repeated token ends the read truncated.
async fn read_pages(
    cwd: &Path,
    cfg: &Cfg,
    op: &str,
    path: &str,
    items_key: &str,
) -> Result<(Vec<Value>, bool), OriginError> {
    let mut all: Vec<Value> = Vec::new();
    let mut tokens: HashSet<String> = HashSet::new();
    let mut token: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut target = format!("{path}?pageSize={PAGE_SIZE}");
        if let Some(token_value) = &token {
            target.push_str(&format!("&pageToken={}", encode_segment(token_value)));
        }
        let page = api_json(cwd, cfg, op, Method::GET, &target, None).await?;
        if let Some(items) = page.get(items_key).and_then(Value::as_array) {
            all.extend(items.iter().cloned());
        }
        let next = page
            .get("nextPageToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string);
        match next {
            None => return Ok((all, false)),
            Some(next) => {
                if !tokens.insert(next.clone()) {
                    return Ok((all, true));
                }
                token = Some(next);
            }
        }
    }
    Ok((all, true))
}

// ---------------------------------------------------------------------------
// Raw REST shapes and normalisation (upstream `originPullRequests.ts`)
// ---------------------------------------------------------------------------

fn int64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| number.as_f64().map(|f| f as i64)),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn opt_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn opt_string_raw(value: Option<&Value>) -> Option<String> {
    // Timestamps/body pass through as sent (upstream trims only to test emptiness).
    value.and_then(Value::as_str).map(str::to_string)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Label {
    pub name: String,
    pub color: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawPull {
    pub number: i64,
    pub state: String,
    pub is_draft: bool,
    pub title: String,
    pub body: Option<String>,
    pub head_ref: String,
    pub head_sha: Option<String>,
    pub base_ref: String,
    pub base_sha: Option<String>,
    pub author: Option<Value>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub closed_at: Option<String>,
    pub merged_at: Option<String>,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub labels: Vec<Label>,
    pub web_url: String,
    pub stack_parent: Option<i64>,
    pub version_head_sha: Option<String>,
    pub version_base_sha: Option<String>,
    pub potential_merge_state: Option<String>,
    pub potential_merge_base_sha: Option<String>,
}

impl RawPull {
    fn state_word(&self) -> &'static str {
        if self.state == "merged" || self.merged_at.is_some() {
            "merged"
        } else if self.state == "closed" {
            "closed"
        } else {
            "open"
        }
    }
    fn updated_at(&self) -> String {
        let trimmed = |text: &Option<String>| {
            text.as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        trimmed(&self.updated_at)
            .or_else(|| trimmed(&self.created_at))
            .unwrap_or_else(|| UNKNOWN_TIME.to_string())
    }
    fn created_at(&self) -> String {
        self.created_at
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.updated_at())
    }
}

/// `"mergeable"` / `"conflicting"` from the merge Origin prepared for this
/// version, only while the version was built on the current head.
fn prepared_mergeability(pull: &RawPull) -> &'static str {
    let Some(head_sha) = &pull.head_sha else {
        return "unknown";
    };
    if pull.version_head_sha.as_deref() != Some(head_sha.as_str()) {
        return "unknown";
    }
    match pull.potential_merge_state.as_deref() {
        Some("prepared") => "mergeable",
        Some("merge_conflict") => "conflicting",
        _ => "unknown",
    }
}

fn parse_pull(value: &Value) -> Result<RawPull, OriginError> {
    let number = int64(value.get("number"))
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            origin_error(
                "invalid-response",
                "Cursor Origin returned a response this version cannot read.",
            )
        })?;
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            origin_error(
                "invalid-response",
                "Cursor Origin returned a response this version cannot read.",
            )
        })?
        .to_string();
    let head = value.get("head");
    let base = value.get("base");
    let labels = value
        .get("labels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|label| {
                    label.get("name").and_then(Value::as_str).map(|name| Label {
                        name: name.to_string(),
                        color: label
                            .get("color")
                            .and_then(Value::as_str)
                            .map(|c| c.trim_start_matches('#').to_string())
                            .filter(|c| !c.is_empty()),
                        description: label
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let version = value.get("version");
    let potential = version.and_then(|v| v.get("potentialMergeCommit"));
    Ok(RawPull {
        number,
        state: value
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
        is_draft: value.get("draft").and_then(Value::as_bool).unwrap_or(false)
            || value
                .get("isDraft")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        title,
        body: opt_string_raw(value.get("body")),
        head_ref: head
            .and_then(|h| h.get("ref"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        head_sha: opt_string(head.and_then(|h| h.get("sha"))),
        base_ref: base
            .and_then(|b| b.get("ref"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        base_sha: opt_string(base.and_then(|b| b.get("sha"))),
        author: value.get("author").filter(|a| !a.is_null()).cloned(),
        created_at: opt_string_raw(value.get("createdAt")),
        updated_at: opt_string_raw(value.get("updatedAt")),
        closed_at: opt_string_raw(value.get("closedAt")),
        merged_at: opt_string_raw(value.get("mergedAt")),
        additions: int64(value.get("additions")).unwrap_or(0).max(0),
        deletions: int64(value.get("deletions")).unwrap_or(0).max(0),
        changed_files: int64(value.get("changedFiles")).unwrap_or(0).max(0),
        labels,
        web_url: value
            .get("webUrl")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        stack_parent: value
            .get("stack")
            .and_then(|stack| stack.get("parentPullRequest"))
            .and_then(|parent| int64(parent.get("number"))),
        version_head_sha: opt_string(version.and_then(|v| v.get("headSha"))),
        version_base_sha: opt_string(version.and_then(|v| v.get("baseSha"))),
        potential_merge_state: opt_string(potential.and_then(|p| p.get("state"))),
        potential_merge_base_sha: opt_string(potential.and_then(|p| p.get("baseSha"))),
    })
}

/// The id an actor's avatar is keyed by (user, then app, then service account).
fn actor_id(actor: &Value) -> Option<String> {
    for kind in ["user", "app", "serviceAccount"] {
        if let Some(id) = actor
            .get(kind)
            .and_then(|entry| entry.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        {
            return Some(id.to_string());
        }
    }
    None
}

fn avatar_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Every `{id, avatarUrl}` pair anywhere in CLI JSON output.
fn harvest_avatars(value: &Value, out: &mut HashMap<String, String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                harvest_avatars(item, out);
            }
        }
        Value::Object(map) => {
            if let (Some(id), Some(url)) = (
                map.get("id").and_then(Value::as_str),
                map.get("avatarUrl").and_then(Value::as_str),
            ) {
                out.insert(id.to_string(), url.trim().to_string());
            }
            for child in map.values() {
                harvest_avatars(child, out);
            }
        }
        _ => {}
    }
}

fn origin_actor(actor: Option<&Value>) -> Option<PrSummaryAuthor> {
    let actor = actor?;
    let id = actor_id(actor);
    let avatar_url = id
        .as_deref()
        .and_then(|key| {
            avatar_cache()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(key)
                .cloned()
        })
        .filter(|url| !url.is_empty());
    let user = actor.get("user");
    let login = user
        .and_then(|u| u.get("handle"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .or_else(|| {
            user.and_then(|u| u.get("email"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            user.and_then(|u| u.get("displayName"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        });
    if let Some(login) = login {
        return Some(PrSummaryAuthor {
            login,
            name: user
                .and_then(|u| u.get("displayName"))
                .and_then(Value::as_str)
                .map(str::to_string),
            avatar_url,
        });
    }
    let bot = actor
        .get("app")
        .filter(|a| !a.is_null())
        .or_else(|| actor.get("serviceAccount").filter(|a| !a.is_null()));
    let name = bot
        .and_then(|b| b.get("displayName"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .or_else(|| {
            bot.and_then(|b| b.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    name.map(|login| PrSummaryAuthor {
        login,
        name: None,
        avatar_url,
    })
}

/// Read avatars from one CLI invocation into the cache; a failed read is
/// decoration only (upstream leaves initials rather than failing).
async fn read_avatars(cwd: &Path, cfg: &Cfg, args: &[String], wanted_ids: &[String]) {
    let Ok(stdout) = execute_origin(cwd, cfg, "readAvatars", args).await else {
        return;
    };
    let Ok(json) = serde_json::from_str::<Value>(&stdout) else {
        return;
    };
    let mut harvested = HashMap::new();
    harvest_avatars(&json, &mut harvested);
    let mut cache = avatar_cache().lock().unwrap_or_else(|p| p.into_inner());
    for (id, url) in harvested {
        cache.insert(id, url);
    }
    for id in wanted_ids {
        cache.entry(id.clone()).or_insert_with(String::new);
    }
}

async fn avatars_for(cwd: &Path, cfg: &Cfg, actors: &[Option<Value>], args: &[String]) {
    let wanted: Vec<String> = actors
        .iter()
        .filter_map(|a| a.as_ref().and_then(actor_id))
        .collect();
    let missing: Vec<String> = {
        let cache = avatar_cache().lock().unwrap_or_else(|p| p.into_inner());
        wanted
            .iter()
            .filter(|id| !cache.contains_key(id.as_str()))
            .cloned()
            .collect()
    };
    if !missing.is_empty() {
        read_avatars(cwd, cfg, args, &missing).await;
    }
}

fn to_forge_pull(pull: &RawPull) -> PullRequest {
    PullRequest {
        number: pull.number,
        title: pull.title.clone(),
        url: if pull.web_url.is_empty() {
            // Repository unknown at mapping time; callers fix up the URL.
            pull.web_url.clone()
        } else {
            pull.web_url.clone()
        },
        state: match pull.state_word() {
            "merged" => "MERGED".to_string(),
            "closed" => "CLOSED".to_string(),
            _ => "OPEN".to_string(),
        },
        is_draft: pull.is_draft,
        author: origin_actor(pull.author.as_ref()).map(|a| crate::forge::Author {
            login: a.login,
            name: a.name,
        }),
        created_at: Some(pull.created_at()),
        updated_at: Some(pull.updated_at()),
        head_ref_name: Some(pull.head_ref.clone()),
        base_ref_name: Some(pull.base_ref.clone()),
        labels: pull.labels.iter().map(|l| l.name.clone()).collect(),
        mergeable: None,
        review_decision: None,
        check_summary: None,
        body: pull.body.clone(),
        review_request_logins: Vec::new(),
        latest_review_logins: Vec::new(),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Pull {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub head_ref: String,
    pub head_sha: Option<String>,
    pub base_ref: String,
    pub base_sha: Option<String>,
    pub author: Option<PrSummaryAuthor>,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub created_at: Option<String>,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub merged_at: Option<String>,
    pub labels: Vec<Label>,
    pub mergeability: String,
    pub stack_parent: Option<i64>,
}

fn raw_to_pull(raw: &RawPull, fallback_url: &str) -> Pull {
    Pull {
        number: raw.number,
        title: raw.title.clone(),
        url: if raw.web_url.is_empty() {
            fallback_url.to_string()
        } else {
            raw.web_url.clone()
        },
        state: raw.state_word().to_string(),
        is_draft: raw.is_draft,
        head_ref: raw.head_ref.clone(),
        head_sha: raw.head_sha.clone(),
        base_ref: raw.base_ref.clone(),
        base_sha: raw.base_sha.clone(),
        author: origin_actor(raw.author.as_ref()),
        additions: raw.additions,
        deletions: raw.deletions,
        changed_files: raw.changed_files,
        created_at: raw.created_at.clone(),
        updated_at: raw.updated_at(),
        closed_at: raw.closed_at.clone(),
        merged_at: raw.merged_at.clone(),
        labels: raw.labels.clone(),
        mergeability: prepared_mergeability(raw).to_string(),
        stack_parent: raw.stack_parent,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub name: String,
    pub status: String,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// One Origin check run mapped to the neutral check vocabulary.
fn origin_check(run: &Value) -> Check {
    let name = run
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let status = run
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let conclusion = run
        .get("conclusion")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let status_word = if status != "completed" {
        if status == "failing" {
            "failure"
        } else {
            "pending"
        }
    } else {
        match conclusion {
            "success" => "success",
            "skipped" => "skipped",
            "neutral" | "stale" => "neutral",
            "cancelled" => "cancelled",
            "action_required" => "action-required",
            _ => "failure",
        }
    };
    Check {
        name,
        status: status_word.to_string(),
        description: run
            .get("output")
            .and_then(|o| o.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string),
        url: run
            .get("detailsUrl")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

/// Roll a check list up to `passing` / `failing` / `pending` (upstream).
pub(crate) fn checks_state(checks: &[Check]) -> Option<&'static str> {
    if checks.is_empty() {
        return None;
    }
    if checks.iter().any(|c| {
        matches!(
            c.status.as_str(),
            "failure" | "cancelled" | "action-required"
        )
    }) {
        return Some("failing");
    }
    if checks.iter().any(|c| c.status == "pending") {
        return Some("pending");
    }
    Some("passing")
}

/// Quote a path for a unified patch header, git-style (upstream
/// `quoteGitPatchPath` from `@t3tools/shared/gitPatchPath`).
fn quote_git_patch_path(path: &str) -> String {
    let mut body = String::new();
    let mut quoting = false;
    for ch in path.chars() {
        let escape = match ch {
            '"' => Some("\\\""),
            '\\' => Some("\\\\"),
            '\u{7}' => Some("\\a"),
            '\u{8}' => Some("\\b"),
            '\t' => Some("\\t"),
            '\n' => Some("\\n"),
            '\u{b}' => Some("\\v"),
            '\u{c}' => Some("\\f"),
            '\r' => Some("\\r"),
            _ => None,
        };
        if let Some(escape) = escape {
            body.push_str(escape);
            quoting = true;
        } else if ch < ' ' || ch == '\u{7f}' {
            body.push_str(&format!("\\{:03o}", ch as u32));
            quoting = true;
        } else {
            body.push(ch);
        }
    }
    if quoting {
        format!("\"{body}\"")
    } else {
        path.to_string()
    }
}

/// A unified patch for a file list (upstream `originFilesPatch`).
pub(crate) fn files_patch(files: &[Value]) -> String {
    let mut out = String::new();
    for file in files {
        let filename = file
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let old_path = file
            .get("previousFilename")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .unwrap_or(filename);
        let status = file
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let added = status == "added";
        let removed = matches!(status, "removed" | "deleted");
        let action = if status == "copied" { "copy" } else { "rename" };
        let before = quote_git_patch_path(&format!("a/{old_path}"));
        let after = quote_git_patch_path(&format!("b/{filename}"));
        let mut header = vec![format!("diff --git {before} {after}")];
        if added {
            header.push("new file mode 100644".to_string());
        } else if removed {
            header.push("deleted file mode 100644".to_string());
        }
        let patch = file.get("patch").and_then(Value::as_str);
        if old_path != filename {
            let changes = int64(file.get("changes")).unwrap_or(0);
            let similarity = if patch.is_some() || changes > 0 {
                0
            } else {
                100
            };
            header.push(format!("similarity index {similarity}%"));
            header.push(format!("{action} from {}", quote_git_patch_path(old_path)));
            header.push(format!("{action} to {}", quote_git_patch_path(filename)));
        }
        out.push_str(&header.join("\n"));
        out.push('\n');
        if let Some(patch) = patch {
            out.push_str(&format!(
                "--- {}\n",
                if added {
                    "/dev/null".to_string()
                } else {
                    before.clone()
                }
            ));
            out.push_str(&format!(
                "+++ {}\n",
                if removed {
                    "/dev/null".to_string()
                } else {
                    after.clone()
                }
            ));
            out.push_str(patch.strip_suffix('\n').unwrap_or(patch));
            out.push('\n');
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Public operations (cwd resolved through the environment config)
// ---------------------------------------------------------------------------

fn validate_repo(repo: &Repo) -> Result<Repo> {
    let host = repo.host.trim().to_ascii_lowercase();
    anyhow::ensure!(host == GIT_HOST, "not a Cursor Origin host: {}", repo.host);
    let repository = normalize_repository_path(&repo.repository).ok_or_else(|| {
        anyhow::anyhow!("invalid Cursor Origin repository path: {}", repo.repository)
    })?;
    let (owner, name) = {
        let (owner, name) = repository.split_once('/').expect("validated two segments");
        (owner.to_string(), name.to_string())
    };
    Ok(Repo {
        host: GIT_HOST.to_string(),
        repository,
        owner,
        name,
    })
}

fn validate_title_body(title: &str, body: &str) -> Result<(String, String)> {
    let title = title.trim().to_string();
    anyhow::ensure!(!title.is_empty(), "pull request title must not be empty");
    anyhow::ensure!(
        title.chars().count() <= MAX_TITLE_CHARS,
        "pull request title is too long"
    );
    anyhow::ensure!(
        !title.contains('\0') && !body.contains('\0'),
        "title and body must not contain NUL bytes"
    );
    anyhow::ensure!(
        body.len() <= MAX_BODY_BYTES,
        "pull request body is too large"
    );
    Ok((title, body.to_string()))
}

async fn get_raw_pull(
    cwd: &Path,
    cfg: &Cfg,
    repo: &Repo,
    number: i64,
) -> Result<RawPull, OriginError> {
    let value = api_json(
        cwd,
        cfg,
        "getPullRequest",
        Method::GET,
        &pull_path(&repo.repository, number, ""),
        None,
    )
    .await?;
    parse_pull(&value)
}

/// List pull requests (upstream PR-provider list: state-filtered, newest
/// updated first). `head` narrows to one branch when given.
pub(crate) async fn reviews(cwd: &Path, repo: &Repo) -> Result<Vec<PullRequest>> {
    reviews_filtered(cwd, repo, None, "open", None, None).await
}

pub(crate) async fn reviews_filtered(
    cwd: &Path,
    repo: &Repo,
    head: Option<&str>,
    state: &str,
    limit: Option<u32>,
    author: Option<&str>,
) -> Result<Vec<PullRequest>> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let limit = limit.unwrap_or(LIST_LIMIT).clamp(1, PAGE_SIZE);
    let mut query = format!("state={state}&pageSize={limit}&sortBy=updated");
    if let Some(head) = head.filter(|text| !text.trim().is_empty()) {
        query.push_str(&format!("&head={}", encode_segment(head.trim())));
    }
    if let Some(author) = author.filter(|text| !text.trim().is_empty()) {
        query.push_str(&format!("&author={}", encode_segment(author.trim())));
    }
    let path = format!("{}/pulls?{query}", repository_path(&repo.repository));
    let value = api_json(cwd, &cfg, "listChangeRequests", Method::GET, &path, None)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let items = value
        .get("pullRequests")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let raws: Vec<RawPull> = items.iter().filter_map(parse_pull_ok).collect();
    let actors: Vec<Option<Value>> = raws.iter().map(|r| r.author.clone()).collect();
    let avatar_args = vec![
        "pr".to_string(),
        "list".to_string(),
        "-R".to_string(),
        repo.repository.clone(),
        "-s".to_string(),
        state.to_string(),
        "-L".to_string(),
        limit.to_string(),
        "--json".to_string(),
        "author".to_string(),
    ];
    avatars_for(cwd, &cfg, &actors, &avatar_args).await;
    Ok(raws
        .iter()
        .map(|raw| {
            let mut pr = to_forge_pull(raw);
            if pr.url.is_empty() {
                pr.url = change_request_url(&repo.repository, raw.number);
            }
            pr
        })
        .collect())
}

fn parse_pull_ok(value: &Value) -> Option<RawPull> {
    parse_pull(value).ok()
}

/// One pull request read (any state), with line counts.
pub(crate) async fn summary(cwd: &Path, repo: &Repo, number: i64) -> Result<Pull> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let raw = get_raw_pull(cwd, &cfg, &repo, number)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let args = vec![
        "pr".to_string(),
        "view".to_string(),
        number.to_string(),
        "-R".to_string(),
        repo.repository.clone(),
        "--json".to_string(),
        "author".to_string(),
    ];
    avatars_for(cwd, &cfg, &[raw.author.clone()], &args).await;
    Ok(raw_to_pull(
        &raw,
        &change_request_url(&repo.repository, number),
    ))
}

#[derive(Debug, Clone)]
pub(crate) struct Detail {
    pub pull: Pull,
    pub checks: Vec<Check>,
    pub checks_state: Option<String>,
    pub merge_capabilities: (bool, bool),
    pub body: String,
}

async fn list_checks(
    cwd: &Path,
    cfg: &Cfg,
    repo: &Repo,
    sha: &str,
) -> Result<(Vec<Check>, bool), OriginError> {
    let path = format!(
        "{}/commits/{}/check-runs",
        repository_path(&repo.repository),
        encode_segment(sha)
    );
    let (items, truncated) = read_pages(cwd, cfg, "listChecks", &path, "checkRuns").await?;
    Ok((items.iter().map(origin_check).collect(), truncated))
}

async fn mergeability_of(
    cwd: &Path,
    cfg: &Cfg,
    repo: &Repo,
    raw: &RawPull,
) -> Result<String, OriginError> {
    if raw.state_word() != "open" || raw.head_sha.is_none() {
        return Ok("unknown".to_string());
    }
    let head_sha = raw.head_sha.clone().expect("checked above");
    let tip_path = format!(
        "{}/git/ref/{}",
        repository_path(&repo.repository),
        encode_segment(&format!("heads/{}", raw.base_ref))
    );
    let tip = recover(
        async {
            let value = api_json(cwd, cfg, "getBaseTip", Method::GET, &tip_path, None).await?;
            Ok::<Option<String>, OriginError>(opt_string(
                value.get("object").and_then(|o| o.get("sha")),
            ))
        },
        None,
    )
    .await?;
    let Some(tip) = tip else {
        return Ok("unknown".to_string());
    };
    let prepared_base = raw
        .potential_merge_base_sha
        .clone()
        .or_else(|| raw.version_base_sha.clone());
    if prepared_base.as_deref() == Some(tip.as_str()) {
        return Ok(prepared_mergeability(raw).to_string());
    }
    let path = format!(
        "{}/mergeability?expectedHeadSha={}",
        pull_path(&repo.repository, raw.number, ""),
        encode_segment(&head_sha)
    );
    let answer = recover(
        api_json(cwd, cfg, "getMergeability", Method::GET, &path, None),
        Value::Null,
    )
    .await?;
    if answer.is_null() {
        return Ok("unknown".to_string());
    }
    if let Some(answer_sha) = answer.get("headSha").and_then(Value::as_str) {
        if answer_sha != head_sha {
            return Ok("unknown".to_string());
        }
    }
    let conflicting = answer
        .get("blockers")
        .and_then(Value::as_array)
        .is_some_and(|blockers| {
            blockers
                .iter()
                .any(|b| b.get("kind").and_then(Value::as_str) == Some("merge_conflict"))
        });
    if conflicting {
        return Ok("conflicting".to_string());
    }
    if answer.get("verdict").and_then(Value::as_str) == Some("mergeable") {
        return Ok("mergeable".to_string());
    }
    Ok("unknown".to_string())
}

/// Full detail read: the pull request, its head's check runs, its real
/// mergeability, and the repository's merge settings.
pub(crate) async fn detail(cwd: &Path, repo: &Repo, number: i64) -> Result<Detail, anyhow::Error> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let raw = get_raw_pull(cwd, &cfg, &repo, number)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let args = vec![
        "pr".to_string(),
        "view".to_string(),
        number.to_string(),
        "-R".to_string(),
        repo.repository.clone(),
        "--json".to_string(),
        "author".to_string(),
    ];
    avatars_for(cwd, &cfg, &[raw.author.clone()], &args).await;
    let (checks, truncated) = match &raw.head_sha {
        Some(sha) => recover(list_checks(cwd, &cfg, &repo, sha), (Vec::new(), false))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?,
        None => (Vec::new(), false),
    };
    let checks_state = checks_state(&checks).map(str::to_string);
    let checks_state = if truncated && checks_state.as_deref() == Some("passing") {
        Some("pending".to_string())
    } else {
        checks_state
    };
    let mergeability = mergeability_of(cwd, &cfg, &repo, &raw)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let settings = recover(
        api_json(
            cwd,
            &cfg,
            "getRepository",
            Method::GET,
            &repository_path(&repo.repository),
            None,
        ),
        Value::Null,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    let merge_capabilities = (
        settings
            .get("allowMergeCommit")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        settings
            .get("allowSquashMerge")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    );
    let mut pull = raw_to_pull(&raw, &change_request_url(&repo.repository, number));
    pull.mergeability = mergeability;
    Ok(Detail {
        pull,
        checks,
        checks_state,
        merge_capabilities,
        body: raw.body.clone().unwrap_or_default(),
    })
}

/// The head commit's checks for one pull request: `(checks, state)`.
pub(crate) async fn checks(
    cwd: &Path,
    repo: &Repo,
    number: i64,
) -> Result<(Vec<Check>, Option<String>, String)> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let raw = get_raw_pull(cwd, &cfg, &repo, number)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let state = raw.state_word().to_string();
    let Some(sha) = &raw.head_sha else {
        return Ok((Vec::new(), None, state));
    };
    let (checks, _truncated) = list_checks(cwd, &cfg, &repo, sha)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let rollup = checks_state(&checks).map(str::to_string);
    Ok((checks, rollup, state))
}

#[derive(Debug, Clone)]
pub(crate) struct ActivityComment {
    pub id: String,
    pub kind: String,
    pub author: Option<PrSummaryAuthor>,
    pub body: String,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub url: Option<String>,
    pub path: Option<String>,
    pub review_state: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct ActivityThread {
    pub id: String,
    pub path: String,
    pub line: Option<i64>,
    pub side: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub comments: Vec<ActivityComment>,
}

#[derive(Debug, Clone)]
pub(crate) struct ActivityCommit {
    pub oid: String,
    pub message_headline: String,
    pub committed_date: String,
    pub additions: Option<i64>,
    pub deletions: Option<i64>,
}

#[derive(Debug, Clone)]
pub(crate) struct Activity {
    pub comments: Vec<ActivityComment>,
    pub comments_truncated: bool,
    pub threads: Vec<ActivityThread>,
    pub threads_truncated: bool,
    pub commits: Vec<ActivityCommit>,
}

fn edited_at(comment: &Value) -> Option<String> {
    let created = comment
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let updated = comment.get("updatedAt").and_then(Value::as_str);
    updated.filter(|text| *text != created).map(str::to_string)
}

/// Comments, reviews, threads and commits for one pull request. A part
/// that cannot be read (other than a refusal) reads as empty+truncated,
/// upstream-style; a 404 still fails, as upstream keeps it.
pub(crate) async fn activity(cwd: &Path, repo: &Repo, number: i64) -> Result<Activity> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let base = pull_path(&repo.repository, number, "");
    let unread: (Vec<Value>, bool) = (Vec::new(), true);
    let read_part = |op: &'static str, suffix: &'static str, key: &'static str| {
        let cfg = cfg.clone();
        let cwd = cwd.to_path_buf();
        let base = base.clone();
        async move {
            let (items, truncated) =
                read_pages(&cwd, &cfg, op, &format!("{base}{suffix}"), key).await?;
            Ok::<(Vec<Value>, bool), OriginError>((items, truncated))
        }
    };
    let comments = recover(
        read_part("listComments", "/comments", "comments"),
        unread.clone(),
    )
    .await?;
    let reviews = recover(
        read_part("listReviews", "/reviews", "reviews"),
        unread.clone(),
    )
    .await?;
    let commits = recover(read_part("listCommits", "/commits", "commits"), unread).await?;
    let head_sha = match get_raw_pull(cwd, &cfg, &repo, number).await {
        Ok(raw) => raw.head_sha,
        Err(error) if is_fatal(&error) => bail!("{error}"),
        Err(_) => None,
    };
    let mut actors: Vec<Option<Value>> = Vec::new();
    for comment in &comments.0 {
        actors.push(comment.get("author").filter(|a| !a.is_null()).cloned());
    }
    for review in &reviews.0 {
        actors.push(review.get("author").filter(|a| !a.is_null()).cloned());
    }
    let args = vec![
        "pr".to_string(),
        "view".to_string(),
        number.to_string(),
        "-R".to_string(),
        repo.repository.clone(),
        "--json".to_string(),
        "author,reviews,comments".to_string(),
    ];
    avatars_for(cwd, &cfg, &actors, &args).await;

    let mut discussion: Vec<ActivityComment> = Vec::new();
    let mut threads: Vec<ActivityThread> = Vec::new();
    let mut thread_index: HashMap<String, usize> = HashMap::new();
    for comment in &comments.0 {
        let id = comment
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let body = comment
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let created = comment
            .get("createdAt")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let author = origin_actor(comment.get("author"));
        let thread = comment.get("thread").filter(|t| !t.is_null());
        let thread_path = thread
            .and_then(|t| t.get("path"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let (Some(thread), Some(path)) = (thread, thread_path) {
            let thread_id = thread
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let line = int64(thread.get("endLine")).or_else(|| int64(thread.get("startLine")));
            let entry = ActivityComment {
                id,
                kind: "review-comment".to_string(),
                author,
                body,
                created_at: created,
                edited_at: edited_at(comment),
                url: None,
                path: Some(path.clone()),
                review_state: None,
            };
            if let Some(index) = thread_index.get(&thread_id) {
                threads[*index].comments.push(entry);
            } else {
                let version_head = thread
                    .get("version")
                    .and_then(|v| v.get("headSha"))
                    .and_then(Value::as_str);
                let outdated = match (&head_sha, version_head) {
                    (Some(current), Some(theirs)) => theirs != current,
                    _ => false,
                };
                thread_index.insert(thread_id.clone(), threads.len());
                threads.push(ActivityThread {
                    id: thread_id,
                    path,
                    line: line.filter(|n| *n > 0),
                    side: if thread.get("side").and_then(Value::as_str) == Some("left") {
                        "left".to_string()
                    } else {
                        "right".to_string()
                    },
                    is_resolved: thread
                        .get("resolvedAt")
                        .is_some_and(|v| !v.is_null() && v.as_str() != Some("")),
                    is_outdated: outdated,
                    comments: vec![entry],
                });
            }
        } else {
            discussion.push(ActivityComment {
                id,
                kind: "issue-comment".to_string(),
                author,
                body,
                created_at: created,
                edited_at: edited_at(comment),
                url: None,
                path: None,
                review_state: None,
            });
        }
    }
    for review in &reviews.0 {
        let verdict = review
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let dismissed = review
            .get("dismissal")
            .and_then(|d| d.get("dismissedAt"))
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""));
        let review_state = if dismissed {
            "DISMISSED"
        } else {
            match verdict {
                "approve" => "APPROVED",
                "request_changes" => "CHANGES_REQUESTED",
                _ => "COMMENTED",
            }
        };
        discussion.push(ActivityComment {
            id: review
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            kind: "review".to_string(),
            author: origin_actor(review.get("author")),
            body: review
                .get("body")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            created_at: review
                .get("submittedAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            edited_at: None,
            url: None,
            path: None,
            review_state: Some(review_state.to_string()),
        });
    }
    discussion.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let commit_values: Vec<ActivityCommit> = commits
        .0
        .iter()
        .map(|commit| {
            let message = commit
                .get("commit")
                .and_then(|c| c.get("message"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let date = commit
                .get("commit")
                .and_then(|c| c.get("committer"))
                .and_then(|p| p.get("date"))
                .and_then(Value::as_str)
                .or_else(|| {
                    commit
                        .get("commit")
                        .and_then(|c| c.get("author"))
                        .and_then(|p| p.get("date"))
                        .and_then(Value::as_str)
                })
                .unwrap_or(UNKNOWN_TIME)
                .to_string();
            ActivityCommit {
                oid: commit
                    .get("sha")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                message_headline: message.lines().next().unwrap_or_default().to_string(),
                committed_date: date,
                additions: commit.get("stats").and_then(|s| int64(s.get("additions"))),
                deletions: commit.get("stats").and_then(|s| int64(s.get("deletions"))),
            }
        })
        .collect();
    Ok(Activity {
        comments: discussion,
        comments_truncated: comments.1 || reviews.1,
        threads,
        threads_truncated: comments.1,
        commits: commit_values,
    })
}

/// The unified patch for one pull request's files (upstream `getDiff`).
pub(crate) async fn diff_patch(cwd: &Path, repo: &Repo, number: i64) -> Result<(String, bool)> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let path = pull_path(&repo.repository, number, "/files");
    let (files, truncated) = read_pages(cwd, &cfg, "getDiff", &path, "files")
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let patchless = files
        .iter()
        .any(|f| f.get("patch").is_none_or(|p| p.is_null()));
    Ok((files_patch(&files), truncated || patchless))
}

// -- writes -----------------------------------------------------------------

async fn write_op(
    cwd: &Path,
    cfg: &Cfg,
    op: &str,
    method: Method,
    path: &str,
    body: &Value,
) -> Result<()> {
    api_json(cwd, cfg, op, method, path, Some(body))
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

pub(crate) async fn comment(cwd: &Path, repo: &Repo, number: i64, body: &str) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    write_op(
        cwd,
        &cfg,
        "comment",
        Method::POST,
        &pull_path(&repo.repository, number, "/comments"),
        &json!({ "body": body }),
    )
    .await
}

pub(crate) async fn update(
    cwd: &Path,
    repo: &Repo,
    number: i64,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let mut payload = json!({});
    if let Some(title) = title {
        payload["title"] = json!(title);
    }
    if let Some(body) = body {
        payload["body"] = json!(body);
    }
    write_op(
        cwd,
        &cfg,
        "updateChangeRequest",
        Method::PATCH,
        &pull_path(&repo.repository, number, ""),
        &payload,
    )
    .await
}

pub(crate) async fn update_comment(
    cwd: &Path,
    repo: &Repo,
    comment_id: &str,
    body: &str,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let path = format!(
        "{}/pulls/comments/{}",
        repository_path(&repo.repository),
        encode_segment(comment_id)
    );
    write_op(
        cwd,
        &cfg,
        "updateComment",
        Method::PATCH,
        &path,
        &json!({ "body": body }),
    )
    .await
}

pub(crate) async fn submit_review(
    cwd: &Path,
    repo: &Repo,
    number: i64,
    verdict: &str,
    body: &str,
    comments: &[crate::forge::ReviewCommentDraft],
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let mapped_verdict = if verdict == "request-changes" {
        "request_changes"
    } else {
        verdict
    };
    let mapped_comments: Vec<Value> = comments
        .iter()
        .map(|comment| {
            let (side, line) = match &comment.position {
                crate::forge::ReviewPosition::Added { new_line } => ("right", *new_line),
                crate::forge::ReviewPosition::Deleted { old_line } => ("left", *old_line),
                crate::forge::ReviewPosition::Context { old_line, new_line, left } => {
                    if *left { ("left", *old_line) } else { ("right", *new_line) }
                }
            };
            json!({
                "body": comment.body,
                "inline": { "path": comment.path, "side": side, "startLine": line, "endLine": line },
            })
        })
        .collect();
    write_op(
        cwd,
        &cfg,
        "submitReview",
        Method::POST,
        &pull_path(&repo.repository, number, "/reviews"),
        &json!({ "verdict": mapped_verdict, "body": body, "comments": mapped_comments }),
    )
    .await
}

pub(crate) async fn reply_to_thread(
    cwd: &Path,
    repo: &Repo,
    number: i64,
    thread_id: &str,
    body: &str,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    write_op(
        cwd,
        &cfg,
        "replyToThread",
        Method::POST,
        &pull_path(&repo.repository, number, "/comments"),
        &json!({ "body": body, "threadId": thread_id }),
    )
    .await
}

pub(crate) async fn set_thread_resolution(
    cwd: &Path,
    repo: &Repo,
    thread_id: &str,
    resolved: bool,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let path = format!(
        "{}/pulls/threads/{}",
        repository_path(&repo.repository),
        encode_segment(thread_id)
    );
    write_op(
        cwd,
        &cfg,
        "setThreadResolution",
        Method::PATCH,
        &path,
        &json!({ "resolved": resolved }),
    )
    .await
}

/// One PR action: merge / ready / draft / close / reopen. A merge of a
/// stacked pull request whose open parent exists is refused upstream
/// (Origin would merge the whole stack); `merge_method` is merge/squash.
pub(crate) async fn run_action(
    cwd: &Path,
    repo: &Repo,
    number: i64,
    action: &str,
    merge_method: Option<&str>,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let path = pull_path(&repo.repository, number, "");
    match action {
        "merge" => {
            let raw = get_raw_pull(cwd, &cfg, &repo, number)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(parent_number) = raw.stack_parent {
                let parent = get_raw_pull(cwd, &cfg, &repo, parent_number)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if parent.state_word() == "open" {
                    bail!(
                        "This pull request is stacked on #{parent_number}. Merge #{parent_number} first, or merge the stack on Cursor Origin."
                    );
                }
            }
            let method = if merge_method == Some("squash") {
                "squash"
            } else {
                "merge"
            };
            write_op(
                cwd,
                &cfg,
                "runAction",
                Method::POST,
                &format!("{path}/merge"),
                &json!({ "mergeMethod": method }),
            )
            .await
        }
        "close" => {
            write_op(
                cwd,
                &cfg,
                "runAction",
                Method::PATCH,
                &path,
                &json!({ "state": "closed" }),
            )
            .await
        }
        "reopen" => {
            write_op(
                cwd,
                &cfg,
                "runAction",
                Method::PATCH,
                &path,
                &json!({ "state": "open" }),
            )
            .await
        }
        "ready" => {
            write_op(
                cwd,
                &cfg,
                "runAction",
                Method::PATCH,
                &path,
                &json!({ "draft": false }),
            )
            .await
        }
        "draft" => {
            write_op(
                cwd,
                &cfg,
                "runAction",
                Method::PATCH,
                &path,
                &json!({ "draft": true }),
            )
            .await
        }
        other => bail!("Cursor Origin does not support {other}."),
    }
}

pub(crate) async fn set_reaction() -> Result<()> {
    bail!("Reactions are not supported for Cursor Origin yet.")
}

pub(crate) async fn reviewer_candidates() -> Result<()> {
    bail!("Cursor Origin does not list reviewer candidates.")
}

pub(crate) async fn request_reviewers() -> Result<()> {
    bail!("Requesting reviewers is not supported for Cursor Origin yet.")
}

/// Create a pull request from the branch checked out at `cwd`. The branch
/// must already have an upstream on the matching Origin remote; this never
/// pushes. `draft` is always sent (Origin creates drafts unless told
/// otherwise). Returns the created pull request's web URL.
pub(crate) async fn create_review(
    cwd: &Path,
    repo: &Repo,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> Result<String> {
    let (title, body) = validate_title_body(title, body)?;
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let branch = workspace::current_branch(cwd).await?;
    let origin = workspace::remote_origin(cwd).await.unwrap_or_default();
    let origin_repo = parse_origin_remote(&origin);
    anyhow::ensure!(
        origin_repo
            .as_ref()
            .is_some_and(|parsed| parsed.repository.eq_ignore_ascii_case(&repo.repository)),
        "current branch {branch} is not known on the Cursor Origin remote {} (push it first); this tool does not push",
        repo.repository
    );
    let upstream = workspace::branch_upstream(cwd, &branch).await?;
    anyhow::ensure!(
        upstream.is_some(),
        "branch {branch} has no upstream on the Cursor Origin remote; push it first with `git push -u origin {branch}`, then try again"
    );
    let base_ref = match base.map(str::trim).filter(|text| !text.is_empty()) {
        Some(base) => base.to_string(),
        None => default_branch_with(cwd, &cfg, &repo)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .ok_or_else(|| anyhow::anyhow!("could not determine the repository default branch; set the base branch explicitly"))?,
    };
    let payload = json!({
        "title": title,
        "body": body,
        "head": branch,
        "base": base_ref,
        "draft": draft,
    });
    let created = api_json(
        cwd,
        &cfg,
        "createChangeRequest",
        Method::POST,
        &format!("{}/pulls", repository_path(&repo.repository)),
        Some(&payload),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(url) = created
        .get("webUrl")
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
    {
        return Ok(url.to_string());
    }
    if let Some(number) = int64(created.get("number")) {
        return Ok(change_request_url(&repo.repository, number));
    }
    // Origin's answer may carry neither (upstream discards it and the list
    // refreshes); find the new pull request by its head branch and title.
    let listed = reviews_filtered(cwd, &repo, Some(&branch), "open", Some(20), None).await?;
    if let Some(pr) = listed
        .iter()
        .find(|pr| pr.title == title || pr.head_ref_name.as_deref() == Some(branch.as_str()))
    {
        return Ok(pr.url.clone());
    }
    bail!(
        "Cursor Origin created the pull request but did not report its URL; refresh the pull request list"
    )
}

/// Check out a pull request (or branch) through the CLI:
/// `origin pr checkout -R {repo} --remote {remote} [--force] {number|branch}`.
pub(crate) async fn checkout(
    cwd: &Path,
    repo: &Repo,
    reference: &str,
    force: bool,
    remote_name: Option<&str>,
) -> Result<()> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    let (linked, number) = pull_reference(reference);
    if number.is_none() && reference.trim().starts_with('-') {
        bail!("Specify a pull request number, branch, or Cursor Origin pull request URL.");
    }
    if let Some(linked) = &linked {
        if !linked.eq_ignore_ascii_case(&repo.repository) {
            bail!(
                "That pull request is in {linked}, not this checkout's {}.",
                repo.repository
            );
        }
    }
    let remote = match remote_name.map(str::trim).filter(|text| !text.is_empty()) {
        Some(name) => name.to_string(),
        None => workspace::primary_remote_name(cwd).await?,
    };
    let target = match number {
        Some(number) => number.to_string(),
        None => reference.trim().to_string(),
    };
    let mut args = vec![
        "pr".to_string(),
        "checkout".to_string(),
        "-R".to_string(),
        repo.repository.clone(),
        "--remote".to_string(),
        remote,
    ];
    if force {
        args.push("--force".to_string());
    }
    args.push(target);
    execute_origin(cwd, &cfg, "checkoutChangeRequest", &args)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

// -- repository operations ----------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CloneUrls {
    pub name_with_owner: String,
    pub url: String,
    pub ssh_url: String,
}

fn clone_urls(repo_value: &Value, fallback: &str) -> CloneUrls {
    let name_with_owner = opt_string(repo_value.get("fullName")).unwrap_or_else(|| {
        let owner = repo_value
            .get("owner")
            .and_then(|o| o.get("slug"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = repo_value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if owner.is_empty() || name.is_empty() {
            fallback.to_string()
        } else {
            format!("{owner}/{name}")
        }
    });
    // Origin documents no SSH clone URL, and `origin auth login` already
    // configures git's HTTPS credential helper, so HTTPS stands in for both.
    let url = opt_string(repo_value.get("cloneUrl"))
        .unwrap_or_else(|| format!("https://{GIT_HOST}/{name_with_owner}.git"));
    CloneUrls {
        ssh_url: url.clone(),
        name_with_owner,
        url,
    }
}

/// Clone URLs for a repository named as `owner/name`, an Origin git URL,
/// or a cursor.com web URL. The repository is read from the API first, so
/// a missing or inaccessible repository is an error, never a guess.
pub(crate) async fn get_clone_urls(cwd: &Path, input: &str) -> Result<CloneUrls> {
    let repository = parse_origin_repository(input).ok_or_else(|| {
        anyhow::anyhow!("Specify an Origin repository as owner/name or a Cursor Origin URL.")
    })?;
    let cfg = cfg_from_env();
    let value = api_json(cwd, &cfg, "getRepositoryCloneUrls", Method::GET, &repository_path(&repository), None)
        .await
        .map_err(|error| {
            if error.reason == "not-found" {
                anyhow::anyhow!("Repository {repository} was not found on Cursor Origin.")
            } else if error.http_status == Some(403) {
                anyhow::anyhow!(
                    "Your Cursor account does not have access to {repository} on Origin. Ask the repository owner for access and try again."
                )
            } else {
                anyhow::anyhow!("{error}")
            }
        })?;
    Ok(clone_urls(&value, &repository))
}

/// The signed-in user's own namespace slug (the owner new repositories
/// belong to), from `/v1/origin/namespaces`.
pub(crate) async fn personal_namespace(cwd: &Path) -> Result<String> {
    let cfg = cfg_from_env();
    personal_namespace_with(cwd, &cfg)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

async fn personal_namespace_with(cwd: &Path, cfg: &Cfg) -> Result<String, OriginError> {
    let value = api_json(
        cwd,
        cfg,
        "personalNamespace",
        Method::GET,
        "/v1/origin/namespaces",
        None,
    )
    .await?;
    let slug = value
        .get("namespaces")
        .and_then(Value::as_array)
        .and_then(|items| {
            items.iter().find_map(|entry| {
                let namespace = entry.get("namespace")?;
                if namespace.get("type").and_then(Value::as_str) == Some("user") {
                    namespace
                        .get("slug")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                } else {
                    None
                }
            })
        });
    slug.ok_or_else(|| {
        origin_error(
            "not-found",
            "This Cursor account has no Origin namespace. Claim one at cursor.com/codebase.",
        )
    })
}

/// Create a private repository. Origin repositories are private only:
/// a public request is refused before any request, upstream-style.
pub(crate) async fn create_repository(
    cwd: &Path,
    input: &str,
    visibility: &str,
) -> Result<CloneUrls> {
    if visibility == "public" {
        bail!("Cursor Origin repositories are private. Choose private visibility.");
    }
    anyhow::ensure!(visibility == "private", "visibility must be private");
    let parts: Vec<&str> = input.trim().split('/').collect();
    anyhow::ensure!(
        (parts.len() == 1 || parts.len() == 2) && parts.iter().all(|part| !part.trim().is_empty()),
        "Specify an Origin repository as owner/name or name."
    );
    let cfg = cfg_from_env();
    let (owner, name) = if parts.len() == 2 {
        (parts[0].trim().to_string(), parts[1].trim().to_string())
    } else {
        (
            personal_namespace_with(cwd, &cfg)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?,
            parts[0].trim().to_string(),
        )
    };
    api_json(
        cwd,
        &cfg,
        "createRepository",
        Method::POST,
        &format!("/v1/origin/repos/{}", encode_segment(&owner)),
        Some(&json!({ "name": name })),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    // Origin creates repositories internal (visible to the whole team) and
    // only takes a visibility on update, so make it private straight after
    // (two retries a second apart, upstream-style).
    let full = format!("{owner}/{name}");
    let mut made_private: Option<Value> = None;
    for attempt in 0..3 {
        match api_json(
            cwd,
            &cfg,
            "createRepository",
            Method::PATCH,
            &repository_path(&full),
            Some(&json!({ "visibility": "private" })),
        )
        .await
        {
            Ok(value) => {
                made_private = Some(value);
                break;
            }
            Err(error) => {
                if is_fatal(&error) || attempt == 2 {
                    return Err(anyhow::anyhow!(
                        "Created {full}, but could not make it private, so your Cursor team can still see it. Set it to private on cursor.com. ({error})"
                    ));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    Ok(clone_urls(&made_private.unwrap_or_default(), &full))
}

async fn default_branch_with(
    cwd: &Path,
    cfg: &Cfg,
    repo: &Repo,
) -> Result<Option<String>, OriginError> {
    let value = api_json(
        cwd,
        cfg,
        "getDefaultBranch",
        Method::GET,
        &repository_path(&repo.repository),
        None,
    )
    .await?;
    Ok(opt_string(value.get("defaultBranch")))
}

pub(crate) async fn default_branch(cwd: &Path, repo: &Repo) -> Result<Option<String>> {
    let repo = validate_repo(repo)?;
    let cfg = cfg_from_env();
    default_branch_with(cwd, &cfg, &repo)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))
}

// -- issues: not offered upstream ---------------------------------------------

pub(crate) async fn issues() -> Result<Vec<crate::forge::Issue>> {
    bail!(
        "Cursor Origin registers no issue tracker upstream (pull requests only); no request was sent"
    )
}

pub(crate) async fn create_issue() -> Result<String> {
    bail!(
        "Cursor Origin registers no issue tracker upstream (pull requests only); no request was sent"
    )
}

// -- discovery auth probe ------------------------------------------------------

/// Probe `origin auth status --json` for discovery: the account is the
/// signed-in email here; callers expecting upstream's namespace slug use
/// [`personal_namespace`] instead.
pub(crate) async fn discovery_auth(cwd: &Path) -> Result<AuthStatus, OriginError> {
    auth_status(cwd, &cfg_from_env()).await
}

pub(crate) fn origin_bin() -> PathBuf {
    cfg_from_env().origin_bin
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex as StdMutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn parses_change_request_urls() {
        assert_eq!(
            parse_change_request_url("https://cursor.com/codebase/Acme/Web/pull/7"),
            Some(("acme/web".to_string(), 7))
        );
        assert_eq!(
            parse_change_request_url("https://www.cursor.com/codebase/acme/web/pull/7/files"),
            Some(("acme/web".to_string(), 7))
        );
        assert_eq!(
            parse_change_request_url("https://github.com/acme/web/pull/7"),
            None
        );
        assert_eq!(
            parse_change_request_url("https://cursor.com/codebase/acme/web"),
            None
        );
        assert_eq!(
            parse_change_request_url("https://cursor.com/codebase/acme/web/pull/0"),
            None
        );
    }

    #[test]
    fn parses_repository_inputs() {
        for input in [
            "bedair81/mic-mute-tray",
            "  bedair81/mic-mute-tray.git  ",
            "https://origin.cursor.com/bedair81/mic-mute-tray.git",
            "https://origin.cursor.com/bedair81/mic-mute-tray/",
            "git@origin.cursor.com:bedair81/mic-mute-tray.git",
            "ssh://git@origin.cursor.com/bedair81/mic-mute-tray.git",
            "https://cursor.com/codebase/bedair81/mic-mute-tray",
            "https://www.cursor.com/codebase/bedair81/mic-mute-tray/",
            "https://cursor.com/codebase/bedair81/mic-mute-tray/tree/main",
            "https://cursor.com/codebase/bedair81/mic-mute-tray/blob/main/README.md",
        ] {
            assert_eq!(
                parse_origin_repository(input).as_deref(),
                Some("bedair81/mic-mute-tray"),
                "{input}"
            );
        }
        for input in [
            "",
            "mic-mute-tray",
            "a/b/c",
            "../repo",
            "https://github.com/a/b",
            "a//b",
        ] {
            assert_eq!(parse_origin_repository(input), None, "{input}");
        }
    }

    #[test]
    fn pull_reference_separates_numbers_links_and_branches() {
        assert_eq!(pull_reference("42"), (None, Some(42)));
        assert_eq!(pull_reference(" #42 "), (None, Some(42)));
        assert_eq!(
            pull_reference("https://cursor.com/codebase/Acme/Web/pull/7"),
            (Some("acme/web".to_string()), Some(7))
        );
        for branch in [
            "123/fix",
            "feature/pull/42",
            "https://github.com/acme/web/pull/7",
        ] {
            assert_eq!(pull_reference(branch), (None, None), "{branch}");
        }
    }

    #[test]
    fn parses_remotes() {
        let repo = parse_origin_remote("git@origin.cursor.com:acme/web.git").unwrap();
        assert_eq!(repo.repository, "acme/web");
        assert_eq!(repo.owner, "acme");
        assert_eq!(
            parse_origin_remote("https://origin.cursor.com/acme/web")
                .unwrap()
                .name,
            "web"
        );
        assert!(parse_origin_remote("https://github.com/acme/web").is_none());
        assert!(parse_origin_remote("https://origin.cursor.com/acme").is_none());
        assert!(parse_origin_remote("https://origin.cursor.com/acme/web/extra").is_none());
    }

    #[test]
    fn maps_checks_and_rollup() {
        let run = |status: &str, conclusion: Option<&str>| {
            let mut value = json!({ "name": format!("{status}-{}", conclusion.unwrap_or("")), "status": status });
            if let Some(conclusion) = conclusion {
                value["conclusion"] = json!(conclusion);
            }
            origin_check(&value)
        };
        assert_eq!(checks_state(&[]), None);
        assert_eq!(
            checks_state(&[
                run("completed", Some("success")),
                run("completed", Some("skipped"))
            ]),
            Some("passing")
        );
        assert_eq!(
            checks_state(&[run("completed", Some("success")), run("in_progress", None)]),
            Some("pending")
        );
        assert_eq!(
            checks_state(&[
                run("completed", Some("success")),
                run("completed", Some("cancelled"))
            ]),
            Some("failing")
        );
        assert_eq!(
            checks_state(&[
                run("in_progress", None),
                run("completed", Some("action_required"))
            ]),
            Some("failing")
        );
    }

    #[test]
    fn parses_auth_status_and_account() {
        let status = parse_auth_status(
            r#"{"authenticated":true,"tokenValid":true,"account":{"email":"ada@example.com"}}"#,
        )
        .unwrap();
        assert_eq!(
            origin_account(Some(&status)).as_deref(),
            Some("ada@example.com")
        );
        let refused = parse_auth_status(
            r#"{"authenticated":true,"tokenValid":false,"account":{"email":"ada@example.com"}}"#,
        )
        .unwrap();
        assert_eq!(origin_account(Some(&refused)), None);
        assert_eq!(parse_auth_status("not json"), None);
        assert_eq!(parse_auth_status("{}"), None);
    }

    #[test]
    fn builds_files_patch() {
        let files = vec![
            json!({ "filename": "src/lib.rs", "status": "modified", "patch": "@@ -1 +1 @@\n-old\n+new\n" }),
            json!({ "filename": "new.txt", "status": "added", "patch": "+hi\n" }),
            json!({ "filename": "renamed.txt", "status": "renamed", "previousFilename": "old.txt", "changes": 0 }),
        ];
        let patch = files_patch(&files);
        assert!(
            patch.contains("diff --git a/src/lib.rs b/src/lib.rs"),
            "{patch}"
        );
        assert!(patch.contains("new file mode 100644"), "{patch}");
        assert!(patch.contains("similarity index 100%"), "{patch}");
        assert!(
            patch.contains("rename from old.txt\nrename to renamed.txt"),
            "{patch}"
        );
    }

    #[test]
    fn classifies_cli_failures() {
        let signed_out = CliRun {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Error: not authenticated; run origin auth login".to_string(),
        };
        let error = classify_cli_failure("authStatus", &signed_out);
        assert_eq!(error.reason, "unauthenticated");
        assert!(error.detail.contains("origin auth login"));
        let boom = CliRun {
            exit_code: 1,
            stdout: String::new(),
            stderr: "Error: something broke".to_string(),
        };
        let error = classify_cli_failure("authToken", &boom);
        assert!(error.detail.contains("could not hand over a session token"));
    }

    // -- local fixture HTTP + CLI -------------------------------------------

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        authorization: Option<String>,
        body: String,
    }

    #[derive(Debug, Clone)]
    struct StubResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn ok_json(body: &str) -> StubResponse {
        StubResponse {
            status: 200,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    struct StubServer {
        base_url: String,
        requests: Arc<StdMutex<Vec<RecordedRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for StubServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl StubServer {
        fn recorded(&self) -> Vec<RecordedRequest> {
            self.requests.lock().expect("lock").clone()
        }
    }

    async fn start_stub<F>(handler: F) -> StubServer
    where
        F: Fn(&RecordedRequest) -> StubResponse + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let authority = listener.local_addr().expect("addr").to_string();
        let requests: Arc<StdMutex<Vec<RecordedRequest>>> = Arc::new(StdMutex::new(Vec::new()));
        let recorded = requests.clone();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.len() > 1_048_576 {
                                    return;
                                }
                            }
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_string();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let mut authorization = None;
                    let mut content_length: usize = 0;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            if key == "authorization" {
                                authorization = Some(v.trim().to_string());
                            }
                            if key == "content-length" {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let body_start = header_end + 4;
                    while buf.len() < body_start + content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = String::from_utf8_lossy(
                        &buf[body_start..usize::min(buf.len(), body_start + content_length)],
                    )
                    .to_string();
                    let req = RecordedRequest {
                        method,
                        target,
                        authorization,
                        body,
                    };
                    recorded.lock().expect("lock").push(req.clone());
                    let response = handler(&req);
                    let reason = match response.status {
                        200 => "OK",
                        201 => "Created",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        _ => "Status",
                    };
                    let mut out = format!(
                        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                        response.status,
                        reason,
                        response.body.len()
                    );
                    for (k, v) in &response.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&response.body);
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        StubServer {
            base_url: format!("http://{authority}"),
            requests,
            handle,
        }
    }

    #[cfg(unix)]
    fn write_fake_origin(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("fake-origin");
        std::fs::write(
            &path,
            "#!/bin/sh\n\
             if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"token\" ]; then printf 'fixture-token-123\\n'; exit 0; fi\n\
             if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then printf '{\"authenticated\":true,\"tokenValid\":true,\"account\":{\"email\":\"ada@example.com\"}}\\n'; exit 0; fi\n\
             if [ \"$1\" = \"pr\" ]; then printf '[{\"author\":{\"id\":\"u1\",\"avatarUrl\":\"https://avatars.example/ada.png\"}}]\\n'; exit 0; fi\n\
             echo \"fake origin: unsupported: $*\" >&2; exit 1\n",
        )
        .expect("write fake origin");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    fn fixture_cfg(server: &StubServer, bin: &Path) -> Cfg {
        Cfg {
            api_base: server.base_url.clone(),
            origin_bin: bin.to_path_buf(),
        }
    }

    fn acme_repo() -> Repo {
        Repo {
            host: GIT_HOST.to_string(),
            repository: "acme/web".to_string(),
            owner: "acme".to_string(),
            name: "web".to_string(),
        }
    }

    const PULL_JSON: &str = r##"{
      "number": 7, "state": "open", "draft": true, "title": "Fix the frobnicate",
      "body": "Details", "head": {"ref": "fix/frob", "sha": "abc123"},
      "base": {"ref": "main", "sha": "def456"},
      "author": {"user": {"id": "u1", "email": "ada@example.com", "displayName": "Ada L", "handle": "ada"}},
      "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z",
      "additions": "120", "deletions": 30, "changedFiles": 4,
      "labels": [{"name": "bug", "color": "#d73a4a", "description": "Broken"}],
      "webUrl": "https://cursor.com/codebase/acme/web/pull/7",
      "version": {"headSha": "abc123", "baseSha": "def456", "potentialMergeCommit": {"state": "prepared", "baseSha": "def456"}}
    }"##;

    #[cfg(unix)]
    #[tokio::test]
    async fn lists_and_reads_pull_requests_with_cli_token() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_origin(dir.path());
        let server = start_stub(|req| {
            if req.target == "/v1/origin/repos/acme/web/pulls?state=open&pageSize=50&sortBy=updated"
            {
                ok_json(&format!(r#"{{"pullRequests":[{PULL_JSON}]}}"#))
            } else if req.target == "/v1/origin/repos/acme/web/pulls/7" {
                ok_json(PULL_JSON)
            } else {
                StubResponse {
                    status: 404,
                    headers: vec![],
                    body: r#"{"message":"nope"}"#.to_string(),
                }
            }
        })
        .await;
        let cfg = fixture_cfg(&server, &bin);
        // List through the internal path (public reviews() reads env config).
        let value = api_json(
            dir.path(),
            &cfg,
            "list",
            Method::GET,
            "/v1/origin/repos/acme/web/pulls?state=open&pageSize=50&sortBy=updated",
            None,
        )
        .await
        .unwrap();
        let raw = parse_pull(&value["pullRequests"][0]).unwrap();
        assert_eq!(raw.number, 7);
        assert_eq!(raw.additions, 120);
        assert_eq!(raw_to_pull(&raw, "").mergeability, "mergeable");
        // Every request carried the fixture CLI's token as a Bearer header.
        assert!(
            server
                .recorded()
                .iter()
                .all(|r| r.authorization.as_deref() == Some("Bearer fixture-token-123")),
            "{:?}",
            server.recorded()
        );
        // Viewer comes from `origin auth status --json`.
        let account = viewer_with(dir.path(), &cfg).await.unwrap();
        assert_eq!(account, "ada@example.com");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn retries_once_after_a_refused_token() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_origin(dir.path());
        let calls = Arc::new(StdMutex::new(0usize));
        let seen = calls.clone();
        let server = start_stub(move |_req| {
            let mut count = seen.lock().unwrap();
            *count += 1;
            if *count == 1 {
                StubResponse { status: 401, headers: vec![], body: r#"{"message":"expired"}"#.to_string() }
            } else {
                ok_json(r#"{"name":"web","owner":{"slug":"acme"},"defaultBranch":"main","cloneUrl":"https://origin.cursor.com/acme/web.git"}"#)
            }
        })
        .await;
        let cfg = fixture_cfg(&server, &bin);
        // A fresh cache key per api_base keeps this test's 401_retry isolated.
        let value = api_json(
            dir.path(),
            &cfg,
            "getRepository",
            Method::GET,
            "/v1/origin/repos/acme/web",
            None,
        )
        .await
        .unwrap();
        assert_eq!(value["defaultBranch"], "main");
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detail_reads_checks_and_mergeability() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_origin(dir.path());
        let server = start_stub(|req| {
            if req.target == "/v1/origin/repos/acme/web/pulls/7" {
                ok_json(PULL_JSON)
            } else if req.target.starts_with("/v1/origin/repos/acme/web/commits/abc123/check-runs") {
                ok_json(r#"{"checkRuns":[{"name":"ci","status":"completed","conclusion":"success"},{"name":"lint","status":"completed","conclusion":"failure","output":{"title":"2 errors"}}]}"#)
            } else if req.target == "/v1/origin/repos/acme/web/git/ref/heads%2Fmain" {
                ok_json(r#"{"object":{"sha":"def456"}}"#)
            } else if req.target == "/v1/origin/repos/acme/web" {
                ok_json(r#"{"name":"web","owner":{"slug":"acme"},"allowMergeCommit":true,"allowSquashMerge":false}"#)
            } else {
                StubResponse { status: 404, headers: vec![], body: "{}".to_string() }
            }
        })
        .await;
        let cfg = fixture_cfg(&server, &bin);
        let repo = acme_repo();
        let raw = get_raw_pull(dir.path(), &cfg, &repo, 7).await.unwrap();
        let (checks, truncated) = list_checks(dir.path(), &cfg, &repo, "abc123")
            .await
            .unwrap();
        assert!(!truncated);
        assert_eq!(checks.len(), 2);
        assert_eq!(checks_state(&checks), Some("failing"));
        let mergeability = mergeability_of(dir.path(), &cfg, &repo, &raw)
            .await
            .unwrap();
        assert_eq!(mergeability, "mergeable");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mutations_send_upstream_shapes() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_origin(dir.path());
        let server = start_stub(|req| {
            if req.target == "/v1/origin/repos/acme/web/pulls/7" && req.method == "GET" {
                ok_json(PULL_JSON)
            } else {
                ok_json("{}")
            }
        })
        .await;
        let cfg = fixture_cfg(&server, &bin);
        let repo = acme_repo();
        write_op(
            dir.path(),
            &cfg,
            "comment",
            Method::POST,
            &pull_path(&repo.repository, 7, "/comments"),
            &json!({ "body": "hi" }),
        )
        .await
        .unwrap();
        // submit_review reads env cfg; drive its shape through write_op instead.
        write_op(
            dir.path(),
            &cfg,
            "submitReview",
            Method::POST,
            &pull_path(&repo.repository, 7, "/reviews"),
            &json!({ "verdict": "request_changes", "body": "b", "comments": [{"body": "c", "inline": {"path": "a.rs", "side": "right", "startLine": 3, "endLine": 3}}] }),
        )
        .await
        .unwrap();
        write_op(
            dir.path(),
            &cfg,
            "runAction",
            Method::PATCH,
            &pull_path(&repo.repository, 7, ""),
            &json!({ "draft": false }),
        )
        .await
        .unwrap();
        let sent = server.recorded();
        assert!(
            sent.iter()
                .any(|r| r.target.ends_with("/pulls/7/comments") && r.body.contains("\"hi\"")),
            "{sent:?}"
        );
        assert!(
            sent.iter()
                .any(|r| r.target.ends_with("/pulls/7/reviews")
                    && r.body.contains("request_changes")),
            "{sent:?}"
        );
        assert!(
            sent.iter()
                .any(|r| r.method == "PATCH" && r.body.contains("\"draft\":false")),
            "{sent:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clone_urls_come_from_the_repository_read() {
        let dir = tempfile::tempdir().unwrap();
        let bin = write_fake_origin(dir.path());
        let server = start_stub(|_req| ok_json(r#"{"name":"web","owner":{"slug":"acme"}}"#)).await;
        let cfg = fixture_cfg(&server, &bin);
        let value = api_json(
            dir.path(),
            &cfg,
            "getRepository",
            Method::GET,
            &repository_path("acme/web"),
            None,
        )
        .await
        .unwrap();
        let urls = clone_urls(&value, "acme/web");
        assert_eq!(urls.name_with_owner, "acme/web");
        assert_eq!(urls.url, "https://origin.cursor.com/acme/web.git");
        assert_eq!(urls.ssh_url, urls.url);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detects_origin_remote_from_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        git(&["init", "--quiet"]);
        git(&[
            "remote",
            "add",
            "origin",
            "git@origin.cursor.com:acme/web.git",
        ]);
        let repo = detect(dir.path()).await.unwrap().expect("origin repo");
        assert_eq!(repo.repository, "acme/web");
        assert_eq!(repo.web_url(), "https://cursor.com/codebase/acme/web");
        git(&[
            "remote",
            "set-url",
            "origin",
            "https://github.com/acme/web.git",
        ]);
        assert!(detect(dir.path()).await.unwrap().is_none());
    }
}
