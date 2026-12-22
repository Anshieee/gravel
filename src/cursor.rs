//! Real subprocess adapter for the Cursor Agent CLI (`cursor-agent`), the
//! non-interactive print mode documented in the official Cursor CLI docs
//! (parameters / output-format / headless / using pages at
//! `cursor.com/docs/cli/...`):
//!
//! * `cursor-agent --print --output-format stream-json ...`
//! * `--model <model>` selects a model.
//! * `--resume=<chatId>` resumes a session (`--continue` is not used: it
//!   would resume whatever is most recent in the directory, not the
//!   session this caller asked for).
//! * The prompt is the final positional argument, passed after a `--`
//!   separator so a dash-leading prompt can never be re-parsed as flags.
//!
//! The pinned upstream T3 driver (`packages/provider-cursor`,
//! `@cursor/sdk` 1.5.5) is a Node SDK driver, not a CLI driver. This
//! module is deliberately only the CLI adapter: no Node/JS SDK is used
//! and no SDK feature parity is claimed (see "Known gaps").
//!
//! # Permissions (`RunRequest::writable`)
//!
//! * Not writable: `--mode=ask`. The official docs define Ask mode as
//!   "explore code without making changes ... without editing files",
//!   started with the `--mode=ask` flag. `--mode=plan` is *not* used for
//!   this: plan mode asks clarifying questions, and no verifiable
//!   headless contract exists for how unanswered questions behave in
//!   print mode, so it is not silently substituted for read-only.
//! * Writable: no `--mode` flag (agent mode is the CLI default when no
//!   mode is specified), and *no* `--force`/`--yolo`. Per the official
//!   headless docs, print mode without `--force` still runs file edits
//!   inside the workspace (plus allowlisted or sandboxable shell
//!   commands and `permissions.allow` rules), while anything that would
//!   need approval is rejected — print mode cannot stop to ask.
//! * Both modes pass `--sandbox enabled` and `--trust` (workspace trust
//!   for headless mode only; it grants no command approval).
//!   `--sandbox enabled` restricts shell commands (workspace
//!   read/write sandbox, protected paths, sandbox network policy); it
//!   is *not* a read-only filesystem sandbox, so the read-only
//!   guarantee rests on Ask mode's no-edit tool set, not on the
//!   sandbox. `--sandbox disabled`, `--approve-mcps`, `--api-key`
//!   (keys travel in the environment, never argv) and `--force`/`--yolo`
//!   (the documented "run every action without approval" bypass, also
//!   the CLI's Run-Everything equivalent) are never passed. A
//!   `writable` request therefore never asks for unrestricted/full
//!   access; actions that need approval fail closed instead.
//! * Provider-native user settings still apply beyond these flags, as
//!   with every provider in this layer: a CLI config with
//!   `approvalMode: unrestricted` is documented by Cursor to behave
//!   like `--force`, and `permissions.allow` rules, hooks, MCP config
//!   and `.cursor` project config are loaded by the CLI itself. This
//!   layer controls only the flags it passes.
//!
//! # Streaming (`--output-format stream-json`)
//!
//! NDJSON, one JSON object per line (official output-format docs):
//! `system`/`init` (carries `session_id`), `user` (echoes the prompt;
//! ignored), `assistant` (one complete message per event, emitted as
//! [`AgentEvent::Text`]), `tool_call` `started`/`completed`
//! ([`AgentEvent::Tool`]), and a terminal `result`. The `result` text
//! concatenates every assistant message, so it is only emitted as text
//! when no assistant text arrived (no duplication). `--stream-partial-output`
//! is not requested; if a future CLI version sends partial assistant
//! events anyway, the documented filtering is applied (events with
//! `timestamp_ms` and no `model_call_id` are deltas ->
//! [`AgentEvent::Delta`]; events with `model_call_id` are buffered
//! duplicates and skipped). The stream must end with a successful
//! terminal `result` event — per the docs a successful run always
//! emits one, so EOF after exit 0 without it is an error, not success.
//! Unknown event types/fields are ignored.
//!
//! # Sessions
//!
//! The first `session_id` carried by an init, assistant-text, or
//! result event is emitted once as [`AgentEvent::Session`] (tool-call
//! and unknown events carrying one do not emit it); persist it and pass it back as
//! `RunRequest::session_id` to resume with `--resume=<id>` in the same
//! working directory.
//!
//! # Binary resolution
//!
//! [`providers`] reports availability by searching `PATH` for the
//! `cursor-agent` executable (the installer's canonical name; the same
//! installer also creates an `agent` alias, selectable via the
//! overrides below). Overrides, in priority order:
//! `T3_CURSOR_AGENT_BIN` / `CURSOR_AGENT_BIN`, then `T3_CURSOR_BIN` /
//! `CURSOR_BIN`. Overrides may be absolute/relative paths or bare names
//! resolved through `PATH`. This is the supported way for tests (and
//! users with wrapper scripts) to substitute a binary.
//!
//! # Cancellation and failure semantics
//!
//! Mirrors `provider::run`: cancelling `cancel` (or dropping the event
//! receiver) terminates the child's whole process group (SIGTERM, then
//! SIGKILL after a grace period; `kill_on_drop` is also set), emits
//! `Status("cancelled")` for explicit cancellation, and returns `Ok`.
//! A non-zero exit, a terminal error `result`, or a stream that ends
//! without a terminal successful `result` is an `Err` carrying the
//! exit status and a bounded tail of captured stderr. Stdout lines are
//! read through a bounded reader (oversized lines discarded); stderr
//! is drained concurrently so the child can never block on a full
//! pipe. The prompt is passed as argv, so it can appear in the process
//! list and is bounded by the operating system's argument limits;
//! stdin is `/dev/null` (the documented prompt channel is positional
//! argv, not stdin).
//!
//! # Known gaps (SDK-only capabilities not supported)
//!
//! The pinned upstream SDK driver exposes capabilities with no
//! verified CLI-print contract, which this one-shot adapter does not
//! fake: SDK account/auth surfaces (browser sign-in and credential
//! store, `CURSOR_API_KEY` injection per instance, account/usage
//! probing against `api.cursor.com`, model-catalog discovery — auth
//! here is whatever the user's own `cursor-agent login` / environment
//! already provides; this layer never reads, passes, or probes a key),
//! inline MCP server configuration and dynamic/custom tools (the CLI
//! loads MCP from user/project config itself; `--approve-mcps` is
//! never passed), SDK `settingSources` selection, custom subagent
//! definitions, active steering and queued messages (`run.steer`),
//! in-process run cancellation (`run.cancel` — here cancellation is
//! process-group termination), history listing (`listMessages`),
//! context-usage/checkpoint reads and conversation rewind, turn
//! summarization/`resumeTurn` continuations, standalone text
//! generation, the SDK local store's separate resume-store working
//! directory, and the SDK's full-access runtime policy
//! (`local.force`, sandbox disabled, no auto-review). Builds moved to
//! the separate Grok channel (`grok` binary) document different
//! headless format names; there is no fallback translation — failures
//! surface as errors.

use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

use crate::provider::{AgentEvent, ProviderInfo, RunRequest};

/// Canonical provider id returned in [`providers`].
pub(crate) const PROVIDER_ID: &str = "cursor";
/// Human-readable label returned in [`providers`].
pub(crate) const PROVIDER_LABEL: &str = "Cursor Agent";
/// Canonical binary name looked up on `PATH`.
pub(crate) const COMMAND: &str = "cursor-agent";

/// Environment variables that override the spawned binary, in priority
/// order. See the module docs.
const ENV_VARS: [&str; 4] = [
    "T3_CURSOR_AGENT_BIN",
    "CURSOR_AGENT_BIN",
    "T3_CURSOR_BIN",
    "CURSOR_BIN",
];

const MAX_STDOUT_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_LINE_BYTES: usize = 8 * 1024;
const STDERR_TAIL_LINES: usize = 50;
const STDERR_FINISH_TIMEOUT: Duration = Duration::from_secs(2);

/// Lists this provider with current binary availability.
pub fn providers() -> Vec<ProviderInfo> {
    vec![ProviderInfo {
        id: PROVIDER_ID,
        label: PROVIDER_LABEL,
        command: COMMAND,
        available: available(),
    }]
}

/// Whether the `cursor-agent` binary (or its environment override)
/// currently resolves to an executable.
pub fn available() -> bool {
    command_available(&resolve_program())
}

/// Whether `provider` names this adapter (id or accepted alias).
pub fn supports(provider: &str) -> bool {
    parse_provider(provider).is_ok()
}

/// Runs one prompt against the Cursor Agent CLI, streaming events to
/// `events` until the run completes, `cancel` fires, or the receiver
/// is dropped. See the module docs for argv, permission, streaming and
/// cancellation contracts.
pub async fn run(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    run_with_program(request, events, cancel, None).await
}

/// `run` with an explicit binary override, used by the in-file
/// fake-binary tests so they never mutate process environment.
pub(crate) async fn run_with_program(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
    program_override: Option<String>,
) -> Result<()> {
    parse_provider(&request.provider)?;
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

    let built = build_command(
        &request.prompt,
        model.as_deref(),
        session_id.as_deref(),
        request.writable,
    );
    let program = match &program_override {
        Some(program) if !program.trim().is_empty() => program.clone(),
        _ => resolve_program(),
    };
    tracing::info!(
        provider = PROVIDER_ID,
        model = model.as_deref().unwrap_or_default(),
        resuming = session_id.is_some(),
        writable = request.writable,
        cwd = %request.cwd.display(),
        prompt_chars = request.prompt.chars().count(),
        binary = %program,
        "starting cursor provider process",
    );

    let mut cmd = Command::new(&program);
    cmd.args(&built.args)
        .current_dir(&request.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn `{program}` for provider `{PROVIDER_ID}`; check it is installed and on PATH, or set {}",
            ENV_VARS.join(" or ")
        )
    })?;
    let stdout = child
        .stdout
        .take()
        .context("provider stdout was not piped")?;
    let stderr = child
        .stderr
        .take()
        .context("provider stderr was not piped")?;
    let stderr_handle = {
        let sender = events.clone();
        tokio::spawn(async move { drain_stderr(stderr, sender).await })
    };

    let mut parser = CursorParser::default();
    let mut reader = BoundedLineReader::new(stdout, MAX_STDOUT_LINE_BYTES);
    let mut cancelled = false;
    let mut receiver_closed = false;

    'read: loop {
        let outcome = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break 'read;
            }
            outcome = reader.next_line() => outcome,
        };
        let bytes = match outcome {
            Ok(LineOutcome::Line(bytes)) => bytes,
            Ok(LineOutcome::Oversized) => {
                tracing::warn!(provider = PROVIDER_ID, "discarded oversized cursor event");
                continue;
            }
            Ok(LineOutcome::Eof) => break,
            Err(error) => {
                terminate_and_reap(&mut child).await;
                return Err(error).context("reading cursor stdout");
            }
        };
        let line = String::from_utf8_lossy(&bytes);
        for event in parser.parse_line(&line) {
            tokio::select! {
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break 'read;
                }
                sent = events.send(event) => {
                    if sent.is_err() {
                        receiver_closed = true;
                        break 'read;
                    }
                }
            }
        }
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
    }

    let status = if cancelled || receiver_closed {
        terminate_and_reap(&mut child).await;
        None
    } else {
        tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                terminate_and_reap(&mut child).await;
                None
            }
            waited = child.wait() => Some(waited.context("waiting for cursor process")?),
        }
    };
    let stderr_tail = finish_stderr(stderr_handle).await;

    if cancelled {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            events.send(AgentEvent::Status("cancelled".to_string())),
        )
        .await;
        return Ok(());
    }
    if receiver_closed {
        return Ok(());
    }

    let status = status.expect("status present when neither cancelled nor receiver-closed");
    let stderr_context = if stderr_tail.is_empty() {
        String::new()
    } else {
        format!(
            "; stderr: {}",
            truncate_chars(&stderr_tail.join(" | "), 1_000)
        )
    };
    if !status.success() {
        bail!("{PROVIDER_ID} exited with {status}{stderr_context}");
    }
    if let Some(error) = parser.terminal_error {
        bail!("{PROVIDER_ID} reported an error: {error}{stderr_context}");
    }
    if !parser.saw_success_result {
        bail!("{PROVIDER_ID} stream ended without a terminal result event{stderr_context}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Provider naming and binary resolution
// ---------------------------------------------------------------------------

/// Resolves a caller-supplied provider name (id, label-ish alias, case
/// and separator variants) to this adapter, or errors.
fn parse_provider(name: &str) -> Result<()> {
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
        "cursor" | "cursor-agent" | "cursoragent" => Ok(()),
        other => bail!("unknown provider {other:?}; expected: {PROVIDER_ID}"),
    }
}

/// The program to spawn: the first non-empty override env var, else
/// the canonical command name.
fn resolve_program() -> String {
    pick_program(
        COMMAND,
        ENV_VARS
            .iter()
            .filter_map(|var| std::env::var(var).ok())
            .collect(),
    )
}

fn pick_program(canonical: &str, values: Vec<String>) -> String {
    for value in values {
        let value = value.trim();
        if !value.is_empty() {
            return value.to_string();
        }
    }
    canonical.to_string()
}

/// Whether `program` (a bare name or a path) resolves to an executable
/// file, honoring the current `PATH` for bare names.
fn command_available(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        is_executable(Path::new(program))
    } else {
        match std::env::var_os("PATH") {
            Some(path_var) => path_contains_executable(&path_var, program),
            None => false,
        }
    }
}

/// Whether `program` is found as an executable in any directory of the
/// given `PATH` value (an empty entry means the current directory, as in
/// execvp semantics).
fn path_contains_executable(path_var: &std::ffi::OsStr, program: &str) -> bool {
    std::env::split_paths(path_var).any(|dir| is_executable(&dir.join(program)))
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
// Request normalization and command construction
// ---------------------------------------------------------------------------

/// Trims an optional string field; empty/whitespace-only becomes `None`.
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

/// Models are single tokens without whitespace in the CLI's model
/// selectors, and a leading `-` would be parsed as a flag by the CLI.
fn validate_model(model: &str) -> Result<()> {
    if model.starts_with('-') {
        bail!("invalid model {model:?}: must not start with '-'");
    }
    if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid model {model:?}: must not contain whitespace or control characters");
    }
    Ok(())
}

/// Session ids are CLI-minted chat UUIDs; only control characters and
/// a leading `-` (flag injection) are rejected.
fn validate_session_id(session_id: &str) -> Result<()> {
    if session_id.starts_with('-') {
        bail!("invalid session_id {session_id:?}: must not start with '-'");
    }
    if session_id.chars().any(|c| c.is_control()) {
        bail!("invalid session_id {session_id:?}: must not contain control characters");
    }
    Ok(())
}

/// A fully-built spawn argv (canonical program name plus arguments).
/// The program actually spawned may differ via the env overrides
/// above; argument construction always uses the canonical CLI surface.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BuiltCommand {
    program: String,
    args: Vec<String>,
}

/// Builds the exact argv for one run. Pure and validated by the
/// `validate_*` checks in [`run_with_program`]. The working directory
/// is pinned with the child's `current_dir`, matching the other
/// adapters that rely on process cwd rather than a provider flag.
fn build_command(
    prompt: &str,
    model: Option<&str>,
    session_id: Option<&str>,
    writable: bool,
) -> BuiltCommand {
    debug_assert!(model.is_none_or(|m| !m.starts_with('-')));
    debug_assert!(session_id.is_none_or(|s| !s.starts_with('-')));

    let mut args: Vec<String> = Vec::new();
    args.push("--print".to_string());
    args.push("--output-format".to_string());
    args.push("stream-json".to_string());
    if let Some(model) = model {
        args.push("--model".to_string());
        args.push(model.to_string());
    }
    if let Some(session) = session_id {
        // `=` form: `--resume` takes an optional value, and the
        // documented invocation shape is `--resume="chat-id-here"`.
        args.push(format!("--resume={session}"));
    }
    if !writable {
        args.push("--mode=ask".to_string());
    }
    args.push("--sandbox".to_string());
    args.push("enabled".to_string());
    args.push("--trust".to_string());
    args.push("--".to_string());
    args.push(prompt.to_string());
    BuiltCommand {
        program: COMMAND.to_string(),
        args,
    }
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

/// Drains stderr to EOF so the child can never block on a full pipe.
/// Lines are logged, forwarded as capped `Status("stderr: …")` events
/// (a dropped/slow receiver stops forwarding, never draining), and the
/// last [`STDERR_TAIL_LINES`] capped lines are returned for errors.
async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    events: Sender<AgentEvent>,
) -> Vec<String> {
    let mut reader = BoundedLineReader::new(stderr, MAX_STDERR_LINE_BYTES);
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut send_open = true;
    loop {
        let outcome = match reader.next_line().await {
            Ok(outcome) => outcome,
            Err(err) => {
                tracing::warn!(provider = PROVIDER_ID, error = %err, "reading cursor stderr failed");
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
        tracing::warn!(provider = PROVIDER_ID, stderr = %capped, "cursor stderr");
        tail.push_back(capped.clone());
        while tail.len() > STDERR_TAIL_LINES {
            tail.pop_front();
        }
        if send_open {
            let event = AgentEvent::Status(format!("stderr: {capped}"));
            match tokio::time::timeout(Duration::from_secs(1), events.send(event)).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => send_open = false,
                Err(_) => send_open = false,
            }
        }
    }
    tail.into_iter().collect()
}

/// Awaits the stderr drain task briefly; aborts it if a grandchild
/// process is holding the pipe open past child exit.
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

/// Sends a signal to the child's whole process group on Unix (the
/// child is spawned with `process_group(0)`). Elsewhere a no-op;
/// `terminate_and_reap` falls back to killing the child directly.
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

/// Terminates the child (SIGTERM to the group, grace, SIGKILL) and
/// reaps it. Bounded to ~4 s; `kill_on_drop` is the final backstop.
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
// stream-json parser (one JSON object per stdout line)
// ---------------------------------------------------------------------------

/// Stateful per-run parser. State exists to (a) emit each session id
/// once, (b) avoid duplicating the terminal `result` text when the
/// same text already arrived as assistant messages, and (c) record
/// terminal errors / whether a successful terminal result was seen.
#[derive(Debug, Default)]
struct CursorParser {
    session_seen: Option<String>,
    text_emitted: bool,
    terminal_error: Option<String>,
    saw_success_result: bool,
}

impl CursorParser {
    fn set_terminal_error(&mut self, message: String) {
        if self.terminal_error.is_none() && !message.trim().is_empty() {
            self.terminal_error = Some(truncate_chars(message.trim(), 1_000));
        }
    }

    fn note_session(&mut self, id: Option<String>, out: &mut Vec<AgentEvent>) {
        if let Some(id) = id
            && self.session_seen.as_deref() != Some(id.as_str())
        {
            self.session_seen = Some(id.clone());
            out.push(AgentEvent::Session(id));
        }
    }

    /// Parses one stdout line. Non-JSON/non-object lines (diagnostics a
    /// CLI may interleave) become a single capped `Status`; blank
    /// lines are dropped; unknown event types are ignored.
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return out;
        }
        let value: Value = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) if value.is_object() => value,
            _ => {
                tracing::debug!(
                    provider = PROVIDER_ID,
                    line = %truncate_chars(trimmed, 200),
                    "non-JSON cursor stdout line",
                );
                out.push(AgentEvent::Status(truncate_chars(trimmed, 1_000)));
                return out;
            }
        };
        match str_field(&value, "type").unwrap_or_default() {
            // Session ids are captured from init, assistant-text, and
            // result events only: tool-call and unknown events carrying
            // a session_id do not emit (or consume) it.
            "system" => self.note_session(extract_session_id(&value), &mut out),
            "assistant" => self.parse_assistant(&value, &mut out),
            "tool_call" => self.parse_tool_call(&value, &mut out),
            "result" => self.parse_result(&value, &mut out),
            "thinking" => {
                if let Some(text) = thinking_text(&value)
                    && !text.trim().is_empty()
                {
                    out.push(AgentEvent::Status(format!(
                        "thinking: {}",
                        truncate_chars(text.trim(), 1_000)
                    )));
                }
            }
            "error" => {
                let message = error_message_from(&value);
                self.set_terminal_error(message.clone());
                out.push(AgentEvent::Status(format!("error: {message}")));
            }
            // user (prompt echo) and unknown future types: nothing to emit.
            _ => {}
        }
        out
    }

    fn parse_assistant(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        // Documented --stream-partial-output filtering (not requested
        // by this adapter, applied defensively): a buffered flush
        // carries model_call_id and duplicates earlier deltas; a
        // streaming delta carries timestamp_ms only.
        let delta = value.get("timestamp_ms").is_some() && value.get("model_call_id").is_none();
        if value.get("model_call_id").is_some() {
            return;
        }
        let Some(content) = value.pointer("/message/content") else {
            return;
        };
        let emit = |parser: &mut Self, out: &mut Vec<AgentEvent>, text: &str| {
            if text.is_empty() {
                return;
            }
            parser.note_session(extract_session_id(value), out);
            parser.text_emitted = true;
            if delta {
                out.push(AgentEvent::Delta(text.to_string()));
            } else {
                out.push(AgentEvent::Text(text.to_string()));
            }
        };
        match content {
            Value::String(text) => emit(self, out, text),
            Value::Array(blocks) => {
                for block in blocks {
                    match str_field(block, "type").unwrap_or_default() {
                        "thinking" => {
                            if let Some(thinking) = str_field(block, "thinking")
                                && !thinking.trim().is_empty()
                            {
                                out.push(AgentEvent::Status(format!(
                                    "thinking: {}",
                                    truncate_chars(thinking.trim(), 1_000)
                                )));
                            }
                        }
                        _ => {
                            if let Some(text) = str_field(block, "text") {
                                emit(self, out, text);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn parse_tool_call(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        let Some((label, args, result)) = tool_call_parts(value) else {
            return;
        };
        if label == "updateTodos" {
            if let Some(status) = cursor_todo_description(&args, result.as_ref()) {
                out.push(AgentEvent::Status(status));
            }
            return;
        }
        let subtype = str_field(value, "subtype").unwrap_or_default();
        let mut description = cursor_tool_description(&label, &args);
        if subtype == "completed" {
            description.push_str(&tool_call_outcome(&label, result.as_ref()));
        }
        out.push(AgentEvent::Tool(description));
    }

    fn parse_result(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        self.note_session(extract_session_id(value), out);
        let subtype = str_field(value, "subtype").unwrap_or_default();
        let is_error =
            value.get("is_error") == Some(&Value::Bool(true)) || subtype.starts_with("error");
        let result_text = str_field(value, "result").unwrap_or_default();
        if is_error {
            let mut message = error_message_from(value);
            if message.is_empty() {
                message = result_text.to_string();
            }
            if message.trim().is_empty() {
                message = if subtype.is_empty() {
                    "cursor run failed".to_string()
                } else {
                    format!("cursor run failed ({subtype})")
                };
            }
            self.set_terminal_error(message.clone());
            out.push(AgentEvent::Status(format!("error: {message}")));
            return;
        }
        self.saw_success_result = true;
        // The terminal result concatenates all assistant messages; it
        // is only new text if no assistant event carried text.
        if !self.text_emitted && !result_text.is_empty() {
            self.text_emitted = true;
            out.push(AgentEvent::Text(result_text.to_string()));
        }
        out.push(AgentEvent::Status("turn completed".to_string()));
    }
}

/// Extracts `(label, args, result)` from a `tool_call` event: either
/// the `tool_call.function {name, arguments}` form (arguments is a
/// JSON string) or a `<name>ToolCall {args, result}` entry such as
/// `readToolCall`/`writeToolCall`/`shellToolCall`.
fn tool_call_parts(value: &Value) -> Option<(String, Value, Option<Value>)> {
    let tool_call = value.get("tool_call")?;
    if let Some(function) = tool_call.get("function") {
        let name = str_field(function, "name")
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("tool")
            .to_string();
        let args = match str_field(function, "arguments") {
            Some(raw) => serde_json::from_str::<Value>(raw.trim())
                .unwrap_or_else(|_| Value::String(raw.to_string())),
            None => function.get("arguments").cloned().unwrap_or(Value::Null),
        };
        return Some((name, args, None));
    }
    let entries = tool_call.as_object()?;
    let preferred = entries.iter().find(|(key, _)| key.ends_with("ToolCall"));
    let (key, entry) = preferred.or_else(|| entries.iter().next())?;
    let base = key.strip_suffix("ToolCall").unwrap_or(key.as_str());
    let label = decapitalize_first(base);
    let args = entry.get("args").cloned().unwrap_or(Value::Null);
    let result = entry.get("result").cloned();
    Some((label, args, result))
}

fn decapitalize_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_lowercase(), chars.as_str()),
        None => String::new(),
    }
}

/// One-line description of a tool invocation. File tools show only
/// their path (never file contents such as `fileText`); shell tools
/// show the command; MCP tools show provider and tool name.
fn cursor_tool_description(label: &str, args: &Value) -> String {
    match label {
        "read" | "write" | "edit" | "delete" | "ls" => {
            let path = str_field(args, "file_path")
                .or_else(|| str_field(args, "filePath"))
                .or_else(|| str_field(args, "path"))
                .unwrap_or_default();
            describe_tool(label, path)
        }
        "shell" => {
            let command = str_field(args, "command").unwrap_or_default().trim();
            if command.is_empty() {
                label.to_string()
            } else {
                format!("$ {}", truncate_chars(command, 240))
            }
        }
        "mcp" => {
            let provider = str_field(args, "providerIdentifier").unwrap_or_default();
            let tool = str_field(args, "toolName").unwrap_or_default();
            match (provider.trim().is_empty(), tool.trim().is_empty()) {
                (false, false) => format!("mcp {provider}: {tool}"),
                (false, true) => format!("mcp {provider}"),
                (true, false) => format!("mcp: {tool}"),
                (true, true) => describe_tool(label, &summarize_tool_input(args)),
            }
        }
        _ => describe_tool(label, &summarize_tool_input(args)),
    }
}

/// Completion suffix for a tool call: shell exit code, an error
/// message, or a permission denial; empty when there is no outcome.
fn tool_call_outcome(label: &str, result: Option<&Value>) -> String {
    let Some(result) = result else {
        return String::new();
    };
    if let Some(success) = result.get("success") {
        if label == "shell"
            && let Some(code) = success.get("exitCode").and_then(number_label)
        {
            return format!(" (exit {code})");
        }
        return String::new();
    }
    if let Some(error) = result.get("error") {
        let message = error
            .get("errorMessage")
            .and_then(Value::as_str)
            .or_else(|| error.get("message").and_then(Value::as_str))
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .trim();
        if message.is_empty() {
            return " (error)".to_string();
        }
        return format!(" (error: {})", truncate_chars(message, 240));
    }
    if result.get("permissionDenied").is_some() {
        return " (denied)".to_string();
    }
    String::new()
}

fn number_label(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => Some(text.clone()),
        _ => None,
    }
}

fn cursor_todo_description(args: &Value, result: Option<&Value>) -> Option<String> {
    let todos = result
        .and_then(|result| result.pointer("/success/todos"))
        .or_else(|| args.get("todos"))?;
    let Value::Array(items) = todos else {
        return None;
    };
    let parts: Vec<String> = items
        .iter()
        .filter_map(|entry| {
            let content = str_field(entry, "content")?.trim();
            if content.is_empty() {
                return None;
            }
            let status = str_field(entry, "status").unwrap_or_default();
            if status == "cancelled" {
                return None;
            }
            let marker = match status {
                "completed" => "[x]",
                "inProgress" | "in_progress" => "[~]",
                _ => "[ ]",
            };
            Some(format!("{marker} {content}"))
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(format!(
        "plan: {}",
        truncate_chars(&parts.join("; "), 1_000)
    ))
}

fn thinking_text(value: &Value) -> Option<String> {
    str_field(value, "thinking")
        .or_else(|| str_field(value, "text"))
        .or_else(|| value.pointer("/message/content").and_then(content_text))
        .map(str::to_string)
}

fn content_text(content: &Value) -> Option<&str> {
    match content {
        Value::String(text) => Some(text),
        Value::Array(blocks) => blocks.iter().find_map(|block| str_field(block, "text")),
        _ => None,
    }
}

/// Best-effort error message from the shapes an error-bearing event
/// may carry: a top-level `error` (string, `{message}` or
/// `{errorMessage}`), a top-level `message`, or a `result` string.
fn error_message_from(value: &Value) -> String {
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| error.get("errorMessage").and_then(Value::as_str))
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .trim();
        if !message.is_empty() {
            return truncate_chars(message, 1_000);
        }
    }
    if let Some(message) = str_field(value, "message")
        && !message.trim().is_empty()
    {
        return truncate_chars(message.trim(), 1_000);
    }
    String::new()
}

// ---------------------------------------------------------------------------
// Parser helpers
// ---------------------------------------------------------------------------

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// First session id carried by an event (`session_id` per the
/// stream-json docs, with the other spellings this codebase accepts
/// checked defensively).
fn extract_session_id(value: &Value) -> Option<String> {
    for key in ["session_id", "sessionId", "sessionID"] {
        if let Some(id) = str_field(value, key)
            && !id.trim().is_empty()
        {
            return Some(id.to_string());
        }
    }
    None
}

/// Truncates to at most `max` characters, ending with an ellipsis when cut.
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

/// One-line summary of a tool invocation input: the most recognizable
/// string field (shell command, file path, pattern, …), else compact
/// JSON. Always capped so a single Tool event stays a single line.
fn summarize_tool_input(input: &Value) -> String {
    const CAP: usize = 240;
    match input {
        Value::String(text) => truncate_chars(text.trim(), CAP),
        Value::Object(map) if map.is_empty() => String::new(),
        Value::Object(_) => {
            for key in [
                "command",
                "file_path",
                "filePath",
                "path",
                "globPattern",
                "pattern",
                "query",
                "url",
                "toolName",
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    // -- providers() / naming --------------------------------------------------

    #[test]
    fn providers_lists_cursor_agent() {
        let providers = providers();
        assert_eq!(providers.len(), 1);
        let info = &providers[0];
        assert_eq!(info.id, "cursor");
        assert_eq!(info.label, "Cursor Agent");
        assert_eq!(info.command, "cursor-agent");
        // Serializes with exactly the provider-layer field names.
        let value = serde_json::to_value(info).unwrap();
        assert_eq!(value["id"], "cursor");
        assert_eq!(value["label"], "Cursor Agent");
        assert_eq!(value["command"], "cursor-agent");
        assert!(value["available"].is_boolean());
        assert_eq!(available(), info.available);
    }

    #[test]
    fn provider_aliases_normalize() {
        for alias in [
            "cursor",
            "Cursor",
            " CURSOR ",
            "cursor-agent",
            "Cursor Agent",
            "cursor_agent",
            "CURSORAGENT",
        ] {
            assert!(supports(alias), "{alias:?}");
        }
        for alias in ["grok", "codex", "cursor-cli", ""] {
            assert!(!supports(alias), "{alias:?}");
        }
        let err = parse_provider("grok").unwrap_err().to_string();
        assert!(err.contains("unknown provider"), "{err}");
        assert!(err.contains("expected: cursor"), "{err}");
    }

    #[test]
    fn validation_rejects_flag_like_and_control_values() {
        assert!(validate_model("--force").is_err());
        assert!(validate_model("-m").is_err());
        assert!(validate_model("composer-2\n--force").is_err());
        assert!(validate_model("composer-2").is_ok());
        assert!(validate_model("claude-sonnet-4-5-thinking").is_ok());

        assert!(validate_session_id("--resume").is_err());
        assert!(validate_session_id("abc\ndef").is_err());
        assert!(validate_session_id("c6b62c6f-7ead-4fd6-9922-e952131177ff").is_ok());
    }

    #[test]
    fn clean_opt_treats_blank_as_absent() {
        assert_eq!(clean_opt(None), None);
        assert_eq!(clean_opt(Some("  ".to_string())), None);
        assert_eq!(clean_opt(Some(" x ".to_string())), Some("x".to_string()));
    }

    #[test]
    fn pick_program_prefers_first_non_empty_override() {
        assert_eq!(pick_program("cursor-agent", vec![]), "cursor-agent");
        assert_eq!(
            pick_program(
                "cursor-agent",
                vec!["  ".to_string(), "/opt/cursor-agent".to_string()]
            ),
            "/opt/cursor-agent"
        );
        assert_eq!(
            pick_program(
                "cursor-agent",
                vec!["agent".to_string(), "/opt/other".to_string()]
            ),
            "agent"
        );
    }

    #[test]
    fn truncate_and_summarize_stay_bounded() {
        assert_eq!(truncate_chars("héllo wörld", 5).chars().count(), 5);
        let bash = serde_json::json!({"command": "ls -la", "description": "list"});
        assert_eq!(summarize_tool_input(&bash), "ls -la");
        let long = serde_json::json!({"pattern": "x".repeat(500)});
        assert_eq!(summarize_tool_input(&long).chars().count(), 240);
    }

    // -- argv construction -------------------------------------------------------

    #[test]
    fn fresh_readonly_args_use_ask_mode_and_sandbox() {
        let built = build_command("-starts with dash", Some("composer-2"), None, false);
        assert_eq!(built.program, "cursor-agent");
        assert_eq!(
            built.args,
            argv(&[
                "--print",
                "--output-format",
                "stream-json",
                "--model",
                "composer-2",
                "--mode=ask",
                "--sandbox",
                "enabled",
                "--trust",
                "--",
                "-starts with dash",
            ])
        );
    }

    #[test]
    fn fresh_writable_args_have_no_mode_and_no_force() {
        let built = build_command("add docs", None, None, true);
        assert_eq!(
            built.args,
            argv(&[
                "--print",
                "--output-format",
                "stream-json",
                "--sandbox",
                "enabled",
                "--trust",
                "--",
                "add docs",
            ])
        );
        assert!(!built.args.iter().any(|a| a.starts_with("--mode")));
    }

    #[test]
    fn resume_args_use_equals_form_and_keep_permissions() {
        let built = build_command(
            "continue please",
            Some("auto"),
            Some("c6b62c6f-7ead-4fd6-9922-e952131177ff"),
            true,
        );
        assert_eq!(
            built.args,
            argv(&[
                "--print",
                "--output-format",
                "stream-json",
                "--model",
                "auto",
                "--resume=c6b62c6f-7ead-4fd6-9922-e952131177ff",
                "--sandbox",
                "enabled",
                "--trust",
                "--",
                "continue please",
            ])
        );
        // Read-only resume keeps ask mode alongside --resume.
        let readonly = build_command("again", None, Some("abc-123"), false);
        assert!(readonly.args.contains(&"--mode=ask".to_string()));
        assert!(readonly.args.contains(&"--resume=abc-123".to_string()));
    }

    #[test]
    fn no_dangerous_flags_in_any_argv() {
        for writable in [false, true] {
            for session in [None, Some("s-1")] {
                let built = build_command("hi", Some("auto"), session, writable);
                for dangerous in ["--force", "-f", "--yolo", "--approve-mcps", "--api-key"] {
                    assert!(
                        !built.args.iter().any(|a| a == dangerous),
                        "{dangerous} in {:?}",
                        built.args
                    );
                }
                assert!(
                    !built
                        .args
                        .windows(2)
                        .any(|w| w == ["--sandbox", "disabled"]),
                    "{:?}",
                    built.args
                );
                assert!(!built.args.iter().any(|a| a.contains("dangerously")));
                // The prompt is always the final element, after `--`.
                assert_eq!(built.args[built.args.len() - 2], "--");
                assert_eq!(built.args.last().unwrap(), "hi");
            }
        }
    }

    // -- stream-json parser ---------------------------------------------------------

    #[test]
    fn parser_maps_documented_example_stream() {
        let mut parser = CursorParser::default();
        assert_eq!(
            parser.parse_line(
                r#"{"type":"system","subtype":"init","apiKeySource":"login","cwd":"/work","session_id":"sess-1","model":"Composer 2","permissionMode":"default"}"#
            ),
            vec![AgentEvent::Session("sess-1".to_string())]
        );
        // The user event echoes the prompt; it is not new output.
        assert!(parser
            .parse_line(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Read README.md"}]},"session_id":"sess-1"}"#
            )
            .is_empty());
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"I'll read the README.md file"}]},"session_id":"sess-1"}"#
            ),
            vec![AgentEvent::Text(
                "I'll read the README.md file".to_string()
            )]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"started","call_id":"c1","tool_call":{"readToolCall":{"args":{"path":"README.md"}}},"session_id":"sess-1"}"#
            ),
            vec![AgentEvent::Tool("read: README.md".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"completed","call_id":"c1","tool_call":{"readToolCall":{"args":{"path":"README.md"},"result":{"success":{"content":"Project","totalLines":54}}}},"session_id":"sess-1"}"#
            ),
            vec![AgentEvent::Tool("read: README.md".to_string())]
        );
        // The terminal result concatenates all assistant text; already
        // emitted above, so only the completion status remains.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"result","subtype":"success","duration_ms":5234,"is_error":false,"result":"I'll read the README.md file","session_id":"sess-1"}"#
            ),
            vec![AgentEvent::Status("turn completed".to_string())]
        );
        assert!(parser.saw_success_result);
        assert!(parser.terminal_error.is_none());
    }

    #[test]
    fn parser_uses_result_text_when_no_assistant_text_arrived() {
        let mut parser = CursorParser::default();
        assert_eq!(
            parser.parse_line(
                r#"{"type":"result","subtype":"success","is_error":false,"result":"Only in result.","session_id":"s9"}"#
            ),
            vec![
                AgentEvent::Session("s9".to_string()),
                AgentEvent::Text("Only in result.".to_string()),
                AgentEvent::Status("turn completed".to_string()),
            ]
        );
    }

    #[test]
    fn parser_error_result_is_terminal() {
        let mut parser = CursorParser::default();
        let events = parser.parse_line(
            r#"{"type":"result","subtype":"error","is_error":true,"result":"API Error: slow down","session_id":"s1"}"#,
        );
        assert_eq!(
            parser.terminal_error.as_deref(),
            Some("API Error: slow down")
        );
        assert!(!parser.saw_success_result);
        assert!(matches!(events.last(), Some(AgentEvent::Status(s)) if s.starts_with("error: ")));

        let mut parser = CursorParser::default();
        parser.parse_line(
            r#"{"type":"result","subtype":"success","is_error":true,"error":{"message":"boom"},"session_id":"s2"}"#,
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("boom"));
    }

    #[test]
    fn parser_tool_variants_are_single_bounded_lines() {
        let mut parser = CursorParser::default();
        // Write tools show the path only, never fileText.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"started","call_id":"c2","tool_call":{"writeToolCall":{"args":{"path":"summary.txt","fileText":"SECRET BODY"}}},"session_id":"s1"}"#
            ),
            vec![AgentEvent::Tool("write: summary.txt".to_string())]
        );
        // Shell completions carry the exit code.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"completed","call_id":"c3","tool_call":{"shellToolCall":{"args":{"command":"cargo test"},"result":{"success":{"exitCode":3}}}}}"#
            ),
            vec![AgentEvent::Tool("$ cargo test (exit 3)".to_string())]
        );
        // Tool errors surface the CLI's errorMessage, capped to one line.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"completed","call_id":"c4","tool_call":{"readToolCall":{"args":{"path":"x.rs"},"result":{"error":{"errorMessage":"Invalid arguments: path required"}}}}}"#
            ),
            vec![AgentEvent::Tool(
                "read: x.rs (error: Invalid arguments: path required)".to_string()
            )]
        );
        // function-form tools summarize their JSON arguments string.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"started","call_id":"c5","tool_call":{"function":{"name":"web_search","arguments":"{\"query\":\"cursor cli flags\"}"}}}"#
            ),
            vec![AgentEvent::Tool(
                "web_search: cursor cli flags".to_string()
            )]
        );
        // MCP tools are named provider + tool, not raw arguments.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_call","subtype":"started","call_id":"c6","tool_call":{"mcpToolCall":{"args":{"providerIdentifier":"docs","toolName":"search","arguments":{"q":"secret"}}}}}"#
            ),
            vec![AgentEvent::Tool("mcp docs: search".to_string())]
        );
    }

    #[test]
    fn parser_todo_tool_becomes_plan_status() {
        let mut parser = CursorParser::default();
        let events = parser.parse_line(
            r#"{"type":"tool_call","subtype":"completed","call_id":"c7","tool_call":{"updateTodosToolCall":{"args":{"todos":[{"content":"old","status":"cancelled"}]},"result":{"success":{"todos":[{"content":"write parser","status":"completed"},{"content":"wire binary","status":"inProgress"},{"content":"run tests","status":"pending"}]}}}}}"#,
        );
        assert_eq!(
            events,
            vec![AgentEvent::Status(
                "plan: [x] write parser; [~] wire binary; [ ] run tests".to_string()
            )]
        );
    }

    #[test]
    fn parser_partial_output_filtering_and_session_dedup() {
        let mut parser = CursorParser::default();
        // Streaming delta: timestamp_ms present, no model_call_id.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","timestamp_ms":10,"message":{"role":"assistant","content":[{"type":"text","text":"Hel"}]},"session_id":"s1"}"#
            ),
            vec![
                AgentEvent::Session("s1".to_string()),
                AgentEvent::Delta("Hel".to_string()),
            ]
        );
        // Buffered flush before a tool call duplicates the deltas.
        assert!(parser
            .parse_line(
                r#"{"type":"assistant","timestamp_ms":20,"model_call_id":"mc1","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]},"session_id":"s1"}"#
            )
            .is_empty());
        // Same session id is never re-emitted.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Done"}]},"session_id":"s1"}"#
            ),
            vec![AgentEvent::Text("Done".to_string())]
        );
    }

    #[test]
    fn parser_ignores_unknowns_and_surfaces_diagnostics() {
        let mut parser = CursorParser::default();
        assert!(parser.parse_line("").is_empty());
        assert!(
            parser
                .parse_line(r#"{"type":"some.future.event","session_id":"s1"}"#)
                .is_empty()
        );
        assert_eq!(
            parser.parse_line("plain diagnostic line"),
            vec![AgentEvent::Status("plain diagnostic line".to_string())]
        );
        // Thinking blocks become capped status lines.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"weighing options"}]},"session_id":"s1"}"#
            ),
            vec![AgentEvent::Status(
                "thinking: weighing options".to_string()
            )]
        );
        assert!(parser.terminal_error.is_none());
        assert!(!parser.saw_success_result);
    }

    #[test]
    fn parser_top_level_error_event_is_terminal() {
        let mut parser = CursorParser::default();
        let events = parser.parse_line(r#"{"type":"error","message":"stream broke"}"#);
        assert_eq!(
            events,
            vec![AgentEvent::Status("error: stream broke".to_string())]
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("stream broke"));
    }

    // -- PATH availability -----------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn path_contains_executable_checks_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("t3-cursor-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain-tool");
        std::fs::write(&plain, "echo hi\n").unwrap();
        let exec = dir.join("exec-tool");
        std::fs::write(&exec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path_var = std::env::join_paths([&dir]).unwrap();
        assert!(path_contains_executable(&path_var, "exec-tool"));
        assert!(!path_contains_executable(&path_var, "plain-tool"));
        assert!(!path_contains_executable(&path_var, "missing-tool"));
        let empty = std::ffi::OsString::new();
        assert!(!path_contains_executable(&empty, "exec-tool"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- run() validation (no processes spawned) --------------------------------------

    #[tokio::test]
    async fn run_rejects_unknown_provider_empty_prompt_and_bad_cwd() {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run(req("grok", "hi"), tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown provider"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("cursor", "   ");
        request.cwd = std::env::temp_dir();
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("prompt must not be empty"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("cursor", "hi");
        request.cwd = PathBuf::from("/definitely/not/a/real/dir-xyz");
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("working directory"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("cursor", "hi");
        request.cwd = std::env::temp_dir();
        request.model = Some("--force".to_string());
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid model"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("cursor", "hi");
        request.cwd = std::env::temp_dir();
        request.session_id = Some("--force".to_string());
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid session_id"), "{err}");
    }

    #[tokio::test]
    async fn run_precancelled_returns_ok_without_spawning() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut request = req("cursor", "hi");
        request.cwd = std::env::temp_dir();
        run(request, tx, cancel).await.unwrap();
        assert!(rx.try_recv().is_err());
    }

    // -- run() against fake binaries (no real model is ever invoked) -------------------

    #[cfg(unix)]
    #[tokio::test]
    async fn run_against_fake_binary_streams_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("t3-cursor-stub-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();

        let write_stub = |name: &str, body: &str| -> PathBuf {
            let path = root.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let collect = |rx: tokio::sync::mpsc::Receiver<AgentEvent>| {
            let mut rx = rx;
            let mut events = Vec::new();
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
            events
        };

        // Missing binary: spawn failure is a contextual Err.
        {
            let mut request = req("cursor", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let missing = root.join("no-such-cursor-agent").display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(missing))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("failed to spawn"), "{err}");
            assert!(err.contains("T3_CURSOR_AGENT_BIN"), "{err}");
        }

        // Success stub: canned stream-json, one stderr line, argv recorded.
        let args_file = root.join("cursor.args");
        let mut stub_body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n",
            args_file.display()
        );
        stub_body.push_str(
            "echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"stub-session\",\"model\":\"Stub\"}'\n\
             echo '{\"type\":\"assistant\",\"session_id\":\"stub-session\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"cursor says hi\"}]}}'\n\
             echo '{\"type\":\"tool_call\",\"subtype\":\"started\",\"call_id\":\"c1\",\"tool_call\":{\"readToolCall\":{\"args\":{\"path\":\"README.md\"}}}}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"cursor says hi\",\"session_id\":\"stub-session\"}'\n\
             echo 'cursor stub warning' >&2\n",
        );
        let stub = write_stub("cursor-agent", &stub_body);
        {
            let mut request = req("cursor", "hello cursor");
            request.cwd = work.clone();
            request.model = Some("composer-2".to_string());
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let program = stub.display().to_string();
            run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap();
            let events = collect(rx);
            assert!(
                events.contains(&AgentEvent::Session("stub-session".to_string())),
                "{events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|e| **e == AgentEvent::Text("cursor says hi".to_string()))
                    .count(),
                1,
                "{events:?}"
            );
            assert!(
                events.contains(&AgentEvent::Tool("read: README.md".to_string())),
                "{events:?}"
            );
            assert!(
                events.iter().any(
                    |e| matches!(e, AgentEvent::Status(s) if s.contains("cursor stub warning"))
                ),
                "{events:?}"
            );
            // Exact argv: read-only requests pin ask mode + sandbox.
            assert_eq!(
                std::fs::read_to_string(&args_file).unwrap(),
                "--print\n--output-format\nstream-json\n--model\ncomposer-2\n--mode=ask\n--sandbox\nenabled\n--trust\n--\nhello cursor\n"
            );
        }

        // Resume + writable: --resume=<id>, no ask mode, prompt last.
        {
            let mut request = req("cursor", "continue please");
            request.cwd = work.clone();
            request.session_id = Some("stub-session".to_string());
            request.writable = true;
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let program = stub.display().to_string();
            run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap();
            let _ = collect(rx);
            assert_eq!(
                std::fs::read_to_string(&args_file).unwrap(),
                "--print\n--output-format\nstream-json\n--resume=stub-session\n--sandbox\nenabled\n--trust\n--\ncontinue please\n"
            );
        }

        // Non-zero exit: Err carries status and the stderr tail.
        let failing = write_stub(
            "cursor-fail",
            "#!/bin/sh\necho 'fatal stub boom' >&2\nexit 3\n",
        );
        {
            let mut request = req("cursor", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(64);
            let program = failing.display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("exited with"), "{err}");
            assert!(err.contains("fatal stub boom"), "{err}");
        }

        // Terminal error result with exit 0 is still an Err.
        let erroring = write_stub(
            "cursor-error",
            "#!/bin/sh\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"stub-session\"}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"error\",\"is_error\":true,\"result\":\"model unavailable\",\"session_id\":\"stub-session\"}'\n",
        );
        {
            let mut request = req("cursor", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(64);
            let program = erroring.display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("reported an error"), "{err}");
            assert!(err.contains("model unavailable"), "{err}");
        }

        // Exit 0 without a terminal result violates the documented
        // stream contract and is an Err, not a silent success.
        let truncated = write_stub(
            "cursor-truncated",
            "#!/bin/sh\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"stub-session\"}'\n\
             echo '{\"type\":\"assistant\",\"session_id\":\"stub-session\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"partial\"}]}}'\n",
        );
        {
            let mut request = req("cursor", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(64);
            let program = truncated.display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("without a terminal result"), "{err}");
        }

        // Cancellation: a stub that emits one line then sleeps must be
        // terminated promptly (process group), not after its sleep.
        let sleepy = write_stub(
            "cursor-sleep",
            "#!/bin/sh\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"stub-session\"}'\n\
             sleep 60\n",
        );
        {
            let mut request = req("cursor", "hi");
            request.cwd = work.clone();
            let cancel = CancellationToken::new();
            let cancel2 = cancel.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let started = std::time::Instant::now();
            let program = sleepy.display().to_string();
            let handle =
                tokio::spawn(
                    async move { run_with_program(request, tx, cancel2, Some(program)).await },
                );
            tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .unwrap();
            cancel.cancel();
            let result = tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .expect("run must return promptly after cancellation")
                .unwrap();
            result.unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "cancellation took too long: {:?}",
                started.elapsed()
            );
            let mut saw_cancelled = false;
            while let Ok(event) = rx.try_recv() {
                if event == AgentEvent::Status("cancelled".to_string()) {
                    saw_cancelled = true;
                }
            }
            assert!(saw_cancelled, "expected a cancelled status event");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
