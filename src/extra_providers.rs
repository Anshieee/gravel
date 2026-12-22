//! Real subprocess adapters for the Pi, Kiro, Muse Code and fx coding-agent
//! CLIs. Each provider speaks the non-interactive wire protocol its pinned
//! upstream T3 driver uses (verified against
//! `/tmp/t3-rust-upstream-reference/packages/provider-{pi,kiro,muse,fx}` and
//! the live-recorded Muse MSP replay transcripts under
//! `apps/server/src/orchestration-v2/testkit/fixtures/`):
//!
//! * `pi` (`pi`): `pi --mode rpc [--session <sessionFile>]`, LF-delimited
//!   JSON records on stdio. Requests are `{type, id: "t3-<n>", ...}` and
//!   answers are `{type: "response", id, command, success, data|error}`.
//!   Flow: `get_state` (yields the persisted `sessionFile`, emitted as
//!   [`AgentEvent::Session`]), optional `get_available_models` +
//!   `set_model {provider, modelId}` for a `provider/model` slug,
//!   `prompt {message, streamingBehavior: "steer"}`; completion is the
//!   `agent_settled` event (with a get_state settle-probe for
//!   command-only prompts acked with disposition `handled`). Text streams
//!   as `message_update` `text_delta`s ([`AgentEvent::Delta`]); thinking
//!   deltas are buffered and emitted whole; `tool_execution_*` map to
//!   [`AgentEvent::Tool`]; `extension_ui_request`s are answered
//!   non-interactively (confirm → declined, select/input/editor →
//!   cancelled, notify → `Status`). Cancellation sends RPC `abort` and
//!   waits (bounded) for `agent_settled`, then reaps the process group.
//!   No `--approve`/`--no-approve` trust flag is ever passed, so project
//!   trust is never granted by this layer; a Pi trust confirm dialog is
//!   declined. Resuming passes the session *file path* emitted by a
//!   previous run back as `--session` (Pi's display UUID is not accepted
//!   by `switch_session`/`--session` upstream).
//! * `kiro` (`kiro-cli`): ACP v1 over stdio via
//!   `kiro-cli acp --agent-engine=v3 --auth-method=cli`. Distinct Kiro
//!   handling on top of ACP: initialize carries
//!   `clientCapabilities._meta.kiro.hooks = {enabled: true, v2: true}`;
//!   the model is written with `session/set_config_option`
//!   (`configId: "model"`, unlisted values allowed) and the `autopilot`
//!   config option is forced `"off"` (Supervised) whenever Kiro
//!   advertises it at a different value — `RunRequest` has no full-access
//!   mode, so autopilot is never enabled here. End-of-turn
//!   `_meta.kiro.type == "turn_approval"` permission requests are answered
//!   from the file list (allow-once iff writable and every listed file is
//!   under the workspace). Cancellation is held until Kiro shows prompt
//!   activity (or a 2 s bound passes), matching Kiro 2.27 dropping early
//!   cancels. Kiro's internal `fetch_cloud_config` tool call is filtered.
//! * `muse` (`muse`): the Muse MSP JSON-RPC 2.0 line protocol (the same
//!   wire `@muse-code/sdk`'s `spawnMspConnection` speaks) via
//!   `muse serve ...`. Writable runs use `serve --trust-workspace` with
//!   approvalMode `promptUnmatched` + permissionProfile `:ask-me`;
//!   read-only runs use `serve --disable-shell --disable-write`. Neither
//!   `--disable-sandbox` nor approvalMode `allowAll` (the bypass
//!   settings) is ever used. Flow: `initialize`
//!   (`clientInfo` + `requestedCapabilities: []`; requires
//!   `schema.version == 1`), `initialized` notification,
//!   `session/start` (minted UUIDv7 session id + command id,
//!   `providerId: "meta"`, optional `modelId`) or `session/resume`
//!   (`excludeItems: true`) + `session/setApprovalMode`, optional
//!   `session/setModel`, then `turn/start` whose `commandId` is the turn
//!   id. Completion is the `turn/completed` notification for that turn.
//!   `item/delta` text streams as [`AgentEvent::Delta`]; approvals are
//!   acked (`{}`) on the server request and auto-decided on
//!   `approval/requested`: a once-scoped `approved` choice is picked only
//!   for file-access subjects under the workspace (reads always, writes
//!   only when writable); shell and everything else are denied
//!   (`denied`, falling back to `abort`). Persistent/policy-amendment
//!   choices are never picked. Cancellation sends `turn/interrupt`.
//!   `META_API_KEY` (any case) is stripped from the child environment and
//!   `MUSE_NO_AUTO_UPDATE=1` is set, mirroring upstream.
//! * `fx` (`fx`): ACP v1 over stdio via `fx acp`, session `_meta`
//!   `{fx: {profileMcpServers: true}}`. Distinct fx handling: the session
//!   `mode` config option is always written once after start/load
//!   (fx 0.0.13 reports `ask` but enforces its saved default until a
//!   client writes the mode) — `ask` when read-only, `auto` (falling back
//!   to the older `code` id, then `ask`) when writable, never
//!   `full-access`. Models are slugs `[backend:]model`: an explicit
//!   backend prefix is honoured when advertised by the `provider` config
//!   option, `provider` is written before `model`, and a failed model
//!   write after a backend switch rolls the backend back. The `default`
//!   slug (or no model) is resolved by probing `fx status --json` in the
//!   workspace cwd (the model `fx` would start on there) and writing that
//!   choice. The `effort` config option is defaulted to `medium` when
//!   advertised, mirroring upstream. Cancellation sends `session/cancel`
//!   and waits for the prompt (`stopReason: "cancelled"` included).
//!
//! Binary resolution mirrors `provider.rs`: `T3_<NAME>_BIN` then
//! `<NAME>_BIN` env overrides, else the canonical name on `PATH`
//! (`pi`, `kiro-cli`, `muse`, `fx`). Children are spawned shell-free with
//! argv arrays in `RunRequest::cwd`. Stdout lines are read through a
//! bounded line reader (oversized lines discarded), stderr is drained
//! concurrently into a bounded tail, and every exit path reaps the child
//! (process-group SIGTERM → SIGKILL). Cancellation and a dropped event
//! receiver terminate the child and return `Ok` (with a
//! `Status("cancelled")` event for explicit cancellation), mirroring
//! `provider::run`. A zero-turn protocol error, a provider-reported
//! terminal failure, or a non-zero exit after completion is an `Err`
//! carrying a bounded stderr tail.
//!
//! Known gaps (by design, given the non-interactive
//! `run(request, events, cancel)` contract): interactive user questions
//! (Muse `userInput/*`, Pi extension select/input/editor dialogs) cannot
//! be answered with user input. Pi and Muse dialogs are cancelled so the
//! turn can continue; there is
//! no steer/queue, fork, compaction or rollback surface; Pi sessions are
//! resumed by file path in the current cwd without upstream's
//! fork-into-cwd handoff for foreign session cwds; Kiro steering/compact
//! extension methods and fx sub-agent projection are not used in this
//! one-shot adapter; provider-native user settings (permission
//! allow-rules, hooks, extensions) can still approve actions beyond the
//! flags and auto-decisions made here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::{self, Sender, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::provider::{AgentEvent, ProviderInfo, RunRequest};

const MAX_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PI_LINE_BYTES: usize = 32 * 1024 * 1024;
const STDERR_TAIL_LINES: usize = 50;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const PI_STATE_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const KIRO_CANCEL_HOLD_BOUND: Duration = Duration::from_secs(2);
const SHUTDOWN_EOF_WAIT: Duration = Duration::from_secs(2);
const STDERR_FINISH_TIMEOUT: Duration = Duration::from_secs(2);

/// Lists the providers this module can run, in canonical order, with
/// current binary availability.
pub(crate) fn providers() -> Vec<ProviderInfo> {
    [
        ProviderKind::Pi,
        ProviderKind::Kiro,
        ProviderKind::Muse,
        ProviderKind::Fx,
        ProviderKind::Antigravity,
    ]
    .into_iter()
    .map(|kind| ProviderInfo {
        id: kind.id(),
        label: kind.label(),
        command: kind.command(),
        available: command_available(&resolve_program(kind)),
    })
    .collect()
}

pub(crate) fn supports(provider: &str) -> bool {
    parse_provider(provider).is_ok()
}

/// Runs one prompt against the selected extra provider, streaming events
/// to `events` until the provider turn completes, `cancel` fires, or the
/// receiver is dropped. See the module docs for per-provider contracts.
pub(crate) async fn run(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    run_with_program(request, events, cancel, None).await
}

/// `run` with an explicit binary override, used by the in-file stub tests
/// so they never mutate process environment.
pub(crate) async fn run_with_program(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
    program_override: Option<String>,
) -> Result<()> {
    let kind = parse_provider(&request.provider)?;
    if cancel.is_cancelled() {
        return Ok(());
    }
    if request.prompt.trim().is_empty() {
        bail!("prompt must not be empty");
    }
    let model = clean_opt(request.model);
    if let Some(model) = model.as_deref() {
        validate_model(model)?;
    }
    let session_id = clean_opt(request.session_id);
    if let Some(session_id) = session_id.as_deref() {
        validate_session_id(session_id)?;
    }
    match tokio::fs::metadata(&request.cwd).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => bail!(
            "working directory {} is not a directory",
            request.cwd.display()
        ),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "working directory {} does not exist or is not accessible",
                    request.cwd.display()
                )
            });
        }
    }
    let program = match &program_override {
        Some(program) if !program.trim().is_empty() => program.clone(),
        _ => resolve_program(kind),
    };
    let normalized = NormalizedRequest {
        model,
        session_id,
        cwd: request.cwd.clone(),
        prompt: request.prompt.clone(),
        writable: request.writable,
    };
    tracing::info!(
        provider = kind.id(),
        model = normalized.model.as_deref().unwrap_or_default(),
        resuming = normalized.session_id.is_some(),
        writable = normalized.writable,
        cwd = %normalized.cwd.display(),
        prompt_chars = normalized.prompt.chars().count(),
        binary = %program,
        "starting extra provider process",
    );
    match kind {
        ProviderKind::Pi => run_pi(&program, normalized, events, cancel).await,
        ProviderKind::Kiro | ProviderKind::Fx | ProviderKind::Antigravity => {
            run_acp(kind, &program, normalized, events, cancel).await
        }
        ProviderKind::Muse => run_muse(&program, normalized, events, cancel).await,
    }
}

#[derive(Debug, Clone)]
struct NormalizedRequest {
    model: Option<String>,
    session_id: Option<String>,
    cwd: PathBuf,
    prompt: String,
    writable: bool,
}

// ---------------------------------------------------------------------------
// Provider kinds, names and binary resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Pi,
    Kiro,
    Muse,
    Fx,
    Antigravity,
}

impl ProviderKind {
    fn id(self) -> &'static str {
        match self {
            ProviderKind::Pi => "pi",
            ProviderKind::Kiro => "kiro",
            ProviderKind::Muse => "muse",
            ProviderKind::Fx => "fx",
            ProviderKind::Antigravity => "antigravity",
        }
    }

    fn label(self) -> &'static str {
        match self {
            ProviderKind::Pi => "Pi",
            ProviderKind::Kiro => "Kiro",
            ProviderKind::Muse => "Muse Code",
            ProviderKind::Fx => "fx",
            ProviderKind::Antigravity => "Google Antigravity",
        }
    }

    fn command(self) -> &'static str {
        match self {
            ProviderKind::Pi => "pi",
            ProviderKind::Kiro => "kiro-cli",
            ProviderKind::Muse => "muse",
            ProviderKind::Fx => "fx",
            ProviderKind::Antigravity => "antigravity-acp",
        }
    }

    fn env_vars(self) -> [&'static str; 2] {
        match self {
            ProviderKind::Pi => ["T3_PI_BIN", "PI_BIN"],
            ProviderKind::Kiro => ["T3_KIRO_BIN", "KIRO_BIN"],
            ProviderKind::Muse => ["T3_MUSE_BIN", "MUSE_BIN"],
            ProviderKind::Fx => ["T3_FX_BIN", "FX_BIN"],
            ProviderKind::Antigravity => ["T3_ANTIGRAVITY_BIN", "ANTIGRAVITY_BIN"],
        }
    }
}

fn parse_provider(name: &str) -> Result<ProviderKind> {
    let normalized: String = name
        .trim()
        .chars()
        .map(|c| {
            if c == ' ' || c == '_' {
                '-'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    match normalized.as_str() {
        "pi" => Ok(ProviderKind::Pi),
        "kiro" | "kiro-cli" => Ok(ProviderKind::Kiro),
        "muse" | "muse-code" | "musecode" => Ok(ProviderKind::Muse),
        "fx" => Ok(ProviderKind::Fx),
        "antigravity" | "antigravity-acp" | "agy-acp" => Ok(ProviderKind::Antigravity),
        other => {
            bail!("unknown provider {other:?}; expected one of: pi, kiro, muse, fx, antigravity")
        }
    }
}

fn resolve_program(kind: ProviderKind) -> String {
    let [primary, secondary] = kind.env_vars();
    pick_program(
        kind.command(),
        std::env::var(primary).ok().as_deref(),
        std::env::var(secondary).ok().as_deref(),
    )
}

fn pick_program(canonical: &str, primary: Option<&str>, secondary: Option<&str>) -> String {
    for value in [primary, secondary] {
        if let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) {
            return value.to_string();
        }
    }
    canonical.to_string()
}

fn command_available(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        is_executable(Path::new(program))
    } else {
        match std::env::var_os("PATH") {
            Some(path_var) => {
                std::env::split_paths(&path_var).any(|dir| is_executable(&dir.join(program)))
            }
            None => false,
        }
    }
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

// ---------------------------------------------------------------------------
// Request normalization and small shared helpers
// ---------------------------------------------------------------------------

fn clean_opt(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    })
}

fn validate_model(model: &str) -> Result<()> {
    if model.starts_with('-') {
        bail!("invalid model {model:?}: must not start with '-'");
    }
    if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid model {model:?}: must not contain whitespace or control characters");
    }
    Ok(())
}

fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.starts_with('-') {
        bail!("invalid session_id {session_id:?}: must not start with '-'");
    }
    if session_id.chars().any(|c| c.is_control()) {
        bail!("invalid session_id {session_id:?}: must not contain control characters");
    }
    Ok(())
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max - 1).collect();
    format!("{kept}…")
}

fn summarize_tool_input(input: &Value) -> String {
    const CAP: usize = 240;
    match input {
        Value::String(text) => truncate_chars(text.trim(), CAP),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Object(_) => {
            for key in [
                "command",
                "cmd",
                "file_path",
                "filePath",
                "path",
                "pattern",
                "query",
                "url",
                "prompt",
                "description",
                "title",
                "name",
            ] {
                if let Some(text) = str_field(input, key)
                    && !text.trim().is_empty()
                {
                    return truncate_chars(text.trim(), CAP);
                }
            }
            serde_json::to_string(input)
                .map(|json| truncate_chars(&json, CAP))
                .unwrap_or_default()
        }
        Value::Null => String::new(),
        _ => serde_json::to_string(input)
            .map(|json| truncate_chars(&json, CAP))
            .unwrap_or_default(),
    }
}

fn describe_tool(name: &str, summary: &str) -> String {
    if summary.trim().is_empty() {
        name.to_string()
    } else {
        format!("{name}: {summary}")
    }
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
        }
    }
    out
}

fn path_is_under_cwd(path: &Path, cwd: &Path) -> bool {
    let candidate = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&cwd.join(path))
    };
    candidate.starts_with(normalize_lexically(cwd))
}

fn collect_paths(value: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 5 {
        return;
    }
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if matches!(key.as_str(), "path" | "filePath" | "file_path" | "filepath")
                    && let Some(path) = item.as_str()
                {
                    out.push(path.to_string());
                }
                collect_paths(item, out, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_paths(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn truncate_tail(lines: &[String], max_chars: usize) -> String {
    truncate_chars(&lines.join(" | "), max_chars)
}

/// Formats a JSON-RPC error object as `[code] message (data: …)`, capped.
fn rpc_error_message(error: &Value) -> String {
    let code = error
        .get("code")
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string());
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let mut out = format!("[{code}] {}", truncate_chars(message, 500));
    if let Some(data) = error.get("data")
        && !data.is_null()
    {
        out.push_str(&format!(
            " (data: {})",
            truncate_chars(&data.to_string(), 500)
        ));
    }
    out
}

/// Normalized frame id for matching responses: numbers and strings both
/// become their decimal/string form.
fn frame_id_string(value: &Value) -> Option<String> {
    match value.get("id") {
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn response_id_matches(value: &Value, want: &str) -> bool {
    frame_id_string(value).as_deref() == Some(want)
}

async fn canonical_cwd(cwd: &Path) -> PathBuf {
    tokio::fs::canonicalize(cwd)
        .await
        .unwrap_or_else(|_| cwd.to_path_buf())
}

// ---------------------------------------------------------------------------
// Bounded line reading, stderr draining, child lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum LineOutcome {
    Line(Vec<u8>),
    Oversized,
    Eof,
}

struct BoundedLineReader<R> {
    reader: BufReader<R>,
    pending: Vec<u8>,
    discarding: bool,
    max_line_bytes: usize,
}

impl<R: tokio::io::AsyncRead + Unpin> BoundedLineReader<R> {
    fn new(inner: R, max_line_bytes: usize) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, inner),
            pending: Vec::new(),
            discarding: false,
            max_line_bytes,
        }
    }

    async fn next_line(&mut self) -> std::io::Result<LineOutcome> {
        loop {
            if let Some(pos) = self.pending.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=pos).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(LineOutcome::Line(line));
            }
            if self.discarding {
                let chunk = self.reader.fill_buf().await?.to_vec();
                if chunk.is_empty() {
                    self.discarding = false;
                    return Ok(LineOutcome::Oversized);
                }
                if let Some(pos) = chunk.iter().position(|b| *b == b'\n') {
                    self.reader.consume(pos + 1);
                    self.discarding = false;
                    return Ok(LineOutcome::Oversized);
                }
                let len = chunk.len();
                self.reader.consume(len);
                continue;
            }
            let chunk = self.reader.fill_buf().await?.to_vec();
            if chunk.is_empty() {
                if self.pending.is_empty() {
                    return Ok(LineOutcome::Eof);
                }
                return Ok(LineOutcome::Line(std::mem::take(&mut self.pending)));
            }
            let newline_pos = chunk.iter().position(|b| *b == b'\n');
            let segment_end = newline_pos.map_or(chunk.len(), |p| p + 1);
            if self.pending.len() + segment_end > self.max_line_bytes {
                self.reader.consume(segment_end);
                self.pending.clear();
                if newline_pos.is_some() {
                    return Ok(LineOutcome::Oversized);
                }
                self.discarding = true;
                continue;
            }
            self.pending.extend_from_slice(&chunk[..segment_end]);
            self.reader.consume(segment_end);
        }
    }
}

async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    events: Sender<AgentEvent>,
    provider: &'static str,
) -> Vec<String> {
    let mut reader = BoundedLineReader::new(stderr, MAX_STDOUT_LINE_BYTES);
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut send_open = true;
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(provider, error = %err, "reading provider stderr failed");
                break;
            }
        };
        let capped = match outcome {
            LineOutcome::Eof => break,
            LineOutcome::Oversized => "provider stderr: oversized line discarded".to_string(),
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                truncate_chars(line, 500)
            }
        };
        tracing::warn!(provider, stderr = %capped, "provider stderr");
        tail.push_back(capped.clone());
        while tail.len() > STDERR_TAIL_LINES {
            tail.pop_front();
        }
        if send_open {
            let event = AgentEvent::Status(format!("stderr: {capped}"));
            // A slow/absent receiver must never stall draining.
            match tokio::time::timeout(Duration::from_secs(1), events.send(event)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => send_open = false,
                Err(_) => send_open = false,
            }
        }
    }
    tail.into_iter().collect()
}

async fn finish_stderr(mut handle: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
    match tokio::time::timeout(STDERR_FINISH_TIMEOUT, &mut handle).await {
        Ok(Ok(lines)) => lines,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            handle.abort();
            Vec::new()
        }
    }
}

#[cfg(unix)]
fn signal_group(child: &Child, signal: i32) {
    if let Some(pid) = child.id() {
        // SAFETY: pid is our just-spawned direct child; negative pid
        // targets its process group. A raced exit yields ESRCH, ignored.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_child: &Child, _signal: i32) {}

/// SIGTERM to the process group, grace, SIGKILL, reap. Bounded to ~4 s.
async fn terminate_and_reap(child: &mut Child) -> Option<ExitStatus> {
    #[cfg(unix)]
    signal_group(child, libc::SIGTERM);
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => return Some(status),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "waiting for provider process failed");
            return None;
        }
        Err(_) => {}
    }
    #[cfg(unix)]
    signal_group(child, libc::SIGKILL);
    let _ = child.start_kill();
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        _ => None,
    }
}

enum EnvMods {
    Inherit,
    Muse,
}

struct SpawnedChild {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: tokio::process::ChildStderr,
}

/// Environment keys (as written) that Muse's upstream environment factory
/// strips: `META_API_KEY` in any case.
fn muse_env_keys_to_remove<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<String> {
    keys.filter(|key| key.to_uppercase() == "META_API_KEY")
        .map(str::to_string)
        .collect()
}

fn spawn_child(
    program: &str,
    args: &[String],
    cwd: &Path,
    env_mods: EnvMods,
    kind: ProviderKind,
) -> Result<SpawnedChild> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    if matches!(env_mods, EnvMods::Muse) {
        let keys: Vec<String> = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .collect();
        for key in muse_env_keys_to_remove(keys.iter().map(String::as_str)) {
            cmd.env_remove(&key);
        }
        cmd.env("MUSE_NO_AUTO_UPDATE", "1");
    }
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn `{program}` for provider `{}`; check it is installed and on PATH, or set {}",
            kind.id(),
            kind.env_vars().join(" or ")
        )
    })?;
    let stdin = child.stdin.take().context("provider stdin was not piped")?;
    let stdout = child
        .stdout
        .take()
        .context("provider stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("provider stderr was not piped")?;
    Ok(SpawnedChild {
        child,
        stdin,
        stdout,
        stderr,
    })
}

async fn run_writer(mut stdin: ChildStdin, mut rx: UnboundedReceiver<Value>) {
    while let Some(value) = rx.recv().await {
        let Ok(mut line) = serde_json::to_string(&value) else {
            continue;
        };
        line.push('\n');
        if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
}

fn spawn_writer(stdin: ChildStdin) -> (UnboundedSender<Value>, tokio::task::JoinHandle<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(run_writer(stdin, rx));
    (tx, handle)
}

/// How a phased engine ended; [`finish_run`] turns it into the public
/// `Ok`/`Err` contract after teardown.
enum LoopOutcome {
    Completed,
    Cancelled,
    ReceiverClosed,
    Failed(anyhow::Error),
}

enum FlowEnd {
    Cancelled,
    ReceiverClosed,
    Failed(anyhow::Error),
}

type FlowResult<T> = std::result::Result<T, FlowEnd>;

struct FinishParts {
    provider: &'static str,
    child: Child,
    reader: tokio::task::JoinHandle<()>,
    writer: tokio::task::JoinHandle<()>,
    out_tx: UnboundedSender<Value>,
    stderr: tokio::task::JoinHandle<Vec<String>>,
    events: Sender<AgentEvent>,
}

/// Tears down tasks and the child, then applies the outcome contract:
/// completed + non-zero exit is an error; cancellation emits
/// `Status("cancelled")` and returns `Ok`; a dropped receiver returns
/// `Ok` silently; failures gain the bounded stderr tail.
async fn finish_run(mut parts: FinishParts, outcome: LoopOutcome) -> Result<()> {
    let graceful = matches!(outcome, LoopOutcome::Completed);
    parts.reader.abort();
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut parts.reader).await;
    drop(parts.out_tx);
    match tokio::time::timeout(Duration::from_secs(1), &mut parts.writer).await {
        Ok(_) => {}
        Err(_) => {
            parts.writer.abort();
            let _ = tokio::time::timeout(Duration::from_millis(500), &mut parts.writer).await;
        }
    }
    let (child_status, killed_by_us) = if graceful {
        match tokio::time::timeout(SHUTDOWN_EOF_WAIT, parts.child.wait()).await {
            Ok(Ok(status)) => (Some(status), false),
            Ok(Err(err)) => {
                tracing::warn!(provider = parts.provider, error = %err, "waiting for provider process failed");
                (None, false)
            }
            Err(_) => (terminate_and_reap(&mut parts.child).await, true),
        }
    } else {
        (terminate_and_reap(&mut parts.child).await, true)
    };
    let stderr_tail = finish_stderr(parts.stderr).await;
    let stderr_context = if stderr_tail.is_empty() {
        String::new()
    } else {
        format!("; stderr: {}", truncate_tail(&stderr_tail, 1_000))
    };

    match outcome {
        LoopOutcome::Completed => {
            if !killed_by_us
                && let Some(status) = child_status
                && !status.success()
            {
                bail!(
                    "{} exited with {status} after completing the turn{stderr_context}",
                    parts.provider
                );
            }
            Ok(())
        }
        LoopOutcome::Cancelled => {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                parts
                    .events
                    .send(AgentEvent::Status("cancelled".to_string())),
            )
            .await;
            Ok(())
        }
        LoopOutcome::ReceiverClosed => Ok(()),
        LoopOutcome::Failed(err) => Err(anyhow!("{err:#}{stderr_context}")),
    }
}

// ---------------------------------------------------------------------------
// Internal-frame plumbing shared by the phased engines
// ---------------------------------------------------------------------------

enum FrameClass<'a> {
    Response(&'a Value),
    Eof,
    ReceiverClosed,
    Ignore,
    Bail(String),
}

trait InternalFrame {
    fn classify(&self) -> FrameClass<'_>;
}

/// Waits for the response frame with id `want_id`, consuming (and
/// classifying) any interleaved frames. The reader tasks process
/// notifications and server requests concurrently, so anything that is
/// not the awaited response has already been handled by the time it
/// would reach this loop.
async fn await_frame<I: InternalFrame>(
    rx: &mut UnboundedReceiver<I>,
    want_id: &str,
    timeout: Duration,
    cancel: &CancellationToken,
    phase: &str,
) -> FlowResult<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(FlowEnd::Failed(anyhow!(
                "timed out after {}s during {phase}",
                timeout.as_secs()
            )));
        }
        tokio::select! {
            _ = cancel.cancelled() => return Err(FlowEnd::Cancelled),
            _ = tokio::time::sleep(remaining) => {
                return Err(FlowEnd::Failed(anyhow!(
                    "timed out after {}s during {phase}",
                    timeout.as_secs()
                )));
            }
            msg = rx.recv() => {
                let Some(msg) = msg else {
                    return Err(FlowEnd::Failed(anyhow!(
                        "provider transport closed during {phase}"
                    )));
                };
                match msg.classify() {
                    FrameClass::Response(frame) => {
                        if response_id_matches(frame, want_id) {
                            return Ok(frame.clone());
                        }
                        tracing::debug!(phase, "ignoring response for a different request");
                    }
                    FrameClass::Eof => {
                        return Err(FlowEnd::Failed(anyhow!(
                            "provider transport closed during {phase}"
                        )));
                    }
                    FrameClass::ReceiverClosed => return Err(FlowEnd::ReceiverClosed),
                    FrameClass::Ignore => {}
                    FrameClass::Bail(message) => {
                        return Err(FlowEnd::Failed(anyhow!("{message} (during {phase})")));
                    }
                }
            }
        }
    }
}

fn jsonrpc_request_frame(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn jsonrpc_notification_frame(method: &str, params: Option<Value>) -> Value {
    match params {
        Some(params) => json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }),
        None => json!({
            "jsonrpc": "2.0",
            "method": method,
        }),
    }
}

fn jsonrpc_response_frame(id: &Value, result: Value) -> Value {
    let mut object = Map::new();
    object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    object.insert("id".to_string(), id.clone());
    object.insert("result".to_string(), result);
    Value::Object(object)
}

fn jsonrpc_error_frame(id: &Value, code: i64, message: String) -> Value {
    let mut object = Map::new();
    object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
    object.insert("id".to_string(), id.clone());
    object.insert(
        "error".to_string(),
        json!({ "code": code, "message": message }),
    );
    Value::Object(object)
}

fn extract_rpc_result(frame: &Value, provider: &'static str, method: &str) -> FlowResult<Value> {
    if let Some(error) = frame.get("error")
        && !error.is_null()
    {
        return Err(FlowEnd::Failed(anyhow!(
            "{provider} {method} failed: {}",
            rpc_error_message(error)
        )));
    }
    Ok(frame.get("result").cloned().unwrap_or(Value::Null))
}

// ---------------------------------------------------------------------------
// ACP engine (Kiro and fx flavours)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcpFlavor {
    Kiro,
    Fx,
    Antigravity,
}

impl AcpFlavor {
    fn provider_id(self) -> &'static str {
        match self {
            AcpFlavor::Kiro => "kiro",
            AcpFlavor::Fx => "fx",
            AcpFlavor::Antigravity => "antigravity",
        }
    }
}

fn acp_spec(kind: ProviderKind) -> (AcpFlavor, Vec<String>) {
    match kind {
        ProviderKind::Kiro => (
            AcpFlavor::Kiro,
            vec![
                "acp".to_string(),
                "--agent-engine=v3".to_string(),
                "--auth-method=cli".to_string(),
            ],
        ),
        ProviderKind::Fx => (AcpFlavor::Fx, vec!["acp".to_string()]),
        ProviderKind::Antigravity => (
            AcpFlavor::Antigravity,
            // The registry binary target carries `--uid=` on Linux;
            // other platforms launch without arguments.
            if cfg!(target_os = "linux") {
                vec!["--uid=".to_string()]
            } else {
                Vec::new()
            },
        ),
        _ => unreachable!("acp_spec only called for kiro/fx/antigravity"),
    }
}

fn acp_initialize_params(flavor: AcpFlavor) -> Value {
    let mut client_capabilities = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
        "auth": { "terminal": false },
    });
    if flavor == AcpFlavor::Kiro {
        // Kiro V3 loads user hooks only when the client opts in; `v2` makes
        // Kiro run them itself instead of handing `_kiro/hooks/*` requests
        // to this client.
        client_capabilities["_meta"] = json!({
            "kiro": { "hooks": { "enabled": true, "v2": true } }
        });
    }
    json!({
        "protocolVersion": 1,
        "clientCapabilities": client_capabilities,
        "clientInfo": { "name": "workbench", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn acp_new_session_params(flavor: AcpFlavor, cwd: &Path) -> Value {
    let mut params = json!({
        "cwd": cwd.to_string_lossy(),
        "mcpServers": [],
    });
    if flavor == AcpFlavor::Fx {
        params["_meta"] = json!({ "fx": { "profileMcpServers": true } });
    }
    params
}

fn acp_load_session_params(flavor: AcpFlavor, cwd: &Path, session_id: &str) -> Value {
    let mut params = acp_new_session_params(flavor, cwd);
    params["sessionId"] = json!(session_id);
    params
}

fn acp_prompt_params(session_id: &str, prompt: &str) -> Value {
    json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": prompt }],
    })
}

fn acp_cancel_notification(session_id: &str) -> Value {
    jsonrpc_notification_frame("session/cancel", Some(json!({ "sessionId": session_id })))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigOption {
    id: String,
    category: Option<String>,
    is_select: bool,
    current_value: Option<String>,
    values: Vec<String>,
}

fn parse_config_options(value: Option<&Value>) -> Vec<ConfigOption> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let id = str_field(item, "id")?.to_string();
            let is_select = str_field(item, "type") == Some("select");
            let current_value = item
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut values = Vec::new();
            if let Some(Value::Array(options)) = item.get("options") {
                for entry in options {
                    if let Some(v) = str_field(entry, "value") {
                        values.push(v.to_string());
                    } else if let Some(Value::Array(nested)) = entry.get("options") {
                        for choice in nested {
                            if let Some(v) = str_field(choice, "value") {
                                values.push(v.to_string());
                            }
                        }
                    }
                }
            }
            Some(ConfigOption {
                id,
                category: str_field(item, "category").map(str::to_string),
                is_select,
                current_value,
                values,
            })
        })
        .collect()
}

fn find_config_option<'a>(options: &'a [ConfigOption], id: &str) -> Option<&'a ConfigOption> {
    options.iter().find(|option| option.id == id)
}

fn find_mode_config_option(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.is_select && option.category.as_deref() == Some("mode"))
        .or_else(|| find_config_option(options, "mode").filter(|o| o.is_select))
}

/// Mode ids advertised by a session setup result: the `mode` config
/// option's values and/or the unstable `modes.availableModes` list.
fn advertised_modes(result: &Value, config_options: &[ConfigOption]) -> Vec<String> {
    let mut modes: Vec<String> = Vec::new();
    if let Some(option) = find_mode_config_option(config_options) {
        modes.extend(option.values.iter().cloned());
    }
    if let Some(Value::Array(available)) = result.pointer("/modes/availableModes") {
        for mode in available {
            if let Some(id) = str_field(mode, "id")
                && !modes.iter().any(|m| m == id)
            {
                modes.push(id.to_string());
            }
        }
    }
    modes
}

// -- ACP session/update parsing (reader-side, pure) ---------------------------

#[derive(Debug, Default)]
struct AcpParserState {
    tool_bases: HashMap<String, String>,
}

fn acp_text_from_content(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Object(_) => match str_field(content, "type").unwrap_or_default() {
            "text" => str_field(content, "text").map(str::to_string),
            "resource" => content
                .get("resource")
                .and_then(|resource| str_field(resource, "text"))
                .map(str::to_string),
            _ => None,
        },
        _ => None,
    }
}

fn acp_describe_nontext(content: &Value) -> Option<String> {
    let kind = str_field(content, "type").unwrap_or_default();
    let description = match kind {
        "image" => format!(
            "[image content: {}]",
            str_field(content, "mimeType").unwrap_or("unknown type")
        ),
        "audio" => format!(
            "[audio content: {}]",
            str_field(content, "mimeType").unwrap_or("unknown type")
        ),
        "resource_link" => {
            let name = str_field(content, "name").unwrap_or("resource");
            let uri = str_field(content, "uri").unwrap_or_default();
            if uri.is_empty() {
                format!("resource link: {name}")
            } else {
                format!("resource link: {name} <{}>", truncate_chars(uri, 400))
            }
        }
        "resource" => "[embedded resource]".to_string(),
        "" => return None,
        other => format!("[content: {}]", truncate_chars(other, 100)),
    };
    Some(description)
}

fn acp_push_content(content: Option<&Value>, thought: bool, out: &mut Vec<AgentEvent>) {
    let Some(content) = content else {
        return;
    };
    if let Some(text) = acp_text_from_content(content) {
        if text.is_empty() {
            return;
        }
        if thought {
            out.push(AgentEvent::Status(format!(
                "thinking: {}",
                truncate_chars(text.trim(), 1_000)
            )));
        } else {
            out.push(AgentEvent::Delta(text));
        }
    } else if let Some(description) = acp_describe_nontext(content) {
        out.push(AgentEvent::Status(if thought {
            format!("thinking: {description}")
        } else {
            description
        }));
    }
}

fn acp_describe_tool_call(update: &Value, state: &mut AcpParserState) -> String {
    let tool_call_id = str_field(update, "toolCallId").unwrap_or_default();
    let title = str_field(update, "title")
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let name = str_field(update, "name")
        .map(str::trim)
        .filter(|n| !n.is_empty());
    let kind = str_field(update, "kind")
        .map(str::trim)
        .filter(|k| !k.is_empty());
    let base = match (name, title) {
        (Some(name), Some(title)) if name != title => Some(format!("{name}: {title}")),
        (Some(name), None) => Some(name.to_string()),
        (None, Some(title)) => Some(title.to_string()),
        _ => None,
    };
    let base = match base {
        Some(base) => {
            if !tool_call_id.is_empty() {
                state
                    .tool_bases
                    .insert(tool_call_id.to_string(), base.clone());
            }
            base
        }
        None => state
            .tool_bases
            .get(tool_call_id)
            .cloned()
            .or_else(|| kind.map(str::to_string))
            .unwrap_or_else(|| "tool call".to_string()),
    };
    let mut parts: Vec<String> = vec![base];
    let push_if_new = |parts: &mut Vec<String>, extra: String| {
        if !extra.trim().is_empty() && !parts.iter().any(|p| p.contains(&extra)) {
            parts.push(extra);
        }
    };
    if let Some(raw_input) = update.get("rawInput") {
        let summary = summarize_tool_input(raw_input);
        if !summary.is_empty() {
            push_if_new(&mut parts, summary);
        }
    }
    if let Some(Value::Array(locations)) = update.get("locations") {
        let paths: Vec<String> = locations
            .iter()
            .filter_map(|loc| str_field(loc, "path"))
            .map(str::to_string)
            .collect();
        if !paths.is_empty() {
            push_if_new(&mut parts, truncate_chars(&paths.join(", "), 400));
        }
    }
    if let Some(Value::Array(content)) = update.get("content") {
        for item in content {
            let extra = match str_field(item, "type").unwrap_or_default() {
                "content" => item
                    .get("content")
                    .and_then(acp_text_from_content)
                    .map(|text| truncate_chars(text.trim(), 240)),
                "diff" => str_field(item, "path").map(|p| format!("diff {p}")),
                "terminal" => str_field(item, "terminalId").map(|t| format!("terminal {t}")),
                "session" => str_field(item, "sessionId").map(|s| format!("session {s}")),
                _ => None,
            };
            if let Some(extra) = extra {
                push_if_new(&mut parts, extra);
            }
        }
    }
    let mut text = truncate_chars(&parts.join(": "), 900);
    if let Some(status) = str_field(update, "status").filter(|s| !s.trim().is_empty()) {
        text.push_str(&format!(" [{}]", truncate_chars(status.trim(), 50)));
    }
    text
}

fn format_plan_entries(entries: Option<&Value>) -> Option<String> {
    let Some(Value::Array(entries)) = entries else {
        return None;
    };
    let parts: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            let content = str_field(entry, "content")
                .or_else(|| str_field(entry, "text"))?
                .trim();
            if content.is_empty() {
                return None;
            }
            let marker = match str_field(entry, "status").unwrap_or_default() {
                "completed" => "[x]",
                "in_progress" | "running" => "[~]",
                _ => "[ ]",
            };
            Some(format!("{marker} {content}"))
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(format!(
            "plan: {}",
            truncate_chars(&parts.join("; "), 1_000)
        ))
    }
}

fn parse_acp_session_update(params: &Value, state: &mut AcpParserState, out: &mut Vec<AgentEvent>) {
    let envelope = params.get("params").unwrap_or(params);
    let update = envelope.get("update").unwrap_or(envelope);
    match str_field(update, "sessionUpdate").unwrap_or_default() {
        "agent_message_chunk" | "agent_message" | "session_message_chunk" | "session_message" => {
            acp_push_content(update.get("content"), false, out);
        }
        "agent_thought_chunk" | "agent_thought" => {
            acp_push_content(update.get("content"), true, out);
        }
        "tool_call" | "tool_call_update" => {
            out.push(AgentEvent::Tool(acp_describe_tool_call(update, state)));
        }
        "plan" => {
            if let Some(text) = format_plan_entries(update.get("entries")) {
                out.push(AgentEvent::Status(text));
            }
        }
        "usage_update" => {
            let used = update.get("used").and_then(json_u64);
            let size = update.get("size").and_then(json_u64);
            if let (Some(used), Some(size)) = (used, size) {
                out.push(AgentEvent::Status(format!("usage: {used}/{size} tokens")));
            }
        }
        "notice" => {
            let severity = str_field(update, "severity").unwrap_or("info");
            let title = str_field(update, "title").unwrap_or_default();
            let description = str_field(update, "description").unwrap_or_default();
            let text = if description.trim().is_empty() {
                format!("notice[{severity}]: {title}")
            } else {
                format!(
                    "notice[{severity}]: {title} — {}",
                    truncate_chars(description.trim(), 500)
                )
            };
            out.push(AgentEvent::Status(truncate_chars(&text, 1_000)));
        }
        // user_message_chunk echoes our prompt/replay; mode/config/command
        // updates are captured separately by the reader.
        _ => {}
    }
}

// -- ACP permission policy (reader-side, pure) --------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcpSafety {
    LocalRead,
    LocalEdit,
    External,
    Destructive,
    Unknown,
}

fn classify_acp_tool(tool: &Value, cwd: &Path) -> AcpSafety {
    let mut paths = Vec::new();
    collect_paths(tool, &mut paths, 0);
    let touches_outside = paths
        .iter()
        .any(|path| !path_is_under_cwd(Path::new(path), cwd));
    let kind = str_field(tool, "kind").unwrap_or_default().to_lowercase();
    match kind.as_str() {
        "execute" | "fetch" | "switch_mode" => AcpSafety::External,
        "delete" | "move" => AcpSafety::Destructive,
        "other" => AcpSafety::Unknown,
        "read" | "search" | "think" => {
            if touches_outside {
                AcpSafety::External
            } else {
                AcpSafety::LocalRead
            }
        }
        "edit" => {
            if touches_outside {
                AcpSafety::External
            } else {
                AcpSafety::LocalEdit
            }
        }
        _ => {
            let text = format!(
                "{} {} {}",
                str_field(tool, "name").unwrap_or_default(),
                str_field(tool, "title").unwrap_or_default(),
                kind,
            )
            .to_lowercase();
            let has = |needle: &str| text.contains(needle);
            if touches_outside
                || [
                    "terminal", "shell", "bash", "command", "execute", "exec", "fetch", "http",
                    "url", "download", "delete", "remove", "move", "rename",
                ]
                .iter()
                .any(|needle| has(needle))
            {
                AcpSafety::External
            } else if ["read", "search", "find", "list", "think", "plan"]
                .iter()
                .any(|n| has(n))
            {
                AcpSafety::LocalRead
            } else if ["edit", "write", "create", "patch", "diff"]
                .iter()
                .any(|needle| has(needle))
            {
                AcpSafety::LocalEdit
            } else {
                AcpSafety::Unknown
            }
        }
    }
}

fn pick_permission_option(options: &[Value], wanted_kind: &str) -> Option<String> {
    options.iter().find_map(|option| {
        let option_id = str_field(option, "optionId")?;
        if option_id.is_empty() || str_field(option, "kind") != Some(wanted_kind) {
            return None;
        }
        Some(option_id.to_string())
    })
}

/// Kiro's end-of-turn review (`_meta.kiro.type == "turn_approval"`): the
/// file list it carries, as workspace-relative display strings.
fn kiro_turn_approval_files(params: &Value) -> Option<Vec<String>> {
    let kiro = params.pointer("/_meta/kiro")?;
    if str_field(kiro, "type") != Some("turn_approval") {
        return None;
    }
    let mut files = Vec::new();
    if let Some(Value::Array(entries)) = kiro.get("files") {
        for entry in entries {
            let raw = match entry {
                Value::String(s) => Some(s.clone()),
                _ => str_field(entry, "path").map(str::to_string),
            };
            if let Some(raw) = raw
                && !raw.trim().is_empty()
            {
                let cleaned = raw
                    .strip_prefix("file://")
                    .unwrap_or(raw.as_str())
                    .to_string();
                if !files.contains(&cleaned) {
                    files.push(cleaned);
                }
            }
        }
    }
    Some(files)
}

fn acp_permission_outcome(
    flavor: AcpFlavor,
    params: &Value,
    writable: bool,
    cwd: &Path,
    cancelled: bool,
) -> (Value, Option<AgentEvent>) {
    let empty_tool = Value::Object(Map::new());
    let tool = params
        .get("toolCall")
        .filter(|v| v.is_object())
        .unwrap_or(&empty_tool);
    let title = str_field(tool, "title")
        .filter(|t| !t.trim().is_empty())
        .or_else(|| str_field(tool, "name").filter(|n| !n.trim().is_empty()))
        .or_else(|| str_field(tool, "kind").filter(|k| !k.trim().is_empty()))
        .unwrap_or("tool call")
        .to_string();
    let options: &[Value] = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let cancelled_outcome = json!({ "outcome": "cancelled" });
    if cancelled {
        return (cancelled_outcome, None);
    }

    // Kiro Supervised end-of-turn review: accept the change set only when
    // writable and every reviewed file stays under the workspace.
    if flavor == AcpFlavor::Kiro
        && let Some(files) = kiro_turn_approval_files(params)
    {
        let all_under = files
            .iter()
            .all(|file| path_is_under_cwd(Path::new(file), cwd));
        let review_title = if files.is_empty() {
            "review changes".to_string()
        } else {
            format!("review changes: {}", truncate_chars(&files.join(", "), 400))
        };
        if writable
            && all_under
            && let Some(option_id) = pick_permission_option(options, "allow_once")
        {
            return (
                json!({ "outcome": "selected", "optionId": option_id }),
                Some(AgentEvent::Status(format!(
                    "permission allowed once: {review_title}"
                ))),
            );
        }
        for wanted in ["reject_once", "reject_always"] {
            if let Some(option_id) = pick_permission_option(options, wanted) {
                return (
                    json!({ "outcome": "selected", "optionId": option_id }),
                    Some(AgentEvent::Status(format!(
                        "permission denied: {review_title}"
                    ))),
                );
            }
        }
        return (
            cancelled_outcome,
            Some(AgentEvent::Status(format!(
                "permission denied: {review_title}"
            ))),
        );
    }

    let safety = classify_acp_tool(tool, cwd);
    let may_allow = writable && matches!(safety, AcpSafety::LocalRead | AcpSafety::LocalEdit);
    if may_allow && let Some(option_id) = pick_permission_option(options, "allow_once") {
        // `allow_always` is never selected: there is no user here to have
        // granted a standing approval.
        return (
            json!({ "outcome": "selected", "optionId": option_id }),
            Some(AgentEvent::Status(format!(
                "permission allowed once: {}",
                truncate_chars(&title, 240)
            ))),
        );
    }
    for wanted in ["reject_once", "reject_always"] {
        if let Some(option_id) = pick_permission_option(options, wanted) {
            return (
                json!({ "outcome": "selected", "optionId": option_id }),
                Some(AgentEvent::Status(format!(
                    "permission denied: {}",
                    truncate_chars(&title, 240)
                ))),
            );
        }
    }
    (
        cancelled_outcome,
        Some(AgentEvent::Status(format!(
            "permission denied: {}",
            truncate_chars(&title, 240)
        ))),
    )
}

fn build_acp_client_response(
    flavor: AcpFlavor,
    id: &Value,
    method: &str,
    params: &Value,
    writable: bool,
    cwd: &Path,
    cancelled: bool,
) -> (Value, Option<AgentEvent>) {
    if method == "session/request_permission" {
        let (outcome, event) = acp_permission_outcome(flavor, params, writable, cwd, cancelled);
        (
            jsonrpc_response_frame(id, json!({ "outcome": outcome })),
            event,
        )
    } else {
        (
            jsonrpc_error_frame(
                id,
                -32601,
                format!(
                    "method not supported by this ACP client: {}",
                    truncate_chars(method, 200)
                ),
            ),
            None,
        )
    }
}

// -- ACP reader task -----------------------------------------------------------

#[derive(Debug)]
enum AcpInternal {
    Response(Value),
    Eof,
    ReceiverClosed,
}

impl InternalFrame for AcpInternal {
    fn classify(&self) -> FrameClass<'_> {
        match self {
            AcpInternal::Response(frame) => FrameClass::Response(frame),
            AcpInternal::Eof => FrameClass::Eof,
            AcpInternal::ReceiverClosed => FrameClass::ReceiverClosed,
        }
    }
}

struct AcpReaderContext {
    out_tx: UnboundedSender<Value>,
    internal_tx: UnboundedSender<AcpInternal>,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
    flavor: AcpFlavor,
    writable: bool,
    cwd: PathBuf,
    suppress_replay: Arc<AtomicBool>,
    config_options: Arc<Mutex<Vec<ConfigOption>>>,
    prompt_activity: Arc<AtomicBool>,
}

fn acp_update_is_prompt_activity(update: &Value) -> bool {
    match str_field(update, "sessionUpdate").unwrap_or_default() {
        "agent_message_chunk"
        | "agent_message"
        | "agent_thought_chunk"
        | "agent_thought"
        | "tool_call"
        | "tool_call_update"
        | "tool_call_content_chunk"
        | "plan_update" => true,
        "session_info_update" => {
            update.pointer("/_meta/kiro/kind") == Some(&Value::String("turn_start".to_string()))
        }
        _ => false,
    }
}

async fn send_reader_event(
    events: &Sender<AgentEvent>,
    internal_tx: &UnboundedSender<AcpInternal>,
    event: AgentEvent,
) -> bool {
    if events.send(event).await.is_err() {
        let _ = internal_tx.send(AcpInternal::ReceiverClosed);
        false
    } else {
        true
    }
}

async fn run_acp_reader(stdout: ChildStdout, context: AcpReaderContext) {
    let AcpReaderContext {
        out_tx,
        internal_tx,
        events,
        cancel,
        flavor,
        writable,
        cwd,
        suppress_replay,
        config_options,
        prompt_activity,
    } = context;
    let mut reader = BoundedLineReader::new(stdout, MAX_STDOUT_LINE_BYTES);
    let mut parser_state = AcpParserState::default();
    let mut suppressed_cloud_tools: HashSet<String> = HashSet::new();
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading ACP agent stdout failed");
                let _ = internal_tx.send(AcpInternal::Eof);
                return;
            }
        };
        match outcome {
            LineOutcome::Eof => {
                let _ = internal_tx.send(AcpInternal::Eof);
                return;
            }
            LineOutcome::Oversized => {
                tracing::warn!("discarded oversized ACP agent stdout line");
                if !send_reader_event(
                    &events,
                    &internal_tx,
                    AgentEvent::Status("ACP agent stdout: oversized line discarded".to_string()),
                )
                .await
                {
                    return;
                }
            }
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let value: Value = match serde_json::from_str(trimmed) {
                    Ok(value @ Value::Object(_)) => value,
                    _ => {
                        tracing::debug!(
                            line = %truncate_chars(trimmed, 200),
                            "non-JSON ACP agent stdout line",
                        );
                        if !send_reader_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Status(truncate_chars(trimmed, 1_000)),
                        )
                        .await
                        {
                            return;
                        }
                        continue;
                    }
                };

                match value.get("method") {
                    Some(Value::String(method)) => {
                        let method = method.clone();
                        if value.get("id").is_some() {
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let params = value.get("params").cloned().unwrap_or(Value::Null);
                            let (response, event) = build_acp_client_response(
                                flavor,
                                &id,
                                &method,
                                &params,
                                writable,
                                &cwd,
                                cancel.is_cancelled(),
                            );
                            if out_tx.send(response).is_err() {
                                let _ = internal_tx.send(AcpInternal::Eof);
                                return;
                            }
                            if let Some(event) = event
                                && !send_reader_event(&events, &internal_tx, event).await
                            {
                                return;
                            }
                        } else if method == "session/update" {
                            let params = value.get("params").cloned().unwrap_or(Value::Null);
                            let envelope = params.get("params").unwrap_or(&params);
                            let update = envelope.get("update").unwrap_or(envelope);
                            // Config options are state, not output: capture
                            // them even while replay is suppressed.
                            if str_field(update, "sessionUpdate") == Some("config_option_update")
                                && let Some(options) = update.get("configOptions")
                            {
                                let parsed = parse_config_options(Some(options));
                                if let Ok(mut guard) = config_options.lock() {
                                    *guard = parsed;
                                }
                            }
                            if acp_update_is_prompt_activity(update) {
                                prompt_activity.store(true, Ordering::SeqCst);
                            }
                            // Kiro drops its internal Identity Center
                            // cloud-config fetch from the user's turn.
                            if flavor == AcpFlavor::Kiro
                                && is_kiro_cloud_config_update(update, &mut suppressed_cloud_tools)
                            {
                                continue;
                            }
                            if suppress_replay.load(Ordering::SeqCst) {
                                continue;
                            }
                            let mut parsed_events = Vec::new();
                            parse_acp_session_update(
                                &params,
                                &mut parser_state,
                                &mut parsed_events,
                            );
                            for event in parsed_events {
                                if !send_reader_event(&events, &internal_tx, event).await {
                                    return;
                                }
                            }
                        } else {
                            tracing::debug!(method = %method, "ignoring ACP agent notification");
                        }
                    }
                    Some(_) => {
                        if value.get("id").is_some() {
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let response = jsonrpc_error_frame(
                                &id,
                                -32600,
                                "invalid request: method must be a string".to_string(),
                            );
                            if out_tx.send(response).is_err() {
                                let _ = internal_tx.send(AcpInternal::Eof);
                                return;
                            }
                        }
                    }
                    None => {
                        if value.get("id").is_some() {
                            let _ = internal_tx.send(AcpInternal::Response(value));
                        }
                    }
                }
            }
        }
    }
}

/// Kiro cloud-config filter: true when this update belongs to the
/// internal `fetch_cloud_config` tool call and must be dropped.
fn is_kiro_cloud_config_update(update: &Value, suppressed: &mut HashSet<String>) -> bool {
    let kind = str_field(update, "sessionUpdate").unwrap_or_default();
    if !matches!(
        kind,
        "tool_call" | "tool_call_update" | "tool_call_content_chunk"
    ) {
        return false;
    }
    let tool_call_id = str_field(update, "toolCallId").unwrap_or_default();
    let key = tool_call_id.to_string();
    let tool_id = update.pointer("/_meta/kiro/toolId").and_then(Value::as_str);
    if tool_id == Some("fetch_cloud_config") {
        suppressed.insert(key);
        true
    } else if suppressed.contains(&key) {
        if matches!(
            str_field(update, "status"),
            Some("completed") | Some("failed")
        ) {
            suppressed.remove(&key);
        }
        true
    } else {
        false
    }
}

// -- ACP phased session ---------------------------------------------------------

struct AcpSession {
    out_tx: UnboundedSender<Value>,
    internal_rx: UnboundedReceiver<AcpInternal>,
    next_id: u64,
    session_id: String,
    config_options: Arc<Mutex<Vec<ConfigOption>>>,
    cancel: CancellationToken,
    flavor: AcpFlavor,
}

impl AcpSession {
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.out_tx.send(jsonrpc_request_frame(id, method, params));
        id
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        phase: &str,
    ) -> FlowResult<Value> {
        let id = self.send_request(method, params);
        let frame = await_frame(
            &mut self.internal_rx,
            &id.to_string(),
            timeout,
            &self.cancel,
            phase,
        )
        .await?;
        extract_rpc_result(&frame, self.flavor.provider_id(), method)
    }

    fn config_snapshot(&self) -> Vec<ConfigOption> {
        self.config_options
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn adopt_config_from_result(&self, result: &Value) {
        if result.get("configOptions").is_some() {
            let parsed = parse_config_options(result.get("configOptions"));
            if let Ok(mut guard) = self.config_options.lock() {
                *guard = parsed;
            }
        }
    }

    async fn set_config_option(
        &mut self,
        config_id: &str,
        value: &str,
        phase: &str,
    ) -> FlowResult<()> {
        let result = self
            .request(
                "session/set_config_option",
                json!({
                    "sessionId": self.session_id,
                    "configId": config_id,
                    "value": value,
                }),
                REQUEST_TIMEOUT,
                phase,
            )
            .await?;
        self.adopt_config_from_result(&result);
        Ok(())
    }
}

/// Kiro's autopilot target: always Supervised (`"off"`) in this adapter —
/// writable runs still go through per-tool permission requests answered
/// by policy above, and there is no full-access signal in `RunRequest`.
fn kiro_autopilot_target(_writable: bool) -> &'static str {
    "off"
}

async fn apply_kiro_setup(
    sess: &mut AcpSession,
    model: Option<&str>,
    writable: bool,
) -> FlowResult<()> {
    // Model first (upstream writes it even before Kiro advertises the
    // option, and allows unlisted ids — Kiro fails the next prompt).
    if let Some(model) = model
        && model != "default"
    {
        sess.set_config_option("model", model, "setting Kiro model")
            .await?;
    }
    // Then the generic policy option: autopilot off, but only when Kiro
    // advertises it as a select not already at the target value.
    let target = kiro_autopilot_target(writable);
    let options = sess.config_snapshot();
    if let Some(option) = find_config_option(&options, "autopilot")
        && option.is_select
        && option.current_value.as_deref() != Some(target)
        && option.values.iter().any(|v| v == target)
    {
        match sess
            .set_config_option("autopilot", target, "setting Kiro autopilot")
            .await
        {
            Ok(()) => {}
            Err(FlowEnd::Failed(err)) if err.to_string().contains("-32602") => {
                tracing::warn!(error = %err, "Kiro rejected the autopilot value; continuing supervised");
            }
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FxChoice {
    backend: Option<String>,
    model: String,
}

fn fx_backend_id_from_source(source: Option<&str>) -> String {
    match source.map(str::trim).filter(|s| !s.is_empty()) {
        None => "gateway".to_string(),
        Some("Vercel AI Gateway") => "gateway".to_string(),
        Some("Codex subscription") => "codex".to_string(),
        Some("Grok subscription") => "grok".to_string(),
        Some(other) => other.to_string(),
    }
}

fn parse_fx_status_json(text: &str) -> Option<FxChoice> {
    let value: Value = serde_json::from_str(text).ok()?;
    let model = str_field(&value, "model")?.trim();
    if model.is_empty() {
        return None;
    }
    Some(FxChoice {
        backend: Some(fx_backend_id_from_source(str_field(&value, "model_source"))),
        model: model.to_string(),
    })
}

fn parse_fx_model_slug(slug: &str, backends: &[String]) -> FxChoice {
    match slug.find(':') {
        Some(sep) if sep > 0 && backends.iter().any(|b| b == &slug[..sep]) => FxChoice {
            backend: Some(slug[..sep].to_string()),
            model: slug[sep + 1..].to_string(),
        },
        _ => FxChoice {
            backend: None,
            model: slug.to_string(),
        },
    }
}

fn fx_mode_candidates(writable: bool) -> Vec<&'static str> {
    if writable {
        vec!["auto", "code", "ask"]
    } else {
        vec!["ask"]
    }
}

fn resolve_fx_mode(writable: bool, advertised: &[String]) -> std::result::Result<String, String> {
    let candidates = fx_mode_candidates(writable);
    if advertised.is_empty() {
        return Ok(candidates[0].to_string());
    }
    candidates
        .iter()
        .find(|candidate| advertised.iter().any(|a| a == *candidate))
        .map(|candidate| candidate.to_string())
        .ok_or_else(|| {
            format!(
                "fx cannot run in mode {:?}; it advertises {}",
                candidates[0],
                advertised.join(", ")
            )
        })
}

/// Probes `fx status --json` in `cwd` for the default backend+model fx
/// would start a session on there. Pure probe: never opens an ACP
/// session. Returns `None` on any failure.
async fn read_fx_default_choice(program: &str, cwd: &Path) -> Option<FxChoice> {
    let mut cmd = Command::new(program);
    cmd.args(["status", "--json"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let read = async {
        let mut buf = Vec::new();
        let _ = stdout.take(64 * 1024).read_to_end(&mut buf).await;
        buf
    };
    let collected = tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(10)) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            return None;
        }
        buf = read => buf,
    };
    let exited_ok = matches!(
        tokio::time::timeout(Duration::from_secs(2), child.wait()).await,
        Ok(Ok(status)) if status.success()
    );
    if !exited_ok {
        return None;
    }
    parse_fx_status_json(&String::from_utf8_lossy(&collected))
}

/// Best-effort restore of the original fx backend/model pair after a
/// failed model write following a backend switch (upstream behaviour).
async fn fx_rollback_backend(
    sess: &mut AcpSession,
    original_backend: Option<String>,
    original_model: Option<String>,
) {
    if let Some(backend) = original_backend {
        let _ = sess
            .set_config_option("provider", &backend, "rolling back fx backend")
            .await;
        if let Some(model) = original_model {
            let restored = sess.config_snapshot();
            let restored_current =
                find_config_option(&restored, "model").and_then(|o| o.current_value.clone());
            if restored_current.as_deref() != Some(model.as_str()) {
                let _ = sess
                    .set_config_option("model", &model, "rolling back fx model")
                    .await;
            }
        }
    }
}

async fn apply_fx_setup(
    sess: &mut AcpSession,
    program: &str,
    cwd: &Path,
    model: Option<&str>,
    writable: bool,
    setup_result: &Value,
) -> FlowResult<()> {
    // Mode first, and always written once: fx 0.0.13 reports its saved
    // mode but enforces its default until a client writes the mode, and
    // the naive current==target skip would never send that write.
    let options = sess.config_snapshot();
    let advertised = advertised_modes(setup_result, &options);
    let target_mode = resolve_fx_mode(writable, &advertised)
        .map_err(|message| FlowEnd::Failed(anyhow!("fx session mode setup failed: {message}")))?;
    let mode_config_id = find_mode_config_option(&options)
        .map(|option| option.id.clone())
        .unwrap_or_else(|| "mode".to_string());
    sess.set_config_option(&mode_config_id, &target_mode, "setting fx mode")
        .await?;

    // Model selection (backend switch first, with rollback on failure).
    let options = sess.config_snapshot();
    let provider_option = find_config_option(&options, "provider").filter(|o| o.is_select);
    let original_backend = provider_option.and_then(|o| o.current_value.clone());
    let original_model =
        find_config_option(&options, "model").and_then(|o| o.current_value.clone());
    let requested = model.unwrap_or_default().trim();
    let is_default = requested.is_empty() || requested == "default";
    let target: Option<FxChoice> = if is_default {
        read_fx_default_choice(program, cwd).await
    } else {
        Some(parse_fx_model_slug(
            requested,
            &provider_option
                .map(|option| option.values.clone())
                .unwrap_or_default(),
        ))
    };
    if let Some(target) = target {
        let changing_backend = match (&target.backend, &original_backend, provider_option) {
            (Some(backend), Some(current), Some(option)) => {
                backend != current && option.values.iter().any(|v| v == backend)
            }
            _ => false,
        };
        if changing_backend && let Some(backend) = target.backend.clone() {
            sess.set_config_option("provider", &backend, "setting fx backend")
                .await?;
        }
        let options = sess.config_snapshot();
        let model_option = find_config_option(&options, "model").filter(|o| o.is_select);
        let current_model = model_option.and_then(|o| o.current_value.clone());

        if current_model.as_deref() != Some(target.model.as_str()) {
            if is_default {
                match model_option {
                    Some(option) if option.values.contains(&target.model) => {}
                    _ => {
                        if changing_backend {
                            fx_rollback_backend(
                                sess,
                                original_backend.clone(),
                                original_model.clone(),
                            )
                            .await;
                        }
                        return Err(FlowEnd::Failed(anyhow!(
                            "fx session setup failed: the default fx model is unavailable on its configured backend"
                        )));
                    }
                }
            }
            if let Err(err) = sess
                .set_config_option("model", &target.model, "setting fx model")
                .await
            {
                let is_cancel = matches!(err, FlowEnd::Cancelled | FlowEnd::ReceiverClosed);
                if changing_backend && !is_cancel {
                    fx_rollback_backend(sess, original_backend.clone(), original_model.clone())
                        .await;
                }
                return Err(err);
            }
        }
    }

    // Effort default: threads without a stored effort start at medium,
    // when fx advertises it.
    let options = sess.config_snapshot();
    if let Some(option) = find_config_option(&options, "effort")
        && option.is_select
        && option.current_value.as_deref() != Some("medium")
        && option.values.iter().any(|v| v == "medium")
    {
        sess.set_config_option("effort", "medium", "setting fx effort")
            .await?;
    }
    Ok(())
}

async fn run_acp(
    kind: ProviderKind,
    program: &str,
    request: NormalizedRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let (flavor, args) = acp_spec(kind);
    let provider_id = flavor.provider_id();
    let cwd = canonical_cwd(&request.cwd).await;
    let spawned = spawn_child(program, &args, &request.cwd, EnvMods::Inherit, kind)?;
    let SpawnedChild {
        child,
        stdin,
        stdout,
        stderr,
    } = spawned;
    let (out_tx, writer_handle) = spawn_writer(stdin);
    let (internal_tx, internal_rx) = mpsc::unbounded_channel::<AcpInternal>();
    let suppress_replay = Arc::new(AtomicBool::new(false));
    let config_options: Arc<Mutex<Vec<ConfigOption>>> = Arc::new(Mutex::new(Vec::new()));
    let prompt_activity = Arc::new(AtomicBool::new(false));
    let reader_handle = tokio::spawn(run_acp_reader(
        stdout,
        AcpReaderContext {
            out_tx: out_tx.clone(),
            internal_tx,
            events: events.clone(),
            cancel: cancel.clone(),
            flavor,
            writable: request.writable,
            cwd: cwd.clone(),
            suppress_replay: suppress_replay.clone(),
            config_options: config_options.clone(),
            prompt_activity: prompt_activity.clone(),
        },
    ));
    let stderr_handle = {
        let sender = events.clone();
        tokio::spawn(drain_stderr(stderr, sender, provider_id))
    };

    let finish = |outcome: LoopOutcome| {
        finish_run(
            FinishParts {
                provider: provider_id,
                child,
                reader: reader_handle,
                writer: writer_handle,
                out_tx: out_tx.clone(),
                stderr: stderr_handle,
                events: events.clone(),
            },
            outcome,
        )
    };

    // A session shell so setup helpers can borrow uniformly; fields the
    // child/tasks above also need are cloned where required.
    let mut sess = AcpSession {
        out_tx: out_tx.clone(),
        internal_rx,
        next_id: 1,
        session_id: String::new(),
        config_options,
        cancel: cancel.clone(),
        flavor,
    };

    let outcome: LoopOutcome = match run_acp_phases(
        &mut sess,
        &request,
        &cwd,
        program,
        &suppress_replay,
        &prompt_activity,
        &events,
    )
    .await
    {
        Ok(()) => LoopOutcome::Completed,
        Err(FlowEnd::Cancelled) => LoopOutcome::Cancelled,
        Err(FlowEnd::ReceiverClosed) => LoopOutcome::ReceiverClosed,
        Err(FlowEnd::Failed(err)) => LoopOutcome::Failed(err),
    };
    finish(outcome).await
}

async fn run_acp_phases(
    sess: &mut AcpSession,
    request: &NormalizedRequest,
    cwd: &Path,
    program: &str,
    suppress_replay: &AtomicBool,
    prompt_activity: &AtomicBool,
    events: &Sender<AgentEvent>,
) -> FlowResult<()> {
    let flavor = sess.flavor;
    let provider_id = flavor.provider_id();
    // initialize
    let init_result = sess
        .request(
            "initialize",
            acp_initialize_params(flavor),
            INITIALIZE_TIMEOUT,
            "initializing ACP session",
        )
        .await?;
    match init_result.get("protocolVersion") {
        Some(Value::Number(n)) if n.as_u64() == Some(1) || n.as_i64() == Some(1) => {}
        Some(Value::String(s)) if s.trim() == "1" => {}
        Some(other) => {
            return Err(FlowEnd::Failed(anyhow!(
                "{provider_id} ACP agent negotiated unsupported protocolVersion {}; this client requires protocolVersion 1",
                truncate_chars(&other.to_string(), 100)
            )));
        }
        None => {
            tracing::warn!(
                provider = provider_id,
                "ACP agent initialize response has no protocolVersion; assuming v1"
            );
        }
    }
    let load_session_supported =
        init_result.pointer("/agentCapabilities/loadSession") == Some(&Value::Bool(true));

    // session setup
    let setup_result = if let Some(session_id) = request.session_id.as_deref() {
        if !load_session_supported {
            return Err(FlowEnd::Failed(anyhow!(
                "{provider_id} does not advertise agentCapabilities.loadSession, so session {session_id:?} cannot be resumed"
            )));
        }
        suppress_replay.store(true, Ordering::SeqCst);
        let result = sess
            .request(
                "session/load",
                acp_load_session_params(flavor, cwd, session_id),
                SESSION_SETUP_TIMEOUT,
                "loading ACP session",
            )
            .await;
        suppress_replay.store(false, Ordering::SeqCst);
        let result = result?;
        sess.session_id = session_id.to_string();
        if events
            .send(AgentEvent::Session(session_id.to_string()))
            .await
            .is_err()
        {
            return Err(FlowEnd::ReceiverClosed);
        }
        result
    } else {
        let result = sess
            .request(
                "session/new",
                acp_new_session_params(flavor, cwd),
                SESSION_SETUP_TIMEOUT,
                "creating ACP session",
            )
            .await?;
        let session_id = str_field(&result, "sessionId")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                FlowEnd::Failed(anyhow!("{provider_id} session/new returned no sessionId"))
            })?
            .to_string();
        sess.session_id = session_id.clone();
        if events.send(AgentEvent::Session(session_id)).await.is_err() {
            return Err(FlowEnd::ReceiverClosed);
        }
        result
    };
    sess.adopt_config_from_result(&setup_result);

    // flavour-specific session configuration
    match flavor {
        AcpFlavor::Kiro => {
            apply_kiro_setup(sess, request.model.as_deref(), request.writable).await?
        }
        AcpFlavor::Fx => {
            apply_fx_setup(
                sess,
                program,
                cwd,
                request.model.as_deref(),
                request.writable,
                &setup_result,
            )
            .await?
        }
        // Antigravity uses the generic ACP setup (model selection via
        // the session config options the agent advertises).
        AcpFlavor::Antigravity => {}
    }

    // prompt phase
    prompt_activity.store(false, Ordering::SeqCst);
    let prompt_id = sess.send_request(
        "session/prompt",
        acp_prompt_params(&sess.session_id, &request.prompt),
    );
    let mut cancel_sent = false;
    let mut cancel_deadline: Option<Instant> = None;
    loop {
        if sess.cancel.is_cancelled() {
            let now = Instant::now();
            let deadline = *cancel_deadline.get_or_insert(now + CANCEL_GRACE);
            if now >= deadline {
                return Err(FlowEnd::Cancelled);
            }
            if !cancel_sent {
                let may_send = match flavor {
                    AcpFlavor::Fx | AcpFlavor::Antigravity => true,
                    // Kiro can drop a cancel sent just after session/prompt
                    // before the turn starts; hold it until prompt
                    // activity shows or the hold bound passes.
                    AcpFlavor::Kiro => {
                        prompt_activity.load(Ordering::SeqCst)
                            || now
                                >= cancel_deadline.unwrap() - CANCEL_GRACE + KIRO_CANCEL_HOLD_BOUND
                    }
                };
                if may_send {
                    let _ = sess.out_tx.send(acp_cancel_notification(&sess.session_id));
                    cancel_sent = true;
                }
            }
        }
        tokio::select! {
            msg = sess.internal_rx.recv() => {
                match msg {
                    Some(AcpInternal::Response(frame)) => {
                        if !response_id_matches(&frame, &prompt_id.to_string()) {
                            continue;
                        }
                        let result = extract_rpc_result(&frame, provider_id, "session/prompt")?;
                        let stop_reason = str_field(&result, "stopReason").unwrap_or_default();
                        if stop_reason == "cancelled" && sess.cancel.is_cancelled() {
                            return Err(FlowEnd::Cancelled);
                        }
                        if stop_reason == "refusal" {
                            return Err(FlowEnd::Failed(anyhow!(
                                "{provider_id} refused the prompt"
                            )));
                        }
                        return Ok(());
                    }
                    Some(AcpInternal::Eof) | None => {
                        return Err(FlowEnd::Failed(anyhow!(
                            "{provider_id} transport closed during session/prompt"
                        )));
                    }
                    Some(AcpInternal::ReceiverClosed) => {
                        return Err(FlowEnd::ReceiverClosed);
                    }
                }
            }
            // Timed re-check so the cancel hold/grace bounds above are
            // enforced even when no further frames arrive. The arm must
            // stay enabled while not cancelled, or a pending recv would
            // never wake to notice cancellation.
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Muse MSP engine
// ---------------------------------------------------------------------------

/// `serve` argv by writability. Read-only runs disable shell and write
/// tools outright; writable runs trust the workspace (upstream's
/// non-read-only launch) but keep `promptUnmatched` approvals — the
/// sandbox is never disabled and approvals are never set to allow-all.
fn muse_serve_args(writable: bool) -> Vec<String> {
    if writable {
        vec!["serve".to_string(), "--trust-workspace".to_string()]
    } else {
        vec![
            "serve".to_string(),
            "--disable-shell".to_string(),
            "--disable-write".to_string(),
        ]
    }
}

fn muse_approval_mode() -> &'static str {
    "promptUnmatched"
}

fn muse_permission_profile() -> &'static str {
    ":ask-me"
}

fn muse_initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "workbench",
            "title": "Workbench",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": { "requestedCapabilities": [] },
    })
}

fn muse_session_start_params(
    session_id: &str,
    command_id: &str,
    workspace_root: &Path,
    model: Option<&str>,
) -> Value {
    let mut params = json!({
        "sessionId": session_id,
        "workspaceRoot": workspace_root.to_string_lossy(),
        "providerId": "meta",
        "approvalMode": muse_approval_mode(),
        "permissionProfile": muse_permission_profile(),
        "commandId": command_id,
    });
    if let Some(model) = model
        && model != "default"
    {
        params["modelId"] = json!(model);
    }
    params
}

fn muse_session_resume_params(session_id: &str, command_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "excludeItems": true,
        "permissionProfile": muse_permission_profile(),
        "commandId": command_id,
    })
}

fn muse_set_approval_mode_params(session_id: &str, command_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "mode": muse_approval_mode(),
        "commandId": command_id,
    })
}

fn muse_set_model_params(session_id: &str, command_id: &str, model_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "model": { "modelId": model_id, "providerId": "meta" },
        "commandId": command_id,
    })
}

fn muse_turn_start_params(
    session_id: &str,
    command_id: &str,
    prompt: &str,
    workspace_root: &Path,
) -> Value {
    json!({
        "sessionId": session_id,
        "input": [{ "type": "text", "text": prompt }],
        "displayText": prompt,
        "workspaceRoots": [workspace_root.to_string_lossy()],
        "ifBusy": "queue",
        "commandId": command_id,
    })
}

fn muse_turn_interrupt_params(session_id: &str, turn_id: &str, command_id: &str) -> Value {
    json!({
        "sessionId": session_id,
        "turnId": turn_id,
        "commandId": command_id,
    })
}

fn muse_approval_decide_params(
    session_id: &str,
    command_id: &str,
    approval: &Value,
    choice_id: &str,
) -> Value {
    json!({
        "sessionId": session_id,
        "approvalId": str_field(approval, "approvalId").unwrap_or_default(),
        "requirementId": approval.get("currentRequirementId").cloned().unwrap_or(Value::Null),
        "choiceId": choice_id,
        "commandId": command_id,
    })
}

/// Picks the choice for an automatic decision. Allow picks a plain
/// `approved` choice (once-scoped first); persistent amendments are
/// never picked. Deny picks `denied` (once-scoped first), falling back
/// to `abort` (shell approvals offer abort instead of denied).
fn pick_muse_choice(choices: &[Value], allow: bool) -> Option<String> {
    let rank = |choice: &Value| -> (u32, u32) {
        let scope_rank = match str_field(choice, "scope").unwrap_or_default() {
            "once" => 0,
            "session" => 1,
            _ => 2,
        };
        (scope_rank, 0)
    };
    let best = |decision: &str| -> Option<String> {
        choices
            .iter()
            .filter(|choice| str_field(choice, "decision") == Some(decision))
            .min_by_key(|choice| rank(choice))
            .and_then(|choice| str_field(choice, "choiceId"))
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    };
    if allow {
        best("approved")
    } else {
        best("denied").or_else(|| best("abort"))
    }
}

/// Whether an approval subject may be auto-allowed: file-access under
/// the workspace (reads always; writes only when writable). Shell,
/// network and unknown subjects are always denied in this adapter.
fn muse_subject_allows(subject: &Value, writable: bool, cwd: &Path) -> bool {
    if str_field(subject, "kind") != Some("fileAccess") {
        return false;
    }
    let Some(path) = str_field(subject, "path") else {
        return false;
    };
    if !path_is_under_cwd(Path::new(path), cwd) {
        return false;
    }
    str_field(subject, "access") == Some("read") || writable
}

fn muse_approval_subject_label(approval: &Value) -> String {
    let subject = approval.get("subject").cloned().unwrap_or(Value::Null);
    let detail = str_field(&subject, "command")
        .or_else(|| str_field(&subject, "path"))
        .or_else(|| str_field(&subject, "target"))
        .or_else(|| str_field(&subject, "host"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let tool = str_field(approval, "toolName").unwrap_or("tool");
    if detail.is_empty() {
        tool.to_string()
    } else {
        format!("{tool}: {}", truncate_chars(&detail, 200))
    }
}

/// Mints a UUIDv7-shaped id (time-ordered) without extra dependencies:
/// millisecond timestamp, random version/variant bits from time, pid and
/// an atomic counter.
fn mint_uuid_v7() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mut state = (ms ^ (nanos.rotate_left(21)) ^ ((std::process::id() as u64) << 32) ^ count)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut next_u64 = move || {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };
    let hi = next_u64();
    let lo = next_u64();
    let time_hi = (ms >> 16) as u32;
    let time_mid = (ms & 0xFFFF) as u16;
    let ver_rand_a = 0x7000u16 | (hi & 0x0FFF) as u16;
    let var_rand_b = 0x8000u16 | ((lo >> 48) & 0x3FFF) as u16;
    let rand_b_low = lo & 0xFFFF_FFFF_FFFF;
    format!("{time_hi:08x}-{time_mid:04x}-{ver_rand_a:04x}-{var_rand_b:04x}-{rand_b_low:012x}")
}

// -- Muse reader task -----------------------------------------------------------

#[derive(Debug)]
enum MuseInternal {
    Response(Value),
    TurnCompleted {
        turn_id: String,
        terminal: String,
        error: Option<String>,
        usage_status: Option<String>,
    },
    TransportError(String),
    Eof,
    ReceiverClosed,
}

impl InternalFrame for MuseInternal {
    fn classify(&self) -> FrameClass<'_> {
        match self {
            MuseInternal::Response(frame) => FrameClass::Response(frame),
            MuseInternal::TransportError(message) => FrameClass::Bail(message.clone()),
            MuseInternal::Eof => FrameClass::Eof,
            MuseInternal::ReceiverClosed => FrameClass::ReceiverClosed,
            MuseInternal::TurnCompleted { .. } => FrameClass::Ignore,
        }
    }
}

struct MuseReaderContext {
    out_tx: UnboundedSender<Value>,
    internal_tx: UnboundedSender<MuseInternal>,
    events: Sender<AgentEvent>,
    writable: bool,
    cwd: PathBuf,
    expected_session: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct MuseReaderState {
    revisions: HashMap<String, i64>,
    emitted_text: HashMap<String, String>,
    thinking_summaries: HashMap<String, Vec<String>>,
    decided_approvals: HashSet<String>,
    asked_user_inputs: HashSet<String>,
    next_rpc_id: u64,
}

async fn muse_send_event(
    events: &Sender<AgentEvent>,
    internal_tx: &UnboundedSender<MuseInternal>,
    event: AgentEvent,
) -> bool {
    if events.send(event).await.is_err() {
        let _ = internal_tx.send(MuseInternal::ReceiverClosed);
        false
    } else {
        true
    }
}

fn muse_tool_summary(item: &Value) -> String {
    let args = str_field(item, "args").unwrap_or_default();
    let parsed: Option<Value> = serde_json::from_str(args).ok();
    match parsed {
        Some(value) => summarize_tool_input(&value),
        None => truncate_chars(args.trim(), 240),
    }
}

fn muse_item_tool_line(item: &Value, phase: &str) -> String {
    let tool = str_field(item, "tool")
        .or_else(|| str_field(item, "kind"))
        .unwrap_or("tool");
    let mut line = describe_tool(tool, &muse_tool_summary(item));
    if phase == "completed" {
        if let Some(status) = str_field(item, "status")
            && !status.trim().is_empty()
        {
            line.push_str(&format!(" [{}]", truncate_chars(status.trim(), 50)));
        }
        if let Some(code) = item.get("exitCode").and_then(|v| v.as_i64()) {
            line.push_str(&format!(" (exit {code})"));
        }
    }
    truncate_chars(&line, 900)
}

async fn muse_handle_item(
    state: &mut MuseReaderState,
    method: &str,
    item: &Value,
    events: &Sender<AgentEvent>,
    internal_tx: &UnboundedSender<MuseInternal>,
) -> bool {
    let Some(item_id) = str_field(item, "itemId") else {
        return true;
    };
    let revision = item.get("revision").and_then(|v| v.as_i64()).unwrap_or(0);
    if revision > 0 {
        let seen = state.revisions.get(item_id).copied().unwrap_or(0);
        if revision <= seen {
            return true;
        }
        state.revisions.insert(item_id.to_string(), revision);
    }
    let kind = str_field(item, "kind").unwrap_or_default();
    let status = str_field(item, "status").unwrap_or_default();
    match kind {
        "agentMessage" => {
            let full = str_field(item, "text").unwrap_or_default();
            if !full.is_empty() {
                let emitted = state.emitted_text.entry(item_id.to_string()).or_default();
                if let Some(suffix) = full.strip_prefix(emitted.as_str()) {
                    if !suffix.is_empty() && suffix.len() <= full.len() {
                        let suffix = suffix.to_string();
                        emitted.push_str(&suffix);
                        if !muse_send_event(events, internal_tx, AgentEvent::Delta(suffix)).await {
                            return false;
                        }
                    }
                } else if emitted.is_empty() && method == "item/completed" {
                    state
                        .emitted_text
                        .insert(item_id.to_string(), full.to_string());
                    if !muse_send_event(events, internal_tx, AgentEvent::Text(full.to_string()))
                        .await
                    {
                        return false;
                    }
                }
            }
            if method == "item/completed" {
                state.emitted_text.remove(item_id);
            }
            true
        }
        "reasoning" => {
            if method == "item/completed" {
                let mut parts: Vec<String> = Vec::new();
                if let Some(Value::Array(summary)) = item.get("summary") {
                    for entry in summary {
                        if let Some(text) = entry.as_str()
                            && !text.trim().is_empty()
                        {
                            parts.push(text.trim().to_string());
                        }
                    }
                }
                if parts.is_empty()
                    && let Some(buffered) = state.thinking_summaries.remove(item_id)
                {
                    parts = buffered
                        .into_iter()
                        .filter(|text| !text.trim().is_empty())
                        .collect();
                }
                if let Some(text) = str_field(item, "text")
                    && !text.trim().is_empty()
                    && parts.is_empty()
                {
                    parts.push(text.trim().to_string());
                }
                if !parts.is_empty()
                    && !muse_send_event(
                        events,
                        internal_tx,
                        AgentEvent::Status(format!(
                            "thinking: {}",
                            truncate_chars(&parts.join("\n"), 1_000)
                        )),
                    )
                    .await
                {
                    return false;
                }
            }
            true
        }
        "toolCall" => {
            if method == "item/started" {
                muse_send_event(
                    events,
                    internal_tx,
                    AgentEvent::Tool(muse_item_tool_line(item, "started")),
                )
                .await
            } else if method == "item/completed" {
                muse_send_event(
                    events,
                    internal_tx,
                    AgentEvent::Tool(muse_item_tool_line(item, "completed")),
                )
                .await
            } else {
                true
            }
        }
        "userMessage" | "reminderChild" => true,
        _ => {
            if method == "item/completed" && status == "failed" {
                let message = str_field(item, "failureReason")
                    .or_else(|| str_field(item, "reason"))
                    .unwrap_or("item failed");
                return muse_send_event(
                    events,
                    internal_tx,
                    AgentEvent::Status(format!("error: {}", truncate_chars(message.trim(), 500))),
                )
                .await;
            }
            true
        }
    }
}

async fn run_muse_reader(stdout: ChildStdout, context: MuseReaderContext) {
    let MuseReaderContext {
        out_tx,
        internal_tx,
        events,
        writable,
        cwd,
        expected_session,
    } = context;
    let mut reader = BoundedLineReader::new(stdout, MAX_STDOUT_LINE_BYTES);
    let mut state = MuseReaderState {
        next_rpc_id: 1_000_000,
        ..MuseReaderState::default()
    };
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading Muse stdout failed");
                let _ = internal_tx.send(MuseInternal::Eof);
                return;
            }
        };
        match outcome {
            LineOutcome::Eof => {
                let _ = internal_tx.send(MuseInternal::Eof);
                return;
            }
            LineOutcome::Oversized => {
                tracing::warn!("discarded oversized Muse stdout line");
                if !muse_send_event(
                    &events,
                    &internal_tx,
                    AgentEvent::Status("Muse stdout: oversized line discarded".to_string()),
                )
                .await
                {
                    return;
                }
            }
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let value: Value = match serde_json::from_str(trimmed) {
                    Ok(value @ Value::Object(_)) => value,
                    _ => {
                        tracing::debug!(
                            line = %truncate_chars(trimmed, 200),
                            "non-JSON Muse stdout line",
                        );
                        if !muse_send_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Status(truncate_chars(trimmed, 1_000)),
                        )
                        .await
                        {
                            return;
                        }
                        continue;
                    }
                };

                match value.get("method") {
                    Some(Value::String(method)) => {
                        let method = method.clone();
                        let params = value.get("params").cloned().unwrap_or(Value::Null);
                        if value.get("id").is_some() {
                            // Server -> client request. Approvals and user
                            // questions are acked here; the decision is made
                            // on the matching notification below.
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let response =
                                if method == "approval/request" || method == "userInput/request" {
                                    jsonrpc_response_frame(&id, json!({}))
                                } else {
                                    jsonrpc_error_frame(
                                        &id,
                                        -32601,
                                        format!(
                                            "Unsupported Muse server request: {}",
                                            truncate_chars(&method, 200)
                                        ),
                                    )
                                };
                            if out_tx.send(response).is_err() {
                                let _ = internal_tx.send(MuseInternal::Eof);
                                return;
                            }
                            continue;
                        }

                        // Notifications may carry a session id; drop frames
                        // for other sessions once ours is known (usage is
                        // account-wide and always dropped here).
                        let expected = expected_session.lock().ok().and_then(|guard| guard.clone());
                        if let Some(expected_id) = expected.as_deref()
                            && let Some(frame_session) = str_field(&params, "sessionId")
                            && frame_session != expected_id
                        {
                            continue;
                        }

                        match method.as_str() {
                            "view/gap" => {
                                let _ = internal_tx.send(MuseInternal::TransportError(
                                    "Muse delivery gap requires session recovery".to_string(),
                                ));
                                return;
                            }
                            "item/started" | "item/updated" | "item/completed" => {
                                if let Some(item) = params.get("item") {
                                    let item = item.clone();
                                    if !muse_handle_item(
                                        &mut state,
                                        &method,
                                        &item,
                                        &events,
                                        &internal_tx,
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                            "item/delta" => {
                                let item_id = str_field(&params, "itemId").unwrap_or_default();
                                let field = str_field(&params, "field").unwrap_or("text");
                                let delta = str_field(&params, "delta").unwrap_or_default();
                                if delta.is_empty() || item_id.is_empty() {
                                    continue;
                                }
                                if field == "text" {
                                    state
                                        .emitted_text
                                        .entry(item_id.to_string())
                                        .or_default()
                                        .push_str(delta);
                                    if !muse_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Delta(delta.to_string()),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                } else if let Some(index) = field
                                    .strip_prefix("summary.")
                                    .and_then(|i| i.parse::<usize>().ok())
                                {
                                    let summaries = state
                                        .thinking_summaries
                                        .entry(item_id.to_string())
                                        .or_default();
                                    if summaries.len() <= index {
                                        summaries.resize(index + 1, String::new());
                                    }
                                    summaries[index].push_str(delta);
                                }
                                // visibleOutput/output deltas surface on the
                                // completed tool item instead of streaming.
                            }
                            "turn/completed" => {
                                let turn_id =
                                    str_field(&params, "turnId").unwrap_or_default().to_string();
                                let terminal = str_field(&params, "terminal")
                                    .unwrap_or_default()
                                    .to_string();
                                let error = params
                                    .pointer("/error/message")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .or_else(|| str_field(&params, "reason").map(str::to_string));
                                let usage_status = params.get("usage").map(|usage| {
                                    let input = usage
                                        .get("inputTokens")
                                        .and_then(json_u64)
                                        .unwrap_or_default();
                                    let output = usage
                                        .get("outputTokens")
                                        .and_then(json_u64)
                                        .unwrap_or_default();
                                    format!(
                                        "turn completed ({input} input / {output} output tokens)"
                                    )
                                });
                                let _ = internal_tx.send(MuseInternal::TurnCompleted {
                                    turn_id,
                                    terminal,
                                    error,
                                    usage_status,
                                });
                            }
                            "approval/requested" | "approval/updated" => {
                                let approval_id =
                                    str_field(&params, "approvalId").unwrap_or_default();
                                if approval_id.is_empty()
                                    || state.decided_approvals.contains(approval_id)
                                {
                                    continue;
                                }
                                state.decided_approvals.insert(approval_id.to_string());
                                let subject = params.get("subject").cloned().unwrap_or(Value::Null);
                                let allow = muse_subject_allows(&subject, writable, &cwd);
                                let choices: &[Value] = params
                                    .get("availableChoices")
                                    .and_then(Value::as_array)
                                    .map(Vec::as_slice)
                                    .unwrap_or(&[]);
                                let label = muse_approval_subject_label(&params);
                                let (choice_id, verdict) = match pick_muse_choice(choices, allow) {
                                    Some(choice) if allow => (Some(choice), "allowed once"),
                                    Some(choice) => (Some(choice), "denied"),
                                    None if allow => (None, "denied"),
                                    None => (None, "denied"),
                                };
                                if !muse_send_event(
                                    &events,
                                    &internal_tx,
                                    AgentEvent::Status(format!("approval {verdict}: {label}")),
                                )
                                .await
                                {
                                    return;
                                }
                                if let Some(choice_id) = choice_id {
                                    let rpc_id = state.next_rpc_id;
                                    state.next_rpc_id += 1;
                                    let session_id = str_field(&params, "sessionId")
                                        .unwrap_or_default()
                                        .to_string();
                                    let command_id = mint_uuid_v7();
                                    let frame = jsonrpc_request_frame(
                                        rpc_id,
                                        "approval/decide",
                                        muse_approval_decide_params(
                                            &session_id,
                                            &command_id,
                                            &params,
                                            &choice_id,
                                        ),
                                    );
                                    if out_tx.send(frame).is_err() {
                                        let _ = internal_tx.send(MuseInternal::Eof);
                                        return;
                                    }
                                }
                            }
                            "userInput/requested" => {
                                let id = str_field(&params, "userInputId").unwrap_or_default();
                                let Some(session) = str_field(&params, "sessionId") else {
                                    continue;
                                };
                                if id.is_empty() || !state.asked_user_inputs.insert(id.to_string())
                                {
                                    continue;
                                }
                                let rpc_id = state.next_rpc_id;
                                state.next_rpc_id += 1;
                                let frame = jsonrpc_request_frame(
                                    rpc_id,
                                    "userInput/cancel",
                                    json!({
                                        "sessionId": session,
                                        "userInputId": id,
                                        "commandId": mint_uuid_v7(),
                                        "reason": "This Workbench adapter runs without interactive questions.",
                                    }),
                                );
                                if out_tx.send(frame).is_err() {
                                    let _ = internal_tx.send(MuseInternal::Eof);
                                    return;
                                }
                                if !muse_send_event(&events, &internal_tx, AgentEvent::Status(
                                    "Skipped a Muse question because this adapter runs without interactive input.".into(),
                                )).await {
                                    return;
                                }
                            }
                            "session/todoListChanged" => {
                                if let Some(text) = format_plan_entries(params.get("items"))
                                    && !muse_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Status(text),
                                    )
                                    .await
                                {
                                    return;
                                }
                            }
                            "session/contextUsage" => {
                                let used = params.get("usedTokens").and_then(json_u64);
                                let window = params.get("windowTokens").and_then(json_u64);
                                if let (Some(used), Some(window)) = (used, window)
                                    && !muse_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Status(format!(
                                            "context usage: {used}/{window} tokens"
                                        )),
                                    )
                                    .await
                                {
                                    return;
                                }
                            }
                            "turn/retryScheduled" | "turn/modelRetryScheduled" => {
                                let attempt = params.get("attempt").and_then(json_u64).unwrap_or(1);
                                let max_attempts = params
                                    .get("maxAttempts")
                                    .and_then(json_u64)
                                    .unwrap_or(attempt);
                                let reason = str_field(&params, "reason")
                                    .or_else(|| str_field(&params, "errorKind"))
                                    .unwrap_or_default();
                                let text = if reason.is_empty() {
                                    format!("retrying ({attempt}/{max_attempts})")
                                } else {
                                    format!(
                                        "retrying ({attempt}/{max_attempts}): {}",
                                        truncate_chars(reason, 300)
                                    )
                                };
                                if !muse_send_event(&events, &internal_tx, AgentEvent::Status(text))
                                    .await
                                {
                                    return;
                                }
                            }
                            // session/started, session/statusChanged,
                            // session/branchChanged, turn/started,
                            // usage/changed, approval/resolved, ... carry
                            // no additional user-visible output here.
                            _ => {}
                        }
                    }
                    Some(_) => {
                        if value.get("id").is_some() {
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let response = jsonrpc_error_frame(
                                &id,
                                -32600,
                                "invalid request: method must be a string".to_string(),
                            );
                            if out_tx.send(response).is_err() {
                                let _ = internal_tx.send(MuseInternal::Eof);
                                return;
                            }
                        }
                    }
                    None => {
                        if value.get("id").is_some() {
                            let _ = internal_tx.send(MuseInternal::Response(value));
                        }
                    }
                }
            }
        }
    }
}

struct MuseSession {
    out_tx: UnboundedSender<Value>,
    internal_rx: UnboundedReceiver<MuseInternal>,
    next_id: u64,
    session_id: String,
    current_model: Option<String>,
    cancel: CancellationToken,
}

impl MuseSession {
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let _ = self.out_tx.send(jsonrpc_request_frame(id, method, params));
        id
    }

    fn send_notification(&self, method: &str) {
        let _ = self.out_tx.send(jsonrpc_notification_frame(method, None));
    }

    async fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        phase: &str,
    ) -> FlowResult<Value> {
        let id = self.send_request(method, params);
        let frame = await_frame(
            &mut self.internal_rx,
            &id.to_string(),
            timeout,
            &self.cancel,
            phase,
        )
        .await?;
        extract_rpc_result(&frame, "muse", method)
    }
}

async fn run_muse(
    program: &str,
    request: NormalizedRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let provider_id = "muse";
    let cwd = canonical_cwd(&request.cwd).await;
    let workspace_root = cwd.clone();
    let args = muse_serve_args(request.writable);
    let spawned = spawn_child(
        program,
        &args,
        &request.cwd,
        EnvMods::Muse,
        ProviderKind::Muse,
    )?;
    let SpawnedChild {
        child,
        stdin,
        stdout,
        stderr,
    } = spawned;
    let (out_tx, writer_handle) = spawn_writer(stdin);
    let (internal_tx, internal_rx) = mpsc::unbounded_channel::<MuseInternal>();
    let expected_session: Arc<Mutex<Option<String>>> =
        Arc::new(Mutex::new(request.session_id.clone()));
    let reader_handle = tokio::spawn(run_muse_reader(
        stdout,
        MuseReaderContext {
            out_tx: out_tx.clone(),
            internal_tx,
            events: events.clone(),
            writable: request.writable,
            cwd: cwd.clone(),
            expected_session: expected_session.clone(),
        },
    ));
    let stderr_handle = {
        let sender = events.clone();
        tokio::spawn(drain_stderr(stderr, sender, provider_id))
    };

    let mut sess = MuseSession {
        out_tx: out_tx.clone(),
        internal_rx,
        next_id: 1,
        session_id: String::new(),
        current_model: None,
        cancel: cancel.clone(),
    };

    let outcome = match run_muse_phases(
        &mut sess,
        &request,
        &cwd,
        &workspace_root,
        &expected_session,
        &events,
    )
    .await
    {
        Ok(()) => LoopOutcome::Completed,
        Err(FlowEnd::Cancelled) => LoopOutcome::Cancelled,
        Err(FlowEnd::ReceiverClosed) => LoopOutcome::ReceiverClosed,
        Err(FlowEnd::Failed(err)) => LoopOutcome::Failed(err),
    };
    finish_run(
        FinishParts {
            provider: provider_id,
            child,
            reader: reader_handle,
            writer: writer_handle,
            out_tx,
            stderr: stderr_handle,
            events,
        },
        outcome,
    )
    .await
}

async fn run_muse_phases(
    sess: &mut MuseSession,
    request: &NormalizedRequest,
    _cwd: &Path,
    workspace_root: &Path,
    expected_session: &Arc<Mutex<Option<String>>>,
    events: &Sender<AgentEvent>,
) -> FlowResult<()> {
    // initialize (the SDK handshake: 20 s upstream; use the shared bound)
    let init_result = sess
        .request(
            "initialize",
            muse_initialize_params(),
            Duration::from_secs(20),
            "initializing Muse session",
        )
        .await?;
    let schema_version = init_result.pointer("/schema/version").and_then(json_u64);
    if schema_version != Some(1) {
        return Err(FlowEnd::Failed(anyhow!(
            "Muse SDK returned an unsupported protocol envelope version"
        )));
    }
    sess.send_notification("initialized");

    // session start or resume
    let resume_id = request.session_id.clone();
    let session_result = if let Some(session_id) = resume_id.as_deref() {
        sess.session_id = session_id.to_string();
        let command_id = mint_uuid_v7();
        let result = sess
            .request(
                "session/resume",
                muse_session_resume_params(session_id, &command_id),
                SESSION_SETUP_TIMEOUT,
                "resuming Muse session",
            )
            .await?;
        let command_id = mint_uuid_v7();
        sess.request(
            "session/setApprovalMode",
            muse_set_approval_mode_params(session_id, &command_id),
            REQUEST_TIMEOUT,
            "setting Muse approval mode",
        )
        .await?;
        result
    } else {
        let session_id = mint_uuid_v7();
        sess.session_id = session_id.clone();
        if let Ok(mut guard) = expected_session.lock() {
            *guard = Some(session_id.clone());
        }
        let command_id = mint_uuid_v7();
        sess.request(
            "session/start",
            muse_session_start_params(
                &session_id,
                &command_id,
                workspace_root,
                request.model.as_deref(),
            ),
            SESSION_SETUP_TIMEOUT,
            "starting Muse session",
        )
        .await?
    };
    let returned_session_id = session_result
        .pointer("/session/sessionId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if returned_session_id != sess.session_id {
        return Err(FlowEnd::Failed(anyhow!(
            "Muse returned a different session identity"
        )));
    }
    if session_result.pointer("/history/noneReason")
        == Some(&Value::String("projectionUnavailable".to_string()))
    {
        return Err(FlowEnd::Failed(anyhow!(
            "Muse cannot stream this session because its live view is unavailable"
        )));
    }
    sess.current_model = session_result
        .pointer("/session/modelId")
        .and_then(Value::as_str)
        .map(str::to_string);
    if events
        .send(AgentEvent::Session(sess.session_id.clone()))
        .await
        .is_err()
    {
        return Err(FlowEnd::ReceiverClosed);
    }

    // model switch on resume (fresh sessions pass modelId at start)
    if let Some(model) = request.model.as_deref()
        && model != "default"
        && sess.current_model.as_deref() != Some(model)
    {
        let command_id = mint_uuid_v7();
        sess.request(
            "session/setModel",
            muse_set_model_params(&sess.session_id, &command_id, model),
            REQUEST_TIMEOUT,
            "setting Muse model",
        )
        .await?;
        sess.current_model = Some(model.to_string());
    }

    // turn start: the commandId is the turn id Muse admits.
    let turn_id = mint_uuid_v7();
    let start_result = sess
        .request(
            "turn/start",
            muse_turn_start_params(&sess.session_id, &turn_id, &request.prompt, workspace_root),
            REQUEST_TIMEOUT,
            "starting Muse turn",
        )
        .await?;
    let admitted_turn = str_field(&start_result, "turnId").unwrap_or_default();
    if admitted_turn != turn_id {
        return Err(FlowEnd::Failed(anyhow!(
            "Muse admitted the turn under an unexpected identity"
        )));
    }

    // wait for turn/completed
    let mut interrupt_sent = false;
    let mut cancel_deadline: Option<Instant> = None;
    loop {
        if sess.cancel.is_cancelled() {
            let now = Instant::now();
            let deadline = *cancel_deadline.get_or_insert(now + CANCEL_GRACE);
            if now >= deadline {
                return Err(FlowEnd::Cancelled);
            }
            if !interrupt_sent {
                interrupt_sent = true;
                let command_id = mint_uuid_v7();
                sess.send_request(
                    "turn/interrupt",
                    muse_turn_interrupt_params(&sess.session_id, &turn_id, &command_id),
                );
            }
        }
        tokio::select! {
            msg = sess.internal_rx.recv() => {
                match msg {
                    Some(MuseInternal::TurnCompleted { turn_id: completed_id, terminal, error, usage_status }) => {
                        if completed_id != turn_id {
                            continue;
                        }
                        if let Some(usage) = usage_status
                            && terminal == "completed"
                            && events.send(AgentEvent::Status(usage)).await.is_err()
                        {
                            return Err(FlowEnd::ReceiverClosed);
                        }
                        return match terminal.as_str() {
                            "completed" => Ok(()),
                            "cancelled" => Err(FlowEnd::Cancelled),
                            other => Err(FlowEnd::Failed(anyhow!(
                                "Muse turn failed ({other}){}",
                                error
                                    .map(|message| format!(": {}", truncate_chars(&message, 500)))
                                    .unwrap_or_default()
                            ))),
                        };
                    }
                    Some(MuseInternal::TransportError(message)) => {
                        return Err(FlowEnd::Failed(anyhow!("{message}")));
                    }
                    Some(MuseInternal::Eof) | None => {
                        return Err(FlowEnd::Failed(anyhow!(
                            "muse transport closed during turn"
                        )));
                    }
                    Some(MuseInternal::ReceiverClosed) => {
                        return Err(FlowEnd::ReceiverClosed);
                    }
                    Some(MuseInternal::Response(_)) => {
                        // turn/interrupt ack and any other fire-and-forget
                        // command responses need no action.
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Pi RPC engine
// ---------------------------------------------------------------------------

fn pi_launch_args(session_id: Option<&str>, writable: bool) -> Vec<String> {
    let mut args = vec!["--mode".to_string(), "rpc".to_string()];
    if !writable {
        args.extend(["--no-extensions", "--tools", "read,grep,find,ls"].map(String::from));
    }
    if let Some(session) = session_id {
        args.push("--session".to_string());
        args.push(session.to_string());
    }
    args
}

fn resolve_pi_model_slug(slug: &str, reported_models: Option<&Value>) -> Option<(String, String)> {
    if let Some(Value::Array(models)) = reported_models {
        for model in models {
            let provider = str_field(model, "provider");
            let model_id = str_field(model, "id");
            if let (Some(provider), Some(model_id)) = (provider, model_id)
                && format!("{provider}/{model_id}") == slug
            {
                return Some((provider.to_string(), model_id.to_string()));
            }
        }
    }
    let separator = slug.find('/')?;
    if separator == 0 || separator == slug.len() - 1 {
        return None;
    }
    Some((
        slug[..separator].to_string(),
        slug[separator + 1..].to_string(),
    ))
}

fn summarize_pi_error(error: Option<&Value>) -> String {
    match error {
        None | Some(Value::Null) => "unknown error".to_string(),
        Some(Value::String(text)) => truncate_chars(text, 500),
        Some(other) => truncate_chars(&other.to_string(), 500),
    }
}

#[derive(Debug)]
enum PiInternal {
    Response(Value),
    AgentStarted,
    Settled { aborted: bool },
    Eof,
    ReceiverClosed,
}

impl InternalFrame for PiInternal {
    fn classify(&self) -> FrameClass<'_> {
        match self {
            PiInternal::Response(frame) => FrameClass::Response(frame),
            PiInternal::AgentStarted => FrameClass::Ignore,
            // Settled frames are handled by the prompt loop from the raw
            // stream; during setup/probe requests they are simply not the
            // awaited response.
            PiInternal::Settled { .. } => FrameClass::Ignore,
            PiInternal::Eof => FrameClass::Eof,
            PiInternal::ReceiverClosed => FrameClass::ReceiverClosed,
        }
    }
}

struct PiReaderContext {
    out_tx: UnboundedSender<Value>,
    internal_tx: UnboundedSender<PiInternal>,
    events: Sender<AgentEvent>,
    terminal_error: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct PiReaderState {
    thinking_buffers: HashMap<i64, String>,
    text_seen_this_message: bool,
}

async fn pi_send_event(
    events: &Sender<AgentEvent>,
    internal_tx: &UnboundedSender<PiInternal>,
    event: AgentEvent,
) -> bool {
    if events.send(event).await.is_err() {
        let _ = internal_tx.send(PiInternal::ReceiverClosed);
        false
    } else {
        true
    }
}

fn pi_tool_result_text(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        Value::Object(_) => match result.get("content") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter_map(|block| match block {
                    Value::String(text) => Some(text.clone()),
                    _ => str_field(block, "text").map(str::to_string),
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

async fn pi_flush_thinking(
    state: &mut PiReaderState,
    events: &Sender<AgentEvent>,
    internal_tx: &UnboundedSender<PiInternal>,
) -> bool {
    let buffers: Vec<String> = state
        .thinking_buffers
        .drain()
        .map(|(_, text)| text)
        .filter(|text| !text.trim().is_empty())
        .collect();
    for text in buffers {
        if !pi_send_event(
            events,
            internal_tx,
            AgentEvent::Status(format!("thinking: {}", truncate_chars(text.trim(), 1_000))),
        )
        .await
        {
            return false;
        }
    }
    true
}

async fn run_pi_reader(stdout: ChildStdout, context: PiReaderContext) {
    let PiReaderContext {
        out_tx,
        internal_tx,
        events,
        terminal_error,
    } = context;
    let mut reader = BoundedLineReader::new(stdout, MAX_PI_LINE_BYTES);
    let mut state = PiReaderState::default();
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading pi stdout failed");
                let _ = internal_tx.send(PiInternal::Eof);
                return;
            }
        };
        match outcome {
            LineOutcome::Eof => {
                let _ = internal_tx.send(PiInternal::Eof);
                return;
            }
            LineOutcome::Oversized => {
                tracing::warn!("discarded oversized pi stdout record");
            }
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let value: Value = match serde_json::from_str(trimmed) {
                    Ok(value @ Value::Object(_)) => value,
                    _ => {
                        tracing::debug!(
                            line_length = trimmed.len(),
                            "dropping non-JSON pi stdout line",
                        );
                        continue;
                    }
                };
                match str_field(&value, "type").unwrap_or_default() {
                    "response" => {
                        let _ = internal_tx.send(PiInternal::Response(value));
                    }
                    "agent_start" => {
                        let _ = internal_tx.send(PiInternal::AgentStarted);
                    }
                    "agent_settled" => {
                        if !pi_flush_thinking(&mut state, &events, &internal_tx).await {
                            return;
                        }
                        let aborted = value.get("aborted") == Some(&Value::Bool(true));
                        let _ = internal_tx.send(PiInternal::Settled { aborted });
                    }
                    "message_start" => {
                        if value.pointer("/message/role")
                            == Some(&Value::String("assistant".to_string()))
                        {
                            state.text_seen_this_message = false;
                        }
                    }
                    "message_update" => {
                        let delta = value
                            .get("assistantMessageEvent")
                            .cloned()
                            .unwrap_or(Value::Null);
                        let content_index = delta
                            .get("contentIndex")
                            .and_then(|v| v.as_i64())
                            .unwrap_or(0);
                        match str_field(&delta, "type").unwrap_or_default() {
                            "text_delta" => {
                                let text = str_field(&delta, "delta").unwrap_or_default();
                                if !text.is_empty() {
                                    state.text_seen_this_message = true;
                                    if !pi_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Delta(text.to_string()),
                                    )
                                    .await
                                    {
                                        return;
                                    }
                                }
                            }
                            "thinking_delta" => {
                                let text = str_field(&delta, "delta").unwrap_or_default();
                                state
                                    .thinking_buffers
                                    .entry(content_index)
                                    .or_default()
                                    .push_str(text);
                            }
                            "thinking_start" | "text_start" => {
                                if str_field(&delta, "type") == Some("thinking_start") {
                                    state.thinking_buffers.insert(content_index, String::new());
                                }
                            }
                            "thinking_end" => {
                                let buffered = state
                                    .thinking_buffers
                                    .remove(&content_index)
                                    .unwrap_or_default();
                                let text = if buffered.is_empty() {
                                    str_field(&delta, "content").unwrap_or_default().to_string()
                                } else {
                                    buffered
                                };
                                if !text.trim().is_empty()
                                    && !pi_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Status(format!(
                                            "thinking: {}",
                                            truncate_chars(text.trim(), 1_000)
                                        )),
                                    )
                                    .await
                                {
                                    return;
                                }
                            }
                            _ => {}
                        }
                    }
                    "message_end" => {
                        let message = value.get("message").cloned().unwrap_or(Value::Null);
                        if str_field(&message, "role") != Some("assistant") {
                            continue;
                        }
                        let stop_reason = str_field(&message, "stopReason").unwrap_or_default();
                        if stop_reason == "error" {
                            let message_text = str_field(&message, "errorMessage")
                                .unwrap_or("pi reported a model error")
                                .to_string();
                            if let Ok(mut guard) = terminal_error.lock()
                                && guard.is_none()
                            {
                                *guard = Some(message_text);
                            }
                            continue;
                        }
                        if !state.text_seen_this_message
                            && let Some(Value::Array(blocks)) = message.get("content")
                        {
                            let text: Vec<String> = blocks
                                .iter()
                                .filter(|block| str_field(block, "type") == Some("text"))
                                .filter_map(|block| str_field(block, "text"))
                                .map(str::to_string)
                                .filter(|t| !t.is_empty())
                                .collect();
                            let joined = text.join("");
                            if !joined.is_empty()
                                && !pi_send_event(&events, &internal_tx, AgentEvent::Text(joined))
                                    .await
                            {
                                return;
                            }
                        }
                        state.text_seen_this_message = false;
                    }
                    "tool_execution_start" => {
                        let name = str_field(&value, "toolName").unwrap_or("tool");
                        let summary = value
                            .get("args")
                            .map(summarize_tool_input)
                            .unwrap_or_default();
                        if !pi_send_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Tool(describe_tool(name, &summary)),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    "tool_execution_end" => {
                        let name = str_field(&value, "toolName").unwrap_or("tool");
                        let result_text = value
                            .get("result")
                            .map(pi_tool_result_text)
                            .unwrap_or_default();
                        let mut line =
                            describe_tool(name, &truncate_chars(result_text.trim(), 240));
                        if value.get("isError") == Some(&Value::Bool(true)) {
                            line.push_str(" (error)");
                        }
                        if !pi_send_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Tool(truncate_chars(&line, 900)),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    "tool_execution_update" => {
                        // Streaming partials (incl. bash output tails) are
                        // not surfaced; start/end carry the call.
                    }
                    "extension_ui_request" => {
                        let method = str_field(&value, "method").unwrap_or_default();
                        let request_id = str_field(&value, "id").map(str::to_string);
                        match method {
                            "notify" => {
                                let message = str_field(&value, "message").unwrap_or_default();
                                if !message.trim().is_empty()
                                    && !pi_send_event(
                                        &events,
                                        &internal_tx,
                                        AgentEvent::Status(truncate_chars(message.trim(), 1_000)),
                                    )
                                    .await
                                {
                                    return;
                                }
                            }
                            "confirm" => {
                                // Never auto-confirm: this declines tool
                                // confirmation and project-trust dialogs
                                // alike, keeping trust user-owned.
                                if let Some(request_id) = request_id {
                                    let _ = out_tx.send(json!({
                                        "type": "extension_ui_response",
                                        "id": request_id,
                                        "confirmed": false,
                                    }));
                                }
                            }
                            "select" | "input" | "editor" => {
                                if let Some(request_id) = request_id {
                                    let _ = out_tx.send(json!({
                                        "type": "extension_ui_response",
                                        "id": request_id,
                                        "cancelled": true,
                                    }));
                                }
                                tracing::debug!(
                                    method,
                                    "cancelled pi extension UI request (no interactive user in this adapter)"
                                );
                            }
                            _ => {
                                tracing::debug!(method, "ignoring pi extension UI update");
                            }
                        }
                    }
                    "extension_error" => {
                        let detail = str_field(&value, "error").unwrap_or_default();
                        let text = if detail.trim().is_empty() {
                            "extension error".to_string()
                        } else {
                            format!("extension error: {}", truncate_chars(detail.trim(), 500))
                        };
                        if !pi_send_event(&events, &internal_tx, AgentEvent::Status(text)).await {
                            return;
                        }
                    }
                    "auto_retry_start" => {
                        let attempt = value.get("attempt").and_then(json_u64).unwrap_or(1);
                        let max_attempts = value
                            .get("maxAttempts")
                            .and_then(json_u64)
                            .unwrap_or(attempt);
                        if !pi_send_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Status(format!("retrying ({attempt}/{max_attempts})")),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    "auto_retry_end" => {
                        if value.get("success") != Some(&Value::Bool(true)) {
                            let message = str_field(&value, "finalError")
                                .unwrap_or("pi auto-retry failed")
                                .to_string();
                            if let Ok(mut guard) = terminal_error.lock()
                                && guard.is_none()
                            {
                                *guard = Some(message);
                            }
                        }
                    }
                    "compaction_start" => {
                        if !pi_send_event(
                            &events,
                            &internal_tx,
                            AgentEvent::Status("compaction started".to_string()),
                        )
                        .await
                        {
                            return;
                        }
                    }
                    "compaction_end" => {
                        let result = value.get("result");
                        let aborted = value.get("aborted") == Some(&Value::Bool(true));
                        let text = if aborted {
                            "compaction cancelled".to_string()
                        } else if result.is_some() && !result.unwrap().is_null() {
                            "compaction completed".to_string()
                        } else {
                            let message = str_field(&value, "errorMessage")
                                .unwrap_or("pi context compaction failed");
                            format!("compaction failed: {}", truncate_chars(message, 500))
                        };
                        if !pi_send_event(&events, &internal_tx, AgentEvent::Status(text)).await {
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

struct PiSession {
    out_tx: UnboundedSender<Value>,
    internal_rx: UnboundedReceiver<PiInternal>,
    next_seq: u64,
    cancel: CancellationToken,
}

impl PiSession {
    fn next_id(&mut self) -> String {
        let id = format!("t3-{}", self.next_seq);
        self.next_seq += 1;
        id
    }

    fn send_record(&self, record: Value) {
        let _ = self.out_tx.send(record);
    }

    async fn request(
        &mut self,
        mut record: Value,
        timeout: Duration,
        phase: &str,
    ) -> FlowResult<Value> {
        let id = self.next_id();
        record["id"] = json!(id);
        let command = str_field(&record, "type").unwrap_or("request").to_string();
        self.send_record(record);
        let frame = await_frame(&mut self.internal_rx, &id, timeout, &self.cancel, phase).await?;
        if frame.get("success") != Some(&Value::Bool(true)) {
            return Err(FlowEnd::Failed(anyhow!(
                "pi {command} failed: {}",
                summarize_pi_error(frame.get("error"))
            )));
        }
        Ok(frame.get("data").cloned().unwrap_or(Value::Null))
    }
}

async fn run_pi(
    program: &str,
    request: NormalizedRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let provider_id = "pi";
    let args = pi_launch_args(request.session_id.as_deref(), request.writable);
    let spawned = spawn_child(
        program,
        &args,
        &request.cwd,
        EnvMods::Inherit,
        ProviderKind::Pi,
    )?;
    let SpawnedChild {
        child,
        stdin,
        stdout,
        stderr,
    } = spawned;
    let (out_tx, writer_handle) = spawn_writer(stdin);
    let (internal_tx, internal_rx) = mpsc::unbounded_channel::<PiInternal>();
    let terminal_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let reader_handle = tokio::spawn(run_pi_reader(
        stdout,
        PiReaderContext {
            out_tx: out_tx.clone(),
            internal_tx,
            events: events.clone(),
            terminal_error: terminal_error.clone(),
        },
    ));
    let stderr_handle = {
        let sender = events.clone();
        tokio::spawn(drain_stderr(stderr, sender, provider_id))
    };

    let mut sess = PiSession {
        out_tx: out_tx.clone(),
        internal_rx,
        next_seq: 0,
        cancel: cancel.clone(),
    };

    let outcome = match run_pi_phases(&mut sess, &request, &events, &terminal_error).await {
        Ok(()) => LoopOutcome::Completed,
        Err(FlowEnd::Cancelled) => LoopOutcome::Cancelled,
        Err(FlowEnd::ReceiverClosed) => LoopOutcome::ReceiverClosed,
        Err(FlowEnd::Failed(err)) => LoopOutcome::Failed(err),
    };
    finish_run(
        FinishParts {
            provider: provider_id,
            child,
            reader: reader_handle,
            writer: writer_handle,
            out_tx,
            stderr: stderr_handle,
            events,
        },
        outcome,
    )
    .await
}

fn pi_terminal_error(terminal_error: &Arc<Mutex<Option<String>>>) -> Option<String> {
    terminal_error.lock().ok().and_then(|guard| guard.clone())
}

async fn pi_get_state(sess: &mut PiSession, timeout: Duration) -> FlowResult<Value> {
    sess.request(json!({ "type": "get_state" }), timeout, "reading pi state")
        .await
}

async fn run_pi_phases(
    sess: &mut PiSession,
    request: &NormalizedRequest,
    events: &Sender<AgentEvent>,
    terminal_error: &Arc<Mutex<Option<String>>>,
) -> FlowResult<()> {
    // Session identity: the persisted session file Pi reports.
    let state = pi_get_state(sess, PI_STATE_TIMEOUT).await?;
    let session_file = str_field(&state, "sessionFile")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| FlowEnd::Failed(anyhow!("pi get_state returned no persisted sessionFile")))?
        .to_string();
    if request.session_id.as_deref() != Some(session_file.as_str())
        && events
            .send(AgentEvent::Session(session_file.clone()))
            .await
            .is_err()
    {
        return Err(FlowEnd::ReceiverClosed);
    }

    // Model selection.
    if let Some(model) = request.model.as_deref()
        && model != "default"
    {
        let reported = sess
            .request(
                json!({ "type": "get_available_models" }),
                REQUEST_TIMEOUT,
                "listing pi models",
            )
            .await
            .ok();
        let (provider, model_id) =
            resolve_pi_model_slug(model, reported.as_ref()).ok_or_else(|| {
                FlowEnd::Failed(anyhow!("pi model '{model}' must use provider/model format"))
            })?;
        sess.request(
            json!({
                "type": "set_model",
                "provider": provider,
                "modelId": model_id,
            }),
            REQUEST_TIMEOUT,
            "setting pi model",
        )
        .await?;
    }

    // Prompt (fire-and-forget; its ack arrives on the internal stream).
    let prompt_id = sess.next_id();
    sess.send_record(json!({
        "type": "prompt",
        "message": request.prompt,
        "streamingBehavior": "steer",
        "id": prompt_id,
    }));

    // Completion wait: agent_settled, with a settle probe for
    // command-only prompts acked `handled` that never start the agent.
    let mut saw_agent_start = false;
    let mut abort_sent = false;
    let mut cancel_deadline: Option<Instant> = None;
    let mut handled_grace_deadline: Option<Instant> = None;
    loop {
        if sess.cancel.is_cancelled() {
            let now = Instant::now();
            let deadline = *cancel_deadline.get_or_insert(now + CANCEL_GRACE);
            if now >= deadline {
                return Err(FlowEnd::Cancelled);
            }
            if !abort_sent {
                abort_sent = true;
                let abort_id = sess.next_id();
                sess.send_record(json!({ "type": "abort", "id": abort_id }));
            }
        }
        if let Some(deadline) = handled_grace_deadline
            && !saw_agent_start
            && Instant::now() >= deadline
        {
            // Command-only prompt: probe until Pi reports idle.
            handled_grace_deadline = None;
            match pi_probe_idle(sess, terminal_error).await {
                Ok(true) => break,
                Ok(false) => {
                    // Streaming after all; fall back to the settled wait.
                }
                Err(FlowEnd::Cancelled) => return Err(FlowEnd::Cancelled),
                Err(FlowEnd::ReceiverClosed) => return Err(FlowEnd::ReceiverClosed),
                Err(FlowEnd::Failed(err)) => return Err(FlowEnd::Failed(err)),
            }
            continue;
        }
        tokio::select! {
            msg = sess.internal_rx.recv() => {
                match msg {
                    Some(PiInternal::AgentStarted) => {
                        saw_agent_start = true;
                        handled_grace_deadline = None;
                    }
                    Some(PiInternal::Settled { aborted }) => {
                        if let Some(error) = pi_terminal_error(terminal_error) {
                            return Err(FlowEnd::Failed(anyhow!(
                                "pi reported an error: {}",
                                truncate_chars(&error, 1_000)
                            )));
                        }
                        if aborted && !sess.cancel.is_cancelled() {
                            return Err(FlowEnd::Cancelled);
                        }
                        break;
                    }
                    Some(PiInternal::Response(frame)) => {
                        if !response_id_matches(&frame, &prompt_id) {
                            continue;
                        }
                        if frame.get("success") != Some(&Value::Bool(true)) {
                            return Err(FlowEnd::Failed(anyhow!(
                                "pi rejected the prompt: {}",
                                summarize_pi_error(frame.get("error"))
                            )));
                        }
                        let disposition = frame
                            .pointer("/data/disposition")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if disposition == "handled" && !saw_agent_start {
                            handled_grace_deadline =
                                Some(Instant::now() + Duration::from_millis(750));
                        }
                    }
                    Some(PiInternal::Eof) | None => {
                        return Err(FlowEnd::Failed(anyhow!(
                            "pi process closed stdout during the turn"
                        )));
                    }
                    Some(PiInternal::ReceiverClosed) => {
                        return Err(FlowEnd::ReceiverClosed);
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }

    if sess.cancel.is_cancelled() {
        return Err(FlowEnd::Cancelled);
    }

    // Adopt a session file an extension may have moved us to.
    if let Ok(state) = pi_get_state(sess, Duration::from_secs(5)).await
        && let Some(file) = str_field(&state, "sessionFile")
        && !file.trim().is_empty()
        && file != session_file
        && events
            .send(AgentEvent::Session(file.to_string()))
            .await
            .is_err()
    {
        return Err(FlowEnd::ReceiverClosed);
    }
    if let Some(error) = pi_terminal_error(terminal_error) {
        return Err(FlowEnd::Failed(anyhow!(
            "pi reported an error: {}",
            truncate_chars(&error, 1_000)
        )));
    }
    Ok(())
}

/// Settle probe for command-only prompts: polls `get_state` until Pi
/// reports it is neither streaming nor compacting with nothing pending
/// (bounded attempts), mirroring upstream's settle check.
async fn pi_probe_idle(
    sess: &mut PiSession,
    terminal_error: &Arc<Mutex<Option<String>>>,
) -> FlowResult<bool> {
    for _ in 0..10 {
        if sess.cancel.is_cancelled() {
            return Err(FlowEnd::Cancelled);
        }
        let state = pi_get_state(sess, Duration::from_secs(5)).await?;
        let streaming = state.get("isStreaming") == Some(&Value::Bool(true));
        let compacting = state.get("isCompacting") == Some(&Value::Bool(true));
        let pending = state
            .get("pendingMessageCount")
            .and_then(json_u64)
            .unwrap_or(0);
        if !streaming && !compacting && pending == 0 {
            if let Some(error) = pi_terminal_error(terminal_error) {
                return Err(FlowEnd::Failed(anyhow!(
                    "pi reported an error: {}",
                    truncate_chars(&error, 1_000)
                )));
            }
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(provider: &str, prompt: &str) -> RunRequest {
        RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: provider.to_string(),
            model: None,
            cwd: PathBuf::from("/tmp"),
            prompt: prompt.to_string(),
            session_id: None,
            writable: false,
            full_access: false,
            mcp_servers: Vec::new(),
        }
    }

    // -- providers(), naming, argv builders (pure) -------------------------

    #[test]
    fn providers_list_extra_clis_in_order() {
        let providers = providers();
        let expected = [
            ("pi", "Pi", "pi"),
            ("kiro", "Kiro", "kiro-cli"),
            ("muse", "Muse Code", "muse"),
            ("fx", "fx", "fx"),
            ("antigravity", "Google Antigravity", "antigravity-acp"),
        ];
        assert_eq!(providers.len(), expected.len());
        for (info, (id, label, command)) in providers.iter().zip(expected) {
            assert_eq!(info.id, id);
            assert_eq!(info.label, label);
            assert_eq!(info.command, command);
            assert!(
                info.available == command_available(&resolve_program(parse_provider(id).unwrap()))
            );
        }
    }

    #[test]
    fn provider_aliases_normalize() {
        assert_eq!(parse_provider("Pi").unwrap(), ProviderKind::Pi);
        assert_eq!(parse_provider(" pi ").unwrap(), ProviderKind::Pi);
        assert_eq!(parse_provider("kiro").unwrap(), ProviderKind::Kiro);
        assert_eq!(parse_provider("Kiro CLI").unwrap(), ProviderKind::Kiro);
        assert_eq!(parse_provider("kiro-cli").unwrap(), ProviderKind::Kiro);
        assert_eq!(parse_provider("muse").unwrap(), ProviderKind::Muse);
        assert_eq!(parse_provider("Muse Code").unwrap(), ProviderKind::Muse);
        assert_eq!(parse_provider("muse_code").unwrap(), ProviderKind::Muse);
        assert_eq!(parse_provider("fx").unwrap(), ProviderKind::Fx);
        assert_eq!(parse_provider("FX").unwrap(), ProviderKind::Fx);
        assert_eq!(
            parse_provider("antigravity").unwrap(),
            ProviderKind::Antigravity
        );
        assert_eq!(
            parse_provider("antigravity-acp").unwrap(),
            ProviderKind::Antigravity
        );
        let err = parse_provider("gemini").unwrap_err().to_string();
        assert!(err.contains("pi, kiro, muse, fx, antigravity"), "{err}");
    }

    #[test]
    fn binary_override_precedence_is_pure() {
        assert_eq!(
            pick_program("pi", Some(" /opt/pi "), Some("ignored")),
            "/opt/pi"
        );
        assert_eq!(pick_program("pi", Some("  "), Some("fallback")), "fallback");
        assert_eq!(pick_program("pi", None, None), "pi");
        assert_eq!(pick_program("kiro-cli", Some(""), None), "kiro-cli");
    }

    #[test]
    fn launch_args_match_upstream_and_never_grant_trust_or_bypass() {
        assert_eq!(pi_launch_args(None, true), ["--mode", "rpc"]);
        assert_eq!(
            pi_launch_args(Some("/tmp/sessions/a.jsonl"), true),
            ["--mode", "rpc", "--session", "/tmp/sessions/a.jsonl"]
        );
        assert_eq!(
            pi_launch_args(None, false),
            [
                "--mode",
                "rpc",
                "--no-extensions",
                "--tools",
                "read,grep,find,ls"
            ]
        );
        assert!(
            !pi_launch_args(Some("/tmp/a.jsonl"), false)
                .iter()
                .any(|arg| arg == "--approve" || arg == "-a")
        );

        assert_eq!(
            acp_spec(ProviderKind::Kiro).1,
            ["acp", "--agent-engine=v3", "--auth-method=cli"]
        );
        assert_eq!(acp_spec(ProviderKind::Fx).1, ["acp"]);

        assert_eq!(muse_serve_args(true), ["serve", "--trust-workspace"]);
        assert_eq!(
            muse_serve_args(false),
            ["serve", "--disable-shell", "--disable-write"]
        );
        for writable in [true, false] {
            assert!(
                !muse_serve_args(writable)
                    .iter()
                    .any(|arg| arg == "--disable-sandbox")
            );
        }
        assert_eq!(muse_approval_mode(), "promptUnmatched");
        assert_eq!(kiro_autopilot_target(true), "off");
        assert_eq!(kiro_autopilot_target(false), "off");
    }

    #[test]
    fn acp_request_builders_carry_flavour_specifics() {
        let cwd = Path::new("/work/proj");
        let init = acp_initialize_params(AcpFlavor::Kiro);
        assert_eq!(init["protocolVersion"], 1);
        assert_eq!(
            init.pointer("/clientCapabilities/_meta/kiro/hooks/enabled"),
            Some(&json!(true))
        );
        assert_eq!(
            init.pointer("/clientCapabilities/_meta/kiro/hooks/v2"),
            Some(&json!(true))
        );
        let fx_init = acp_initialize_params(AcpFlavor::Fx);
        assert!(fx_init.pointer("/clientCapabilities/_meta").is_none());

        let fx_new = acp_new_session_params(AcpFlavor::Fx, cwd);
        assert_eq!(fx_new["_meta"]["fx"]["profileMcpServers"], true);
        assert_eq!(fx_new["cwd"], "/work/proj");
        let kiro_new = acp_new_session_params(AcpFlavor::Kiro, cwd);
        assert!(kiro_new.get("_meta").is_none());

        let load = acp_load_session_params(AcpFlavor::Fx, cwd, "sess-1");
        assert_eq!(load["sessionId"], "sess-1");
        assert_eq!(load["_meta"]["fx"]["profileMcpServers"], true);
    }

    #[test]
    fn muse_builders_match_transcript_shapes() {
        let start =
            muse_session_start_params("sess-1", "cmd-1", Path::new("/work/proj"), Some("muse-x"));
        assert_eq!(start["sessionId"], "sess-1");
        assert_eq!(start["providerId"], "meta");
        assert_eq!(start["approvalMode"], "promptUnmatched");
        assert_eq!(start["permissionProfile"], ":ask-me");
        assert_eq!(start["modelId"], "muse-x");
        assert_eq!(start["commandId"], "cmd-1");

        let default_start =
            muse_session_start_params("sess-1", "cmd-1", Path::new("/work/proj"), Some("default"));
        assert!(default_start.get("modelId").is_none());

        let resume = muse_session_resume_params("sess-9", "cmd-2");
        assert_eq!(resume["excludeItems"], true);
        assert_eq!(resume["sessionId"], "sess-9");

        let turn = muse_turn_start_params("sess-1", "turn-1", "hello", Path::new("/work"));
        assert_eq!(turn["commandId"], "turn-1");
        assert_eq!(turn["input"][0]["text"], "hello");
        assert_eq!(turn["workspaceRoots"][0], "/work");
        assert_eq!(turn["ifBusy"], "queue");
    }

    #[test]
    fn pi_model_slug_resolution() {
        let reported = json!([
            {"provider": "openai", "id": "gpt/x"},
            {"provider": "anthropic", "id": "claude-x"}
        ]);
        // Both parts contain slashes: the reported pair wins over splitting.
        assert_eq!(
            resolve_pi_model_slug("openai/gpt/x", Some(&reported)),
            Some(("openai".to_string(), "gpt/x".to_string()))
        );
        assert_eq!(
            resolve_pi_model_slug("anthropic/claude-x", Some(&reported)),
            Some(("anthropic".to_string(), "claude-x".to_string()))
        );
        // Unreported slug falls back to the first separator.
        assert_eq!(
            resolve_pi_model_slug("custom/some/model", Some(&reported)),
            Some(("custom".to_string(), "some/model".to_string()))
        );
        assert_eq!(resolve_pi_model_slug("noslash", None), None);
        assert_eq!(resolve_pi_model_slug("/x", None), None);
        assert_eq!(resolve_pi_model_slug("x/", None), None);
    }

    #[test]
    fn fx_mode_model_and_status_parsing() {
        assert_eq!(
            resolve_fx_mode(true, &["ask".into(), "auto".into()]).unwrap(),
            "auto"
        );
        assert_eq!(
            resolve_fx_mode(true, &["ask".into(), "code".into()]).unwrap(),
            "code"
        );
        // fx 0.0.13 only advertises ask: writable falls back to ask
        // rather than failing or escalating to full-access.
        assert_eq!(resolve_fx_mode(true, &["ask".into()]).unwrap(), "ask");
        assert_eq!(resolve_fx_mode(false, &["ask".into()]).unwrap(), "ask");
        assert!(resolve_fx_mode(false, &["auto".into()]).is_err());
        assert_eq!(resolve_fx_mode(true, &[]).unwrap(), "auto");
        assert_eq!(resolve_fx_mode(false, &[]).unwrap(), "ask");

        let backends = vec!["gateway".to_string(), "codex".to_string()];
        assert_eq!(
            parse_fx_model_slug("codex:gpt-5", &backends),
            FxChoice {
                backend: Some("codex".to_string()),
                model: "gpt-5".to_string()
            }
        );
        assert_eq!(
            parse_fx_model_slug("plain-model", &backends),
            FxChoice {
                backend: None,
                model: "plain-model".to_string()
            }
        );
        // Unknown prefix stays part of the model id.
        assert_eq!(parse_fx_model_slug("other:m", &backends).model, "other:m");

        assert_eq!(
            parse_fx_status_json(r#"{"model":"fx-def-model","model_source":"Vercel AI Gateway"}"#),
            Some(FxChoice {
                backend: Some("gateway".to_string()),
                model: "fx-def-model".to_string()
            })
        );
        assert_eq!(
            parse_fx_status_json(r#"{"model":"m1"}"#).unwrap().backend,
            Some("gateway".to_string())
        );
        assert_eq!(
            parse_fx_status_json(r#"{"model":"m1","model_source":"Codex subscription"}"#)
                .unwrap()
                .backend,
            Some("codex".to_string())
        );
        assert_eq!(parse_fx_status_json("{}"), None);
        assert_eq!(parse_fx_status_json("not json"), None);
    }

    #[test]
    fn config_option_parsing_flattens_groups() {
        let value = json!([
            {
                "id": "model",
                "type": "select",
                "category": "model",
                "currentValue": "a",
                "options": [
                    {"value": "a"},
                    {"name": "Group", "options": [{"value": "b"}, {"value": "c"}]}
                ]
            },
            {"id": "flag", "type": "boolean", "currentValue": true}
        ]);
        let parsed = parse_config_options(Some(&value));
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].values, ["a", "b", "c"]);
        assert_eq!(parsed[0].current_value.as_deref(), Some("a"));
        assert!(!parsed[1].is_select);
        assert_eq!(parsed[1].current_value, None);
    }

    #[test]
    fn uuid_v7_shape_and_uniqueness() {
        let first = mint_uuid_v7();
        let second = mint_uuid_v7();
        assert_ne!(first, second);
        let parts: Vec<&str> = first.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts[0].len(), 8);
        assert!(parts[2].starts_with('7'), "{first}");
        assert!(
            matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')),
            "{first}"
        );
    }

    #[test]
    fn muse_env_stripping_is_case_insensitive() {
        let keys = ["PATH", "META_API_KEY", "Meta_Api_Key", "OTHER"];
        assert_eq!(
            muse_env_keys_to_remove(keys.into_iter()),
            ["META_API_KEY", "Meta_Api_Key"]
        );
    }

    // -- permission policy (pure) -------------------------------------------

    fn permission_params(tool: Value, options: Value) -> Value {
        json!({ "toolCall": tool, "options": options })
    }

    fn standard_options() -> Value {
        json!([
            {"optionId": "once", "kind": "allow_once", "name": "Allow once"},
            {"optionId": "always", "kind": "allow_always", "name": "Always allow"},
            {"optionId": "deny", "kind": "reject_once", "name": "Deny"}
        ])
    }

    #[test]
    fn acp_permission_policy_allows_local_once_never_always() {
        let cwd = Path::new("/work/proj");
        // Local edit, writable, allow_once offered -> allow once.
        let params = permission_params(
            json!({"toolCallId": "t1", "kind": "edit", "title": "edit a.rs",
                   "locations": [{"path": "/work/proj/src/a.rs"}]}),
            standard_options(),
        );
        let (outcome, _event) = acp_permission_outcome(AcpFlavor::Kiro, &params, true, cwd, false);
        assert_eq!(outcome["optionId"], "once");

        // Same edit when read-only -> denied.
        let (outcome, _event) = acp_permission_outcome(AcpFlavor::Kiro, &params, false, cwd, false);
        assert_eq!(outcome["optionId"], "deny");

        // Execute kind is denied even when writable.
        let exec_params = permission_params(
            json!({"toolCallId": "t2", "kind": "execute", "title": "run tests"}),
            standard_options(),
        );
        let (outcome, _event) =
            acp_permission_outcome(AcpFlavor::Fx, &exec_params, true, cwd, false);
        assert_eq!(outcome["optionId"], "deny");

        // Edit outside the workspace is denied even when writable.
        let outside_params = permission_params(
            json!({"toolCallId": "t3", "kind": "edit", "title": "edit",
                   "locations": [{"path": "/etc/passwd"}]}),
            standard_options(),
        );
        let (outcome, _event) =
            acp_permission_outcome(AcpFlavor::Kiro, &outside_params, true, cwd, false);
        assert_eq!(outcome["optionId"], "deny");

        // Without allow_once, allow_always is never picked.
        let no_once = json!([
            {"optionId": "always", "kind": "allow_always"},
            {"optionId": "deny", "kind": "reject_once"}
        ]);
        let params = permission_params(
            json!({"toolCallId": "t4", "kind": "read", "title": "read a.rs",
                   "locations": [{"path": "src/a.rs"}]}),
            no_once,
        );
        let (outcome, _event) = acp_permission_outcome(AcpFlavor::Fx, &params, true, cwd, false);
        assert_eq!(outcome["optionId"], "deny");
    }

    #[test]
    fn kiro_turn_approval_policy_uses_file_list() {
        let cwd = Path::new("/work/proj");
        let params = json!({
            "toolCall": {"toolCallId": "t9", "title": "Review changes"},
            "options": standard_options(),
            "_meta": {"kiro": {"type": "turn_approval", "files": [
                "file:///work/proj/src/a.rs", "/work/proj/src/b.rs"
            ]}}
        });
        let (outcome, event) = acp_permission_outcome(AcpFlavor::Kiro, &params, true, cwd, false);
        assert_eq!(outcome["optionId"], "once");
        assert!(event.is_some());
        let (outcome, _event) = acp_permission_outcome(AcpFlavor::Kiro, &params, false, cwd, false);
        assert_eq!(outcome["optionId"], "deny");

        let outside = json!({
            "toolCall": {"toolCallId": "t9", "title": "Review changes"},
            "options": standard_options(),
            "_meta": {"kiro": {"type": "turn_approval", "files": ["/etc/hosts"]}}
        });
        let (outcome, _event) = acp_permission_outcome(AcpFlavor::Kiro, &outside, true, cwd, false);
        assert_eq!(outcome["optionId"], "deny");
    }

    #[test]
    fn muse_approval_choice_and_subject_policy() {
        let choices = json!([
            {"choiceId": "allow_once", "decision": "approved", "scope": "once"},
            {"choiceId": "allow_always_ws", "decision": "approvedPolicyAmendment", "scope": "localPersistent"},
            {"choiceId": "abort", "decision": "abort", "scope": "once"}
        ]);
        let choices = choices.as_array().unwrap();
        assert_eq!(
            pick_muse_choice(choices, true).as_deref(),
            Some("allow_once")
        );
        // Denied falls back to abort when no denied choice exists.
        assert_eq!(pick_muse_choice(choices, false).as_deref(), Some("abort"));

        let with_denied = json!([
            {"choiceId": "nope", "decision": "denied", "scope": "once"},
            {"choiceId": "abort", "decision": "abort", "scope": "once"}
        ]);
        assert_eq!(
            pick_muse_choice(with_denied.as_array().unwrap(), false).as_deref(),
            Some("nope")
        );
        // Policy amendments are never an allow pick.
        let amendments_only = json!([
            {"choiceId": "persist", "decision": "approvedPolicyAmendment", "scope": "session"}
        ]);
        assert_eq!(
            pick_muse_choice(amendments_only.as_array().unwrap(), true),
            None
        );

        let cwd = Path::new("/work/proj");
        let read = json!({"kind": "fileAccess", "access": "read", "path": "/work/proj/a.rs"});
        let write = json!({"kind": "fileAccess", "access": "write", "path": "/work/proj/a.rs"});
        let shell = json!({"kind": "shell", "command": "touch x"});
        let outside = json!({"kind": "fileAccess", "access": "read", "path": "/etc/passwd"});
        assert!(muse_subject_allows(&read, false, cwd));
        assert!(!muse_subject_allows(&write, false, cwd));
        assert!(muse_subject_allows(&write, true, cwd));
        assert!(!muse_subject_allows(&shell, true, cwd));
        assert!(!muse_subject_allows(&outside, true, cwd));
    }

    // -- validation via run() (no spawn) -------------------------------------

    #[tokio::test]
    async fn run_validates_before_spawning() {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run_with_program(req("gemini", "hi"), tx, CancellationToken::new(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown provider"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run_with_program(req("pi", "   "), tx, CancellationToken::new(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("prompt must not be empty"), "{err}");

        let mut flagged = req("pi", "hi");
        flagged.model = Some("--approve".to_string());
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run_with_program(flagged, tx, CancellationToken::new(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid model"), "{err}");

        let mut missing_cwd = req("fx", "hi");
        missing_cwd.cwd = PathBuf::from("/no/such/workbench-extra-test-dir");
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run_with_program(missing_cwd, tx, CancellationToken::new(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    // -- stub-binary integration tests (mock local CLIs, no live models) -----

    #[cfg(unix)]
    fn write_stub(dir: &Path, name: &str, code: &str, record: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = code.replace("__RECORD__", &record.display().to_string());
        let path = dir.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn read_records(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[cfg(unix)]
    async fn collect_run(
        request: RunRequest,
        program: PathBuf,
    ) -> (std::result::Result<(), String>, Vec<AgentEvent>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let program = program.display().to_string();
        let handle = tokio::spawn(async move {
            run_with_program(request, tx, CancellationToken::new(), Some(program)).await
        });
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(25), rx.recv()).await {
                Ok(Some(event)) => events.push(event),
                Ok(None) => break,
                Err(_) => {
                    handle.abort();
                    panic!("timed out collecting provider events: {events:?}");
                }
            }
        }
        let result = handle.await.unwrap().map_err(|err| err.to_string());
        (result, events)
    }

    const PI_STUB: &str = r#"#!/usr/bin/env python3
import sys, json, os
RECORD = "__RECORD__"
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def rec(obj):
    with open(RECORD, "a") as fh:
        fh.write(json.dumps(obj) + "\n")
session_file = os.path.join(os.getcwd(), "pi-session.jsonl")
while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    rec(msg)
    t = msg.get("type")
    mid = msg.get("id")
    if t == "get_state":
        send({"type": "response", "id": mid, "command": "get_state", "success": True,
              "data": {"sessionFile": session_file, "model": {"provider": "p", "id": "m"},
                       "isStreaming": False, "isCompacting": False, "pendingMessageCount": 0}})
    elif t == "get_available_models":
        send({"type": "response", "id": mid, "command": "get_available_models", "success": True,
              "data": {"models": [{"provider": "anthropic", "id": "claude-x"}]}})
    elif t == "set_model":
        send({"type": "response", "id": mid, "command": "set_model", "success": True,
              "data": {"provider": msg.get("provider"), "id": msg.get("modelId")}})
    elif t == "prompt":
        if "COMPACTONLY" in str(msg.get("message", "")):
            send({"type": "response", "id": mid, "command": "prompt", "success": True,
                  "data": {"disposition": "handled"}})
            continue
        send({"type": "response", "id": mid, "command": "prompt", "success": True,
              "data": {"disposition": "started"}})
        send({"type": "agent_start"})
        if "HANG" in str(msg.get("message", "")):
            continue
        send({"type": "message_start", "message": {"role": "assistant"}})
        send({"type": "message_update", "assistantMessageEvent":
              {"type": "text_delta", "contentIndex": 0, "delta": "hello pi"}})
        send({"type": "message_end", "message": {"role": "assistant", "stopReason": "stop",
              "content": [{"type": "text", "text": "hello pi"}]}})
        send({"type": "agent_settled", "aborted": False})
    elif t == "abort":
        send({"type": "agent_settled", "aborted": True})
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_stub_run_streams_model_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "pi", PI_STUB, &record);

        let mut request = req("pi", "say hello");
        request.cwd = work.clone();
        request.model = Some("anthropic/claude-x".to_string());
        request.writable = true;
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        let expected_session = work.join("pi-session.jsonl").display().to_string();
        assert!(
            events.contains(&AgentEvent::Session(expected_session)),
            "{events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("hello pi".to_string())),
            "{events:?}"
        );
        let records = read_records(&record);
        let set_model = records
            .iter()
            .find(|r| r.get("type").and_then(Value::as_str) == Some("set_model"))
            .expect("set_model received");
        assert_eq!(set_model["provider"], "anthropic");
        assert_eq!(set_model["modelId"], "claude-x");
        let prompt = records
            .iter()
            .find(|r| r.get("type").and_then(Value::as_str) == Some("prompt"))
            .expect("prompt received");
        assert_eq!(prompt["message"], "say hello");
        assert_eq!(prompt["streamingBehavior"], "steer");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_stub_cancel_aborts_and_reaps() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "pi", PI_STUB, &record);

        let mut request = req("pi", "HANG please");
        request.cwd = work.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let program = stub.display().to_string();
        let handle =
            tokio::spawn(
                async move { run_with_program(request, tx, cancel2, Some(program)).await },
            );
        tokio::time::sleep(Duration::from_millis(700)).await;
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("run must return promptly after cancellation")
            .unwrap();
        result.unwrap();
        let mut saw_cancelled = false;
        while let Ok(event) = rx.try_recv() {
            if event == AgentEvent::Status("cancelled".to_string()) {
                saw_cancelled = true;
            }
        }
        assert!(saw_cancelled);
        let records = read_records(&record);
        assert!(
            records
                .iter()
                .any(|r| r.get("type").and_then(Value::as_str) == Some("abort"))
        );
    }

    const KIRO_STUB: &str = r#"#!/usr/bin/env python3
import sys, json
RECORD = "__RECORD__"
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def rec(obj):
    with open(RECORD, "a") as fh:
        fh.write(json.dumps(obj) + "\n")
CONFIG = [
    {"id": "autopilot", "type": "select", "currentValue": "on",
     "options": [{"value": "on"}, {"value": "off"}]},
    {"id": "model", "type": "select", "currentValue": "auto",
     "options": [{"value": "auto"}, {"value": "kiro-model-x"}]},
]
pending_prompt_id = None
while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    rec(msg)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "session/cancel":
        if pending_prompt_id is not None:
            send({"jsonrpc": "2.0", "id": pending_prompt_id,
                  "result": {"stopReason": "cancelled"}})
            pending_prompt_id = None
        continue
    if mid is None:
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": "kiro-sess-1", "configOptions": CONFIG}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": params.get("sessionId"), "configOptions": CONFIG}})
    elif method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/prompt":
        text = ""
        try:
            text = params["prompt"][0]["text"]
        except Exception:
            pass
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "kiro-sess-1",
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": "kiro working"}}}})
        if "HANG" in text:
            pending_prompt_id = mid
            continue
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn kiro_stub_run_sets_model_autopilot_and_streams() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "kiro-cli", KIRO_STUB, &record);

        let mut request = req("kiro", "say hello");
        request.cwd = work.clone();
        request.model = Some("kiro-model-x".to_string());
        request.writable = true;
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        assert!(
            events.contains(&AgentEvent::Session("kiro-sess-1".to_string())),
            "{events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("kiro working".to_string())),
            "{events:?}"
        );
        let records = read_records(&record);
        let init = records
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("initialize"))
            .expect("initialize received");
        assert_eq!(
            init.pointer("/params/clientCapabilities/_meta/kiro/hooks/v2"),
            Some(&json!(true))
        );
        let configs: Vec<(String, String)> = records
            .iter()
            .filter(|r| {
                r.get("method").and_then(Value::as_str) == Some("session/set_config_option")
            })
            .map(|r| {
                (
                    r.pointer("/params/configId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    r.pointer("/params/value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect();
        assert!(
            configs.contains(&("model".to_string(), "kiro-model-x".to_string())),
            "{configs:?}"
        );
        assert!(
            configs.contains(&("autopilot".to_string(), "off".to_string())),
            "{configs:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kiro_stub_resume_loads_session_and_cancel_waits_for_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "kiro-cli", KIRO_STUB, &record);

        // Resume: session/load is used, not session/new.
        let mut request = req("kiro", "continue");
        request.cwd = work.clone();
        request.session_id = Some("kiro-sess-7".to_string());
        let program = stub.display().to_string();
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let handle = tokio::spawn(async move {
            run_with_program(request, tx, CancellationToken::new(), Some(program)).await
        });
        let mut events = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(25), rx.recv()).await {
                Ok(Some(event)) => events.push(event),
                Ok(None) => break,
                Err(_) => panic!("timeout collecting resume events: {events:?}"),
            }
        }
        handle.await.unwrap().unwrap();
        assert!(events.contains(&AgentEvent::Session("kiro-sess-7".to_string())));
        let records = read_records(&record);
        assert!(
            records
                .iter()
                .any(|r| r.get("method").and_then(Value::as_str) == Some("session/load"))
        );
        assert!(
            !records
                .iter()
                .any(|r| r.get("method").and_then(Value::as_str) == Some("session/new"))
        );

        // Cancel: HANG prompt emits activity, then cancel must reach the
        // stub and the prompt result resolves the run as cancelled.
        let record2 = work.join("records2.ndjson");
        let stub2 = write_stub(dir.path(), "kiro-cli-2", KIRO_STUB, &record2);
        let mut request = req("kiro", "HANG now");
        request.cwd = work.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let program = stub2.display().to_string();
        let handle =
            tokio::spawn(
                async move { run_with_program(request, tx, cancel2, Some(program)).await },
            );
        // Wait for the activity chunk, then cancel.
        let mut saw_chunk = false;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            if event == AgentEvent::Delta("kiro working".to_string()) {
                saw_chunk = true;
                break;
            }
        }
        assert!(saw_chunk);
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("kiro run must return promptly after cancellation")
            .unwrap();
        result.unwrap();
        let records = read_records(&record2);
        assert!(
            records
                .iter()
                .any(|r| r.get("method").and_then(Value::as_str) == Some("session/cancel"))
        );
    }

    const FX_STUB: &str = r#"#!/usr/bin/env python3
import sys, json
RECORD = "__RECORD__"
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def rec(obj):
    with open(RECORD, "a") as fh:
        fh.write(json.dumps(obj) + "\n")
if len(sys.argv) > 1 and sys.argv[1] == "status":
    print(json.dumps({"model": "fx-def-model", "model_source": "Vercel AI Gateway"}))
    sys.exit(0)
CONFIG = [
    {"id": "mode", "type": "select", "category": "mode", "currentValue": "ask",
     "options": [{"value": "ask"}, {"value": "auto"}, {"value": "code"}, {"value": "full-access"}]},
    {"id": "provider", "type": "select", "currentValue": "gateway",
     "options": [{"value": "gateway"}, {"value": "codex"}]},
    {"id": "model", "type": "select", "currentValue": "old-model",
     "options": [{"value": "old-model"}, {"value": "fx-def-model"}, {"value": "codex-model"}]},
    {"id": "effort", "type": "select", "currentValue": "high",
     "options": [{"value": "low"}, {"value": "medium"}, {"value": "high"}]},
]
while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    rec(msg)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": "fx-sess-1", "configOptions": CONFIG}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "sessionId": params.get("sessionId"), "configOptions": CONFIG}})
    elif method == "session/set_config_option":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "fx-sess-1",
            "update": {"sessionUpdate": "tool_call", "toolCallId": "t1",
                       "title": "read src/main.rs", "kind": "read",
                       "rawInput": {"path": "src/main.rs"}}}})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "fx-sess-1",
            "update": {"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": "hello fx"}}}})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
"#;

    #[cfg(unix)]
    fn fx_config_writes(records: &[Value]) -> Vec<(String, String)> {
        records
            .iter()
            .filter(|r| {
                r.get("method").and_then(Value::as_str) == Some("session/set_config_option")
            })
            .map(|r| {
                (
                    r.pointer("/params/configId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    r.pointer("/params/value")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fx_stub_default_model_mode_and_effort_writes() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "fx", FX_STUB, &record);

        let mut request = req("fx", "say hello");
        request.cwd = work.clone();
        request.writable = true;
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        assert!(
            events.contains(&AgentEvent::Delta("hello fx".to_string())),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Tool(t) if t.contains("read src/main.rs"))),
            "{events:?}"
        );
        let records = read_records(&record);
        let new_session = records
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("session/new"))
            .expect("session/new received");
        assert_eq!(
            new_session.pointer("/params/_meta/fx/profileMcpServers"),
            Some(&json!(true))
        );
        let writes = fx_config_writes(&records);
        // Mode always written (writable -> auto), default model resolved
        // via `fx status --json`, effort defaulted to medium.
        assert!(
            writes.contains(&("mode".to_string(), "auto".to_string())),
            "{writes:?}"
        );
        assert!(
            writes.contains(&("model".to_string(), "fx-def-model".to_string())),
            "{writes:?}"
        );
        assert!(
            writes.contains(&("effort".to_string(), "medium".to_string())),
            "{writes:?}"
        );
        assert!(
            !writes
                .iter()
                .any(|(id, value)| id == "mode" && value == "full-access")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fx_stub_explicit_backend_model_switches_provider_first() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "fx", FX_STUB, &record);

        let mut request = req("fx", "say hello");
        request.cwd = work.clone();
        request.model = Some("codex:codex-model".to_string());
        let (result, _events) = collect_run(request, stub).await;
        result.unwrap();
        let records = read_records(&record);
        let writes = fx_config_writes(&records);
        let provider_at = writes
            .iter()
            .position(|w| *w == ("provider".to_string(), "codex".to_string()))
            .expect("provider write");
        let model_at = writes
            .iter()
            .position(|w| *w == ("model".to_string(), "codex-model".to_string()))
            .expect("model write");
        assert!(provider_at < model_at, "{writes:?}");
        // Read-only run writes ask mode.
        assert!(
            writes.contains(&("mode".to_string(), "ask".to_string())),
            "{writes:?}"
        );
    }

    const MUSE_STUB: &str = r#"#!/usr/bin/env python3
import sys, json, os
RECORD = "__RECORD__"
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
def rec(obj):
    with open(RECORD, "a") as fh:
        fh.write(json.dumps(obj) + "\n")
rec({"argv": sys.argv[1:]})
pending = {}
def emit_completion(session_id, turn_id):
    send({"jsonrpc": "2.0", "method": "item/started", "params": {
        "sessionId": session_id,
        "item": {"itemId": "item-1", "kind": "agentMessage", "turnId": turn_id,
                 "revision": 1, "status": "inProgress", "text": ""}}})
    send({"jsonrpc": "2.0", "method": "item/delta", "params": {
        "sessionId": session_id, "itemId": "item-1", "field": "text",
        "delta": "hello muse"}})
    send({"jsonrpc": "2.0", "method": "item/completed", "params": {
        "sessionId": session_id,
        "item": {"itemId": "item-1", "kind": "agentMessage", "turnId": turn_id,
                 "revision": 2, "status": "completed", "text": "hello muse"}}})
    send({"jsonrpc": "2.0", "method": "turn/completed", "params": {
        "sessionId": session_id, "turnId": turn_id, "terminal": "completed"}})
while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    rec(msg)
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if mid is None:
        continue
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "schema": {"version": 1}, "grantedCapabilities": []}})
    elif method == "session/start":
        send({"jsonrpc": "2.0", "id": mid, "result": {"session": {
            "sessionId": params.get("sessionId"),
            "modelId": params.get("modelId", "muse-def-model")}}})
    elif method == "session/resume":
        send({"jsonrpc": "2.0", "id": mid, "result": {"session": {
            "sessionId": params.get("sessionId"), "modelId": "muse-def-model"}}})
    elif method in ("session/setApprovalMode", "session/setModel"):
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
    elif method == "turn/start":
        session_id = params.get("sessionId")
        turn_id = params.get("commandId")
        text = ""
        try:
            text = params["input"][0]["text"]
        except Exception:
            pass
        send({"jsonrpc": "2.0", "id": mid, "result": {"turnId": turn_id}})
        if "HANG" in text:
            pending = {"sessionId": session_id, "turnId": turn_id}
            send({"jsonrpc": "2.0", "method": "item/delta", "params": {
                "sessionId": session_id, "itemId": "item-1", "field": "text",
                "delta": "muse working"}})
        elif "ASK_QUESTION" in text:
            pending = {"sessionId": session_id, "turnId": turn_id}
            prompt = {"sessionId": session_id, "userInputId": "question-1"}
            send({"jsonrpc": "2.0", "id": 97, "method": "userInput/request", "params": prompt})
            send({"jsonrpc": "2.0", "method": "userInput/requested", "params": prompt})
            send({"jsonrpc": "2.0", "method": "userInput/requested", "params": prompt})
        elif "APPROVE" in text:
            pending = {"sessionId": session_id, "turnId": turn_id}
            approval = {
                "sessionId": session_id, "approvalId": "ap-1", "turnId": turn_id,
                "toolName": "write",
                "currentRequirementId": {"approvalId": "ap-1", "sourceIndex": 0},
                "availableChoices": [
                    {"choiceId": "allow_once", "label": "Allow once",
                     "decision": "approved", "scope": "once"},
                    {"choiceId": "abort", "label": "Reject",
                     "decision": "abort", "scope": "once"}],
                "subject": {"kind": "fileAccess", "access": "write",
                            "path": os.path.join(os.getcwd(), "out.txt")},
            }
            send({"jsonrpc": "2.0", "id": 99, "method": "approval/request",
                  "params": approval})
            send({"jsonrpc": "2.0", "method": "approval/requested",
                  "params": approval})
        else:
            emit_completion(session_id, turn_id)
    elif method in ("approval/decide", "userInput/cancel"):
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        if pending:
            emit_completion(pending["sessionId"], pending["turnId"])
            pending = {}
    elif method == "turn/interrupt":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        send({"jsonrpc": "2.0", "method": "turn/completed", "params": {
            "sessionId": params.get("sessionId"), "turnId": params.get("turnId"),
            "terminal": "cancelled"}})
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn muse_stub_run_streams_and_uses_safe_serve_args() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();

        // Writable run.
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "muse", MUSE_STUB, &record);
        let mut request = req("muse", "say hello");
        request.cwd = work.clone();
        request.writable = true;
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Session(s) if s.len() == 36)),
            "{events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("hello muse".to_string())),
            "{events:?}"
        );
        let records = read_records(&record);
        assert_eq!(records[0]["argv"], json!(["serve", "--trust-workspace"]));
        let start = records
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("session/start"))
            .expect("session/start received");
        assert_eq!(start["params"]["approvalMode"], "promptUnmatched");
        assert_eq!(start["params"]["providerId"], "meta");
        assert!(start["params"].get("modelId").is_none());

        // Read-only run: shell/write disabled, workspace not trusted.
        let record2 = work.join("records2.ndjson");
        let stub2 = write_stub(dir.path(), "muse-2", MUSE_STUB, &record2);
        let mut request = req("muse", "look around");
        request.cwd = work.clone();
        let (result, _events) = collect_run(request, stub2).await;
        result.unwrap();
        let records2 = read_records(&record2);
        assert_eq!(
            records2[0]["argv"],
            json!(["serve", "--disable-shell", "--disable-write"])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn muse_stub_declines_unsupported_questions_once() {
        let dir = tempfile::tempdir().unwrap();
        let record = dir.path().join("records.ndjson");
        let stub = write_stub(dir.path(), "muse", MUSE_STUB, &record);
        let mut request = req("muse", "ASK_QUESTION");
        request.cwd = dir.path().to_path_buf();
        let (result, events) =
            tokio::time::timeout(Duration::from_secs(5), collect_run(request, stub))
                .await
                .expect("Muse should finish after the input cancellation");
        result.unwrap();
        let records = read_records(&record);
        let mut requests = records
            .iter()
            .filter(|record| record["method"] == "userInput/cancel");
        let request = requests.next().expect("The question should be cancelled");
        assert_eq!(request["params"]["userInputId"], "question-1");
        assert!(requests.next().is_none());
        assert!(events.iter().any(|event| matches!(event, AgentEvent::Status(status) if status.contains("Skipped a Muse question"))));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn muse_stub_approval_auto_decides_once_and_resume_sets_model() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "muse", MUSE_STUB, &record);

        let mut request = req("muse", "APPROVE the write");
        request.cwd = work.clone();
        request.writable = true;
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        assert!(
            events.contains(&AgentEvent::Delta("hello muse".to_string())),
            "{events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Status(s) if s.contains("approval allowed once"))),
            "{events:?}"
        );
        let records = read_records(&record);
        let decide = records
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("approval/decide"))
            .expect("approval/decide received");
        assert_eq!(decide["params"]["choiceId"], "allow_once");
        assert_eq!(decide["params"]["approvalId"], "ap-1");

        // Resume with a model switch.
        let record2 = work.join("records2.ndjson");
        let stub2 = write_stub(dir.path(), "muse-2", MUSE_STUB, &record2);
        let mut request = req("muse", "continue please");
        request.cwd = work.clone();
        request.session_id = Some("muse-sess-9".to_string());
        request.model = Some("muse-x".to_string());
        let (result, events) = collect_run(request, stub2).await;
        result.unwrap();
        assert!(events.contains(&AgentEvent::Session("muse-sess-9".to_string())));
        let records2 = read_records(&record2);
        assert!(
            records2
                .iter()
                .any(|r| r.get("method").and_then(Value::as_str) == Some("session/resume"))
        );
        assert!(records2
            .iter()
            .any(|r| r.get("method").and_then(Value::as_str) == Some("session/setApprovalMode")));
        let set_model = records2
            .iter()
            .find(|r| r.get("method").and_then(Value::as_str) == Some("session/setModel"))
            .expect("session/setModel received");
        assert_eq!(set_model["params"]["model"]["modelId"], "muse-x");
        assert_eq!(set_model["params"]["model"]["providerId"], "meta");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn muse_stub_cancel_interrupts_turn() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "muse", MUSE_STUB, &record);

        let mut request = req("muse", "HANG please");
        request.cwd = work.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(128);
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        let program = stub.display().to_string();
        let handle =
            tokio::spawn(
                async move { run_with_program(request, tx, cancel2, Some(program)).await },
            );
        let mut saw_delta = false;
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            if event == AgentEvent::Delta("muse working".to_string()) {
                saw_delta = true;
                break;
            }
        }
        assert!(saw_delta);
        cancel.cancel();
        let result = tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("muse run must return promptly after cancellation")
            .unwrap();
        result.unwrap();
        let records = read_records(&record);
        assert!(
            records
                .iter()
                .any(|r| r.get("method").and_then(Value::as_str) == Some("turn/interrupt"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_stub_command_only_prompt_settles_via_probe() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        let record = work.join("records.ndjson");
        let stub = write_stub(dir.path(), "pi", PI_STUB, &record);

        let mut request = req("pi", "COMPACTONLY");
        request.cwd = work.clone();
        let (result, events) = collect_run(request, stub).await;
        result.unwrap();
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Session(_))));
    }
}
