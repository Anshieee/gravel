//! Generic local ACP (Agent Client Protocol) adapter over stdio JSON-RPC.
//!
//! The parent dispatcher is expected to register this module as a provider
//! and call [`run`] for it. This module intentionally knows nothing about a
//! specific ACP agent product: it drives whichever explicitly configured
//! local executable speaks ACP v1 on its stdin/stdout.
//!
//! # Configuration
//!
//! * `WORKBENCH_ACP_COMMAND`: absolute path or bare executable name. There is
//!   no default command and no shell is ever involved; the value is passed
//!   as the single argv[0] to [`tokio::process::Command`].
//! * `WORKBENCH_ACP_ARGS`: optional JSON array of strings, e.g.
//!   `["--model", "x"]`. Absent/empty means no arguments. Any other shape is
//!   a configuration error (never partially applied).
//!
//! [`available`] is true only when a command is configured, the args parse,
//! and the command resolves to an executable file (bare names via `PATH`).
//!
//! # Protocol flow (v1)
//!
//! 1. `initialize` with `protocolVersion: 1` and conservative client
//!    capabilities (`fs` read/write false, `terminal` false,
//!    `auth.terminal` false, no elicitation/MCP/subagents).
//! 2. If `RunRequest::session_id` is present:
//!    `session/load` — but only when the agent advertised
//!    `agentCapabilities.loadSession == true`. There is deliberately no
//!    silent fallback to `session/new`, because that would drop the
//!    conversation the caller asked to resume; unsupported resumption is a
//!    clear error naming `loadSession`.
//!    Replay `session/update` notifications sent during the load are
//!    suppressed (they are history, not this turn's output), then a
//!    [`AgentEvent::Session`] for the loaded id is emitted.
//!    Otherwise `session/new` with the canonical absolute `cwd` and the
//!    environment's MCP servers (`RunRequest::mcp_servers`, empty when none is
//!    configured); the returned `sessionId` is emitted when the agent supports
//!    resumption.
//! 3. `session/prompt` with a single `{type: "text"}` content block.
//!
//! `RunRequest::model` is not sent: ACP v1 has no standard per-session
//! model field (only unstable config options), so a supplied model is
//! ignored (logged) rather than smuggled through an unstable extension.
//! `RunRequest::provider` is also not re-validated here — provider
//! selection is the dispatcher's job; this entry point is ACP-only by
//! construction.
//!
//! # `session/update` parsing
//!
//! `agent_message_chunk` text becomes [`AgentEvent::Delta`], thought chunks
//! become capped `Status("thinking: …")`, tool calls/updates become
//! [`AgentEvent::Tool`] lines carrying name/title, a raw-input summary,
//! locations/content summaries and the `[status]` suffix when present.
//! Plans, usage and notices become `Status`. `user_message_chunk` is
//! ignored (it echoes the prompt / replayed history). Non-text content
//! blocks (image/audio/resource-link) are described by type only — base64
//! payloads are never forwarded.
//!
//! # Agent -> client requests (permissions and unsupported methods)
//!
//! The agent may send requests back on the same pipe. They are always
//! answered; there is no interactive user in this adapter, so permission
//! decisions are a pure, conservative policy over
//! [`crate::provider::RunRequest::writable`]:
//!
//! * Cancelled turn: `{outcome: {outcome: "cancelled"}}`.
//! * Read-only (`writable == false`): always deny, preferring a
//!   `reject_once` option, then `reject_always`, else the `cancelled`
//!   outcome (which is also a denial).
//! * Writable: allow *once* only (`allow_once`, never `allow_always`) and
//!   only for classifiably local read/search/think/edit tool calls whose
//!   paths (locations, diff paths, `rawInput` path fields) stay under the
//!   session cwd. Execute/fetch/switch-mode, delete/move, unknown/other
//!   classifications, and anything touching a path outside cwd are denied.
//!   External and terminal actions are therefore never silently allowed.
//!
//! Every other agent->client method (`fs/*`, `terminal/*`,
//! `elicitation/*`, `mcp/*`, unknown/extensions) is answered with JSON-RPC
//! `-32601` (method not found): this client advertised none of those
//! capabilities, so it never reads files, writes files, or creates
//! terminals on the agent's behalf.
//!
//! # Lifecycle, cancellation and bounds
//!
//! Cancellation sends a `session/cancel` notification (when a prompt is in
//! flight), keeps servicing the pipe until the prompt response arrives or
//! a short grace expires, then terminates the child's process group
//! (SIGTERM, grace, SIGKILL) and reaps it; cancellation returns `Ok` with
//! a `Status("cancelled")` event, mirroring `provider::run`. Setup phases
//! have timeouts (the prompt phase is unbounded except for cancellation,
//! since legitimate turns can run long). stderr is drained concurrently
//! into a bounded tail (also forwarded as capped `Status` events) so the
//! child can never deadlock on a full pipe, and stdout lines are read
//! through a bounded line reader that discards oversized lines instead of
//! buffering them without limit. Normal completion closes stdin, waits
//! briefly for the agent to exit, then terminates/reaps if it lingers.

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc::{self, Sender, UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::provider::{AgentEvent, RunRequest};

/// Environment variable naming the ACP executable (path or bare name).
pub const ACP_COMMAND_ENV: &str = "WORKBENCH_ACP_COMMAND";
/// Environment variable holding optional ACP executable arguments as a
/// JSON array of strings.
pub const ACP_ARGS_ENV: &str = "WORKBENCH_ACP_ARGS";

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_GRACE: Duration = Duration::from_secs(3);
const SHUTDOWN_EOF_WAIT: Duration = Duration::from_secs(2);
const STDERR_FINISH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
const STDERR_TAIL_LINES: usize = 50;
const OUTBOUND_CHANNEL: usize = 64;

/// A fully-resolved ACP executable configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AcpConfig {
    program: String,
    args: Vec<String>,
}

/// Whether a usable ACP command is configured: `WORKBENCH_ACP_COMMAND`
/// names an executable (absolute/relative path, or a bare name found on
/// `PATH`) and `WORKBENCH_ACP_ARGS`, if set, parses as a JSON array of
/// strings. Purely passive — never spawns anything.
pub fn available() -> bool {
    match resolve_config_from_env() {
        Ok(Some(config)) => command_is_available(&config.program),
        Ok(None) => false,
        Err(err) => {
            tracing::debug!(error = %err, "ACP adapter configuration is invalid; reporting unavailable");
            false
        }
    }
}

/// Runs one prompt through the configured ACP agent, streaming
/// [`AgentEvent`]s to `events` until the prompt completes, `cancel`
/// fires, or the receiver is dropped. See the module docs for the full
/// protocol, permission, cancellation and failure semantics.
pub async fn run(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    run_with_config(request, events, cancel, None).await
}

/// Resolves the configuration from the process environment.
fn resolve_config_from_env() -> Result<Option<AcpConfig>> {
    let command = env_var_trimmed(ACP_COMMAND_ENV)?;
    let args = env_var_trimmed(ACP_ARGS_ENV)?;
    resolve_config_from_values(command.as_deref(), args.as_deref())
}

fn env_var_trimmed(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("environment variable {name} is not valid Unicode")
        }
    }
}

/// Pure core of [`resolve_config_from_env`], factored out so tests never
/// mutate process environment. `None`/blank command means unconfigured.
fn resolve_config_from_values(
    command: Option<&str>,
    args_json: Option<&str>,
) -> Result<Option<AcpConfig>> {
    let Some(command) = command.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    if command.contains('\0') {
        bail!("{ACP_COMMAND_ENV} must not contain NUL characters");
    }
    let args = match args_json {
        Some(raw) if !raw.trim().is_empty() => parse_acp_args(raw)?,
        _ => Vec::new(),
    };
    Ok(Some(AcpConfig {
        program: command.to_string(),
        args,
    }))
}

/// Parses `WORKBENCH_ACP_ARGS`: must be a JSON array of strings. Empty or
/// whitespace-only input means no arguments.
fn parse_acp_args(raw: &str) -> Result<Vec<String>> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_str(raw)
        .with_context(|| format!("{ACP_ARGS_ENV} must be a JSON array of strings"))?;
    let Value::Array(items) = value else {
        bail!("{ACP_ARGS_ENV} must be a JSON array of strings");
    };
    let mut args = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(arg) = item.as_str() else {
            bail!("{ACP_ARGS_ENV} entry {index} must be a string");
        };
        if arg.contains('\0') {
            bail!("{ACP_ARGS_ENV} entry {index} must not contain NUL characters");
        }
        args.push(arg.to_string());
    }
    Ok(args)
}

fn command_is_available(program: &str) -> bool {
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
// Request construction (pure)
// ---------------------------------------------------------------------------

fn next_request_id(next: &mut u64) -> u64 {
    let id = *next;
    *next = id.wrapping_add(1);
    id
}

fn request_value(id: u64, method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn notification_value(method: &str, params: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    })
}

fn build_initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            "auth": { "terminal": false },
        },
        "clientInfo": { "name": "workbench", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn build_new_session_params(cwd: &Path, mcp_servers: &[Value]) -> Value {
    json!({
        "cwd": cwd.to_string_lossy(),
        "mcpServers": mcp_servers,
    })
}

fn build_load_session_params(cwd: &Path, session_id: &str, mcp_servers: &[Value]) -> Value {
    json!({
        "sessionId": session_id,
        "cwd": cwd.to_string_lossy(),
        "mcpServers": mcp_servers,
    })
}

fn build_prompt_params(session_id: &str, prompt: &str) -> Value {
    json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": prompt }],
    })
}

fn build_cancel_notification(session_id: &str) -> Value {
    notification_value("session/cancel", json!({ "sessionId": session_id }))
}

/// Parses an `initialize` result. Requires protocolVersion 1 when the
/// agent sends one (a missing version is tolerated with a warning, for
/// sloppy-but-v1 agents); reports `loadSession` support strictly.
fn parse_initialize_result(result: &Value) -> Result<InitializeCaps> {
    if !result.is_object() {
        bail!("ACP initialize response is not a JSON object");
    }
    match result.get("protocolVersion") {
        Some(Value::Number(n)) if n.as_u64() == Some(1) || n.as_i64() == Some(1) => {}
        Some(Value::String(s)) if s.trim() == "1" => {}
        Some(other) => {
            bail!(
                "ACP agent negotiated unsupported protocolVersion {}; this client requires protocolVersion 1",
                truncate_chars(&other.to_string(), 100),
            );
        }
        None => {
            tracing::warn!("ACP agent initialize response has no protocolVersion; assuming v1");
        }
    }
    let load_session = result.pointer("/agentCapabilities/loadSession") == Some(&Value::Bool(true));
    let agent_name = result
        .pointer("/agentInfo/name")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(InitializeCaps {
        load_session,
        agent_name,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitializeCaps {
    load_session: bool,
    agent_name: Option<String>,
}

fn response_id_matches(value: &Value, id: u64) -> bool {
    match value {
        Value::Number(n) => {
            n.as_u64() == Some(id) || n.as_i64() == Some(id as i64) || n.as_f64() == Some(id as f64)
        }
        Value::String(s) => s.parse::<u64>() == Ok(id) || s.trim() == id.to_string(),
        _ => false,
    }
}

/// Formats a JSON-RPC error object as `code message (data: …)`, capped.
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

// ---------------------------------------------------------------------------
// session/update parsing (pure)
// ---------------------------------------------------------------------------

/// Stateful parser state: remembers tool-call titles/names so a later
/// `tool_call_update` that only carries a status still renders usefully.
#[derive(Debug, Default)]
struct UpdateParserState {
    tool_bases: HashMap<String, String>,
}

/// Parses one `session/update` notification. `params` may be the full
/// JSON-RPC message, its `params` envelope (`{sessionId, update}`), or —
/// defensively, for sloppy agents — the update object itself.
fn parse_session_update(params: &Value, state: &mut UpdateParserState) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    let envelope = params.get("params").unwrap_or(params);
    let update = envelope.get("update").unwrap_or(envelope);
    let kind = str_field(update, "sessionUpdate").unwrap_or_default();
    if kind.is_empty() {
        return out;
    }
    match kind {
        "agent_message_chunk" => {
            push_content_events(update.get("content"), false, &mut out);
        }
        "agent_thought_chunk" => {
            push_content_events(update.get("content"), true, &mut out);
        }
        // Echo of our own prompt (or replayed history): never re-emit.
        "user_message_chunk" => {}
        "tool_call" | "tool_call_update" => {
            out.push(AgentEvent::Tool(describe_tool_call(update, state)));
        }
        "plan" => {
            if let Some(text) = format_plan_entries(update.get("entries")) {
                out.push(AgentEvent::Status(text));
            }
        }
        "plan_update" => {
            if let Some(plan) = update.get("plan") {
                let text = match str_field(plan, "type").unwrap_or_default() {
                    "markdown" => str_field(plan, "content")
                        .filter(|c| !c.trim().is_empty())
                        .map(|c| format!("plan: {}", truncate_chars(c.trim(), 1_000))),
                    _ => format_plan_entries(plan.get("entries")),
                };
                if let Some(text) = text {
                    out.push(AgentEvent::Status(text));
                }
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
        "session_message_chunk" => {
            push_content_events(update.get("content"), false, &mut out);
        }
        "session_message" => {
            if let Some(Value::Array(blocks)) = update.get("content") {
                for block in blocks {
                    push_content_events(Some(block), false, &mut out);
                }
            }
        }
        // The provider's own slash commands. T3 lists them in the composer, so
        // they leave this layer as an event instead of being dropped here.
        "available_commands_update" => {
            let commands = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|entry| {
                            let name = str_field(entry, "name")?;
                            if name.trim().is_empty() {
                                return None;
                            }
                            let description = str_field(entry, "description").unwrap_or_default();
                            Some((name.to_string(), description.to_string()))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !commands.is_empty() {
                out.push(AgentEvent::Commands(commands));
            }
        }
        // current_mode_update /
        // config_option_update / session_info_update / compaction_* /
        // prompt_suggestions_update / cursor_update / subagent_update /
        // unknown future variants: no user-visible event in this layer.
        _ => {}
    }
    out
}

fn push_content_events(content: Option<&Value>, thought: bool, out: &mut Vec<AgentEvent>) {
    let Some(content) = content else {
        return;
    };
    if let Some(text) = text_from_content_block(content) {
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
    } else if let Some(description) = describe_nontext_content(content) {
        out.push(AgentEvent::Status(if thought {
            format!("thinking: {description}")
        } else {
            description
        }));
    }
}

/// The displayable text of a content block, if it has any. Handles plain
/// strings (sloppy agents), `text` blocks, and embedded text resources.
/// Binary/base64 payloads intentionally yield `None`.
fn text_from_content_block(content: &Value) -> Option<String> {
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

/// One-line description of a non-text content block, without any payload.
fn describe_nontext_content(content: &Value) -> Option<String> {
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

fn describe_tool_call(update: &Value, state: &mut UpdateParserState) -> String {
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
                    .and_then(text_from_content_block)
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
            let content = str_field(entry, "content")?.trim();
            if content.is_empty() {
                return None;
            }
            let marker = match str_field(entry, "status").unwrap_or_default() {
                "completed" => "[x]",
                "in_progress" => "[~]",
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

// ---------------------------------------------------------------------------
// Agent -> client requests: permissions and unsupported methods (pure)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PermissionVerdict {
    AllowedOnce,
    Denied,
    Cancelled,
}

/// Builds the JSON-RPC response for an agent->client request, plus an
/// optional event describing a permission decision. Never grants
/// filesystem/terminal access: only `session/request_permission` gets a
/// result, everything else is `-32601`.
fn build_client_response(
    id: &Value,
    method: &str,
    params: &Value,
    writable: bool,
    cwd: &Path,
    cancelled: bool,
) -> (Value, Option<AgentEvent>) {
    if method == "session/request_permission" {
        let (outcome, verdict, title) = permission_outcome(params, writable, cwd, cancelled);
        let event = match verdict {
            PermissionVerdict::AllowedOnce => Some(AgentEvent::Status(format!(
                "permission allowed once: {}",
                truncate_chars(&title, 240)
            ))),
            PermissionVerdict::Denied => Some(AgentEvent::Status(format!(
                "permission denied: {}",
                truncate_chars(&title, 240)
            ))),
            PermissionVerdict::Cancelled => None,
        };
        let result = json!({ "outcome": outcome });
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        object.insert("id".to_string(), id.clone());
        object.insert("result".to_string(), result);
        (Value::Object(object), event)
    } else {
        let mut object = Map::new();
        object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
        object.insert("id".to_string(), id.clone());
        object.insert(
            "error".to_string(),
            json!({
                "code": -32601,
                "message": format!("method not supported by this ACP client: {}", truncate_chars(method, 200)),
            }),
        );
        (Value::Object(object), None)
    }
}

fn permission_outcome(
    params: &Value,
    writable: bool,
    cwd: &Path,
    cancelled: bool,
) -> (Value, PermissionVerdict, String) {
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

    let cancelled_outcome = json!({ "outcome": "cancelled" });
    if cancelled {
        return (cancelled_outcome, PermissionVerdict::Cancelled, title);
    }

    let options: &[Value] = params
        .get("options")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let safety = classify_permission_tool(tool, cwd);
    let may_allow = writable && matches!(safety, Safety::LocalRead | Safety::LocalEdit);

    if may_allow && let Some(option_id) = pick_permission_option(options, "allow_once") {
        // `allow_always` is never selected: this adapter has no user to
        // have granted a standing approval.
        return (
            json!({ "outcome": "selected", "optionId": option_id }),
            PermissionVerdict::AllowedOnce,
            title,
        );
    }

    // Deny: prefer reject_once, then reject_always, else cancelled
    // (which agents must also treat as "not approved").
    for wanted in ["reject_once", "reject_always"] {
        if let Some(option_id) = pick_permission_option(options, wanted) {
            return (
                json!({ "outcome": "selected", "optionId": option_id }),
                PermissionVerdict::Denied,
                title,
            );
        }
    }
    (cancelled_outcome, PermissionVerdict::Denied, title)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Safety {
    LocalRead,
    LocalEdit,
    External,
    Destructive,
    Unknown,
}

fn classify_permission_tool(tool: &Value, cwd: &Path) -> Safety {
    let mut paths = Vec::new();
    collect_permission_paths(tool, &mut paths, 0);
    let touches_outside = paths
        .iter()
        .any(|path| !path_is_under_cwd(Path::new(path), cwd));

    let kind = str_field(tool, "kind").unwrap_or_default().to_lowercase();
    match kind.as_str() {
        "execute" | "fetch" | "switch_mode" => Safety::External,
        "delete" | "move" => Safety::Destructive,
        // An explicit "other" kind is the agent declining to classify the
        // tool; never infer an allowance from its name.
        "other" => Safety::Unknown,
        "read" | "search" | "think" => {
            if touches_outside {
                Safety::External
            } else {
                Safety::LocalRead
            }
        }
        "edit" => {
            if touches_outside {
                Safety::External
            } else {
                Safety::LocalEdit
            }
        }
        // Missing/unrecognised kind: fall back to conservative name and
        // title heuristics; anything unrecognised stays Unknown (denied).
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
                Safety::External
            } else if ["read", "search", "find", "list", "think", "plan"]
                .iter()
                .any(|n| has(n))
            {
                Safety::LocalRead
            } else if ["edit", "write", "create", "patch", "diff"]
                .iter()
                .any(|needle| has(needle))
            {
                Safety::LocalEdit
            } else {
                Safety::Unknown
            }
        }
    }
}

/// Collects path-looking strings from `locations`, diff content, and any
/// `path`-ish fields inside `rawInput` (bounded recursion).
fn collect_permission_paths(value: &Value, out: &mut Vec<String>, depth: usize) {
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
                collect_permission_paths(item, out, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_permission_paths(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn path_is_under_cwd(path: &Path, cwd: &Path) -> bool {
    let candidate = if path.is_absolute() {
        normalize_lexically(path)
    } else {
        normalize_lexically(&cwd.join(path))
    };
    candidate.starts_with(normalize_lexically(cwd))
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

// ---------------------------------------------------------------------------
// Small shared helpers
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

fn validate_session_id(session_id: &str) -> Result<()> {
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

/// One-line summary of a tool `rawInput`, mirroring the provider layer's
/// approach: the most recognisable string field, else compact JSON.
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
/// `max_line_bytes` of a single line; oversized lines are discarded up
/// to their newline and reported once as [`LineOutcome::Oversized`].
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

#[derive(Debug)]
enum InternalMsg {
    Response(Value),
    Eof,
    ReceiverClosed,
}

struct ReaderContext {
    out_tx: UnboundedSender<Value>,
    internal_tx: Sender<InternalMsg>,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
    writable: bool,
    cwd: PathBuf,
    suppress_replay: Arc<AtomicBool>,
}

async fn run_reader(stdout: ChildStdout, context: ReaderContext) {
    let ReaderContext {
        out_tx,
        internal_tx,
        events,
        cancel,
        writable,
        cwd,
        suppress_replay,
    } = context;
    let mut reader = BoundedLineReader::new(stdout);
    let mut parser_state = UpdateParserState::default();
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading ACP agent stdout failed");
                let _ = internal_tx.send(InternalMsg::Eof).await;
                return;
            }
        };
        match outcome {
            LineOutcome::Eof => {
                let _ = internal_tx.send(InternalMsg::Eof).await;
                return;
            }
            LineOutcome::Oversized => {
                tracing::warn!("discarded oversized ACP agent stdout line");
                let event =
                    AgentEvent::Status("ACP agent stdout: oversized line discarded".to_string());
                if events.send(event).await.is_err() {
                    let _ = internal_tx.send(InternalMsg::ReceiverClosed).await;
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
                        let event = AgentEvent::Status(truncate_chars(trimmed, 1_000));
                        if events.send(event).await.is_err() {
                            let _ = internal_tx.send(InternalMsg::ReceiverClosed).await;
                            return;
                        }
                        continue;
                    }
                };

                match value.get("method") {
                    Some(Value::String(method)) => {
                        let method = method.clone();
                        if value.get("id").is_some() {
                            // Agent -> client request: always answer.
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let params = value.get("params").cloned().unwrap_or(Value::Null);
                            let (response, event) = build_client_response(
                                &id,
                                &method,
                                &params,
                                writable,
                                &cwd,
                                cancel.is_cancelled(),
                            );
                            if out_tx.send(response).is_err() {
                                tracing::debug!("ACP agent stdin closed while answering request");
                                let _ = internal_tx.send(InternalMsg::Eof).await;
                                return;
                            }
                            if let Some(event) = event
                                && events.send(event).await.is_err()
                            {
                                let _ = internal_tx.send(InternalMsg::ReceiverClosed).await;
                                return;
                            }
                        } else if method == "session/update" {
                            if suppress_replay.load(Ordering::SeqCst) {
                                tracing::debug!(
                                    "suppressing session/update during session/load replay"
                                );
                                continue;
                            }
                            let params = value.get("params").cloned().unwrap_or(Value::Null);
                            for event in parse_session_update(&params, &mut parser_state) {
                                if events.send(event).await.is_err() {
                                    let _ = internal_tx.send(InternalMsg::ReceiverClosed).await;
                                    return;
                                }
                            }
                        } else {
                            tracing::debug!(method = %method, "ignoring ACP agent notification");
                        }
                    }
                    Some(_) => {
                        // Method present but not a string: invalid request.
                        if value.get("id").is_some() {
                            let id = value.get("id").cloned().unwrap_or(Value::Null);
                            let mut object = Map::new();
                            object.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
                            object.insert("id".to_string(), id);
                            object.insert(
                                "error".to_string(),
                                json!({
                                    "code": -32600,
                                    "message": "invalid request: method must be a string",
                                }),
                            );
                            if out_tx.send(Value::Object(object)).is_err() {
                                let _ = internal_tx.send(InternalMsg::Eof).await;
                                return;
                            }
                        }
                    }
                    None => {
                        if value.get("id").is_some()
                            && internal_tx
                                .send(InternalMsg::Response(value))
                                .await
                                .is_err()
                        {
                            return;
                        }
                    }
                }
            }
        }
    }
}

async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    events: Sender<AgentEvent>,
    internal_tx: Sender<InternalMsg>,
) -> Vec<String> {
    let mut reader = BoundedLineReader::new(stderr);
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut send_open = true;
    let mut notified = false;
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(error = %err, "reading ACP agent stderr failed");
                break;
            }
        };
        let capped = match outcome {
            LineOutcome::Eof => break,
            LineOutcome::Oversized => "ACP agent stderr: oversized line discarded".to_string(),
            LineOutcome::Line(bytes) => {
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                truncate_chars(line, 500)
            }
        };
        tracing::warn!(stderr = %capped, "ACP agent stderr");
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
                Ok(Err(_)) => {
                    send_open = false;
                    if !notified {
                        notified = true;
                        let _ = internal_tx.try_send(InternalMsg::ReceiverClosed);
                    }
                }
                Err(_) => {
                    send_open = false;
                }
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
        // SAFETY: pid is our just-spawned direct child; negative pid
        // targets its process group. A raced exit yields ESRCH, ignored.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_child: &Child, _signal: i32) {}

/// SIGTERM to the process group, grace, SIGKILL, reap. Bounded to ~4s.
async fn terminate_and_reap(child: &mut Child) -> Option<ExitStatus> {
    #[cfg(unix)]
    signal_group(child, libc::SIGTERM);
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => return Some(status),
        Ok(Err(err)) => {
            tracing::warn!(error = %err, "waiting for ACP agent process failed");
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

// ---------------------------------------------------------------------------
// The run itself: phased state machine over InternalMsg
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Initialize,
    SessionNew,
    SessionLoad,
    Prompt,
}

impl PendingKind {
    fn label(self) -> &'static str {
        match self {
            Self::Initialize => "initialize",
            Self::SessionNew => "session/new",
            Self::SessionLoad => "session/load",
            Self::Prompt => "session/prompt",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    id: u64,
    kind: PendingKind,
}

enum LoopKind {
    Completed,
    Cancelled,
    ReceiverClosed,
    Failed(anyhow::Error),
}

struct LoopEnd {
    kind: LoopKind,
    graceful_shutdown: bool,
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
    event: AgentEvent,
) -> EmitOutcome {
    if cancel.is_cancelled() {
        return EmitOutcome::CancelledNow;
    }
    tokio::select! {
        _ = cancel.cancelled() => EmitOutcome::CancelledNow,
        sent = events.send(event) => {
            if sent.is_ok() { EmitOutcome::Sent } else { EmitOutcome::Closed }
        }
    }
}

fn send_out(out_tx: &UnboundedSender<Value>, value: Value) -> Result<()> {
    out_tx
        .send(value)
        .map_err(|_| anyhow!("failed to write to ACP agent stdin (stdin closed)"))
}

async fn run_with_config(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
    config_override: Option<AcpConfig>,
) -> Result<()> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    if request.prompt.trim().is_empty() {
        bail!("prompt must not be empty");
    }
    let requested_session_id = clean_opt(request.session_id.clone());
    if let Some(session_id) = requested_session_id.as_deref() {
        validate_session_id(session_id)?;
    }
    if let Some(model) = clean_opt(request.model.clone())
        && model.chars().any(|c| c.is_control())
    {
        bail!("invalid model {model:?}: must not contain control characters");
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
    let cwd = tokio::fs::canonicalize(&request.cwd)
        .await
        .with_context(|| {
            format!(
                "working directory {} does not exist or is not accessible",
                request.cwd.display()
            )
        })?;

    let config = match config_override {
        Some(config) => config,
        None => resolve_config_from_env()?.ok_or_else(|| {
            anyhow!(
                "ACP adapter is not configured: set {ACP_COMMAND_ENV} to an ACP agent executable \
                 (optionally {ACP_ARGS_ENV} to a JSON array of argument strings)"
            )
        })?,
    };
    if config.program.trim().is_empty() {
        bail!("ACP adapter command must not be empty");
    }
    if request
        .model
        .as_deref()
        .is_some_and(|m| !m.trim().is_empty())
    {
        tracing::warn!(
            "ACP adapter does not send a model selector (no standard ACP v1 field); ignoring supplied model"
        );
    }
    tracing::info!(
        binary = %config.program,
        arg_count = config.args.len(),
        resuming = requested_session_id.is_some(),
        writable = request.writable,
        cwd = %cwd.display(),
        prompt_chars = request.prompt.chars().count(),
        "starting ACP agent process",
    );

    let mut cmd = Command::new(&config.program);
    cmd.args(&config.args)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn ACP agent `{}`; check {ACP_COMMAND_ENV} points to an executable ACP agent (or set it)",
            config.program
        )
    })?;

    let stdin = child
        .stdin
        .take()
        .context("ACP agent stdin was not piped")?;
    let stdout = child
        .stdout
        .take()
        .context("ACP agent stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("ACP agent stderr was not piped")?;

    let (out_tx, out_rx) = mpsc::unbounded_channel::<Value>();
    let (internal_tx, mut internal_rx) = mpsc::channel::<InternalMsg>(OUTBOUND_CHANNEL);
    let suppress_replay = Arc::new(AtomicBool::new(false));

    let writer_handle = tokio::spawn(run_writer(stdin, out_rx));
    let reader_handle = tokio::spawn(run_reader(
        stdout,
        ReaderContext {
            out_tx: out_tx.clone(),
            internal_tx: internal_tx.clone(),
            events: events.clone(),
            cancel: cancel.clone(),
            writable: request.writable,
            cwd: cwd.clone(),
            suppress_replay: suppress_replay.clone(),
        },
    ));
    let stderr_handle = {
        let tx = internal_tx.clone();
        tokio::spawn(drain_stderr(stderr, events.clone(), tx))
    };

    let mut next_id: u64 = 1;
    let mut session_id: Option<String> = requested_session_id.clone();
    let mut can_resume = false;
    let mut pending = Pending {
        id: next_request_id(&mut next_id),
        kind: PendingKind::Initialize,
    };
    let mut deadline: Option<tokio::time::Instant> =
        Some(tokio::time::Instant::now() + INITIALIZE_TIMEOUT);
    let mut deadline_duration = INITIALIZE_TIMEOUT;
    let mut cancelling = false;

    let mut loop_end: Option<LoopEnd> = None;
    match send_out(
        &out_tx,
        request_value(pending.id, "initialize", build_initialize_params()),
    ) {
        Ok(()) => {}
        Err(err) => {
            loop_end = Some(LoopEnd {
                kind: LoopKind::Failed(err),
                graceful_shutdown: false,
            });
        }
    }

    'run_loop: while loop_end.is_none() {
        enum Signal {
            CancelNow,
            DeadlineNow,
            Msg(Option<InternalMsg>),
        }
        let phase_deadline = deadline;
        let signal = tokio::select! {
            _ = cancel.cancelled(), if !cancelling => Signal::CancelNow,
            _ = async move {
                match phase_deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            }, if phase_deadline.is_some() => Signal::DeadlineNow,
            msg = internal_rx.recv() => Signal::Msg(msg),
        };

        match signal {
            Signal::CancelNow => {
                cancelling = true;
                if pending.kind == PendingKind::Prompt {
                    if let Some(session) = session_id.clone() {
                        let _ = send_out(&out_tx, build_cancel_notification(&session));
                    }
                    deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                    deadline_duration = CANCEL_GRACE;
                    continue 'run_loop;
                }
                loop_end = Some(LoopEnd {
                    kind: LoopKind::Cancelled,
                    graceful_shutdown: false,
                });
                break 'run_loop;
            }
            Signal::DeadlineNow => {
                if cancelling {
                    loop_end = Some(LoopEnd {
                        kind: LoopKind::Cancelled,
                        graceful_shutdown: false,
                    });
                } else {
                    loop_end = Some(LoopEnd {
                        kind: LoopKind::Failed(anyhow!(
                            "timed out waiting for ACP agent {} response after {}s",
                            pending.kind.label(),
                            deadline_duration.as_secs(),
                        )),
                        graceful_shutdown: false,
                    });
                }
                break 'run_loop;
            }
            Signal::Msg(None) | Signal::Msg(Some(InternalMsg::Eof)) => {
                if cancelling {
                    loop_end = Some(LoopEnd {
                        kind: LoopKind::Cancelled,
                        graceful_shutdown: false,
                    });
                } else {
                    loop_end = Some(LoopEnd {
                        kind: LoopKind::Failed(anyhow!(
                            "ACP agent closed stdout while awaiting {} response",
                            pending.kind.label()
                        )),
                        graceful_shutdown: false,
                    });
                }
                break 'run_loop;
            }
            Signal::Msg(Some(InternalMsg::ReceiverClosed)) => {
                loop_end = Some(LoopEnd {
                    kind: LoopKind::ReceiverClosed,
                    graceful_shutdown: false,
                });
                break 'run_loop;
            }
            Signal::Msg(Some(InternalMsg::Response(resp))) => {
                let current = pending;
                let Some(resp_id) = resp.get("id") else {
                    continue 'run_loop;
                };
                if !response_id_matches(resp_id, current.id) {
                    tracing::debug!(
                        awaiting = current.kind.label(),
                        "ignoring unmatched ACP response"
                    );
                    continue 'run_loop;
                }
                if let Some(error) = resp.get("error") {
                    let message = rpc_error_message(error);
                    if current.kind == PendingKind::Prompt && cancelling {
                        loop_end = Some(LoopEnd {
                            kind: LoopKind::Cancelled,
                            graceful_shutdown: true,
                        });
                    } else {
                        loop_end = Some(LoopEnd {
                            kind: LoopKind::Failed(anyhow!(
                                "ACP agent returned an error for {}: {message}",
                                current.kind.label()
                            )),
                            graceful_shutdown: false,
                        });
                    }
                    break 'run_loop;
                }
                let result = resp.get("result").cloned().unwrap_or(Value::Null);

                match current.kind {
                    PendingKind::Initialize => {
                        let caps = match parse_initialize_result(&result) {
                            Ok(caps) => caps,
                            Err(err) => {
                                loop_end = Some(LoopEnd {
                                    kind: LoopKind::Failed(err),
                                    graceful_shutdown: false,
                                });
                                break 'run_loop;
                            }
                        };
                        can_resume = caps.load_session;
                        if let Some(agent_name) = caps.agent_name.as_deref() {
                            tracing::info!(
                                agent = agent_name,
                                load_session = caps.load_session,
                                "ACP agent initialized"
                            );
                        }
                        if let Some(want) = requested_session_id.clone() {
                            if !caps.load_session {
                                loop_end = Some(LoopEnd {
                                    kind: LoopKind::Failed(anyhow!(
                                        "cannot resume ACP session {want:?}: agent does not support \
                                         session/load (agentCapabilities.loadSession is not true)"
                                    )),
                                    graceful_shutdown: false,
                                });
                                break 'run_loop;
                            }
                            session_id = Some(want.clone());
                            suppress_replay.store(true, Ordering::SeqCst);
                            pending = Pending {
                                id: next_request_id(&mut next_id),
                                kind: PendingKind::SessionLoad,
                            };
                            deadline = Some(tokio::time::Instant::now() + SESSION_SETUP_TIMEOUT);
                            deadline_duration = SESSION_SETUP_TIMEOUT;
                            if let Err(err) = send_out(
                                &out_tx,
                                request_value(
                                    pending.id,
                                    "session/load",
                                    build_load_session_params(&cwd, &want, &request.mcp_servers),
                                ),
                            ) {
                                loop_end = Some(LoopEnd {
                                    kind: LoopKind::Failed(err),
                                    graceful_shutdown: false,
                                });
                                break 'run_loop;
                            }
                        } else {
                            pending = Pending {
                                id: next_request_id(&mut next_id),
                                kind: PendingKind::SessionNew,
                            };
                            deadline = Some(tokio::time::Instant::now() + SESSION_SETUP_TIMEOUT);
                            deadline_duration = SESSION_SETUP_TIMEOUT;
                            if let Err(err) = send_out(
                                &out_tx,
                                request_value(
                                    pending.id,
                                    "session/new",
                                    build_new_session_params(&cwd, &request.mcp_servers),
                                ),
                            ) {
                                loop_end = Some(LoopEnd {
                                    kind: LoopKind::Failed(err),
                                    graceful_shutdown: false,
                                });
                                break 'run_loop;
                            }
                        }
                    }
                    PendingKind::SessionNew | PendingKind::SessionLoad => {
                        let established = if current.kind == PendingKind::SessionNew {
                            match str_field(&result, "sessionId").filter(|s| !s.trim().is_empty()) {
                                Some(id) => id.to_string(),
                                None => {
                                    loop_end = Some(LoopEnd {
                                        kind: LoopKind::Failed(anyhow!(
                                            "ACP session/new response did not include a sessionId"
                                        )),
                                        graceful_shutdown: false,
                                    });
                                    break 'run_loop;
                                }
                            }
                        } else {
                            suppress_replay.store(false, Ordering::SeqCst);
                            match requested_session_id.clone() {
                                Some(id) => id,
                                None => {
                                    loop_end = Some(LoopEnd {
                                        kind: LoopKind::Failed(anyhow!(
                                            "internal error: session/load without a requested session id"
                                        )),
                                        graceful_shutdown: false,
                                    });
                                    break 'run_loop;
                                }
                            }
                        };
                        session_id = Some(established.clone());

                        if can_resume {
                            match emit_event(
                                &events,
                                &cancel,
                                AgentEvent::Session(established.clone()),
                            )
                            .await
                            {
                                EmitOutcome::Sent => {}
                                EmitOutcome::Closed => {
                                    loop_end = Some(LoopEnd {
                                        kind: LoopKind::ReceiverClosed,
                                        graceful_shutdown: false,
                                    });
                                    break 'run_loop;
                                }
                                EmitOutcome::CancelledNow => {
                                    loop_end = Some(LoopEnd {
                                        kind: LoopKind::Cancelled,
                                        graceful_shutdown: false,
                                    });
                                    break 'run_loop;
                                }
                            }
                        }
                        if cancel.is_cancelled() {
                            loop_end = Some(LoopEnd {
                                kind: LoopKind::Cancelled,
                                graceful_shutdown: false,
                            });
                            break 'run_loop;
                        }

                        pending = Pending {
                            id: next_request_id(&mut next_id),
                            kind: PendingKind::Prompt,
                        };
                        deadline = None;
                        if let Err(err) = send_out(
                            &out_tx,
                            request_value(
                                pending.id,
                                "session/prompt",
                                build_prompt_params(&established, &request.prompt),
                            ),
                        ) {
                            loop_end = Some(LoopEnd {
                                kind: LoopKind::Failed(err),
                                graceful_shutdown: false,
                            });
                            break 'run_loop;
                        }
                    }
                    PendingKind::Prompt => {
                        let stop_reason = str_field(&result, "stopReason")
                            .unwrap_or("end_turn")
                            .to_string();
                        if !cancelling && stop_reason != "end_turn" && stop_reason != "cancelled" {
                            let _ = tokio::time::timeout(
                                Duration::from_millis(250),
                                events.send(AgentEvent::Status(format!(
                                    "prompt stopped: {stop_reason}"
                                ))),
                            )
                            .await;
                        }
                        let cancelled_turn = cancelling || stop_reason == "cancelled";
                        loop_end = Some(LoopEnd {
                            kind: if cancelled_turn {
                                LoopKind::Cancelled
                            } else {
                                LoopKind::Completed
                            },
                            graceful_shutdown: true,
                        });
                        break 'run_loop;
                    }
                }
            }
        }
    }

    let loop_end = loop_end.expect("run loop always ends with an outcome");

    // Shutdown: stop reading first, close stdin (drop the last sender),
    // then wait briefly (graceful) or terminate the process group.
    let mut reader_handle = reader_handle;
    reader_handle.abort();
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut reader_handle).await;
    drop(out_tx);
    drop(internal_tx);
    let mut writer_handle = writer_handle;
    match tokio::time::timeout(Duration::from_secs(1), &mut writer_handle).await {
        Ok(_) => {}
        Err(_) => {
            writer_handle.abort();
            let _ = tokio::time::timeout(Duration::from_millis(500), &mut writer_handle).await;
        }
    }

    let (child_status, killed_by_us) = if loop_end.graceful_shutdown {
        match tokio::time::timeout(SHUTDOWN_EOF_WAIT, child.wait()).await {
            Ok(Ok(status)) => (Some(status), false),
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "waiting for ACP agent process failed");
                (None, false)
            }
            Err(_) => (terminate_and_reap(&mut child).await, true),
        }
    } else {
        (terminate_and_reap(&mut child).await, true)
    };
    let stderr_tail = finish_stderr(stderr_handle).await;
    let stderr_context = if stderr_tail.is_empty() {
        String::new()
    } else {
        format!(
            "; stderr: {}",
            truncate_chars(&stderr_tail.join(" | "), 1_000)
        )
    };

    match loop_end.kind {
        LoopKind::Completed => {
            if !killed_by_us
                && let Some(status) = child_status
                && !status.success()
            {
                bail!("ACP agent exited with {status} after completing the prompt{stderr_context}");
            }
            Ok(())
        }
        LoopKind::Cancelled => {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                events.send(AgentEvent::Status("cancelled".to_string())),
            )
            .await;
            Ok(())
        }
        LoopKind::ReceiverClosed => Ok(()),
        LoopKind::Failed(err) => Err(anyhow!("{err:#}{stderr_context}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_req() -> RunRequest {
        RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: "acp".to_string(),
            model: None,
            cwd: PathBuf::from("/tmp"),
            prompt: "hello".to_string(),
            session_id: None,
            writable: false,
            full_access: false,
            mcp_servers: Vec::new(),
        }
    }

    // -- configuration (pure, no env mutation) ---------------------------

    #[test]
    fn config_absent_or_blank_command_is_unconfigured() {
        assert_eq!(resolve_config_from_values(None, None).unwrap(), None);
        assert_eq!(
            resolve_config_from_values(Some("   "), Some("[]")).unwrap(),
            None
        );
    }

    #[test]
    fn config_trims_command_and_defaults_args() {
        let config = resolve_config_from_values(Some("  my-acp-agent "), None)
            .unwrap()
            .expect("configured");
        assert_eq!(config.program, "my-acp-agent");
        assert!(config.args.is_empty());

        let config = resolve_config_from_values(Some("my-acp-agent"), Some("  "))
            .unwrap()
            .expect("configured");
        assert!(config.args.is_empty());
    }

    #[test]
    fn config_parses_args_json_array_of_strings() {
        let config = resolve_config_from_values(
            Some("/opt/acp/agent"),
            Some(r#"["--stdio", "--model", "a b"]"#),
        )
        .unwrap()
        .expect("configured");
        assert_eq!(config.program, "/opt/acp/agent");
        assert_eq!(config.args, vec!["--stdio", "--model", "a b"]);
    }

    #[test]
    fn config_rejects_malformed_args() {
        for bad in [
            "not json",
            r#"{"a": 1}"#,
            r#""just a string""#,
            "[1, 2]",
            r#"["ok", null]"#,
            "[\"ok\\u0000bad\"]",
        ] {
            let err = resolve_config_from_values(Some("agent"), Some(bad))
                .expect_err("malformed args must be an error");
            assert!(
                err.to_string().contains(ACP_ARGS_ENV),
                "error for {bad:?} should name {ACP_ARGS_ENV}: {err}"
            );
        }
    }

    #[test]
    fn availability_of_resolved_configs() {
        assert!(!command_is_available(""));
        assert!(!command_is_available("/nonexistent/acp-agent-xyz-123"));
        #[cfg(unix)]
        {
            assert!(command_is_available("/bin/sh"));
            assert!(command_is_available("sh"));
        }
    }

    // -- request construction --------------------------------------------

    #[test]
    fn initialize_params_are_v1_and_conservative() {
        let params = build_initialize_params();
        assert_eq!(params["protocolVersion"], 1);
        assert_eq!(params["clientCapabilities"]["terminal"], false);
        assert_eq!(params["clientCapabilities"]["fs"]["readTextFile"], false);
        assert_eq!(params["clientCapabilities"]["fs"]["writeTextFile"], false);
        assert_eq!(params["clientCapabilities"]["auth"]["terminal"], false);
        assert!(
            params
                .get("clientCapabilities")
                .unwrap()
                .get("elicitation")
                .is_none()
        );
    }

    #[test]
    fn session_params_use_absolute_cwd_and_carry_the_servers() {
        let cwd = Path::new("/tmp/work");
        let servers = vec![serde_json::json!({
            "name": "files",
            "command": "/usr/bin/npx",
            "args": ["-y", "server"],
            "env": [{"name": "ROOT", "value": "/tmp"}],
        })];
        let new = build_new_session_params(cwd, &servers);
        assert_eq!(new["cwd"], "/tmp/work");
        assert_eq!(new["mcpServers"], serde_json::json!(servers));
        let load = build_load_session_params(cwd, "sess-9", &servers);
        assert_eq!(load["sessionId"], "sess-9");
        assert_eq!(load["cwd"], "/tmp/work");
        assert_eq!(load["mcpServers"], serde_json::json!(servers));
        // Nothing configured still sends the field, as an empty list.
        assert_eq!(
            build_new_session_params(cwd, &[])["mcpServers"],
            serde_json::json!([])
        );
    }

    #[test]
    fn prompt_and_cancel_params() {
        let prompt = build_prompt_params("sess-1", "do it\nnow");
        assert_eq!(prompt["sessionId"], "sess-1");
        assert_eq!(prompt["prompt"][0]["type"], "text");
        assert_eq!(prompt["prompt"][0]["text"], "do it\nnow");

        let cancel = build_cancel_notification("sess-1");
        assert_eq!(cancel["method"], "session/cancel");
        assert_eq!(cancel["params"]["sessionId"], "sess-1");
        assert!(cancel.get("id").is_none(), "cancel is a notification");
    }

    #[test]
    fn next_request_ids_increase() {
        let mut next = 1;
        assert_eq!(next_request_id(&mut next), 1);
        assert_eq!(next_request_id(&mut next), 2);
        assert_eq!(next_request_id(&mut next), 3);
    }

    #[test]
    fn response_id_matching_accepts_number_and_string_echoes() {
        assert!(response_id_matches(&json!(1), 1));
        assert!(response_id_matches(&json!("1"), 1));
        assert!(!response_id_matches(&json!(2), 1));
        assert!(!response_id_matches(&json!("other"), 1));
        assert!(!response_id_matches(&Value::Null, 1));
    }

    // -- initialize parsing ----------------------------------------------

    #[test]
    fn initialize_result_parses_v1_and_load_capability() {
        let caps = parse_initialize_result(&json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": true },
            "agentInfo": { "name": "fake", "version": "1.2.3" },
        }))
        .unwrap();
        assert!(caps.load_session);
        assert_eq!(caps.agent_name.as_deref(), Some("fake"));

        let caps = parse_initialize_result(&json!({ "protocolVersion": 1 })).unwrap();
        assert!(!caps.load_session, "absent loadSession means unsupported");

        let caps = parse_initialize_result(&json!({
            "protocolVersion": 1,
            "agentCapabilities": { "loadSession": false },
        }))
        .unwrap();
        assert!(!caps.load_session);
    }

    #[test]
    fn initialize_result_rejects_other_protocol_versions() {
        let err = parse_initialize_result(&json!({ "protocolVersion": 2 }))
            .expect_err("v2 must be rejected");
        assert!(err.to_string().contains("protocolVersion 2"), "{err}");
        assert!(
            err.to_string().contains("requires protocolVersion 1"),
            "{err}"
        );
    }

    #[test]
    fn rpc_error_message_formats_code_message_and_data() {
        let text = rpc_error_message(&json!({
            "code": -32000,
            "message": "auth_required",
            "data": { "reason": "login" },
        }));
        assert!(text.contains("-32000"), "{text}");
        assert!(text.contains("auth_required"), "{text}");
        assert!(text.contains("login"), "{text}");
    }

    // -- session/update parsing ------------------------------------------

    fn update_params(update: Value) -> Value {
        json!({ "sessionId": "sess-1", "update": update })
    }

    #[test]
    fn agent_message_chunk_text_becomes_text_event() {
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Hello" },
            })),
            &mut state,
        );
        assert_eq!(events, vec![AgentEvent::Delta("Hello".to_string())]);
    }

    #[test]
    fn thought_chunk_becomes_capped_status() {
        let mut state = UpdateParserState::default();
        let long = "x".repeat(5_000);
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": long },
            })),
            &mut state,
        );
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::Status(text) => {
                assert!(text.starts_with("thinking: "), "{text}");
                assert!(text.chars().count() <= 1_010, "capped: {}", text.len());
            }
            other => panic!("expected Status, got {other:?}"),
        }
    }

    #[test]
    fn user_message_chunk_is_ignored() {
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": "the prompt" },
            })),
            &mut state,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn image_chunk_never_leaks_base64_data() {
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "image",
                    "data": "SECRETBASE64PAYLOAD",
                    "mimeType": "image/png",
                },
            })),
            &mut state,
        );
        assert_eq!(events.len(), 1);
        let text = match &events[0] {
            AgentEvent::Status(text) => text.clone(),
            other => panic!("expected Status, got {other:?}"),
        };
        assert!(text.contains("image"), "{text}");
        assert!(!text.contains("SECRETBASE64"), "payload leaked: {text}");
    }

    #[test]
    fn tool_call_then_status_only_update_reuses_title() {
        let mut state = UpdateParserState::default();
        let first = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tool-1",
                "title": "Edit src/main.rs",
                "name": "edit_file",
                "kind": "edit",
                "status": "in_progress",
                "rawInput": { "path": "src/main.rs" },
            })),
            &mut state,
        );
        assert_eq!(first.len(), 1);
        match &first[0] {
            AgentEvent::Tool(text) => {
                assert!(text.contains("edit_file"), "{text}");
                assert!(text.contains("Edit src/main.rs"), "{text}");
                assert!(text.contains("[in_progress]"), "{text}");
            }
            other => panic!("expected Tool, got {other:?}"),
        }

        let second = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tool-1",
                "status": "completed",
            })),
            &mut state,
        );
        assert_eq!(second.len(), 1);
        match &second[0] {
            AgentEvent::Tool(text) => {
                assert!(text.contains("edit_file"), "{text}");
                assert!(text.contains("[completed]"), "{text}");
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    #[test]
    fn failed_tool_status_is_surfaced() {
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tool-9",
                "title": "Run tests",
                "kind": "execute",
                "status": "failed",
                "content": [
                    { "type": "content", "content": { "type": "text", "text": "3 failed" } }
                ],
            })),
            &mut state,
        );
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::Tool(text) => {
                assert!(text.contains("[failed]"), "{text}");
                assert!(text.contains("3 failed"), "{text}");
            }
            other => panic!("expected Tool, got {other:?}"),
        }
    }

    #[test]
    fn plan_usage_and_notice_updates_become_status() {
        let mut state = UpdateParserState::default();
        let plan = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "plan",
                "entries": [
                    { "content": "first", "status": "completed", "priority": "high" },
                    { "content": "second", "status": "in_progress", "priority": "low" },
                ],
            })),
            &mut state,
        );
        match &plan[..] {
            [AgentEvent::Status(text)] => {
                assert!(text.contains("[x] first"), "{text}");
                assert!(text.contains("[~] second"), "{text}");
            }
            other => panic!("expected plan Status, got {other:?}"),
        }

        let usage = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "usage_update",
                "used": 42,
                "size": 200000,
            })),
            &mut state,
        );
        assert_eq!(
            usage,
            vec![AgentEvent::Status("usage: 42/200000 tokens".to_string())]
        );

        let notice = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "notice",
                "severity": "warning",
                "title": "Rate limited",
                "description": "slow down",
            })),
            &mut state,
        );
        match &notice[..] {
            [AgentEvent::Status(text)] => assert!(text.contains("Rate limited"), "{text}"),
            other => panic!("expected notice Status, got {other:?}"),
        }
    }

    #[test]
    fn unknown_update_kinds_are_ignored() {
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &update_params(json!({
                "sessionUpdate": "some_future_update",
                "payload": { "anything": true },
            })),
            &mut state,
        );
        assert!(events.is_empty());
    }

    #[test]
    fn update_without_envelope_is_accepted() {
        // Defensive: some agents nest nothing at all.
        let mut state = UpdateParserState::default();
        let events = parse_session_update(
            &json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "flat" },
            }),
            &mut state,
        );
        assert_eq!(events, vec![AgentEvent::Delta("flat".to_string())]);
    }

    // -- path confinement -------------------------------------------------

    #[test]
    fn paths_under_cwd_classification() {
        let cwd = Path::new("/tmp/ws");
        assert!(path_is_under_cwd(Path::new("/tmp/ws/file.rs"), cwd));
        assert!(path_is_under_cwd(Path::new("src/file.rs"), cwd));
        assert!(path_is_under_cwd(Path::new("./file.rs"), cwd));
        assert!(!path_is_under_cwd(Path::new("/tmp/ws2/file.rs"), cwd));
        assert!(!path_is_under_cwd(Path::new("/tmp/ws/../etc/passwd"), cwd));
        assert!(!path_is_under_cwd(Path::new("../outside.rs"), cwd));
        assert!(!path_is_under_cwd(Path::new("/etc/passwd"), cwd));
    }

    // -- permissions ------------------------------------------------------

    fn permission_params(kind: &str, extra_tool: Value) -> Value {
        let mut tool = json!({
            "toolCallId": "tool-1",
            "title": "Edit file",
            "name": "edit_file",
            "kind": kind,
            "status": "pending",
        });
        tool.as_object_mut()
            .unwrap()
            .extend(extra_tool.as_object().cloned().unwrap_or_default());
        json!({
            "sessionId": "sess-1",
            "toolCall": tool,
            "options": [
                { "optionId": "allow-always", "name": "Allow always", "kind": "allow_always" },
                { "optionId": "allow", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "reject-always", "name": "Reject always", "kind": "reject_always" },
                { "optionId": "reject", "name": "Reject once", "kind": "reject_once" },
            ],
        })
    }

    #[test]
    fn writable_local_edit_allows_once_never_always() {
        let params = permission_params("edit", json!({}));
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::AllowedOnce);
        assert_eq!(outcome["outcome"], "selected");
        assert_eq!(outcome["optionId"], "allow");
    }

    #[test]
    fn writable_local_read_allows_once() {
        let params =
            permission_params("read", json!({ "locations": [{ "path": "/tmp/ws/a.rs" }] }));
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::AllowedOnce);
        assert_eq!(outcome["optionId"], "allow");
    }

    #[test]
    fn read_only_denies_even_local_tools() {
        for kind in ["read", "edit", "search"] {
            let params = permission_params(kind, json!({}));
            let (outcome, verdict, _) =
                permission_outcome(&params, false, Path::new("/tmp/ws"), false);
            assert_eq!(verdict, PermissionVerdict::Denied, "{kind}");
            assert_eq!(outcome["optionId"], "reject", "{kind} prefers reject_once");
        }
    }

    #[test]
    fn writable_never_allows_execute_fetch_or_destructive() {
        for kind in ["execute", "fetch", "delete", "move", "switch_mode", "other"] {
            let params = permission_params(kind, json!({}));
            let (outcome, verdict, _) =
                permission_outcome(&params, true, Path::new("/tmp/ws"), false);
            assert_eq!(verdict, PermissionVerdict::Denied, "{kind}");
            assert_eq!(outcome["optionId"], "reject", "{kind}");
        }
    }

    #[test]
    fn writable_denies_paths_outside_cwd() {
        let params = permission_params(
            "edit",
            json!({ "locations": [{ "path": "/etc/cron.d/evil" }] }),
        );
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::Denied);
        assert_eq!(outcome["optionId"], "reject");

        let params = permission_params(
            "read",
            json!({ "rawInput": { "filePath": "/home/other/secret.txt" } }),
        );
        let (_, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::Denied);
    }

    #[test]
    fn allow_always_only_option_is_not_selected() {
        let mut params = permission_params("edit", json!({}));
        params["options"] = json!([
            { "optionId": "allow-always", "name": "Allow always", "kind": "allow_always" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" },
        ]);
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::Denied);
        assert_eq!(outcome["optionId"], "reject");
    }

    #[test]
    fn missing_reject_option_falls_back_to_cancelled_outcome() {
        let mut params = permission_params("execute", json!({}));
        params["options"] = json!([
            { "optionId": "allow", "name": "Allow", "kind": "allow_once" },
        ]);
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), false);
        assert_eq!(verdict, PermissionVerdict::Denied);
        assert_eq!(outcome, json!({ "outcome": "cancelled" }));
    }

    #[test]
    fn cancelled_turn_answers_cancelled_outcome() {
        let params = permission_params("read", json!({}));
        let (outcome, verdict, _) = permission_outcome(&params, true, Path::new("/tmp/ws"), true);
        assert_eq!(verdict, PermissionVerdict::Cancelled);
        assert_eq!(outcome, json!({ "outcome": "cancelled" }));
    }

    #[test]
    fn permission_response_envelope_and_event() {
        let params = permission_params("execute", json!({}));
        let (response, event) = build_client_response(
            &json!("perm-7"),
            "session/request_permission",
            &params,
            true,
            Path::new("/tmp/ws"),
            false,
        );
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], "perm-7");
        assert_eq!(response["result"]["outcome"]["outcome"], "selected");
        assert_eq!(response["result"]["outcome"]["optionId"], "reject");
        match event {
            Some(AgentEvent::Status(text)) => {
                assert!(text.starts_with("permission denied:"), "{text}");
            }
            other => panic!("expected denial Status event, got {other:?}"),
        }
    }

    #[test]
    fn unsupported_client_methods_get_method_not_found() {
        for method in [
            "fs/read_text_file",
            "fs/write_text_file",
            "terminal/create",
            "terminal/output",
            "terminal/kill",
            "elicitation/create",
            "session/elicitation",
            "mcp/connect",
            "_custom/thing",
            "totally/unknown",
        ] {
            let (response, event) = build_client_response(
                &json!(42),
                method,
                &json!({}),
                true,
                Path::new("/tmp/ws"),
                false,
            );
            assert_eq!(response["id"], 42, "{method}");
            assert_eq!(response["error"]["code"], -32601, "{method}");
            assert!(
                response["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(method),
                "{method} should be named in the error: {response}"
            );
            assert!(event.is_none(), "{method}");
        }
    }

    // -- bounded line reader ----------------------------------------------

    #[tokio::test]
    async fn bounded_reader_splits_lines_and_resyncs_after_oversized() {
        let data: &[u8] = b"short\n123456789012345\nnext\npartial";
        let mut reader = BoundedLineReader::new(data);
        reader.max_line_bytes = 8;
        assert_eq!(
            reader.next_line().await.unwrap(),
            LineOutcome::Line(b"short".to_vec())
        );
        assert_eq!(reader.next_line().await.unwrap(), LineOutcome::Oversized);
        assert_eq!(
            reader.next_line().await.unwrap(),
            LineOutcome::Line(b"next".to_vec())
        );
        assert_eq!(
            reader.next_line().await.unwrap(),
            LineOutcome::Line(b"partial".to_vec())
        );
        assert_eq!(reader.next_line().await.unwrap(), LineOutcome::Eof);
    }

    #[tokio::test]
    async fn bounded_reader_handles_huge_line_without_buffering_it() {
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

    // -- fake-process integration tests ------------------------------------

    #[cfg(unix)]
    const FAKE_AGENT: &str = r###"#!/usr/bin/env python3
import json
import sys

log_path = sys.argv[1]
scenario = sys.argv[2]
log = open(log_path, "a", buffering=1)
stage = "init"
prompt_id = None

def send(obj):
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", **obj}) + "\n")
    sys.stdout.flush()

def update(session_id, payload):
    send({"method": "session/update", "params": {"sessionId": session_id, "update": payload}})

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
        if stage == "await_perm":
            update("sess-1", {"sessionUpdate": "tool_call_update", "toolCallId": "tool-1", "status": "completed"})
            update("sess-1", {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "world"}})
            send({"id": prompt_id, "result": {"stopReason": "end_turn"}})
            stage = "done"
        continue
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        if scenario == "v2":
            send({"id": mid, "result": {"protocolVersion": 2, "agentCapabilities": {}, "authMethods": []}})
        else:
            caps = {"loadSession": scenario != "load_unsupported"}
            send({"id": mid, "result": {"protocolVersion": 1, "agentCapabilities": caps, "authMethods": [], "agentInfo": {"name": "fake-acp", "version": "1.0"}}})
    elif method == "session/new":
        update("sess-1", {"sessionUpdate": "available_commands_update", "availableCommands": []})
        send({"id": mid, "result": {"sessionId": "sess-1"}})
    elif method == "session/load":
        update(params.get("sessionId", "sess-old"), {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "old history"}})
        update(params.get("sessionId", "sess-old"), {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old prompt"}})
        send({"id": mid, "result": {}})
    elif method == "session/prompt":
        prompt_id = mid
        if scenario == "cancel_hang":
            update("sess-1", {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial"}})
            stage = "cancel_wait"
        else:
            update("sess-1", {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello, "}})
            tool = {"toolCallId": "tool-1", "title": "Edit src/main.rs", "name": "edit_file", "kind": "edit", "status": "in_progress", "rawInput": {"path": "src/main.rs"}}
            update("sess-1", {"sessionUpdate": "tool_call", **tool})
            send({
                "id": "perm-1",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess-1",
                    "toolCall": tool,
                    "options": [
                        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "allow-always", "name": "Allow always", "kind": "allow_always"},
                        {"optionId": "reject", "name": "Reject once", "kind": "reject_once"},
                    ],
                },
            })
            stage = "await_perm"
    elif method == "session/cancel":
        # Deliberately never answer the prompt: the client must give up
        # after its cancel grace and terminate us.
        pass
"###;

    #[cfg(unix)]
    fn write_fake_agent(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-acp-agent.py");
        std::fs::write(&script, FAKE_AGENT).unwrap();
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

    #[cfg(unix)]
    async fn run_fake(
        scenario: &str,
        session_id: Option<&str>,
        writable: bool,
        cancel_on_first_delta: bool,
    ) -> (Result<()>, Vec<AgentEvent>, Vec<Value>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let (script, log_path) = write_fake_agent(dir.path());
        let config = AcpConfig {
            program: script.to_string_lossy().into_owned(),
            args: vec![
                log_path.to_string_lossy().into_owned(),
                scenario.to_string(),
            ],
        };
        let request = RunRequest {
            images: Vec::new(),
            env: Vec::new(),
            provider: "acp".to_string(),
            model: None,
            cwd: workspace,
            prompt: "Do the thing".to_string(),
            session_id: session_id.map(str::to_string),
            writable,
            full_access: false,
            mcp_servers: Vec::new(),
        };
        let (tx, mut rx) = mpsc::channel::<AgentEvent>(256);
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                if cancel_on_first_delta && matches!(event, AgentEvent::Delta(_)) {
                    trigger.cancel();
                }
                events.push(event);
            }
            events
        });
        let mut run_handle = tokio::spawn(run_with_config(request, tx, cancel, Some(config)));
        let result = match tokio::time::timeout(Duration::from_secs(15), &mut run_handle).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_err)) => panic!("ACP run task panicked: {join_err}"),
            Err(_) => {
                run_handle.abort();
                panic!("ACP fixture did not finish within 15 seconds");
            }
        };
        let events = collector.await.unwrap();
        let logs = read_log(&log_path);
        (result, events, logs, dir)
    }

    #[cfg(unix)]
    fn canonical_workspace(dir: &tempfile::TempDir) -> String {
        std::fs::canonicalize(dir.path().join("ws"))
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agent_happy_path_new_session_prompt_and_denied_permission() {
        let (result, events, logs, dir) = run_fake("happy", None, false, false).await;
        result.expect("happy path succeeds");

        assert!(
            events.contains(&AgentEvent::Session("sess-1".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("Hello, ".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("world".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Tool(t)
                if t.contains("edit_file") && t.contains("[in_progress]"))),
            "tool start event missing: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Tool(t)
                if t.contains("edit_file") && t.contains("[completed]"))),
            "tool completion event missing: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, AgentEvent::Status(t)
                if t.starts_with("permission denied:"))),
            "permission denial event missing: {events:?}"
        );

        let init = find_log(&logs, "initialize").expect("initialize sent");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
        assert_eq!(
            init["params"]["clientCapabilities"]["fs"]["readTextFile"],
            false
        );

        let new = find_log(&logs, "session/new").expect("session/new sent");
        assert_eq!(new["params"]["cwd"], canonical_workspace(&dir));
        assert_eq!(new["params"]["mcpServers"], serde_json::json!([]));
        assert!(find_log(&logs, "session/load").is_none());

        let prompt = find_log(&logs, "session/prompt").expect("session/prompt sent");
        assert_eq!(prompt["params"]["sessionId"], "sess-1");
        assert_eq!(prompt["params"]["prompt"][0]["type"], "text");
        assert_eq!(prompt["params"]["prompt"][0]["text"], "Do the thing");

        let permission_reply = logs
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some("perm-1"))
            .expect("permission request answered");
        assert_eq!(
            permission_reply["result"]["outcome"]["outcome"], "selected",
            "read-only must answer with a selected reject option: {permission_reply}"
        );
        assert_eq!(
            permission_reply["result"]["outcome"]["optionId"], "reject",
            "read-only must pick reject_once: {permission_reply}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agent_load_supported_suppresses_replay_and_prompts() {
        let (result, events, logs, dir) = run_fake("load", Some("sess-old"), true, false).await;
        result.expect("load path succeeds");

        assert!(
            events.contains(&AgentEvent::Session("sess-old".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Delta("world".to_string())),
            "fresh answer missing: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, AgentEvent::Delta(t)
                if t.contains("old history"))),
            "replayed history leaked into turn events: {events:?}"
        );

        let load = find_log(&logs, "session/load").expect("session/load sent");
        assert_eq!(load["params"]["sessionId"], "sess-old");
        assert_eq!(load["params"]["cwd"], canonical_workspace(&dir));
        assert_eq!(load["params"]["mcpServers"], serde_json::json!([]));
        assert!(find_log(&logs, "session/new").is_none());

        let permission_reply = logs
            .iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some("perm-1"))
            .expect("permission request answered");
        assert_eq!(
            permission_reply["result"]["outcome"]["optionId"], "allow",
            "writable local edit should be allowed once: {permission_reply}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agent_load_unsupported_is_a_clear_error_without_prompting() {
        let (result, _events, logs, _dir) =
            run_fake("load_unsupported", Some("sess-old"), true, false).await;
        let err = result.expect_err("unsupported load must fail");
        let text = format!("{err:#}");
        assert!(text.contains("does not support session/load"), "{text}");
        assert!(text.contains("loadSession"), "{text}");
        assert!(text.contains("sess-old"), "{text}");

        assert!(find_log(&logs, "initialize").is_some());
        assert!(find_log(&logs, "session/load").is_none());
        assert!(find_log(&logs, "session/new").is_none());
        assert!(find_log(&logs, "session/prompt").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agent_v2_only_is_rejected() {
        let (result, _events, logs, _dir) = run_fake("v2", None, false, false).await;
        let err = result.expect_err("protocolVersion 2 must be rejected");
        let text = format!("{err:#}");
        assert!(text.contains("protocolVersion 2"), "{text}");
        assert!(find_log(&logs, "session/new").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fake_agent_cancel_sends_session_cancel_and_reaps_promptly() {
        let started = std::time::Instant::now();
        let (result, events, logs, _dir) = run_fake("cancel_hang", None, false, true).await;
        result.expect("cancellation is not an error");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "cancelled run took too long: {:?}",
            started.elapsed()
        );

        assert!(
            events.contains(&AgentEvent::Delta("partial".to_string())),
            "events: {events:?}"
        );
        assert!(
            events.contains(&AgentEvent::Status("cancelled".to_string())),
            "events: {events:?}"
        );

        let cancel = find_log(&logs, "session/cancel").expect("session/cancel sent");
        assert_eq!(cancel["params"]["sessionId"], "sess-1");
        assert!(
            cancel.get("id").is_none(),
            "session/cancel is a notification"
        );
    }

    #[tokio::test]
    async fn run_without_configuration_is_a_clear_error() {
        // No override: relies on WORKBENCH_ACP_COMMAND being unset in the
        // test environment (the suite never sets it).
        if std::env::var_os(ACP_COMMAND_ENV).is_some_and(|v| !v.is_empty()) {
            return;
        }
        let (tx, _rx) = mpsc::channel::<AgentEvent>(8);
        let err = run(workspace_req(), tx, CancellationToken::new())
            .await
            .expect_err("unconfigured adapter must error");
        let text = format!("{err:#}");
        assert!(text.contains(ACP_COMMAND_ENV), "{text}");
    }
}
