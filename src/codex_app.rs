//! Codex app-server adapter over stdio JSONL (`codex app-server`).
//!
//! This module drives one prompt through a freshly spawned Codex app-server
//! process using the installed CLI's JSONL stdio protocol (the v1 `initialize`
//! handshake plus the v2 `thread/*` and `turn/*` methods). Frames follow the
//! generated wire schema: requests are `{id, method, params}`, notifications
//! are `{method, params}`, responses are `{id, result|error}`. Like the
//! established app-server clients, frames carry no `jsonrpc` field.
//!
//! # Flow
//!
//! 1. `initialize` (id 1) with conservative capabilities, then the
//!    `initialized` notification. The startup phase is bounded by
//!    [`INITIALIZE_TIMEOUT`].
//! 2. `thread/start` for a fresh run, or `thread/resume` with a persisted
//!    thread id (`RunRequest::session_id`) and `excludeTurns: true` so
//!    history is never replayed as new output. The returned thread id is
//!    emitted once as [`AgentEvent::Session`].
//! 3. `turn/start` with typed text and any separate image input items.
//! 4. `item/agentMessage/delta` notifications become [`AgentEvent::Delta`]
//!    token deltas; a completed `agentMessage` item becomes
//!    [`AgentEvent::Text`] only when no deltas were seen for it, so answers
//!    are never duplicated. Reasoning and plan deltas are buffered and
//!    surfaced once, at item completion, as capped `Status` lines. Tool
//!    items (`commandExecution`, `fileChange`, `mcpToolCall`,
//!    `dynamicToolCall`, `webSearch`, …) become meaningful [`AgentEvent::Tool`]
//!    lines. `turn/completed` ends the run: `completed` is success,
//!    `failed` (or a non-retrying `error` notification) is an `Err`.
//!
//! # Permissions: user-decided, one-time approvals only
//!
//! Every thread and turn is started with `approvalPolicy: "on-request"` and
//! `approvalsReviewer: "user"`, and a sandbox of `read-only` when
//! `RunRequest::writable` is false or `workspace-write` when it is true
//! (turns use the equivalent `readOnly` / `workspaceWrite` sandbox policy).
//! Explicit full-access requests use the unrestricted Codex sandbox.
//!
//! The only server→client requests forwarded to the authenticated user are
//! the v2 command and file-change approval requests
//! (`item/commandExecution/requestApproval` and
//! `item/fileChange/requestApproval`). Each is emitted as
//! [`AgentEvent::Approval`] with a freshly minted `request_id`; the matching
//! [`ApprovalDecision`] decides it. Approval always answers with the plain
//! one-time decisions `accept` / `decline` — never `acceptForSession`, never
//! an execpolicy amendment and never a network-policy amendment, even when
//! the server proposes one. Nothing is approved silently: a missing,
//! mismatched or closed decision channel always means *decline*, including
//! for approvals that arrive after cancellation has begun.
//!
//! Everything else server→client is rejected with a JSON-RPC error response
//! and never reaches the user as an approval:
//!
//! * the legacy `applyPatchApproval` / `execCommandApproval` requests (their
//!   decision type carries session-scoped and amendment grants),
//! * `item/permissions/requestApproval` (a filesystem/network grant request;
//!   answering it could escalate beyond the configured sandbox),
//! * `humanCommand` command approvals (a checkpoint this client never opted
//!   into via the `requiredHumanApproval` capability),
//! * user-input, dynamic-tool, MCP elicitation, attestation and auth-refresh
//!   requests, and any unknown method.
//!
//! Malformed supported approval requests (missing ids, unknown kinds) are
//! likewise rejected with an invalid-params error rather than forwarded.
//!
//! # Binary, cancellation and bounds
//!
//! The binary is resolved without a shell: `T3_CODEX_BIN`, then `CODEX_BIN`,
//! then `codex` on `PATH`; [`available`] reports whether it resolves to an
//! executable. The child is spawned directly as `codex app-server --stdio`
//! in the request working directory, in its own process group.
//!
//! Cancellation sends `turn/interrupt` for the in-flight turn (declining any
//! pending approvals first), waits a short grace for `turn/completed`, then
//! terminates the process group (SIGTERM, grace, SIGKILL) and reaps it;
//! cancellation returns `Ok` with `Status("cancelled")`, mirroring
//! `provider::run`. Setup phases (`initialize`, `thread/start`/`resume`,
//! `turn/start`) have timeouts; the turn itself is unbounded except for
//! cancellation. Stdout/stderr lines are read through a bounded reader that
//! discards oversized lines, stderr is drained concurrently into a bounded
//! tail (also forwarded as capped `Status` events), and on normal completion
//! stdin is closed and the server is reaped or terminated if it lingers.
//! Dropping the event receiver tears the run down the same way.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::{self, Receiver, Sender, UnboundedReceiver, UnboundedSender};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::provider::{AgentEvent, ApprovalDecision, RunRequest};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const THREAD_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const TURN_START_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_GRACE: Duration = Duration::from_secs(5);
const SHUTDOWN_EOF_WAIT: Duration = Duration::from_secs(2);
const STDERR_FINISH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
const STDERR_TAIL_LINES: usize = 50;
const APP_SERVER_ARGS: [&str; 2] = ["app-server", "--stdio"];

/// Whether a Codex binary can currently be resolved: the first non-empty
/// `T3_CODEX_BIN` / `CODEX_BIN` override, else `codex` on `PATH`.
/// Purely passive — never spawns anything.
pub(crate) fn available() -> bool {
    command_available(&resolve_program())
}

fn resolve_program() -> String {
    resolve_program_from_values(
        env_var_trimmed("T3_CODEX_BIN").as_deref(),
        env_var_trimmed("CODEX_BIN").as_deref(),
    )
}

fn env_var_trimmed(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Err(_) => None,
    }
}

/// Pure core of [`resolve_program`], factored out so tests never mutate
/// process environment.
fn resolve_program_from_values(primary: Option<&str>, secondary: Option<&str>) -> String {
    for value in [primary, secondary] {
        if let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) {
            return value.to_string();
        }
    }
    "codex".to_string()
}

fn command_available(program: &str) -> bool {
    if program.is_empty() {
        return false;
    }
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
// Request validation (mirrors the provider layer's rules)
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

// ---------------------------------------------------------------------------
// Wire frame and params construction (pure)
// ---------------------------------------------------------------------------

fn alloc_request_id(next: &mut u64) -> u64 {
    let id = *next;
    *next = id.wrapping_add(1);
    id
}

fn request_frame(id: u64, method: &str, params: Value) -> Value {
    json!({
        "id": id,
        "method": method,
        "params": params,
    })
}

fn notification_frame(method: &str) -> Value {
    // The only client notification is `initialized`, which has no params.
    json!({ "method": method })
}

fn response_frame(id: &Value, result: Value) -> Value {
    json!({
        "id": id.clone(),
        "result": result,
    })
}

fn error_frame(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "id": id.clone(),
        "error": {
            "code": code,
            "message": message,
        },
    })
}

fn build_initialize_params() -> Value {
    json!({
        "clientInfo": {
            "name": "workbench",
            "title": "Workbench",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {
            "experimentalApi": false,
        },
    })
}

fn sandbox_mode(writable: bool, full_access: bool) -> &'static str {
    if full_access {
        "danger-full-access"
    } else if writable {
        "workspace-write"
    } else {
        "read-only"
    }
}

fn sandbox_policy_value(writable: bool, full_access: bool) -> Value {
    if full_access {
        json!({ "type": "dangerFullAccess" })
    } else if writable {
        json!({ "type": "workspaceWrite" })
    } else {
        json!({ "type": "readOnly" })
    }
}

fn approval_policy(full_access: bool) -> Value {
    if full_access {
        json!({ "granular": {
            "mcp_elicitations": true,
            "request_permissions": false,
            "rules": false,
            "sandbox_approval": false,
            "skill_approval": false,
        }})
    } else {
        json!("on-request")
    }
}

fn build_thread_start_params(
    cwd: &Path,
    model: Option<&str>,
    writable: bool,
    full_access: bool,
) -> Value {
    let mut params = Map::new();
    params.insert(
        "cwd".to_string(),
        Value::String(cwd.to_string_lossy().into_owned()),
    );
    if let Some(model) = model {
        params.insert("model".to_string(), Value::String(model.to_string()));
    }
    params.insert("approvalPolicy".to_string(), approval_policy(full_access));
    params.insert(
        "approvalsReviewer".to_string(),
        Value::String("user".to_string()),
    );
    params.insert(
        "sandbox".to_string(),
        Value::String(sandbox_mode(writable, full_access).to_string()),
    );
    Value::Object(params)
}

fn build_thread_resume_params(
    thread_id: &str,
    cwd: &Path,
    model: Option<&str>,
    writable: bool,
    full_access: bool,
) -> Value {
    let mut params = Map::new();
    params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
    params.insert(
        "cwd".to_string(),
        Value::String(cwd.to_string_lossy().into_owned()),
    );
    // History must never be replayed as this run's output.
    params.insert("excludeTurns".to_string(), Value::Bool(true));
    if let Some(model) = model {
        params.insert("model".to_string(), Value::String(model.to_string()));
    }
    params.insert("approvalPolicy".to_string(), approval_policy(full_access));
    params.insert(
        "approvalsReviewer".to_string(),
        Value::String("user".to_string()),
    );
    params.insert(
        "sandbox".to_string(),
        Value::String(sandbox_mode(writable, full_access).to_string()),
    );
    Value::Object(params)
}

fn build_turn_start_params(
    thread_id: &str,
    cwd: &Path,
    prompt: &str,
    model: Option<&str>,
    writable: bool,
    full_access: bool,
    images: &[crate::composer_image::ComposerImage],
) -> Value {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut params = Map::new();
    params.insert("threadId".to_string(), Value::String(thread_id.to_string()));
    let mut input = vec![json!({ "type": "text", "text": prompt })];
    input.extend(images.iter().map(|image| json!({
        "type": "image",
        "url": format!("data:{};base64,{}", image.mime, STANDARD.encode(&image.bytes)),
    })));
    params.insert("input".to_string(), Value::Array(input));
    params.insert(
        "cwd".to_string(),
        Value::String(cwd.to_string_lossy().into_owned()),
    );
    if let Some(model) = model {
        params.insert("model".to_string(), Value::String(model.to_string()));
    }
    params.insert("approvalPolicy".to_string(), approval_policy(full_access));
    params.insert(
        "approvalsReviewer".to_string(),
        Value::String("user".to_string()),
    );
    params.insert(
        "sandboxPolicy".to_string(),
        sandbox_policy_value(writable, full_access),
    );
    Value::Object(params)
}

fn build_turn_interrupt_params(thread_id: &str, turn_id: &str) -> Value {
    json!({
        "threadId": thread_id,
        "turnId": turn_id,
    })
}

/// Formats a JSON-RPC error object as `[code] message`, capped.
fn rpc_error_message(error: &Value) -> String {
    let code = error
        .get("code")
        .map(|c| c.to_string())
        .unwrap_or_else(|| "?".to_string());
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    format!("[{code}] {}", truncate_chars(message, 500))
}

#[cfg(test)]
fn response_id_matches(value: &Value, id: u64) -> bool {
    match value {
        Value::Number(n) => {
            n.as_u64() == Some(id) || n.as_i64() == Some(id as i64) || n.as_f64() == Some(id as f64)
        }
        Value::String(s) => s.trim().parse::<u64>() == Ok(id),
        _ => false,
    }
}

fn response_numeric_id(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|v| *v >= 0).map(|v| v as u64)),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Approval requests (pure parsing + response construction)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApprovalKind {
    Command,
    FileChange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedApproval {
    kind: ApprovalKind,
    item_id: String,
    thread_id: String,
    turn_id: String,
    title: String,
    details: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApprovalRejection {
    code: i64,
    message: String,
}

impl ApprovalRejection {
    fn unsupported(message: String) -> Self {
        Self {
            code: -32601,
            message,
        }
    }

    fn invalid_params(message: String) -> Self {
        Self {
            code: -32602,
            message,
        }
    }
}

/// The approval decisions this client will ever send: plain one-time
/// `accept` / `decline`, whatever the server proposed.
fn build_approval_response(id: &Value, _kind: ApprovalKind, approved: bool) -> Value {
    response_frame(
        id,
        json!({ "decision": if approved { "accept" } else { "decline" } }),
    )
}

fn required_id_field(
    params: &Map<String, Value>,
    key: &str,
) -> std::result::Result<String, ApprovalRejection> {
    match params.get(key).and_then(Value::as_str) {
        Some(value) if !value.trim().is_empty() => Ok(value.to_string()),
        _ => Err(ApprovalRejection::invalid_params(format!(
            "approval request is missing a valid `{key}`"
        ))),
    }
}

fn optional_string(params: &Map<String, Value>, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parses a server→client request into a forwardable approval, or a
/// rejection to answer with a JSON-RPC error frame. Only the v2 command and
/// file-change approval requests are forwardable; legacy approval methods,
/// permission-grant requests and every other method are unsupported, and
/// malformed supported requests are invalid params.
fn parse_approval_request(
    method: &str,
    params: &Value,
    file_change_summary: Option<&str>,
) -> std::result::Result<ParsedApproval, ApprovalRejection> {
    match method {
        "item/commandExecution/requestApproval" => parse_command_approval(params),
        "item/fileChange/requestApproval" => {
            parse_file_change_approval(params, file_change_summary)
        }
        "applyPatchApproval" | "execCommandApproval" => Err(ApprovalRejection::unsupported(
            format!("unsupported legacy approval method: {method}"),
        )),
        "item/permissions/requestApproval" => Err(ApprovalRejection::unsupported(
            "permission grant requests are not supported".to_string(),
        )),
        other => Err(ApprovalRejection::unsupported(format!(
            "unsupported server request method: {other}"
        ))),
    }
}

fn parse_command_approval(
    params: &Value,
) -> std::result::Result<ParsedApproval, ApprovalRejection> {
    let Some(params) = params.as_object() else {
        return Err(ApprovalRejection::invalid_params(
            "command approval params must be an object".to_string(),
        ));
    };
    let item_id = required_id_field(params, "itemId")?;
    let thread_id = required_id_field(params, "threadId")?;
    let turn_id = required_id_field(params, "turnId")?;

    let kind = match params.get("kind") {
        None => "command",
        Some(Value::String(kind)) => kind.as_str(),
        Some(_) => {
            return Err(ApprovalRejection::invalid_params(
                "command approval `kind` must be a string".to_string(),
            ));
        }
    };
    match kind {
        "command" | "writeStdin" => {}
        "humanCommand" => {
            return Err(ApprovalRejection::unsupported(
                "humanCommand approvals are not supported by this client".to_string(),
            ));
        }
        other => {
            return Err(ApprovalRejection::invalid_params(format!(
                "unknown command approval kind: {other}"
            )));
        }
    }

    let command = optional_string(params, "command");
    let cwd = optional_string(params, "cwd");
    let reason = optional_string(params, "reason");
    let network = params.get("networkApprovalContext").and_then(|n| {
        let host = str_field(n, "host")?;
        let protocol = str_field(n, "protocol")?;
        Some((protocol.to_string(), host.to_string()))
    });

    let title = if kind == "writeStdin" {
        "Approve terminal input".to_string()
    } else if let Some(command) = command.as_deref() {
        format!("Command approval: $ {}", one_line(command, 200))
    } else if let Some((protocol, host)) = &network {
        format!("Network approval: {protocol}://{host}")
    } else {
        "Command approval".to_string()
    };

    let mut lines: Vec<String> = Vec::new();
    if kind == "writeStdin" {
        lines.push("Kind: input to an existing terminal".to_string());
    }
    match command.as_deref() {
        Some(command) => lines.push(format!("Command: {}", one_line(command, 1_000))),
        None => lines.push("Command: (unspecified)".to_string()),
    }
    if let Some(cwd) = cwd.as_deref() {
        lines.push(format!("Working directory: {cwd}"));
    }
    if let Some((protocol, host)) = &network {
        lines.push(format!("Network: {protocol}://{host}"));
    }
    if let Some(reason) = reason.as_deref() {
        lines.push(format!("Reason: {}", truncate_chars(reason, 500)));
    }
    if let Some(actions) = summarize_command_actions(params.get("commandActions")) {
        lines.push(format!("Actions: {actions}"));
    }
    let proposes_amendment = [
        "proposedExecpolicyAmendment",
        "proposedNetworkPolicyAmendments",
    ]
    .iter()
    .any(|key| {
        params
            .get(*key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    });
    if proposes_amendment {
        lines.push(
            "Note: the server proposed a persistent policy amendment; approval here \
             grants one-time access only."
                .to_string(),
        );
    }
    lines.push(format!("Item: {item_id}"));

    Ok(ParsedApproval {
        kind: ApprovalKind::Command,
        item_id,
        thread_id,
        turn_id,
        title: truncate_chars(&title, 240),
        details: truncate_chars(&lines.join("\n"), 4_000),
    })
}

fn parse_file_change_approval(
    params: &Value,
    file_change_summary: Option<&str>,
) -> std::result::Result<ParsedApproval, ApprovalRejection> {
    let Some(params) = params.as_object() else {
        return Err(ApprovalRejection::invalid_params(
            "file change approval params must be an object".to_string(),
        ));
    };
    let item_id = required_id_field(params, "itemId")?;
    let thread_id = required_id_field(params, "threadId")?;
    let turn_id = required_id_field(params, "turnId")?;
    let reason = optional_string(params, "reason");
    let grant_root = optional_string(params, "grantRoot");

    let mut lines: Vec<String> = Vec::new();
    if let Some(reason) = reason.as_deref() {
        lines.push(format!("Reason: {}", truncate_chars(reason, 500)));
    }
    if let Some(grant_root) = grant_root.as_deref() {
        lines.push(format!(
            "Requested grant root: {grant_root} (approval here applies to this \
             file change only, not to the session)"
        ));
    }
    match file_change_summary.map(str::trim).filter(|s| !s.is_empty()) {
        Some(summary) => lines.push(format!("Changes:\n{summary}")),
        None => lines.push("Changes: (patch details unavailable to this client)".to_string()),
    }
    lines.push(format!("Item: {item_id}"));

    Ok(ParsedApproval {
        kind: ApprovalKind::FileChange,
        item_id,
        thread_id,
        turn_id,
        title: "File change approval".to_string(),
        details: truncate_chars(&lines.join("\n"), 4_000),
    })
}

fn summarize_command_actions(value: Option<&Value>) -> Option<String> {
    let Some(Value::Array(actions)) = value else {
        return None;
    };
    let parts: Vec<String> = actions
        .iter()
        .filter_map(|action| {
            let command = str_field(action, "command")?;
            let command = one_line(command, 200);
            if command.is_empty() {
                None
            } else {
                Some(command)
            }
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(truncate_chars(&parts.join("; "), 600))
    }
}

// ---------------------------------------------------------------------------
// Notification parsing (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnOutcome {
    Completed,
    Interrupted,
    Failed(String),
}

#[derive(Debug, Default)]
struct ParsedNotification {
    events: Vec<AgentEvent>,
    turn_outcome: Option<TurnOutcome>,
}

/// Stateful notification parser. Beyond mapping notifications to events it
/// suppresses the duplicates the wire format would otherwise produce:
/// streamed agent-message deltas vs. the completed item text, reasoning /
/// plan delta floods vs. their completed items, and repeat session ids.
#[derive(Debug, Default)]
struct NotificationParser {
    session_seen: Option<String>,
    agent_delta_items: HashMap<String, usize>,
    reasoning_buffers: HashMap<String, String>,
    plan_buffers: HashMap<String, String>,
    file_change_summaries: HashMap<String, String>,
    terminal_error: Option<String>,
}

impl NotificationParser {
    fn new() -> Self {
        Self::default()
    }

    fn set_terminal_error(&mut self, message: String) {
        if self.terminal_error.is_none() && !message.trim().is_empty() {
            self.terminal_error = Some(message);
        }
    }

    fn session_event(&mut self, id: &str) -> Option<AgentEvent> {
        if id.trim().is_empty() || self.session_seen.as_deref() == Some(id) {
            return None;
        }
        self.session_seen = Some(id.to_string());
        Some(AgentEvent::Session(id.to_string()))
    }

    fn file_change_summary(&self, item_id: &str) -> Option<&str> {
        self.file_change_summaries.get(item_id).map(String::as_str)
    }

    fn parse_notification(&mut self, method: &str, params: &Value) -> ParsedNotification {
        let mut parsed = ParsedNotification::default();
        let out = &mut parsed.events;
        match method {
            "thread/started" => {
                if let Some(id) = notification_thread_id(params)
                    && let Some(event) = self.session_event(&id)
                {
                    out.push(event);
                }
            }
            "turn/started" => {
                out.push(AgentEvent::Status("turn started".to_string()));
            }
            "turn/completed" => {
                parsed.turn_outcome = self.parse_turn_completed(params, out);
            }
            "error" => self.parse_error_notification(params, out),
            "warning" => {
                if let Some(message) = str_field(params, "message")
                    && !message.trim().is_empty()
                {
                    out.push(AgentEvent::Status(truncate_chars(message.trim(), 1_000)));
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = str_field(params, "delta")
                    && !delta.is_empty()
                {
                    let item_id = str_field(params, "itemId").unwrap_or_default();
                    *self
                        .agent_delta_items
                        .entry(item_id.to_string())
                        .or_insert(0) += delta.len();
                    out.push(AgentEvent::Delta(delta.to_string()));
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" => {
                if let Some(delta) = str_field(params, "delta") {
                    let item_id = str_field(params, "itemId").unwrap_or_default();
                    append_capped_buffer(&mut self.reasoning_buffers, item_id, delta);
                }
            }
            "item/plan/delta" => {
                if let Some(delta) = str_field(params, "delta") {
                    let item_id = str_field(params, "itemId").unwrap_or_default();
                    append_capped_buffer(&mut self.plan_buffers, item_id, delta);
                }
            }
            "item/started" => {
                if let Some(item) = params.get("item") {
                    self.handle_item(item, true, out);
                }
            }
            "item/completed" => {
                if let Some(item) = params.get("item") {
                    self.handle_item(item, false, out);
                }
            }
            "item/fileChange/patchUpdated" => {
                let item_id = str_field(params, "itemId").unwrap_or_default();
                if !item_id.is_empty()
                    && let Some(changes) = params.get("changes").and_then(Value::as_array)
                {
                    let changes = file_change_changes_from_array(changes);
                    if !changes.is_empty() {
                        self.file_change_summaries
                            .insert(item_id.to_string(), build_file_change_summary(&changes));
                    }
                }
            }
            // Command/file-change output deltas, token-usage updates, diff
            // updates, approval-review progress and every unknown future
            // notification: the completed tool items carry the meaningful
            // summaries, so these produce no events.
            _ => {}
        }
        parsed
    }

    fn parse_turn_completed(
        &mut self,
        params: &Value,
        out: &mut Vec<AgentEvent>,
    ) -> Option<TurnOutcome> {
        let turn = params.get("turn").unwrap_or(params);
        let status = str_field(turn, "status").unwrap_or_default();
        match status {
            "failed" => {
                let message =
                    turn_error_message(turn).unwrap_or_else(|| "codex turn failed".to_string());
                self.set_terminal_error(message.clone());
                out.push(AgentEvent::Status(format!(
                    "error: {}",
                    truncate_chars(&message, 1_000)
                )));
                Some(TurnOutcome::Failed(message))
            }
            "interrupted" => {
                out.push(AgentEvent::Status("turn interrupted".to_string()));
                Some(TurnOutcome::Interrupted)
            }
            _ => {
                out.push(AgentEvent::Status("turn completed".to_string()));
                Some(TurnOutcome::Completed)
            }
        }
    }

    fn parse_error_notification(&mut self, params: &Value, out: &mut Vec<AgentEvent>) {
        let error = params.get("error").unwrap_or(params);
        let mut message = str_field(error, "message")
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .or_else(|| {
                error.get("codexErrorInfo").and_then(|info| match info {
                    Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                    Value::Object(_) => Some(truncate_chars(&info.to_string(), 200)),
                    _ => None,
                })
            })
            .unwrap_or_else(|| "codex error".to_string());
        if let Some(details) = str_field(error, "additionalDetails")
            && !details.trim().is_empty()
            && details.trim() != message
        {
            message = format!("{message}: {}", details.trim());
        }
        let will_retry = params.get("willRetry") == Some(&Value::Bool(true));
        if will_retry {
            out.push(AgentEvent::Status(truncate_chars(&message, 1_000)));
        } else {
            self.set_terminal_error(message.clone());
            out.push(AgentEvent::Status(format!(
                "error: {}",
                truncate_chars(&message, 1_000)
            )));
        }
    }

    fn handle_item(&mut self, item: &Value, started: bool, out: &mut Vec<AgentEvent>) {
        let item_id = str_field(item, "id").unwrap_or_default().to_string();
        let item_type = str_field(item, "type").unwrap_or_default();
        match item_type {
            "agentMessage" => {
                if !started {
                    // The completed item repeats the streamed text; only
                    // fall back to it when no deltas arrived.
                    let streamed = self.agent_delta_items.remove(&item_id).unwrap_or(0) > 0;
                    if !streamed
                        && let Some(text) = str_field(item, "text")
                        && !text.is_empty()
                    {
                        out.push(AgentEvent::Text(text.to_string()));
                    }
                }
            }
            "reasoning" => {
                if started {
                    self.reasoning_buffers.remove(&item_id);
                } else {
                    let buffered = self.reasoning_buffers.remove(&item_id).unwrap_or_default();
                    let summary = join_string_array(item.get("summary"));
                    let content = join_string_array(item.get("content"));
                    let text = if !summary.trim().is_empty() {
                        summary
                    } else if !content.trim().is_empty() {
                        content
                    } else if let Some(text) =
                        str_field(item, "text").filter(|t| !t.trim().is_empty())
                    {
                        text.to_string()
                    } else {
                        buffered
                    };
                    if !text.trim().is_empty() {
                        out.push(AgentEvent::Status(format!(
                            "thinking: {}",
                            truncate_chars(text.trim(), 1_000)
                        )));
                    }
                }
            }
            "plan" => {
                if started {
                    self.plan_buffers.remove(&item_id);
                } else {
                    let buffered = self.plan_buffers.remove(&item_id).unwrap_or_default();
                    let text = str_field(item, "text")
                        .filter(|t| !t.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or(buffered);
                    if !text.trim().is_empty() {
                        out.push(AgentEvent::Status(format!(
                            "plan: {}",
                            truncate_chars(text.trim(), 1_000)
                        )));
                    }
                }
            }
            "commandExecution" => {
                out.push(AgentEvent::Tool(describe_command_execution(item, started)));
            }
            "fileChange" => {
                let changes = file_change_changes(item);
                if started {
                    if !changes.is_empty() {
                        self.file_change_summaries
                            .insert(item_id.clone(), build_file_change_summary(&changes));
                        out.push(AgentEvent::Tool(file_change_tool_line(item, &changes)));
                    }
                } else {
                    self.file_change_summaries.remove(&item_id);
                    out.push(AgentEvent::Tool(file_change_tool_line(item, &changes)));
                }
            }
            "mcpToolCall" => {
                out.push(AgentEvent::Tool(describe_mcp_tool_call(item)));
            }
            "dynamicToolCall" => {
                out.push(AgentEvent::Tool(describe_dynamic_tool_call(item)));
            }
            "collabAgentToolCall" => {
                let tool = str_field(item, "tool").unwrap_or("tool");
                let status = str_field(item, "status").unwrap_or_default();
                let mut line = format!("agent tool: {tool}");
                if !status.is_empty() {
                    line.push_str(&format!(" [{status}]"));
                }
                out.push(AgentEvent::Tool(line));
            }
            "webSearch" => {
                out.push(AgentEvent::Tool(describe_web_search(item)));
            }
            "imageView" => {
                if !started
                    && let Some(path) = str_field(item, "path")
                    && !path.trim().is_empty()
                {
                    out.push(AgentEvent::Tool(format!(
                        "viewed image: {}",
                        truncate_chars(path.trim(), 400)
                    )));
                }
            }
            "subAgentActivity" => {
                let kind = str_field(item, "kind").unwrap_or("activity");
                let path = str_field(item, "agentPath").unwrap_or_default().trim();
                let line = if path.is_empty() {
                    format!("subagent: {kind}")
                } else {
                    format!("subagent {kind}: {}", truncate_chars(path, 400))
                };
                out.push(AgentEvent::Tool(line));
            }
            "imageGeneration" => {
                if !started {
                    let status = str_field(item, "status").unwrap_or("unknown");
                    out.push(AgentEvent::Tool(format!("image generation [{status}]")));
                }
            }
            "enteredReviewMode" if !started => {
                out.push(AgentEvent::Status("entered review mode".to_string()));
            }
            "exitedReviewMode" if !started => {
                out.push(AgentEvent::Status("exited review mode".to_string()));
            }
            "contextCompaction" if !started => {
                out.push(AgentEvent::Status("context compacted".to_string()));
            }
            _ => {}
        }
    }
}

fn turn_error_message(turn: &Value) -> Option<String> {
    let error = turn.get("error")?;
    let message = str_field(error, "message")
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);
    let info = match error.get("codexErrorInfo") {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Object(_)) => Some(truncate_chars(&error["codexErrorInfo"].to_string(), 200)),
        _ => None,
    };
    match (message, info) {
        (Some(message), Some(info)) if info != message => Some(format!("{message} ({info})")),
        (Some(message), _) => Some(message),
        (None, Some(info)) => Some(info),
        (None, None) => None,
    }
}

/// `(threadId, turnId)` carried by a notification params object, across the
/// spellings (`threadId`/`turnId` scalars and nested `thread`/`turn`
/// objects) the notifications use.
fn notification_ids(params: &Value) -> (Option<String>, Option<String>) {
    let thread_id = str_field(params, "threadId")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            params
                .pointer("/thread/id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        });
    let turn_id = str_field(params, "turnId")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            params
                .pointer("/turn/id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
        });
    (thread_id, turn_id)
}

fn notification_thread_id(params: &Value) -> Option<String> {
    notification_ids(params).0
}

fn append_capped_buffer(map: &mut HashMap<String, String>, key: &str, delta: &str) {
    const MAX_BUFFER_CHARS: usize = 16_384;
    let entry = map.entry(key.to_string()).or_default();
    let remaining = MAX_BUFFER_CHARS.saturating_sub(entry.chars().count());
    if remaining > 0 {
        entry.extend(delta.chars().take(remaining));
    }
}

fn join_string_array(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                _ => str_field(item, "text").map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Tool item descriptions
// ---------------------------------------------------------------------------

fn describe_command_execution(item: &Value, started: bool) -> String {
    let command = one_line(str_field(item, "command").unwrap_or_default(), 240);
    if started {
        return format!("$ {command}");
    }
    let status = str_field(item, "status").unwrap_or_default();
    let exit_code = item.get("exitCode").and_then(|v| {
        v.as_i64()
            .map(|n| n.to_string())
            .or_else(|| v.as_str().map(str::to_string))
    });
    match (exit_code, status) {
        (Some(code), "failed") => format!("$ {command} (exit {code}, failed)"),
        (Some(code), _) => format!("$ {command} (exit {code})"),
        (None, "failed") => format!("$ {command} (failed)"),
        (None, "declined") => format!("$ {command} (declined)"),
        (None, _) => format!("$ {command}"),
    }
}

fn describe_mcp_tool_call(item: &Value) -> String {
    let server = str_field(item, "server").unwrap_or_default().trim();
    let tool = str_field(item, "tool").unwrap_or("tool");
    let mut line = if server.is_empty() {
        format!("mcp tool: {tool}")
    } else {
        format!("mcp {server}: {tool}")
    };
    if let Some(arguments) = item.get("arguments") {
        let summary = summarize_tool_input(arguments);
        if !summary.is_empty() {
            line.push_str(&format!(": {summary}"));
        }
    }
    if let Some(status) = str_field(item, "status").filter(|s| !s.trim().is_empty()) {
        line.push_str(&format!(" [{}]", truncate_chars(status.trim(), 50)));
    }
    truncate_chars(&line, 900)
}

fn describe_dynamic_tool_call(item: &Value) -> String {
    let tool = str_field(item, "tool").unwrap_or("tool");
    let namespace = str_field(item, "namespace")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut line = match namespace {
        Some(namespace) => format!("tool {namespace}/{tool}"),
        None => format!("tool {tool}"),
    };
    if let Some(arguments) = item.get("arguments") {
        let summary = summarize_tool_input(arguments);
        if !summary.is_empty() {
            line.push_str(&format!(": {summary}"));
        }
    }
    if let Some(status) = str_field(item, "status").filter(|s| !s.trim().is_empty()) {
        line.push_str(&format!(" [{}]", truncate_chars(status.trim(), 50)));
    }
    truncate_chars(&line, 900)
}

fn describe_web_search(item: &Value) -> String {
    let query = str_field(item, "query")
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .or_else(|| {
            item.pointer("/action/query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|q| !q.is_empty())
        })
        .unwrap_or_default();
    if query.is_empty() {
        "web search".to_string()
    } else {
        format!("web search: {}", one_line(query, 240))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileChangeEntry {
    kind: String,
    path: String,
    diff: String,
    move_path: Option<String>,
}

fn file_change_changes(item: &Value) -> Vec<FileChangeEntry> {
    match item.get("changes") {
        Some(Value::Array(changes)) => file_change_changes_from_array(changes),
        _ => Vec::new(),
    }
}

fn file_change_changes_from_array(changes: &[Value]) -> Vec<FileChangeEntry> {
    changes
        .iter()
        .filter_map(|change| {
            let path = str_field(change, "path")?.trim().to_string();
            if path.is_empty() {
                return None;
            }
            let (kind, move_path) = match change.get("kind") {
                Some(Value::String(kind)) => (kind.clone(), None),
                Some(kind) => (
                    str_field(kind, "type").unwrap_or_default().to_string(),
                    str_field(kind, "move_path").map(str::to_string),
                ),
                None => (String::new(), None),
            };
            Some(FileChangeEntry {
                kind,
                path,
                diff: str_field(change, "diff").unwrap_or_default().to_string(),
                move_path,
            })
        })
        .collect()
}

fn file_change_tool_line(item: &Value, changes: &[FileChangeEntry]) -> String {
    let status = str_field(item, "status").unwrap_or("unknown");
    if changes.is_empty() {
        return format!("file change [{status}]");
    }
    let parts: Vec<String> = changes
        .iter()
        .map(|change| match (&change.kind, &change.move_path) {
            (kind, Some(move_path)) if !kind.is_empty() => {
                format!("{kind} {} -> {move_path}", change.path)
            }
            (kind, None) if !kind.is_empty() => format!("{kind} {}", change.path),
            (_, Some(move_path)) => format!("{} -> {move_path}", change.path),
            _ => change.path.clone(),
        })
        .collect();
    truncate_chars(
        &format!("file change [{status}]: {}", parts.join(", ")),
        1_000,
    )
}

/// Human-readable patch summary stored for a later file-change approval.
fn build_file_change_summary(changes: &[FileChangeEntry]) -> String {
    let mut lines: Vec<String> = Vec::new();
    for change in changes {
        let mut heading = String::new();
        if !change.kind.is_empty() {
            heading.push_str(&change.kind);
            heading.push(' ');
        }
        heading.push_str(&change.path);
        if let Some(move_path) = change.move_path.as_deref().filter(|p| !p.trim().is_empty()) {
            heading.push_str(&format!(" -> {move_path}"));
        }
        lines.push(heading);
        let diff = change.diff.trim();
        if !diff.is_empty() {
            lines.push(truncate_chars(diff, 400));
        }
    }
    truncate_chars(&lines.join("\n"), 2_000)
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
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

/// Collapses whitespace/control characters to single spaces, then caps.
fn one_line(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut last_was_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !last_was_space {
                out.push(' ');
                last_was_space = true;
            }
        } else {
            out.push(ch);
            last_was_space = false;
        }
    }
    truncate_chars(out.trim(), max)
}

fn summarize_tool_input(input: &Value) -> String {
    const CAP: usize = 240;
    match input {
        Value::String(text) => one_line(text, CAP),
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
                    return one_line(text, CAP);
                }
            }
            serde_json::to_string(input)
                .map(|json| one_line(&json, CAP))
                .unwrap_or_default()
        }
        Value::Null => String::new(),
        _ => serde_json::to_string(input)
            .map(|json| one_line(&json, CAP))
            .unwrap_or_default(),
    }
}

// ---------------------------------------------------------------------------
// Bounded line reading
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
enum LineOutcome {
    Line(Vec<u8>),
    Oversized,
    Eof,
}

/// Reads `\n`-terminated lines without ever buffering more than
/// `max_line_bytes` of a single line; oversized lines are discarded up to
/// their newline and reported once as [`LineOutcome::Oversized`].
struct BoundedLineReader<R> {
    reader: BufReader<R>,
    pending: Vec<u8>,
    discarding: bool,
    max_line_bytes: usize,
}

impl<R: tokio::io::AsyncRead + Unpin> BoundedLineReader<R> {
    fn new(inner: R) -> Self {
        Self {
            reader: BufReader::with_capacity(64 * 1024, inner),
            pending: Vec::new(),
            discarding: false,
            max_line_bytes: MAX_STDOUT_LINE_BYTES,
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

// ---------------------------------------------------------------------------
// Background tasks: stdin writer, stdout reader, stderr drain
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum InboundMsg {
    Line(Vec<u8>),
    Oversized,
    Eof,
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

async fn run_reader(stdout: ChildStdout, tx: UnboundedSender<InboundMsg>) {
    let mut reader = BoundedLineReader::new(stdout);
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading codex app-server stdout failed");
                let _ = tx.send(InboundMsg::Eof);
                return;
            }
        };
        let msg = match outcome {
            LineOutcome::Eof => InboundMsg::Eof,
            LineOutcome::Oversized => InboundMsg::Oversized,
            LineOutcome::Line(bytes) => InboundMsg::Line(bytes),
        };
        let is_eof = matches!(msg, InboundMsg::Eof);
        if tx.send(msg).is_err() {
            return;
        }
        if is_eof {
            return;
        }
    }
}

async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    events: Sender<AgentEvent>,
) -> Vec<String> {
    let mut reader = BoundedLineReader::new(stderr);
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut send_open = true;
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading codex app-server stderr failed");
                break;
            }
        };
        let capped = match outcome {
            LineOutcome::Eof => break,
            LineOutcome::Oversized => {
                "codex app-server stderr: oversized line discarded".to_string()
            }
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                truncate_chars(line, 500)
            }
        };
        tracing::warn!(stderr = %capped, "codex app-server stderr");
        tail.push_back(capped.clone());
        while tail.len() > STDERR_TAIL_LINES {
            tail.pop_front();
        }
        if send_open {
            let event = AgentEvent::Status(format!("stderr: {capped}"));
            // A slow/absent receiver must never stall draining: drop the
            // status after a bounded wait, but keep consuming stderr.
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

// ---------------------------------------------------------------------------
// Process lifecycle
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn signal_group(child: &Child, signal: i32) {
    if let Some(pid) = child.id() {
        // SAFETY: pid is our just-spawned direct child; negative pid targets
        // its process group. A raced exit yields ESRCH, ignored.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_child: &Child, _signal: i32) {}

/// SIGTERM to the process group, grace, SIGKILL, reap. Bounded to ~4s.
async fn terminate_and_reap(child: &mut Child) {
    #[cfg(unix)]
    signal_group(child, libc::SIGTERM);
    if tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .is_ok()
    {
        return;
    }
    #[cfg(unix)]
    signal_group(child, libc::SIGKILL);
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
}

// ---------------------------------------------------------------------------
// The run itself: phased state machine over inbound frames
// ---------------------------------------------------------------------------

/// Runs one prompt through the Codex app-server, streaming
/// [`AgentEvent`]s to `events` until the turn completes, `cancel` fires,
/// or the receiver is dropped. Supported approval requests are forwarded
/// as [`AgentEvent::Approval`] and answered from `decisions`; see the
/// module docs for the full protocol and permission semantics.
pub(crate) async fn run(
    request: RunRequest,
    events: Sender<AgentEvent>,
    decisions: Receiver<ApprovalDecision>,
    cancel: CancellationToken,
) -> Result<()> {
    let program = resolve_program();
    run_inner(
        request,
        events,
        decisions,
        cancel,
        program,
        APP_SERVER_ARGS.iter().map(|s| s.to_string()).collect(),
    )
    .await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Initialize,
    ThreadStart,
    ThreadResume,
    TurnStart,
    TurnInterrupt,
}

impl PendingKind {
    fn method(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::ThreadStart => "thread/start",
            Self::ThreadResume => "thread/resume",
            Self::TurnStart => "turn/start",
            Self::TurnInterrupt => "turn/interrupt",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initialize,
    ThreadSetup,
    TurnStart,
    Running,
    Cancelling,
}

struct PendingApproval {
    server_id: Value,
    kind: ApprovalKind,
}

enum LoopEnd {
    Completed,
    Cancelled,
    ReceiverClosed,
    Failed(anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmitOutcome {
    Sent,
    Closed,
    CancelledNow,
}

async fn emit_event(
    events: &Sender<AgentEvent>,
    cancel: &CancellationToken,
    cancellable: bool,
    event: AgentEvent,
) -> EmitOutcome {
    if cancellable && cancel.is_cancelled() {
        return EmitOutcome::CancelledNow;
    }
    if cancellable {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => EmitOutcome::CancelledNow,
            sent = events.send(event) => {
                if sent.is_ok() { EmitOutcome::Sent } else { EmitOutcome::Closed }
            }
        }
    } else {
        match events.send(event).await {
            Ok(()) => EmitOutcome::Sent,
            Err(_) => EmitOutcome::Closed,
        }
    }
}

fn send_out(out_tx: &UnboundedSender<Value>, value: Value) -> Result<()> {
    out_tx
        .send(value)
        .map_err(|_| anyhow!("failed to write to codex app-server stdin (stdin closed)"))
}

/// Answers every pending approval with a one-time decline. Used whenever no
/// authenticated decision can be expected any more (cancellation, closed
/// decision channel, receiver loss, failure): approval is never implicit.
fn decline_all_pending(
    pending: &mut HashMap<String, PendingApproval>,
    out_tx: &UnboundedSender<Value>,
) {
    let drained: Vec<PendingApproval> = pending.drain().map(|(_, approval)| approval).collect();
    for approval in drained {
        let _ = out_tx.send(build_approval_response(
            &approval.server_id,
            approval.kind,
            false,
        ));
    }
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn run_inner(
    request: RunRequest,
    events: Sender<AgentEvent>,
    mut decisions: Receiver<ApprovalDecision>,
    cancel: CancellationToken,
    program: String,
    program_args: Vec<String>,
) -> Result<()> {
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
    let cwd = match tokio::fs::canonicalize(&request.cwd).await {
        Ok(path) => path,
        Err(_) => request.cwd.clone(),
    };
    let prompt = request.prompt.clone();
    let writable = request.writable;
    let full_access = request.full_access;

    tracing::info!(
        provider = "codex-app",
        model = model.as_deref().unwrap_or_default(),
        resuming = session_id.is_some(),
        writable,
        cwd = %cwd.display(),
        prompt_chars = prompt.chars().count(),
        binary = %program,
        "starting codex app-server process",
    );

    let mut cmd = Command::new(&program);
    cmd.args(&program_args)
        .envs(request.env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn `{program}` for provider `codex-app`; \
             check it is installed and on PATH, or set T3_CODEX_BIN or CODEX_BIN"
        )
    })?;

    let stdin = child
        .stdin
        .take()
        .context("codex app-server stdin was not piped")?;
    let stdout = child
        .stdout
        .take()
        .context("codex app-server stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("codex app-server stderr was not piped")?;

    let stderr_handle = {
        let sender = events.clone();
        tokio::spawn(async move { drain_stderr(stderr, sender).await })
    };
    let (out_tx, out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_handle = tokio::spawn(run_writer(stdin, out_rx));
    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<InboundMsg>();
    let reader_handle = tokio::spawn(run_reader(stdout, in_tx));

    let mut parser = NotificationParser::new();
    let mut pending_requests: HashMap<u64, PendingKind> = HashMap::new();
    let mut pending_approvals: HashMap<String, PendingApproval> = HashMap::new();
    let mut next_request_id: u64 = 2;
    let mut next_approval_seq: u64 = 1;
    let mut thread_id: Option<String> = None;
    let mut turn_id: Option<String> = None;
    let mut phase = Phase::Initialize;
    let mut deadline: Option<Instant> = Some(Instant::now() + INITIALIZE_TIMEOUT);
    let mut decisions_closed = false;
    let mut interrupt_sent = false;

    pending_requests.insert(1, PendingKind::Initialize);
    let mut end: Option<LoopEnd> = match send_out(
        &out_tx,
        request_frame(1, "initialize", build_initialize_params()),
    ) {
        Ok(()) => None,
        Err(err) => Some(LoopEnd::Failed(err)),
    };

    while end.is_none() {
        // Cancellation transition (also reached via the select branch below).
        if phase != Phase::Cancelling && cancel.is_cancelled() {
            decline_all_pending(&mut pending_approvals, &out_tx);
            if !interrupt_sent && let (Some(tid), Some(turn)) = (thread_id.clone(), turn_id.clone())
            {
                let id = alloc_request_id(&mut next_request_id);
                pending_requests.insert(id, PendingKind::TurnInterrupt);
                let _ = send_out(
                    &out_tx,
                    request_frame(
                        id,
                        "turn/interrupt",
                        build_turn_interrupt_params(&tid, &turn),
                    ),
                );
                interrupt_sent = true;
            }
            phase = Phase::Cancelling;
            if thread_id.is_none() || turn_id.is_none() {
                // No turn is known to interrupt; cleanup terminates the
                // process group instead.
                end = Some(LoopEnd::Cancelled);
                break;
            }
            deadline = Some(Instant::now() + CANCEL_GRACE);
            continue;
        }
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            end = Some(match phase {
                Phase::Cancelling => LoopEnd::Cancelled,
                Phase::Initialize => LoopEnd::Failed(anyhow!(
                    "codex app-server did not answer initialize within {}s",
                    INITIALIZE_TIMEOUT.as_secs()
                )),
                Phase::ThreadSetup => LoopEnd::Failed(anyhow!(
                    "codex app-server did not answer thread setup within {}s",
                    THREAD_SETUP_TIMEOUT.as_secs()
                )),
                Phase::TurnStart => LoopEnd::Failed(anyhow!(
                    "codex app-server did not answer turn/start within {}s",
                    TURN_START_TIMEOUT.as_secs()
                )),
                Phase::Running => LoopEnd::Failed(anyhow!(
                    "codex app-server turn deadline exceeded unexpectedly"
                )),
            });
            break;
        }

        let deadline_snapshot = deadline;
        tokio::select! {
            biased;
            _ = cancel.cancelled(), if phase != Phase::Cancelling => {
                // Loop top performs the transition.
            }
            _ = sleep_until_opt(deadline_snapshot), if deadline_snapshot.is_some() => {
                // Loop top handles the expired deadline.
            }
            decision = decisions.recv(), if !decisions_closed => {
                match decision {
                    Some(decision) => {
                        match pending_approvals.remove(&decision.request_id) {
                            Some(pending) => {
                                let response = build_approval_response(
                                    &pending.server_id,
                                    pending.kind,
                                    decision.approved,
                                );
                                if let Err(err) = send_out(&out_tx, response) {
                                    end = Some(if phase == Phase::Cancelling {
                                        LoopEnd::Cancelled
                                    } else {
                                        LoopEnd::Failed(err)
                                    });
                                    break;
                                }
                                let title = format!(
                                    "approval {}: {}",
                                    if decision.approved { "accepted" } else { "declined" },
                                    pending.kind_label()
                                );
                                match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status(truncate_chars(&title, 300))).await {
                                    EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                                    EmitOutcome::Closed => {
                                        end = Some(LoopEnd::ReceiverClosed);
                                        break;
                                    }
                                }
                            }
                            None => {
                                tracing::debug!(
                                    request_id = %decision.request_id,
                                    "ignoring approval decision for unknown codex approval request"
                                );
                            }
                        }
                    }
                    None => {
                        decisions_closed = true;
                        decline_all_pending(&mut pending_approvals, &out_tx);
                    }
                }
            }
            inbound = in_rx.recv() => {
                let msg = match inbound {
                    Some(msg @ InboundMsg::Line(_)) => msg,
                    Some(InboundMsg::Oversized) => {
                        match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status("codex app-server stdout: oversized line discarded".to_string())).await {
                            EmitOutcome::Sent | EmitOutcome::CancelledNow => continue,
                            EmitOutcome::Closed => {
                                end = Some(LoopEnd::ReceiverClosed);
                                break;
                            }
                        }
                    }
                    Some(InboundMsg::Eof) | None => {
                        end = Some(match phase {
                            Phase::Cancelling => LoopEnd::Cancelled,
                            _ if parser.terminal_error.is_some() => LoopEnd::Failed(anyhow!(
                                "{}",
                                parser.terminal_error.as_deref().unwrap_or_default()
                            )),
                            Phase::Initialize => LoopEnd::Failed(anyhow!(
                                "codex app-server exited before initialize completed"
                            )),
                            Phase::ThreadSetup => LoopEnd::Failed(anyhow!(
                                "codex app-server exited before thread setup completed"
                            )),
                            Phase::TurnStart => LoopEnd::Failed(anyhow!(
                                "codex app-server exited before turn/start completed"
                            )),
                            Phase::Running => LoopEnd::Failed(anyhow!(
                                "codex app-server exited before turn completed"
                            )),
                        });
                        break;
                    }
                };
                let InboundMsg::Line(bytes) = msg else {
                    unreachable!("oversized and eof handled above");
                };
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
                            "non-JSON codex app-server stdout line",
                        );
                        match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status(truncate_chars(trimmed, 1_000))).await {
                            EmitOutcome::Sent | EmitOutcome::CancelledNow => continue,
                            EmitOutcome::Closed => {
                                end = Some(LoopEnd::ReceiverClosed);
                                break;
                            }
                        }
                    }
                };

                match classify_frame(&value) {
                    FrameKind::Response => {
                        let Some(id_value) = value.get("id") else {
                            continue;
                        };
                        let Some(numeric_id) = response_numeric_id(id_value) else {
                            tracing::debug!("ignoring codex response with non-numeric id");
                            continue;
                        };
                        let Some(kind) = pending_requests.remove(&numeric_id) else {
                            tracing::debug!(id = numeric_id, "ignoring unmatched codex response");
                            continue;
                        };
                        if let Some(error) = value.get("error") {
                            let message = rpc_error_message(error);
                            if kind == PendingKind::TurnInterrupt {
                                tracing::debug!(error = %message, "turn/interrupt was not accepted");
                                continue;
                            }
                            end = Some(LoopEnd::Failed(anyhow!(
                                "codex app-server {} failed: {}",
                                kind.method(),
                                message
                            )));
                            break;
                        }
                        let result = value.get("result").cloned().unwrap_or(Value::Null);
                        match kind {
                            PendingKind::Initialize => {
                                if !result.is_object() && !result.is_null() {
                                    end = Some(LoopEnd::Failed(anyhow!(
                                        "codex app-server initialize response is not a JSON object"
                                    )));
                                    break;
                                }
                                if let Err(err) = send_out(&out_tx, notification_frame("initialized")) {
                                    end = Some(LoopEnd::Failed(err));
                                    break;
                                }
                                let id = alloc_request_id(&mut next_request_id);
                                let (method, params, pending_kind) = match session_id.as_deref() {
                                    Some(existing) => (
                                        "thread/resume",
                                        build_thread_resume_params(existing, &cwd, model.as_deref(), writable, full_access),
                                        PendingKind::ThreadResume,
                                    ),
                                    None => (
                                        "thread/start",
                                        build_thread_start_params(&cwd, model.as_deref(), writable, full_access),
                                        PendingKind::ThreadStart,
                                    ),
                                };
                                pending_requests.insert(id, pending_kind);
                                if let Err(err) = send_out(&out_tx, request_frame(id, method, params)) {
                                    end = Some(LoopEnd::Failed(err));
                                    break;
                                }
                                phase = Phase::ThreadSetup;
                                deadline = Some(Instant::now() + THREAD_SETUP_TIMEOUT);
                            }
                            PendingKind::ThreadStart | PendingKind::ThreadResume => {
                                let new_thread_id = result
                                    .pointer("/thread/id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .map(str::to_string)
                                    .or_else(|| {
                                        str_field(&result, "threadId")
                                            .filter(|s| !s.trim().is_empty())
                                            .map(str::to_string)
                                    })
                                    .or_else(|| {
                                        str_field(&result, "id")
                                            .filter(|s| !s.trim().is_empty())
                                            .map(str::to_string)
                                    })
                                    // A thread/started notification may have
                                    // already identified the thread.
                                    .or_else(|| thread_id.clone());
                                let Some(new_thread_id) = new_thread_id else {
                                    end = Some(LoopEnd::Failed(anyhow!(
                                        "codex app-server {} response did not include a thread id",
                                        kind.method()
                                    )));
                                    break;
                                };
                                if thread_id.is_none() {
                                    thread_id = Some(new_thread_id.clone());
                                }
                                if let Some(event) = parser.session_event(&new_thread_id) {
                                    match emit_event(&events, &cancel, phase != Phase::Cancelling, event).await {
                                        EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                                        EmitOutcome::Closed => {
                                            end = Some(LoopEnd::ReceiverClosed);
                                            break;
                                        }
                                    }
                                }
                                let Some(current_thread) = thread_id.clone() else {
                                    end = Some(LoopEnd::Failed(anyhow!(
                                        "codex app-server thread id was lost during setup"
                                    )));
                                    break;
                                };
                                let id = alloc_request_id(&mut next_request_id);
                                pending_requests.insert(id, PendingKind::TurnStart);
                                if let Err(err) = send_out(
                                    &out_tx,
                                    request_frame(
                                        id,
                                        "turn/start",
                                        build_turn_start_params(
                                            &current_thread,
                                            &cwd,
                                            &prompt,
                                            model.as_deref(),
                                            writable,
                                            full_access,
                                            &request.images,
                                        ),
                                    ),
                                ) {
                                    end = Some(LoopEnd::Failed(err));
                                    break;
                                }
                                phase = Phase::TurnStart;
                                deadline = Some(Instant::now() + TURN_START_TIMEOUT);
                            }
                            PendingKind::TurnStart => {
                                let new_turn_id = result
                                    .pointer("/turn/id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .map(str::to_string)
                                    .or_else(|| {
                                        str_field(&result, "turnId")
                                            .filter(|s| !s.trim().is_empty())
                                            .map(str::to_string)
                                    })
                                    .or_else(|| {
                                        str_field(&result, "id")
                                            .filter(|s| !s.trim().is_empty())
                                            .map(str::to_string)
                                    });
                                if let Some(new_turn_id) = new_turn_id
                                    && turn_id.is_none()
                                {
                                    turn_id = Some(new_turn_id);
                                }
                                phase = Phase::Running;
                                deadline = None;
                            }
                            PendingKind::TurnInterrupt => {
                                // Turn completion (or the cancel grace
                                // deadline) ends the run.
                            }
                        }
                    }
                    FrameKind::Notification { method, params } => {
                        let (n_thread_id, n_turn_id) = notification_ids(&params);
                        let foreign_thread = match (thread_id.as_deref(), n_thread_id.as_deref()) {
                            (Some(known), Some(incoming)) => known != incoming,
                            _ => false,
                        };
                        let foreign_turn = match (turn_id.as_deref(), n_turn_id.as_deref()) {
                            (Some(known), Some(incoming)) => known != incoming,
                            _ => false,
                        };
                        if foreign_thread || foreign_turn {
                            tracing::debug!(
                                method = %method,
                                "ignoring codex notification for a different thread or turn"
                            );
                            continue;
                        }
                        if thread_id.is_none() {
                            thread_id = n_thread_id.clone();
                        }
                        if turn_id.is_none() {
                            turn_id = n_turn_id.clone();
                        }
                        let parsed = parser.parse_notification(&method, &params);
                        let mut stop_for_emit: Option<LoopEnd> = None;
                        let mut cancelled_during_emit = false;
                        for event in parsed.events {
                            match emit_event(&events, &cancel, phase != Phase::Cancelling, event).await {
                                EmitOutcome::Sent => {}
                                EmitOutcome::CancelledNow => {
                                    cancelled_during_emit = true;
                                    break;
                                }
                                EmitOutcome::Closed => {
                                    stop_for_emit = Some(LoopEnd::ReceiverClosed);
                                    break;
                                }
                            }
                        }
                        if let Some(stop) = stop_for_emit {
                            end = Some(stop);
                            break;
                        }
                        if cancelled_during_emit {
                            continue;
                        }
                        if let Some(outcome) = parsed.turn_outcome {
                            end = Some(match outcome {
                                TurnOutcome::Failed(message) => {
                                    if phase == Phase::Cancelling {
                                        LoopEnd::Cancelled
                                    } else {
                                        LoopEnd::Failed(anyhow!("{message}"))
                                    }
                                }
                                TurnOutcome::Completed | TurnOutcome::Interrupted => {
                                    if phase == Phase::Cancelling {
                                        LoopEnd::Cancelled
                                    } else {
                                        LoopEnd::Completed
                                    }
                                }
                            });
                            break;
                        }
                    }
                    FrameKind::ServerRequest { id, method, params } => {
                        let known_summary = if method == "item/fileChange/requestApproval" {
                            params
                                .get("itemId")
                                .and_then(Value::as_str)
                                .and_then(|item_id| parser.file_change_summary(item_id))
                                .map(str::to_string)
                        } else {
                            None
                        };
                        match parse_approval_request(&method, &params, known_summary.as_deref()) {
                            Ok(approval)
                                if thread_id.as_deref().is_some_and(|known| known != approval.thread_id)
                                    || turn_id.as_deref().is_some_and(|known| known != approval.turn_id) =>
                            {
                                let _ = send_out(
                                    &out_tx,
                                    error_frame(
                                        &id,
                                        -32602,
                                        "approval request is not for the active codex thread or turn",
                                    ),
                                );
                                match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status(format!("rejected codex approval for a different thread or turn: {}", truncate_chars(&approval.title, 200)))).await {
                                    EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                                    EmitOutcome::Closed => {
                                        end = Some(LoopEnd::ReceiverClosed);
                                        break;
                                    }
                                }
                            }
                            Ok(approval) => {
                                if thread_id.is_none() {
                                    thread_id = Some(approval.thread_id.clone());
                                }
                                if turn_id.is_none() {
                                    turn_id = Some(approval.turn_id.clone());
                                }
                                if phase == Phase::Cancelling || decisions_closed {
                                    // Nobody can decide any more: decline
                                    // immediately instead of forwarding.
                                    let _ = send_out(
                                        &out_tx,
                                        build_approval_response(&id, approval.kind, false),
                                    );
                                    continue;
                                }
                                let request_id = format!("codex-approval-{next_approval_seq}");
                                next_approval_seq = next_approval_seq.wrapping_add(1);
                                pending_approvals.insert(
                                    request_id.clone(),
                                    PendingApproval {
                                        server_id: id.clone(),
                                        kind: approval.kind,
                                    },
                                );
                                match emit_event(
                                    &events,
                                    &cancel,
                                    phase != Phase::Cancelling,
                                    AgentEvent::Approval {
                                        request_id,
                                        title: approval.title.clone(),
                                        details: approval.details.clone(),
                                    },
                                ).await {
                                    EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                                    EmitOutcome::Closed => {
                                        end = Some(LoopEnd::ReceiverClosed);
                                        break;
                                    }
                                }
                            }
                            Err(rejection) => {
                                if send_out(
                                    &out_tx,
                                    error_frame(&id, rejection.code, &rejection.message),
                                ).is_err()
                                    && phase != Phase::Cancelling
                                {
                                    end = Some(LoopEnd::Failed(anyhow!(
                                        "failed to reject unsupported codex server request {method}"
                                    )));
                                    break;
                                }
                                match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status(format!("rejected unsupported codex server request: {}", truncate_chars(&rejection.message, 300)))).await {
                                    EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                                    EmitOutcome::Closed => {
                                        end = Some(LoopEnd::ReceiverClosed);
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    FrameKind::Invalid => {
                        tracing::debug!(
                            frame = %truncate_chars(trimmed, 200),
                            "ignoring malformed codex app-server frame"
                        );
                        match emit_event(&events, &cancel, phase != Phase::Cancelling, AgentEvent::Status("codex app-server: malformed frame discarded".to_string())).await {
                            EmitOutcome::Sent | EmitOutcome::CancelledNow => {}
                            EmitOutcome::Closed => {
                                end = Some(LoopEnd::ReceiverClosed);
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    let end = end.expect("loop ends only with an outcome");
    let completed_gracefully = matches!(end, LoopEnd::Completed);
    if !completed_gracefully {
        decline_all_pending(&mut pending_approvals, &out_tx);
    }
    drop(out_tx);

    if completed_gracefully {
        match tokio::time::timeout(SHUTDOWN_EOF_WAIT, child.wait()).await {
            Ok(Ok(status)) => {
                if !status.success() {
                    tracing::warn!(status = %status, "codex app-server exited non-zero after turn completion");
                }
            }
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "waiting for codex app-server process failed");
            }
            Err(_) => {
                terminate_and_reap(&mut child).await;
            }
        }
    } else {
        terminate_and_reap(&mut child).await;
    }
    let stderr_tail = finish_stderr(stderr_handle).await;
    reader_handle.abort();
    writer_handle.abort();

    match end {
        LoopEnd::Completed => Ok(()),
        LoopEnd::Cancelled => {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                events.send(AgentEvent::Status("cancelled".to_string())),
            )
            .await;
            Ok(())
        }
        LoopEnd::ReceiverClosed => Ok(()),
        LoopEnd::Failed(err) => {
            if stderr_tail.is_empty() {
                Err(err)
            } else {
                let context = truncate_chars(&stderr_tail.join(" | "), 1_000);
                bail!("{err}; stderr: {context}")
            }
        }
    }
}

impl PendingApproval {
    fn kind_label(&self) -> &'static str {
        match self.kind {
            ApprovalKind::Command => "command",
            ApprovalKind::FileChange => "file change",
        }
    }
}

enum FrameKind {
    Response,
    Notification {
        method: String,
        params: Value,
    },
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    Invalid,
}

fn classify_frame(value: &Value) -> FrameKind {
    match value.get("method") {
        Some(Value::String(method)) => {
            let method = method.clone();
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            match value.get("id") {
                Some(id @ (Value::String(_) | Value::Number(_))) => FrameKind::ServerRequest {
                    id: id.clone(),
                    method,
                    params,
                },
                Some(_) => FrameKind::Invalid,
                None => FrameKind::Notification { method, params },
            }
        }
        Some(_) => FrameKind::Invalid,
        None => {
            if value.get("id").is_some()
                && (value.get("result").is_some() || value.get("error").is_some())
            {
                FrameKind::Response
            } else {
                FrameKind::Invalid
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn req(prompt: &str) -> RunRequest {
        RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: "codex".to_string(),
            model: None,
            cwd: PathBuf::from("/tmp"),
            prompt: prompt.to_string(),
            session_id: None,
            writable: false,
            full_access: false,
            mcp_servers: Vec::new(),
        }
    }

    #[test]
    fn codex_app_sends_typed_images_after_text() {
        let images = [crate::composer_image::ComposerImage {
            filename: "fixture.jpg".into(), mime: "image/jpeg", bytes: vec![1, 2, 3],
        }];
        let params = build_turn_start_params("t-1", Path::new("/tmp"), "look", None, false, false, &images);
        assert_eq!(params["input"], json!([
            { "type": "text", "text": "look" },
            { "type": "image", "url": "data:image/jpeg;base64,AQID" },
        ]));
    }

    // -- binary resolution ---------------------------------------------------

    #[test]
    fn resolve_program_prefers_explicit_overrides_then_codex() {
        assert_eq!(
            resolve_program_from_values(Some("/opt/codex"), Some("/other/codex")),
            "/opt/codex"
        );
        assert_eq!(
            resolve_program_from_values(Some("  "), Some(" /other/codex ")),
            "/other/codex"
        );
        assert_eq!(resolve_program_from_values(None, Some("")), "codex");
        assert_eq!(resolve_program_from_values(None, None), "codex");
    }

    #[cfg(unix)]
    #[test]
    fn command_available_requires_executable_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain-tool");
        std::fs::write(&plain, "echo hi\n").unwrap();
        let exec = dir.path().join("exec-tool");
        std::fs::write(&exec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(command_available(&exec.to_string_lossy()));
        assert!(!command_available(&plain.to_string_lossy()));
        assert!(!command_available(
            &dir.path().join("missing").to_string_lossy()
        ));
        let path_var = std::env::join_paths([dir.path()]).unwrap();
        assert!(std::env::split_paths(&path_var).any(|d| is_executable(&d.join("exec-tool"))));
    }

    // -- wire builders ---------------------------------------------------------

    #[test]
    fn initialize_params_are_conservative() {
        let params = build_initialize_params();
        assert_eq!(params["clientInfo"]["name"], "workbench");
        assert!(!params["clientInfo"]["version"].as_str().unwrap().is_empty());
        assert_eq!(params["capabilities"]["experimentalApi"], false);
        let frame = request_frame(7, "initialize", params);
        assert_eq!(frame["id"], 7);
        assert_eq!(frame["method"], "initialize");
        assert!(frame.get("jsonrpc").is_none());
    }

    #[test]
    fn thread_and_turn_params_use_on_request_and_never_full_access() {
        let cwd = Path::new("/work/proj");
        for writable in [false, true] {
            let start = build_thread_start_params(cwd, Some("gpt-test"), writable, false);
            assert_eq!(start["cwd"], "/work/proj");
            assert_eq!(start["model"], "gpt-test");
            assert_eq!(start["approvalPolicy"], "on-request");
            assert_eq!(start["approvalsReviewer"], "user");
            assert_eq!(
                start["sandbox"],
                if writable {
                    "workspace-write"
                } else {
                    "read-only"
                }
            );

            let resume = build_thread_resume_params("t-1", cwd, None, writable, false);
            assert_eq!(resume["threadId"], "t-1");
            assert_eq!(resume["excludeTurns"], true);
            assert_eq!(resume["approvalPolicy"], "on-request");
            assert_eq!(resume["approvalsReviewer"], "user");
            assert!(resume.get("model").is_none());

            let turn = build_turn_start_params("t-1", cwd, "hello\nworld", None, writable, false, &[]);
            assert_eq!(turn["threadId"], "t-1");
            assert_eq!(turn["input"][0]["type"], "text");
            assert_eq!(turn["input"][0]["text"], "hello\nworld");
            assert_eq!(turn["approvalPolicy"], "on-request");
            assert_eq!(turn["approvalsReviewer"], "user");
            assert_eq!(
                turn["sandboxPolicy"]["type"],
                if writable {
                    "workspaceWrite"
                } else {
                    "readOnly"
                }
            );
            for value in [&start, &resume, &turn] {
                let encoded = value.to_string();
                assert!(!encoded.contains("danger"), "{encoded}");
                assert!(!encoded.contains("acceptForSession"), "{encoded}");
                assert!(!encoded.contains("\"never\""), "{encoded}");
            }
        }
        assert_eq!(
            build_turn_interrupt_params("t-1", "turn-9"),
            json!({"threadId": "t-1", "turnId": "turn-9"})
        );
    }

    #[test]
    fn response_id_matching_accepts_numeric_and_string_forms() {
        assert!(response_id_matches(&json!(3), 3));
        assert!(response_id_matches(&json!("3"), 3));
        assert!(!response_id_matches(&json!(4), 3));
        assert!(!response_id_matches(&json!("srv-1"), 3));
        assert_eq!(response_numeric_id(&json!(9)), Some(9));
        assert_eq!(response_numeric_id(&json!(null)), None);
    }

    // -- approval parsing ------------------------------------------------------

    #[test]
    fn command_approval_parses_with_details() {
        let params = json!({
            "itemId": "item-1",
            "threadId": "t-1",
            "turnId": "turn-1",
            "startedAtMs": 123,
            "command": "make tea\nnow",
            "cwd": "/work",
            "reason": "needs network",
            "proposedExecpolicyAmendment": ["make tea"],
            "networkApprovalContext": {"host": "example.test", "protocol": "https"},
        });
        let parsed =
            parse_approval_request("item/commandExecution/requestApproval", &params, None).unwrap();
        assert_eq!(parsed.kind, ApprovalKind::Command);
        assert_eq!(parsed.item_id, "item-1");
        assert!(parsed.title.contains("make tea now"), "{}", parsed.title);
        assert!(
            parsed.details.contains("make tea now"),
            "{}",
            parsed.details
        );
        assert!(parsed.details.contains("/work"), "{}", parsed.details);
        assert!(
            parsed.details.contains("needs network"),
            "{}",
            parsed.details
        );
        assert!(
            parsed.details.contains("https://example.test"),
            "{}",
            parsed.details
        );
        assert!(parsed.details.contains("one-time"), "{}", parsed.details);

        let response = build_approval_response(&json!("srv-1"), parsed.kind, true);
        assert_eq!(
            response,
            json!({"id": "srv-1", "result": {"decision": "accept"}})
        );
        let declined = build_approval_response(&json!(5), parsed.kind, false);
        assert_eq!(
            declined,
            json!({"id": 5, "result": {"decision": "decline"}})
        );
    }

    #[test]
    fn write_stdin_command_approval_is_supported() {
        let params = json!({
            "itemId": "i1", "threadId": "t1", "turnId": "u1", "startedAtMs": 1,
            "kind": "writeStdin",
        });
        let parsed =
            parse_approval_request("item/commandExecution/requestApproval", &params, None).unwrap();
        assert_eq!(parsed.kind, ApprovalKind::Command);
        assert!(parsed.title.contains("terminal"), "{}", parsed.title);
    }

    #[test]
    fn file_change_approval_includes_patch_summary() {
        let params = json!({
            "itemId": "fc-1", "threadId": "t1", "turnId": "u1", "startedAtMs": 1,
            "reason": "outside workspace", "grantRoot": "/elsewhere",
        });
        let parsed = parse_approval_request(
            "item/fileChange/requestApproval",
            &params,
            Some("update src/main.rs\n+hello"),
        )
        .unwrap();
        assert_eq!(parsed.kind, ApprovalKind::FileChange);
        assert!(parsed.details.contains("src/main.rs"), "{}", parsed.details);
        assert!(parsed.details.contains("only"), "{}", parsed.details);
        let response = build_approval_response(&json!(2), parsed.kind, true);
        assert_eq!(response["result"]["decision"], "accept");
        assert!(!response.to_string().contains("acceptForSession"));
    }

    #[test]
    fn unsupported_and_malformed_approvals_are_rejected() {
        let valid_ids = json!({
            "itemId": "i1", "threadId": "t1", "turnId": "u1", "startedAtMs": 1,
        });
        // Legacy approval methods: never forwarded.
        for method in ["applyPatchApproval", "execCommandApproval"] {
            let err = parse_approval_request(method, &valid_ids, None).unwrap_err();
            assert_eq!(err.code, -32601, "{method}");
        }
        // Permission grants: never forwarded (escalation guard).
        let err = parse_approval_request("item/permissions/requestApproval", &valid_ids, None)
            .unwrap_err();
        assert_eq!(err.code, -32601);
        // Unknown server requests.
        for method in [
            "item/tool/requestUserInput",
            "item/tool/call",
            "mcpServer/elicitation/request",
            "attestation/generate",
            "account/chatgptAuthTokens/refresh",
            "some/future/method",
        ] {
            let err = parse_approval_request(method, &valid_ids, None).unwrap_err();
            assert_eq!(err.code, -32601, "{method}");
        }
        // humanCommand checkpoint kind: not opted into.
        let mut params = valid_ids.clone();
        params["kind"] = json!("humanCommand");
        let err = parse_approval_request("item/commandExecution/requestApproval", &params, None)
            .unwrap_err();
        assert_eq!(err.code, -32601);
        // Unknown kind.
        params["kind"] = json!("teleport");
        let err = parse_approval_request("item/commandExecution/requestApproval", &params, None)
            .unwrap_err();
        assert_eq!(err.code, -32602);
        // Missing required ids.
        let err = parse_approval_request(
            "item/commandExecution/requestApproval",
            &json!({"threadId": "t1"}),
            None,
        )
        .unwrap_err();
        assert_eq!(err.code, -32602);
        // Non-object params.
        let err = parse_approval_request("item/fileChange/requestApproval", &json!("nope"), None)
            .unwrap_err();
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn frame_classification_distinguishes_requests_notifications_responses() {
        assert!(matches!(
            classify_frame(&json!({"method": "turn/started", "params": {}})),
            FrameKind::Notification { .. }
        ));
        assert!(matches!(
            classify_frame(
                &json!({"id": "s1", "method": "item/fileChange/requestApproval", "params": {}})
            ),
            FrameKind::ServerRequest { .. }
        ));
        assert!(matches!(
            classify_frame(&json!({"id": 3, "result": {}})),
            FrameKind::Response
        ));
        assert!(matches!(
            classify_frame(&json!({"id": 3, "error": {"code": 1, "message": "x"}})),
            FrameKind::Response
        ));
        assert!(matches!(
            classify_frame(&json!({"hello": "world"})),
            FrameKind::Invalid
        ));
    }

    // -- notification parsing --------------------------------------------------

    #[test]
    fn agent_message_deltas_stream_without_duplicating_completed_text() {
        let mut parser = NotificationParser::new();
        let mut parsed = parser.parse_notification(
            "item/agentMessage/delta",
            &json!({"itemId": "m1", "threadId": "t1", "turnId": "u1", "delta": "Hel"}),
        );
        assert_eq!(parsed.events, vec![AgentEvent::Delta("Hel".to_string())]);
        parsed = parser.parse_notification(
            "item/agentMessage/delta",
            &json!({"itemId": "m1", "threadId": "t1", "turnId": "u1", "delta": "lo"}),
        );
        assert_eq!(parsed.events, vec![AgentEvent::Delta("lo".to_string())]);
        // Completed item repeats the full text: must not emit it again.
        parsed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "m1", "type": "agentMessage", "text": "Hello"}}),
        );
        assert!(parsed.events.is_empty(), "{:?}", parsed.events);
        // A message with no deltas falls back to the completed text.
        parsed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "m2", "type": "agentMessage", "text": "Solo"}}),
        );
        assert_eq!(parsed.events, vec![AgentEvent::Text("Solo".to_string())]);
    }

    #[test]
    fn tool_items_become_status_lines() {
        let mut parser = NotificationParser::new();
        let started = parser.parse_notification(
            "item/started",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "c1", "type": "commandExecution", "command": "ls -la", "cwd": "/work", "status": "inProgress", "commandActions": []}}),
        );
        assert_eq!(
            started.events,
            vec![AgentEvent::Tool("$ ls -la".to_string())]
        );

        let completed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "c1", "type": "commandExecution", "command": "ls -la", "cwd": "/work", "status": "completed", "exitCode": 7, "commandActions": []}}),
        );
        assert_eq!(
            completed.events,
            vec![AgentEvent::Tool("$ ls -la (exit 7)".to_string())]
        );

        let file_change = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "f1", "type": "fileChange", "status": "completed", "changes": [{"path": "src/a.rs", "kind": {"type": "update"}, "diff": "@@"}, {"path": "src/b.rs", "kind": {"type": "add"}, "diff": "+x"}]}}),
        );
        assert_eq!(file_change.events.len(), 1);
        let AgentEvent::Tool(line) = &file_change.events[0] else {
            panic!("expected tool event: {:?}", file_change.events);
        };
        assert!(line.contains("update src/a.rs"), "{line}");
        assert!(line.contains("add src/b.rs"), "{line}");
        assert!(line.contains("completed"), "{line}");

        let mcp = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "m1", "type": "mcpToolCall", "server": "docs", "tool": "search", "status": "completed", "arguments": {"query": "rust"}}}),
        );
        assert!(
            matches!(&mcp.events[..], [AgentEvent::Tool(line)] if line.contains("mcp docs: search")),
            "{:?}",
            mcp.events
        );

        let web = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "w1", "type": "webSearch", "query": "codex app-server"}}),
        );
        assert!(
            matches!(&web.events[..], [AgentEvent::Tool(line)] if line.contains("web search: codex app-server")),
            "{:?}",
            web.events
        );
    }

    #[test]
    fn reasoning_and_plan_deltas_flush_once_at_completion() {
        let mut parser = NotificationParser::new();
        for delta in ["think", "ing"] {
            let parsed = parser.parse_notification(
                "item/reasoning/summaryTextDelta",
                &json!({"itemId": "r1", "threadId": "t1", "turnId": "u1", "summaryIndex": 0, "delta": delta}),
            );
            assert!(parsed.events.is_empty());
        }
        let parsed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "r1", "type": "reasoning", "summary": ["thinking"], "content": []}}),
        );
        assert_eq!(
            parsed.events,
            vec![AgentEvent::Status("thinking: thinking".to_string())]
        );
        // Buffer fallback when the completed item carries no text.
        parser.parse_notification(
            "item/reasoning/textDelta",
            &json!({"itemId": "r2", "threadId": "t1", "turnId": "u1", "contentIndex": 0, "delta": "buffered thought"}),
        );
        let parsed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "r2", "type": "reasoning", "summary": [], "content": []}}),
        );
        assert_eq!(
            parsed.events,
            vec![AgentEvent::Status("thinking: buffered thought".to_string())]
        );

        parser.parse_notification(
            "item/plan/delta",
            &json!({"itemId": "p1", "threadId": "t1", "turnId": "u1", "delta": "step "}),
        );
        let parsed = parser.parse_notification(
            "item/completed",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "p1", "type": "plan", "text": "step one"}}),
        );
        assert_eq!(
            parsed.events,
            vec![AgentEvent::Status("plan: step one".to_string())]
        );
    }

    #[test]
    fn file_change_start_is_remembered_for_approval_details() {
        let mut parser = NotificationParser::new();
        parser.parse_notification(
            "item/started",
            &json!({"threadId": "t1", "turnId": "u1", "item": {"id": "f1", "type": "fileChange", "status": "inProgress", "changes": [{"path": "a.txt", "kind": {"type": "add"}, "diff": "+hi"}]}}),
        );
        let summary = parser.file_change_summary("f1").unwrap();
        assert!(summary.contains("add a.txt"), "{summary}");
        assert!(summary.contains("+hi"), "{summary}");
    }

    #[test]
    fn turn_and_error_notifications_map_to_outcomes() {
        let mut parser = NotificationParser::new();
        let parsed = parser.parse_notification("thread/started", &json!({"thread": {"id": "t-1"}}));
        assert_eq!(parsed.events, vec![AgentEvent::Session("t-1".to_string())]);
        // Duplicate session ids are emitted once.
        let parsed = parser.parse_notification("thread/started", &json!({"thread": {"id": "t-1"}}));
        assert!(parsed.events.is_empty());
        assert!(parser.session_event("t-1").is_none());

        // Retrying errors are progress only.
        let parsed = parser.parse_notification(
            "error",
            &json!({"threadId": "t-1", "turnId": "u1", "willRetry": true, "error": {"message": "Reconnecting 1/5"}}),
        );
        assert_eq!(parsed.events.len(), 1);
        assert!(parser.terminal_error.is_none());

        // Non-retrying errors are terminal.
        let parsed = parser.parse_notification(
            "error",
            &json!({"threadId": "t-1", "turnId": "u1", "willRetry": false, "error": {"message": "boom"}}),
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("boom"));
        assert!(matches!(&parsed.events[..], [AgentEvent::Status(s)] if s.starts_with("error: ")));

        let mut parser = NotificationParser::new();
        let parsed = parser.parse_notification(
            "turn/completed",
            &json!({"threadId": "t-1", "turn": {"id": "u1", "status": "completed", "items": []}}),
        );
        assert_eq!(parsed.turn_outcome, Some(TurnOutcome::Completed));
        assert_eq!(
            parsed.events,
            vec![AgentEvent::Status("turn completed".to_string())]
        );

        let parsed = parser.parse_notification(
            "turn/completed",
            &json!({"threadId": "t-1", "turn": {"id": "u1", "status": "failed", "items": [], "error": {"message": "model broke"}}}),
        );
        assert_eq!(
            parsed.turn_outcome,
            Some(TurnOutcome::Failed("model broke".to_string()))
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("model broke"));

        let parsed = parser.parse_notification(
            "turn/completed",
            &json!({"threadId": "t-1", "turn": {"id": "u1", "status": "interrupted", "items": []}}),
        );
        assert_eq!(parsed.turn_outcome, Some(TurnOutcome::Interrupted));

        let parsed = parser.parse_notification(
            "warning",
            &json!({"threadId": "t-1", "message": "careful now"}),
        );
        assert_eq!(
            parsed.events,
            vec![AgentEvent::Status("careful now".to_string())]
        );
        let parsed =
            parser.parse_notification("some/future/notification", &json!({"threadId": "t-1"}));
        assert!(parsed.events.is_empty());
        assert!(parsed.turn_outcome.is_none());
    }

    #[tokio::test]
    async fn bounded_reader_discards_oversized_lines() {
        let mut data = vec![b'a'; 100_000];
        data.extend_from_slice(b"\nafter\n");
        let mut reader = BoundedLineReader::new(&data[..]);
        reader.max_line_bytes = 1024;
        assert_eq!(reader.next_line().await.unwrap(), LineOutcome::Oversized);
        assert_eq!(
            reader.next_line().await.unwrap(),
            LineOutcome::Line(b"after".to_vec())
        );
        assert_eq!(reader.next_line().await.unwrap(), LineOutcome::Eof);
    }

    // -- validation via run_inner (no process spawned) ------------------------

    async fn run_validation(request: RunRequest) -> Result<()> {
        let (events, _rx) = mpsc::channel(4);
        let (_dec_tx, dec_rx) = mpsc::channel(4);
        run_inner(
            request,
            events,
            dec_rx,
            CancellationToken::new(),
            "/definitely/not/a/codex".to_string(),
            vec![],
        )
        .await
    }

    #[tokio::test]
    async fn run_rejects_empty_prompt_bad_model_and_bad_cwd() {
        let mut request = req("   ");
        let err = run_validation(request.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("prompt must not be empty"), "{err}");

        request = req("hi");
        request.model = Some("--dangerously-bypass-approvals-and-sandbox".to_string());
        let err = run_validation(request.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid model"), "{err}");

        request = req("hi");
        request.cwd = PathBuf::from("/definitely/not/a/real/dir-xyz");
        let err = run_validation(request).await.unwrap_err().to_string();
        assert!(err.contains("working directory"), "{err}");
    }

    #[tokio::test]
    async fn run_precancelled_returns_ok_without_spawning() {
        let (events, mut rx) = mpsc::channel(4);
        let (_dec_tx, dec_rx) = mpsc::channel(4);
        let cancel = CancellationToken::new();
        cancel.cancel();
        run_inner(
            req("hi"),
            events,
            dec_rx,
            cancel,
            "/definitely/not/a/codex".to_string(),
            vec![],
        )
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn run_missing_binary_is_contextual_error() {
        let (events, _rx) = mpsc::channel(4);
        let (_dec_tx, dec_rx) = mpsc::channel(4);
        let dir = tempfile::tempdir().unwrap();
        let mut request = req("hi");
        request.cwd = dir.path().to_path_buf();
        let err = run_inner(
            request,
            events,
            dec_rx,
            CancellationToken::new(),
            dir.path()
                .join("no-such-codex")
                .to_string_lossy()
                .into_owned(),
            vec![],
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("failed to spawn"), "{err}");
        assert!(err.contains("T3_CODEX_BIN"), "{err}");
    }

    // -- fake app-server integration tests (no real model) ---------------------

    #[cfg(unix)]
    const FAKE_APP_SERVER: &str = r###"#!/usr/bin/env python3
import json
import sys

log_path = sys.argv[1]
scenario = sys.argv[2]
log = open(log_path, "a", buffering=1)
stage = "init"
thread_id = "thread-1"
turn_id = "turn-1"

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def notify(method, params):
    send({"method": method, "params": params})

def delta(text):
    notify("item/agentMessage/delta", {"itemId": "msg-1", "threadId": thread_id, "turnId": turn_id, "delta": text})

def finish(status="completed", error=None):
    turn = {"id": turn_id, "status": status, "items": []}
    if error is not None:
        turn["error"] = error
    notify("turn/completed", {"threadId": thread_id, "turn": turn})

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    log.write(line + "\n")
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if "method" not in msg:
        # Response to one of our server->client requests.
        if stage == "await_command_approval" and "result" in msg:
            stage = "done"
            delta("approved-ish")
            finish()
        elif stage == "await_file_approval" and "result" in msg:
            stage = "done"
            delta("patched")
            finish()
        elif stage == "await_legacy":
            stage = "done"
            delta("after-legacy-reject")
            finish()
        continue
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        if scenario == "init_error":
            send({"id": mid, "error": {"code": -32000, "message": "stub init boom"}})
        else:
            send({"id": mid, "result": {"userAgent": "stub/1.0", "codexHome": "/tmp", "platformFamily": "unix", "platformOs": "linux"}})
    elif method == "initialized":
        pass
    elif method == "thread/start":
        notify("thread/started", {"thread": {"id": thread_id}})
        send({"id": mid, "result": {"thread": {"id": thread_id}}})
    elif method == "thread/resume":
        thread_id = params.get("threadId", thread_id)
        send({"id": mid, "result": {"thread": {"id": thread_id}}})
    elif method == "turn/start":
        send({"id": mid, "result": {"turn": {"id": turn_id, "status": "inProgress", "items": []}}})
        notify("turn/started", {"threadId": thread_id, "turn": {"id": turn_id, "status": "inProgress", "items": []}})
        if scenario == "happy":
            notify("item/started", {"threadId": thread_id, "turnId": turn_id, "item": {"id": "cmd-1", "type": "commandExecution", "command": "ls", "cwd": params.get("cwd"), "status": "inProgress", "commandActions": []}})
            notify("item/completed", {"threadId": thread_id, "turnId": turn_id, "item": {"id": "cmd-1", "type": "commandExecution", "command": "ls", "cwd": params.get("cwd"), "status": "completed", "exitCode": 0, "commandActions": []}})
            delta("Hel")
            delta("lo")
            notify("item/completed", {"threadId": thread_id, "turnId": turn_id, "item": {"id": "msg-1", "type": "agentMessage", "text": "Hello"}})
            finish()
        elif scenario == "approval_command":
            stage = "await_command_approval"
            send({"id": "srv-cmd-1", "method": "item/commandExecution/requestApproval", "params": {"itemId": "item-1", "threadId": thread_id, "turnId": turn_id, "startedAtMs": 1, "command": "make tea", "cwd": params.get("cwd"), "reason": "stub approval"}})
        elif scenario == "approval_file":
            notify("item/started", {"threadId": thread_id, "turnId": turn_id, "item": {"id": "fc-1", "type": "fileChange", "status": "inProgress", "changes": [{"path": "a.txt", "kind": {"type": "add"}, "diff": "+hi"}]}})
            stage = "await_file_approval"
            send({"id": 43, "method": "item/fileChange/requestApproval", "params": {"itemId": "fc-1", "threadId": thread_id, "turnId": turn_id, "startedAtMs": 1, "reason": "stub patch"}})
        elif scenario == "legacy":
            stage = "await_legacy"
            send({"id": 77, "method": "applyPatchApproval", "params": {"callId": "c1", "conversationId": thread_id, "fileChanges": {}}})
        elif scenario == "cancel":
            delta("partial")
            stage = "cancel_wait"
        elif scenario == "failed":
            finish("failed", {"message": "stub turn boom"})
    elif method == "turn/interrupt":
        send({"id": mid, "result": {}})
        finish("interrupted")
"###;

    #[cfg(unix)]
    fn write_fake_app_server(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-codex-app-server.py");
        std::fs::write(&script, FAKE_APP_SERVER).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        (script, dir.join("received.jsonl"))
    }

    #[cfg(unix)]
    fn read_log(log_path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(log_path).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    #[cfg(unix)]
    fn find_log<'a>(logs: &'a [Value], method: &str) -> Option<&'a Value> {
        logs.iter()
            .find(|entry| entry.get("method").and_then(Value::as_str) == Some(method))
    }

    /// Drives the fake app-server. When `approve` is `Some`, the first
    /// approval event is preceded by a bogus decision (unknown id, always
    /// approved) that must be ignored, then answered for real.
    #[cfg(unix)]
    async fn run_fake(
        scenario: &str,
        session_id: Option<&str>,
        writable: bool,
        approve: Option<bool>,
    ) -> (Result<()>, Vec<AgentEvent>, Vec<Value>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let (script, log_path) = write_fake_app_server(dir.path());
        let request = RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: "codex".to_string(),
            model: None,
            cwd: workspace,
            prompt: "Do the thing".to_string(),
            session_id: session_id.map(str::to_string),
            writable,
            full_access: false,
            mcp_servers: Vec::new(),
        };
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let (dec_tx, dec_rx) = mpsc::channel::<ApprovalDecision>(16);
        let run_handle = tokio::spawn(run_inner(
            request,
            tx,
            dec_rx,
            CancellationToken::new(),
            script.to_string_lossy().into_owned(),
            vec![
                log_path.to_string_lossy().into_owned(),
                scenario.to_string(),
            ],
        ));
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut answered_approval = false;
        loop {
            let event = match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(_) => panic!("timed out collecting fake app-server events for {scenario}"),
            };
            if !answered_approval
                && let Some(approved) = approve
                && let AgentEvent::Approval { request_id, .. } = &event
            {
                answered_approval = true;
                // Bogus decision first: unknown ids must never approve.
                let _ = dec_tx
                    .send(ApprovalDecision {
                        request_id: "codex-approval-bogus".to_string(),
                        approved: true,
                    })
                    .await;
                let _ = dec_tx
                    .send(ApprovalDecision {
                        request_id: request_id.clone(),
                        approved,
                    })
                    .await;
            }
            events.push(event);
        }
        let result = tokio::time::timeout(Duration::from_secs(15), run_handle)
            .await
            .expect("fake app-server run must finish promptly")
            .expect("run task panicked");
        let logs = read_log(&log_path);
        (result, events, logs, dir)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_happy_path_streams_deltas_and_completes() {
        let (result, events, logs, _dir) = run_fake("happy", None, false, None).await;
        result.expect("happy path succeeds");

        assert!(
            events.contains(&AgentEvent::Session("thread-1".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("Hel".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("lo".to_string())),
            "events: {events:?}"
        );
        assert!(
            !events.contains(&AgentEvent::Text("Hello".to_string())),
            "completed text must not duplicate deltas: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Tool(t) if t == "$ ls (exit 0)")),
            "command tool event missing: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Status(s) if s == "turn completed")),
            "turn completed status missing: {events:?}"
        );

        let init = find_log(&logs, "initialize").expect("initialize sent");
        assert_eq!(init["params"]["clientInfo"]["name"], "workbench");
        assert!(find_log(&logs, "initialized").is_some(), "logs: {logs:?}");

        let start = find_log(&logs, "thread/start").expect("thread/start sent");
        assert_eq!(start["params"]["sandbox"], "read-only");
        assert_eq!(start["params"]["approvalPolicy"], "on-request");
        assert_eq!(start["params"]["approvalsReviewer"], "user");

        let turn = find_log(&logs, "turn/start").expect("turn/start sent");
        assert_eq!(turn["params"]["threadId"], "thread-1");
        assert_eq!(turn["params"]["input"][0]["text"], "Do the thing");
        assert_eq!(turn["params"]["sandboxPolicy"]["type"], "readOnly");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_resume_uses_thread_resume_without_replay() {
        let (result, events, logs, _dir) = run_fake("happy", Some("thread-old"), true, None).await;
        result.expect("resume path succeeds");
        assert!(
            events.contains(&AgentEvent::Session("thread-old".to_string())),
            "events: {events:?}"
        );
        let resume = find_log(&logs, "thread/resume").expect("thread/resume sent");
        assert_eq!(resume["params"]["threadId"], "thread-old");
        assert_eq!(resume["params"]["excludeTurns"], true);
        assert_eq!(resume["params"]["sandbox"], "workspace-write");
        assert!(find_log(&logs, "thread/start").is_none());
        let turn = find_log(&logs, "turn/start").expect("turn/start sent");
        assert_eq!(turn["params"]["sandboxPolicy"]["type"], "workspaceWrite");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_command_approval_accept_and_decline() {
        for (approved, expected) in [(true, "accept"), (false, "decline")] {
            let (result, events, logs, _dir) =
                run_fake("approval_command", None, true, Some(approved)).await;
            result.expect("approval path succeeds");
            let approval = events.iter().find_map(|e| match e {
                AgentEvent::Approval { title, details, .. } => Some((title, details)),
                _ => None,
            });
            let (title, details) = approval.expect("approval event emitted");
            assert!(title.contains("make tea"), "title: {title}");
            assert!(details.contains("make tea"), "details: {details}");

            let replies: Vec<&Value> = logs
                .iter()
                .filter(|entry| entry.get("id").and_then(Value::as_str) == Some("srv-cmd-1"))
                .collect();
            assert_eq!(replies.len(), 1, "bogus decision must not reply: {logs:?}");
            assert_eq!(replies[0]["result"]["decision"], expected, "{logs:?}");
            assert!(
                !replies[0].to_string().contains("acceptForSession"),
                "{logs:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_file_approval_uses_item_patch_summary() {
        let (result, events, logs, _dir) = run_fake("approval_file", None, true, Some(true)).await;
        result.expect("file approval path succeeds");
        let approval = events.iter().find_map(|e| match e {
            AgentEvent::Approval { details, .. } => Some(details),
            _ => None,
        });
        let details = approval.expect("approval event emitted");
        assert!(details.contains("a.txt"), "details: {details}");
        let reply = logs
            .iter()
            .find(|entry| entry.get("id") == Some(&json!(43)))
            .expect("file approval answered");
        assert_eq!(reply["result"]["decision"], "accept");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_legacy_approval_is_rejected_without_user_prompt() {
        let (result, events, logs, _dir) = run_fake("legacy", None, false, None).await;
        result.expect("run continues after rejecting legacy approval");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentEvent::Approval { .. })),
            "legacy approval must never reach the user: {events:?}"
        );
        let reply = logs
            .iter()
            .find(|entry| entry.get("id") == Some(&json!(77)))
            .expect("legacy request answered with an error");
        assert_eq!(reply["error"]["code"], -32601, "{reply}");
        assert!(reply.get("result").is_none(), "{reply}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_failed_turn_and_init_error_are_errors() {
        let (result, _events, _logs, _dir) = run_fake("failed", None, false, None).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("stub turn boom"), "{err}");

        let (result, _events, _logs, _dir) = run_fake("init_error", None, false, None).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("stub init boom"), "{err}");
        assert!(err.contains("initialize"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_server_cancellation_interrupts_turn_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let (script, log_path) = write_fake_app_server(dir.path());
        let request = RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: "codex".to_string(),
            model: None,
            cwd: workspace,
            prompt: "Do the thing".to_string(),
            session_id: None,
            writable: false,
            full_access: false,
            mcp_servers: Vec::new(),
        };
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let (_dec_tx, dec_rx) = mpsc::channel::<ApprovalDecision>(16);
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let run_handle = tokio::spawn(run_inner(
            request,
            tx,
            dec_rx,
            run_cancel,
            script.to_string_lossy().into_owned(),
            vec![
                log_path.to_string_lossy().into_owned(),
                "cancel".to_string(),
            ],
        ));
        let mut events: Vec<AgentEvent> = Vec::new();
        let mut cancelled = false;
        loop {
            let event = match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(_) => panic!("timed out waiting for cancellation path"),
            };
            let is_partial = matches!(&event, AgentEvent::Delta(d) if d == "partial");
            events.push(event);
            if is_partial && !cancelled {
                cancelled = true;
                cancel.cancel();
            }
        }
        let result = tokio::time::timeout(Duration::from_secs(15), run_handle)
            .await
            .expect("cancelled run must return promptly")
            .expect("run task panicked");
        result.expect("cancellation is not an error");
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Status(s) if s == "cancelled")),
            "cancelled status missing: {events:?}"
        );
        let logs = read_log(&log_path);
        let interrupt = find_log(&logs, "turn/interrupt").expect("turn/interrupt sent");
        assert_eq!(interrupt["params"]["threadId"], "thread-1");
        assert_eq!(interrupt["params"]["turnId"], "turn-1");
        assert!(
            !format!("{logs:?}").contains("dangerFullAccess"),
            "{logs:?}"
        );
    }
}
