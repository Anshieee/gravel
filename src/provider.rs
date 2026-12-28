//! Provider process layer: spawns real non-interactive coding-agent CLIs,
//! streams their output to the caller as [`AgentEvent`]s, and owns the child
//! process lifecycle (spawn, stderr draining, cancellation, cleanup).
//!
//! Supported providers (canonical ids returned by [`providers`]):
//!
//! | id         | binary     | non-interactive invocation                                  |
//! |------------|------------|-------------------------------------------------------------|
//! | `codex`    | `codex`    | `codex exec --json ...` / `codex exec resume --json ...`    |
//! | `claude`   | `claude`   | `claude -p --output-format stream-json --verbose ...`       |
//! | `opencode` | `opencode` | `opencode run --format json ...`                            |
//!
//! Provider names are normalized case-insensitively, with `-`, `_` and spaces
//! treated alike, so `Claude Code`, `claude-code` and `CLAUDE` all select the
//! Claude adapter. Unknown names are an error before anything is spawned.
//!
//! # Argument passing
//!
//! Children are spawned directly (never through a shell) with argv arrays.
//! Codex reads its prompt over stdin. Claude and OpenCode receive it as the
//! final positional argument after a `--` separator. Model and session
//! values are validated before spawn. Whitespace-only values are treated as
//! absent.
//!
//! Prompts sent through argv can appear in the process list and are bounded
//! by the operating system's argument limits.
//!
//! # Permissions (`RunRequest::writable`)
//!
//! * Codex: `--sandbox read-only` when not writable, `workspace-write` when
//!   writable. An explicit full-access selection uses the
//!   `danger-full-access` sandbox. On resume, Codex carries
//!   over the original session's sandbox policy (`exec resume` has no
//!   sandbox flag), so `writable` does not change a resumed Codex session.
//! * Claude Code: `--permission-mode dontAsk` when not writable (anything
//!   that would prompt is denied, read-only/no-approval actions still run),
//!   `acceptEdits` when writable (edits and common filesystem commands are
//!   auto-approved; other actions still follow Claude's permission rules).
//!   `bypassPermissions` / `--dangerously-skip-permissions` is never passed.
//! * OpenCode: `--auto` (auto-approve permissions not explicitly denied) is
//!   passed only when writable. When not writable, no approval is granted
//!   by this layer; OpenCode's own configuration still governs what it may
//!   do, so read-only is best-effort rather than a hard sandbox.
//!
//! Provider-native user settings (permission allow-rules, hooks, OpenCode
//! config) can still approve actions beyond what the modes above suggest;
//! this layer controls only the flags it passes.
//!
//! # Sessions
//!
//! Fresh runs let the provider mint a session/thread. The first session id
//! observed on the output stream (`thread.started.thread_id` for Codex,
//! `session_id` for Claude, `sessionID` for OpenCode) is emitted once as
//! [`AgentEvent::Session`]; persist it and pass it back as
//! `RunRequest::session_id` to resume that conversation.
//!
//! # Binary resolution
//!
//! [`providers`] reports availability by searching `PATH` for an executable
//! file with the canonical command name. The binary actually spawned can be
//! overridden with an environment variable, in priority order:
//! `T3_CODEX_BIN` / `CODEX_BIN`, `T3_CLAUDE_BIN` / `CLAUDE_BIN`,
//! `T3_OPENCODE_BIN` / `OPENCODE_BIN`. Overrides may be absolute or relative
//! paths or bare names resolved through `PATH`. This is the supported way
//! for tests (and users with wrapper scripts) to substitute a binary.
//!
//! # Cancellation and failure semantics
//!
//! * Cancelling `cancel` (or the caller dropping the event receiver) stops
//!   the run promptly: on Unix the child's whole process group receives
//!   SIGTERM, then SIGKILL after a grace period (`kill_on_drop` is also set
//!   as a backstop). Cancellation is *not* an error: `run` emits
//!   `Status("cancelled")` and returns `Ok(())`.
//! * A non-zero exit status is an `Err` whose message includes the exit
//!   status and a bounded tail of captured stderr.
//! * A provider-reported terminal error (Codex `turn.failed`, Claude
//!   `result` with `is_error`, OpenCode `error` event) is also an `Err`,
//!   even if the process exits 0. Transient Codex `error` lines (e.g.
//!   streaming reconnect notices) are surfaced as `Status` only.
//! * stderr is drained concurrently (provider stderr written to a silent
//!   pipe would deadlock the child), logged via `tracing`, forwarded as
//!   `Status("stderr: ...")` events, and its tail kept for error messages.
//!
//! # Streaming granularity
//!
//! Text is delivered at message granularity, not token granularity: Codex
//! emits complete `agent_message` items, Claude complete `assistant`
//! messages (partial-message streaming is not requested), and OpenCode
//! complete `text` parts. Tool calls, reasoning/thinking, and turn
//! lifecycle lines map to `Tool`/`Status` events as documented on the
//! parsers below. Unknown provider event shapes are ignored, so newer CLI
//! versions that add event types keep working.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

/// Static metadata describing one provider CLI known to this layer.
///
/// `id`, `label` and `command` are compile-time constants so callers can
/// persist and compare them cheaply; `available` reflects whether an
/// executable for `command` (or its environment override, see the module
/// docs) can currently be found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInfo {
    /// Canonical machine id: `"codex"`, `"claude"` or `"opencode"`.
    pub id: &'static str,
    /// Human-readable label, e.g. `"Claude Code"`.
    pub label: &'static str,
    /// Canonical binary name looked up on `PATH`, e.g. `"claude"`.
    pub command: &'static str,
    /// Whether the binary currently resolves to an executable.
    pub available: bool,
}

/// One model a provider can be asked for, in the shape T3's provider status
/// carries: `slug`, `name` and `isDefault`.
///
/// T3 probes each provider CLI at runtime for its catalogue, and so does this
/// layer wherever the CLI can answer: `codex debug models` renders Codex's own
/// catalogue as JSON, and the models it lists are served in its own priority
/// order with the first marked default. A provider whose CLI has no such
/// command, or whose binary is not installed, falls back to the identifiers
/// T3's own contracts name (`packages/contracts/src/model.ts`:
/// `DEFAULT_MODEL`, `DEFAULT_MODEL_BY_PROVIDER`, `MODEL_SLUG_ALIASES_BY_PROVIDER`).
/// The payload's `modelsSource` says which of the two answered, so a contract
/// list that has drifted from the installed CLI is visible instead of silent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderModel {
    pub slug: String,
    pub name: String,
    #[serde(rename = "isDefault")]
    pub is_default: bool,
}

const CODEX_MODELS: &[(&str, bool)] = &[
    ("gpt-6.3-astra", true),
    ("gpt-6-astra", false),
    ("gpt-5.6-sol", false),
    ("gpt-5.6-terra", false),
    ("gpt-5.4", false),
    ("gpt-5.3-codex", false),
    ("gpt-5.3-codex-spark", false),
];

const CLAUDE_MODELS: &[(&str, bool)] = &[
    ("claude-opus-5-5", true),
    ("claude-haiku-5-5", false),
    ("claude-sonnet-4-6", false),
    ("claude-opus-4-6", false),
];

const OPENCODE_MODELS: &[(&str, bool)] = &[("openai/gpt-5", true)];

/// The contract list for a provider id, used when its CLI cannot be asked.
fn contract_models(id: &str) -> Vec<ProviderModel> {
    let slugs: &[(&str, bool)] = match id {
        "codex" | "codex-app" => CODEX_MODELS,
        "claude" => CLAUDE_MODELS,
        "opencode" => OPENCODE_MODELS,
        _ => &[],
    };
    slugs
        .iter()
        .map(|(slug, is_default)| ProviderModel {
            slug: slug.to_string(),
            name: slug.to_string(),
            is_default: *is_default,
        })
        .collect()
}

/// The CLIs that can enumerate their own catalogue, and the argv that asks.
///
/// Claude Code and OpenCode have no catalogue command this build can run - the
/// `claude` and `opencode` binaries are not installed on the host this was
/// driven on - so they stay on the contract list rather than gaining a probe
/// nobody has seen answer.
const MODELS_PROBE: &[(&str, &[&str])] = &[
    ("codex", &["debug", "models"]),
    ("codex-app", &["debug", "models"]),
];

/// Parse `codex debug models`: `{"models":[{slug, display_name, visibility,
/// priority, ...}]}`. Only `visibility: "list"` entries are offered - the rest
/// are internal (`gpt-reserve`, `codex-auto-review`) - and the CLI's priority
/// order is kept, the first listed model being the one T3 calls the default.
fn parse_codex_catalogue(text: &str) -> Option<Vec<ProviderModel>> {
    let value: Value = serde_json::from_str(text).ok()?;
    let mut listed: Vec<(i64, ProviderModel)> = value
        .get("models")?
        .as_array()?
        .iter()
        .filter(|model| model.get("visibility").and_then(Value::as_str) == Some("list"))
        .filter_map(|model| {
            let slug = model.get("slug").and_then(Value::as_str)?.to_string();
            let name = model
                .get("display_name")
                .and_then(Value::as_str)
                .unwrap_or(&slug)
                .to_string();
            let priority = model
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            Some((priority, ProviderModel { slug, name, is_default: false }))
        })
        .collect();
    if listed.is_empty() {
        return None;
    }
    listed.sort_by_key(|(priority, _)| *priority);
    let mut models: Vec<ProviderModel> = listed.into_iter().map(|(_, model)| model).collect();
    if let Some(first) = models.first_mut() {
        first.is_default = true;
    }
    Some(models)
}

/// How long a probed catalogue is reused. The desktop asks for providers on
/// every snapshot, so a probe per request would fork a CLI several times a
/// second, and a catalogue does not change between two polls.
const CATALOGUE_TTL: Duration = Duration::from_secs(300);

struct Catalogue {
    at: std::time::Instant,
    by_driver: Vec<(&'static str, Vec<ProviderModel>)>,
}

static CATALOGUE_CACHE: std::sync::Mutex<Option<Catalogue>> = std::sync::Mutex::new(None);

fn cached_catalogue(id: &str) -> Option<Vec<ProviderModel>> {
    let cache = CATALOGUE_CACHE.lock().ok()?;
    let catalogue = cache.as_ref()?;
    if catalogue.at.elapsed() > CATALOGUE_TTL {
        return None;
    }
    catalogue
        .by_driver
        .iter()
        .find(|(driver, _)| *driver == id)
        .map(|(_, models)| models.clone())
}

fn remember_catalogue(id: &'static str, models: &[ProviderModel]) {
    let Ok(mut cache) = CATALOGUE_CACHE.lock() else {
        return;
    };
    let stale = cache
        .as_ref()
        .map(|catalogue| catalogue.at.elapsed() > CATALOGUE_TTL)
        .unwrap_or(true);
    if stale {
        *cache = Some(Catalogue { at: std::time::Instant::now(), by_driver: Vec::new() });
    }
    let Some(catalogue) = cache.as_mut() else {
        return;
    };
    match catalogue.by_driver.iter_mut().find(|(driver, _)| *driver == id) {
        Some((_, existing)) => *existing = models.to_vec(),
        None => catalogue.by_driver.push((id, models.to_vec())),
    }
}

/// Ask a provider's own CLI for its catalogue. `None` means the CLI could not
/// answer: no probe for that provider, not installed, a non-zero exit, a
/// payload this layer cannot read, or a call that did not finish in ten
/// seconds.
async fn probe_catalogue(info: &ProviderInfo) -> Option<Vec<ProviderModel>> {
    let (_, args) = MODELS_PROBE.iter().find(|(id, _)| *id == info.id)?;
    if !info.available {
        return None;
    }
    let mut command = tokio::process::Command::new(info.command);
    command
        .args(*args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(10), command.output()).await else {
        return None;
    };
    if !output.status.success() {
        return None;
    }
    parse_codex_catalogue(&String::from_utf8_lossy(&output.stdout))
}

/// One provider's catalogue and where it came from: `cli` when the provider's
/// own binary answered, `contract` when this build's identifiers did, `none`
/// when neither had anything to offer.
pub async fn models_for(info: &ProviderInfo) -> (Vec<ProviderModel>, &'static str) {
    if let Some(models) = cached_catalogue(info.id) {
        return (models, "cli");
    }
    if let Some(models) = probe_catalogue(info).await {
        remember_catalogue(info.id, &models);
        return (models, "cli");
    }
    let models = contract_models(info.id);
    let source = if models.is_empty() { "none" } else { "contract" };
    (models, source)
}

/// What a provider's own CLI says about its sign-in.
///
/// T3 runs a managed setup for a new account; this layer asks the question the
/// CLI already answers about itself (`codex login status`) instead of holding a
/// token of its own. A provider with no status command, or one that does not
/// answer, reports `unknown` - an empty answer, not a guessed "signed out".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderAuth {
    /// `signed_in`, `signed_out` or `unknown`.
    pub state: &'static str,
    /// The CLI's own words, verbatim: its first line that is not a warning.
    pub detail: String,
}

/// The status command for each provider id. Providers absent from this table
/// report `unknown`.
const AUTH_STATUS: &[(&str, &[&str])] = &[
    ("codex", &["login", "status"]),
    // Codex with approvals runs the same binary, so it shares the same sign-in.
    ("codex-app", &["login", "status"]),
    // `opencode auth list` exits 0 whether or not a credential is stored, so
    // this driver's answer is the count it prints, not its exit code.
    ("opencode", &["auth", "list"]),
];

/// `opencode auth list` decorates its answer with ANSI colour and box drawing,
/// so the text is cleaned before anything is read out of it.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for digit in chars.by_ref() {
                if digit.is_ascii_alphabetic() {
                    break;
                }
            }
        }
    }
    out
}

/// How many credentials `opencode auth list` reported. Its count line reads
/// `2 credentials`, so a line carrying that word and a bare number answers it.
fn opencode_credential_count(text: &str) -> Option<usize> {
    text.lines()
        .find(|line| line.contains("credential"))
        .and_then(|line| {
            line.split_whitespace()
                .find_map(|word| word.parse::<usize>().ok())
        })
}

async fn auth_for(info: &ProviderInfo) -> ProviderAuth {
    auth_with_env(info, &[]).await
}

/// The same question asked of one account rather than of the default one:
/// the driver's status command run with the environment that account needs
/// (a second `CODEX_HOME`, a different key). No environment means the default
/// account, which is what `auth_for` asks about.
pub async fn auth_with_env(info: &ProviderInfo, env: &[(String, String)]) -> ProviderAuth {
    let unknown = ProviderAuth { state: "unknown", detail: String::new() };
    let Some((_, args)) = AUTH_STATUS.iter().find(|(id, _)| *id == info.id) else {
        return unknown;
    };
    if !info.available {
        return unknown;
    }
    let mut command = tokio::process::Command::new(info.command);
    command
        .args(*args)
        .envs(env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // A status command that hangs must not hold the settings page open.
    let Ok(Ok(output)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), command.output()).await
    else {
        return unknown;
    };
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let text = if stdout.trim().is_empty() { stderr } else { stdout };
    let detail = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("WARNING"))
        .unwrap_or_default()
        .to_string();
    if info.id == "opencode" {
        let cleaned = strip_ansi(&text);
        let count = opencode_credential_count(&cleaned);
        return ProviderAuth {
            state: match count {
                Some(n) if n > 0 => "signed_in",
                Some(_) => "signed_out",
                None => "unknown",
            },
            detail: match count {
                Some(1) => "1 credential".to_string(),
                Some(n) => format!("{n} credentials"),
                None => detail,
            },
        };
    }
    ProviderAuth {
        state: if output.status.success() { "signed_in" } else { "signed_out" },
        detail,
    }
}

/// [`providers`] with each provider's catalogue and its own sign-in state
/// attached, which is what the HTTP surface serves.
pub async fn providers_json_with_auth() -> Vec<Value> {
    let mut out = Vec::new();
    for info in providers() {
        let (models, source) = models_for(&info).await;
        let auth = auth_for(&info).await;
        let mut value = serde_json::to_value(&info).unwrap_or(Value::Null);
        if let Value::Object(map) = &mut value {
            map.insert("models".into(), serde_json::to_value(&models).unwrap_or(Value::Null));
            map.insert("modelsSource".into(), Value::String(source.to_string()));
            map.insert("auth".into(), serde_json::to_value(&auth).unwrap_or(Value::Null));
            // Empty means this build does not run that driver's sign-in, so no
            // control is drawn for it.
            map.insert(
                "signInMethods".into(),
                crate::provider_auth::methods_for(&info.id),
            );
        }
        out.push(value);
    }
    out
}

/// One agent run request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRequest {
    /// Binary images for the latest turn, separate from the prompt string.
    pub images: Vec<crate::composer_image::ComposerImage>,
    /// Provider id or accepted alias (see module docs), e.g. `"codex"`.
    pub provider: String,
    /// Optional provider model selector, passed through verbatim:
    /// a Codex model slug, a Claude model name/alias, or an OpenCode
    /// `provider/model#variant` string.
    pub model: Option<String>,
    /// Working directory for the child process; must exist.
    pub cwd: PathBuf,
    /// The user prompt for this turn.
    pub prompt: String,
    /// Provider session/thread id from a previous run's
    /// [`AgentEvent::Session`] to resume it; `None` starts a new session.
    pub session_id: Option<String>,
    /// Whether the agent may modify the workspace. See the module docs for
    /// the per-provider permission mapping.
    pub writable: bool,
    /// Explicitly request an unrestricted runtime for a supporting provider.
    pub full_access: bool,
    /// The environment this run's account needs: `CODEX_HOME` for a second
    /// Codex account, a key for a second Claude one. Empty is the default
    /// account, which is all there was before provider instances existed.
    pub env: Vec<(String, String)>,
    /// The environment's MCP servers, in the shape a provider session takes
    /// (`crate::mcp_config::session_servers`): what T3 hands every session.
    /// Empty when none is configured.
    pub mcp_servers: Vec<serde_json::Value>,
}

pub(crate) fn supports_images(provider: &str) -> bool {
    matches!(provider, "codex" | "codex-app")
}

pub(crate) fn supports_full_access(provider: &str) -> bool {
    matches!(provider, "codex" | "codex-app")
}

/// One streamed event from a provider run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentEvent {
    /// A chunk of assistant answer text (message-granularity, see module docs).
    Text(String),
    /// Additional text from a token-streaming provider.
    Delta(String),
    /// A supported provider operation is waiting for a user's decision.
    Approval {
        request_id: String,
        title: String,
        details: String,
    },
    /// Progress/diagnostic line: lifecycle, reasoning summary, tool result
    /// prose, provider stderr, or an error notice.
    Status(String),
    /// The provider session/thread id for this run, emitted at most once
    /// per distinct id. Persist it to resume the conversation.
    Session(String),
    /// The commands the provider offers the composer, as (name, description).
    /// ACP advertises these in `available_commands_update`; a provider that
    /// offers none never sends this.
    Commands(Vec<(String, String)>),
    /// A tool invocation (or a short tool-result summary), rendered as a
    /// single human-readable line.
    Tool(String),
    /// Provider-reported token usage for a completed step/turn, normalized
    /// across providers (uncached input excludes cache reads).
    Usage {
        uncached_input_tokens: u64,
        cached_input_tokens: u64,
        cache_creation_tokens: u64,
        output_tokens: u64,
        reasoning_tokens: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalDecision {
    pub request_id: String,
    pub approved: bool,
}

/// Lists the providers this layer can run, in canonical order
/// with current binary availability.
pub fn providers() -> Vec<ProviderInfo> {
    let mut providers: Vec<_> = [
        ProviderKind::Codex,
        ProviderKind::Claude,
        ProviderKind::OpenCode,
    ]
    .into_iter()
    .map(|kind| ProviderInfo {
        id: kind.id(),
        label: kind.label(),
        command: kind.command(),
        available: command_available(&resolve_program(kind)),
    })
    .collect();
    providers.push(ProviderInfo {
        id: "acp",
        label: "ACP agent",
        command: "WORKBENCH_ACP_COMMAND",
        available: crate::acp::available(),
    });
    providers.push(ProviderInfo {
        id: "codex-app",
        label: "Codex with approvals",
        command: "codex",
        available: crate::codex_app::available(),
    });
    providers.extend(crate::cursor::providers());
    providers.extend(crate::extra_providers::providers());
    providers
}

/// Runs one prompt against a provider CLI, streaming events to `events`
/// until the provider exits, `cancel` fires, or the receiver is dropped.
///
/// The caller should be actively receiving from `events` (each send is
/// awaited); if the receiver is dropped the child is terminated and the
/// function returns `Ok(())`. See the module docs for the full
/// cancellation and failure semantics.
pub async fn run(
    request: RunRequest,
    events: Sender<AgentEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    anyhow::ensure!(
        !request.full_access || request.provider == "codex",
        "Full access is unavailable for this provider"
    );
    anyhow::ensure!(request.images.is_empty() || request.provider == "codex",
        "Image attachments are not supported by this provider");
    if request.provider == "acp" {
        return crate::acp::run(request, events, cancel).await;
    }
    if crate::cursor::supports(&request.provider) {
        return crate::cursor::run(request, events, cancel).await;
    }
    if crate::extra_providers::supports(&request.provider) {
        return crate::extra_providers::run(request, events, cancel).await;
    }
    run_with_program(request, events, cancel, None).await
}

pub(crate) async fn run_with_decisions(
    request: RunRequest,
    events: Sender<AgentEvent>,
    decisions: tokio::sync::mpsc::Receiver<ApprovalDecision>,
    cancel: CancellationToken,
) -> Result<()> {
    if request.provider == "codex-app" {
        return crate::codex_app::run(request, events, decisions, cancel).await;
    }
    run(request, events, cancel).await
}

/// `run` with an explicit binary override, used by the stub-binary tests
/// so they never have to mutate process environment (which is unsafe to
/// race with other tests reading the environment).
async fn run_with_program(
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

    let mut built = build_command(
        kind,
        &request.cwd,
        &request.prompt,
        model.as_deref(),
        session_id.as_deref(),
        request.writable,
    );
    insert_mcp_args(kind, &mut built.args, &request.mcp_servers);
    if request.full_access {
        if let Some(index) = built.args.iter().position(|arg| arg == "--sandbox") {
            built.args[index + 1] = "danger-full-access".into();
        }
        built
            .args
            .splice(0..0, ["--ask-for-approval".into(), "never".into()]);
    }
    // A private directory lives as long as the child. User filenames never
    // become paths or options, and each run only sees its own attachments.
    let _image_dir = if request.images.is_empty() {
        None
    } else {
        anyhow::ensure!(kind == ProviderKind::Codex, "Image attachments are not supported by this provider");
        let dir = tempfile::tempdir().context("Could not open temporary image storage")?;
        let mut args = Vec::with_capacity(request.images.len() * 2);
        for (index, image) in request.images.iter().enumerate() {
            let extension = if image.mime == "image/png" { "png" } else { "jpg" };
            let path = dir.path().join(format!("{index}.{extension}"));
            tokio::fs::write(&path, &image.bytes).await.context("Could not stage image for Codex")?;
            args.extend(["--image".to_owned(), path.to_string_lossy().into_owned()]);
        }
        let end_of_options = built.args.iter().position(|arg| arg == "--").expect("Codex arguments delimit options");
        built.args.splice(end_of_options..end_of_options, args);
        Some(dir)
    };
    let prompt_on_stdin = kind == ProviderKind::Codex;
    if prompt_on_stdin {
        *built
            .args
            .last_mut()
            .expect("The command includes a prompt") = "-".into();
    }
    let program = match &program_override {
        Some(program) if !program.trim().is_empty() => program.clone(),
        _ => resolve_program(kind),
    };
    tracing::info!(
        provider = kind.id(),
        model = model.as_deref().unwrap_or_default(),
        resuming = session_id.is_some(),
        writable = request.writable,
        cwd = %request.cwd.display(),
        prompt_chars = request.prompt.chars().count(),
        binary = %program,
        "starting provider process",
    );

    let mut cmd = Command::new(&program);
    cmd.args(&built.args)
        .envs(
            request
                .env
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
        .current_dir(&request.cwd)
        .stdin(if prompt_on_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().with_context(|| {
        format!(
            "failed to spawn `{program}` for provider `{}`; check it is installed and on PATH, or set {}",
            kind.id(),
            kind.env_vars().join(" or ")
        )
    })?;
    let prompt_writer = if prompt_on_stdin {
        let mut stdin = child.stdin.take().context("Provider stdin was not piped")?;
        let prompt = request.prompt;
        Some(tokio::spawn(async move {
            stdin.write_all(prompt.as_bytes()).await?;
            stdin.shutdown().await
        }))
    } else {
        None
    };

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
        let provider = kind.id();
        tokio::spawn(async move { drain_stderr(stderr, sender, provider).await })
    };

    let mut parser = LineParser::new(kind);
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut cancelled = false;
    let mut receiver_closed = false;

    let mut buf: Vec<u8> = Vec::new();
    'read: loop {
        let read = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break 'read;
            }
            result = bounded_line(&mut reader, &mut buf, 4 * 1024 * 1024) => result,
        };
        let too_long = match read {
            Ok(Some(too_long)) => too_long,
            Ok(None) => break,
            Err(error) => {
                terminate_and_reap(&mut child).await;
                return Err(error).context("Reading provider stdout");
            }
        };
        if too_long {
            tracing::warn!(provider = kind.id(), "Discarded oversized provider event");
            continue;
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        for event in parser.parse_line(line) {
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
            waited = child.wait() => Some(waited.context("waiting for provider process")?),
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
        bail!("{} exited with {status}{stderr_context}", kind.id());
    }
    if let Some(mut writer) = prompt_writer {
        match tokio::time::timeout(Duration::from_secs(2), &mut writer).await {
            Ok(result) => result
                .context("Codex stdin task failed")?
                .context("Writing the prompt to Codex")?,
            Err(_) => {
                writer.abort();
                bail!("Codex closed its output before reading the prompt");
            }
        }
    }
    if let Some(error) = parser.terminal_error {
        bail!("{} reported an error: {error}{stderr_context}", kind.id());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Provider kinds, names and binary resolution
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProviderKind {
    Codex,
    Claude,
    OpenCode,
}

impl ProviderKind {
    fn id(self) -> &'static str {
        match self {
            ProviderKind::Codex => "codex",
            ProviderKind::Claude => "claude",
            ProviderKind::OpenCode => "opencode",
        }
    }

    fn label(self) -> &'static str {
        match self {
            ProviderKind::Codex => "Codex",
            ProviderKind::Claude => "Claude Code",
            ProviderKind::OpenCode => "OpenCode",
        }
    }

    fn command(self) -> &'static str {
        match self {
            ProviderKind::Codex => "codex",
            ProviderKind::Claude => "claude",
            ProviderKind::OpenCode => "opencode",
        }
    }

    /// Environment variables that override the spawned binary, in priority
    /// order. See the module docs.
    fn env_vars(self) -> [&'static str; 2] {
        match self {
            ProviderKind::Codex => ["T3_CODEX_BIN", "CODEX_BIN"],
            ProviderKind::Claude => ["T3_CLAUDE_BIN", "CLAUDE_BIN"],
            ProviderKind::OpenCode => ["T3_OPENCODE_BIN", "OPENCODE_BIN"],
        }
    }
}

/// Resolves a caller-supplied provider name (id, label-ish alias, case and
/// separator variants) to a kind, or errors listing the canonical ids.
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
        "codex" => Ok(ProviderKind::Codex),
        "claude" | "claude-code" | "claudecode" => Ok(ProviderKind::Claude),
        "opencode" | "open-code" => Ok(ProviderKind::OpenCode),
        other => bail!("unknown provider {other:?}; expected one of: codex, claude, opencode"),
    }
}

/// The program to spawn for `kind`: the first non-empty override env var,
/// else the canonical command name.
fn resolve_program(kind: ProviderKind) -> String {
    for var in kind.env_vars() {
        if let Ok(value) = std::env::var(var) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    kind.command().to_string()
}

/// Whether `program` (a bare name or a path) resolves to an executable
/// file, honoring the current `PATH` for bare names.
pub(crate) fn command_available(program: &str) -> bool {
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

/// Models are single tokens without whitespace in every provider's format
/// (`gpt-…`, `claude-…`, `provider/model#variant`), and a leading `-` would
/// be parsed as a flag by the provider CLI.
fn validate_model(model: &str) -> Result<()> {
    if model.starts_with('-') {
        bail!("invalid model {model:?}: must not start with '-'");
    }
    if model.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid model {model:?}: must not contain whitespace or control characters");
    }
    Ok(())
}

/// Session ids are provider-minted tokens (Codex/Claude UUIDs, OpenCode
/// `ses_…`); Claude also accepts session names and transcript paths, which
/// may contain spaces, so only control characters and a leading `-` (flag
/// injection) are rejected.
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
/// The program actually spawned may differ via the env overrides above;
/// argument construction always uses the canonical CLI surface.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BuiltCommand {
    program: String,
    args: Vec<String>,
}

/// Builds the exact argv for one run. Pure and validated: this is the
/// single place that knows each provider's non-interactive flags.
fn build_command(
    kind: ProviderKind,
    cwd: &Path,
    prompt: &str,
    model: Option<&str>,
    session_id: Option<&str>,
    writable: bool,
) -> BuiltCommand {
    // Callers (run/tests) validate before building; re-validate by
    // construction here is not possible without a Result, so validation
    // lives in validate_* above and is asserted by unit tests through run.
    debug_assert!(model.is_none_or(|m| !m.starts_with('-')));
    debug_assert!(session_id.is_none_or(|s| !s.starts_with('-')));

    let mut args: Vec<String> = Vec::new();
    let push = |args: &mut Vec<String>, parts: &[&str]| {
        args.extend(parts.iter().map(|p| p.to_string()));
    };

    match kind {
        ProviderKind::Codex => match session_id {
            // `codex exec resume` inherits the session's sandbox and
            // working directory; current_dir() on the child still pins
            // the process cwd. It has no sandbox/-C flags of its own.
            Some(session) => {
                push(&mut args, &["exec", "resume", "--json"]);
                if let Some(model) = model {
                    push(&mut args, &["-m", model]);
                }
                push(&mut args, &["--skip-git-repo-check", "--"]);
                args.push(session.to_string());
            }
            None => {
                push(&mut args, &["exec", "--json", "--color", "never", "-C"]);
                args.push(cwd.to_string_lossy().into_owned());
                push(
                    &mut args,
                    &[
                        "--sandbox",
                        if writable {
                            "workspace-write"
                        } else {
                            "read-only"
                        },
                        "--skip-git-repo-check",
                    ],
                );
                if let Some(model) = model {
                    push(&mut args, &["-m", model]);
                }
                push(&mut args, &["--"]);
            }
        },
        ProviderKind::Claude => {
            push(
                &mut args,
                &["--print", "--output-format", "stream-json", "--verbose"],
            );
            if let Some(model) = model {
                push(&mut args, &["--model", model]);
            }
            if let Some(session) = session_id {
                push(&mut args, &["--resume", session]);
            }
            push(
                &mut args,
                &[
                    "--permission-mode",
                    if writable { "acceptEdits" } else { "dontAsk" },
                ],
            );
            push(&mut args, &["--"]);
        }
        ProviderKind::OpenCode => {
            push(&mut args, &["run", "--format", "json"]);
            if let Some(model) = model {
                push(&mut args, &["--model", model]);
            }
            if let Some(session) = session_id {
                push(&mut args, &["--session", session]);
            }
            if writable {
                push(&mut args, &["--auto"]);
            }
            push(&mut args, &["--"]);
        }
    }

    args.push(prompt.to_string());
    BuiltCommand {
        program: kind.command().to_string(),
        args,
    }
}

// ---------------------------------------------------------------------------
// MCP servers a provider session receives
// ---------------------------------------------------------------------------

/// A variable row as a provider config wants it: `{name, value}` pairs become
/// one map. A later row of the same name wins, as upstream's record does.
fn variable_map(value: Option<&Value>) -> serde_json::Map<String, Value> {
    let mut map = serde_json::Map::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return map;
    };
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        map.insert(
            name.to_string(),
            json!(item.get("value").and_then(Value::as_str).unwrap_or("")),
        );
    }
    map
}

/// Codex's `-c mcp_servers={...}`: one table entry per server, in the shape
/// `mcp_servers.<name>` takes in `config.toml`. Upstream builds the same
/// entries per server (`codexUserMcpServers` in
/// `apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts`); a table
/// override merges into the loaded config, so the user's own file is untouched.
fn codex_mcp_overrides(servers: &[Value]) -> Option<String> {
    let mut map = serde_json::Map::new();
    for server in servers {
        let Some(name) = server.get("name").and_then(Value::as_str) else {
            continue;
        };
        let entry = if server.get("type").and_then(Value::as_str) == Some("http") {
            json!({
                "url": server.get("url").and_then(Value::as_str).unwrap_or(""),
                "http_headers": variable_map(server.get("headers")),
            })
        } else {
            json!({
                "command": server.get("command").and_then(Value::as_str).unwrap_or(""),
                "args": server.get("args").cloned().unwrap_or_else(|| json!([])),
                "env": variable_map(server.get("env")),
            })
        };
        map.insert(name.to_string(), entry);
    }
    (!map.is_empty()).then(|| Value::Object(map).to_string())
}

/// Claude's `--mcp-config`: the SDK's `mcpServers` map, which the CLI reads
/// from that flag. Upstream passes the same map as SDK options
/// (`claudeUserMcpServers` in `apps/server/src/orchestration-v2/Adapters/
/// ClaudeAdapter.ts`).
fn claude_mcp_config(servers: &[Value]) -> Option<String> {
    let mut map = serde_json::Map::new();
    for server in servers {
        let Some(name) = server.get("name").and_then(Value::as_str) else {
            continue;
        };
        let entry = if server.get("type").and_then(Value::as_str) == Some("http") {
            json!({
                "type": "http",
                "url": server.get("url").and_then(Value::as_str).unwrap_or(""),
                "headers": variable_map(server.get("headers")),
            })
        } else {
            json!({
                "type": "stdio",
                "command": server.get("command").and_then(Value::as_str).unwrap_or(""),
                "args": server.get("args").cloned().unwrap_or_else(|| json!([])),
                "env": variable_map(server.get("env")),
            })
        };
        map.insert(name.to_string(), entry);
    }
    (!map.is_empty()).then(|| json!({ "mcpServers": Value::Object(map) }).to_string())
}

/// Adds the provider's own MCP flags to an argv, ahead of the `--` that ends
/// option parsing. OpenCode registers servers through its app's own MCP API at
/// runtime (upstream's `client.mcp.add`), so a one-shot `opencode run` has no
/// flag that carries them; nothing is invented for it here.
fn insert_mcp_args(kind: ProviderKind, args: &mut Vec<String>, servers: &[Value]) {
    let extra: Vec<String> = match kind {
        ProviderKind::Codex => codex_mcp_overrides(servers)
            .map(|config| vec!["-c".to_string(), format!("mcp_servers={config}")])
            .unwrap_or_default(),
        ProviderKind::Claude => claude_mcp_config(servers)
            .map(|config| vec!["--mcp-config".to_string(), config])
            .unwrap_or_default(),
        ProviderKind::OpenCode => Vec::new(),
    };
    if extra.is_empty() {
        return;
    }
    let at = args
        .iter()
        .rposition(|arg| arg == "--")
        .unwrap_or(args.len());
    args.splice(at..at, extra);
}

// ---------------------------------------------------------------------------
// Output parsers (one JSON object per stdout line)
// ---------------------------------------------------------------------------

/// Stateful per-run line parser. State exists to (a) emit each session id
/// once and (b) avoid duplicating Claude's final `result` text when the
/// same text already arrived as `assistant` message blocks.
struct LineParser {
    kind: ProviderKind,
    session_seen: Option<String>,
    claude_text_this_turn: bool,
    terminal_error: Option<String>,
}

impl LineParser {
    fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            session_seen: None,
            claude_text_this_turn: false,
            terminal_error: None,
        }
    }

    fn set_terminal_error(&mut self, message: String) {
        if self.terminal_error.is_none() && !message.trim().is_empty() {
            self.terminal_error = Some(message);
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

    /// Parses one stdout line into zero or more events. Non-JSON and
    /// non-object lines (diagnostics some CLIs interleave) become a single
    /// capped `Status`; blank lines are dropped.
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
                    provider = self.kind.id(),
                    line = %truncate_chars(trimmed, 200),
                    "non-JSON provider stdout line",
                );
                out.push(AgentEvent::Status(truncate_chars(trimmed, 1_000)));
                return out;
            }
        };
        self.note_session(extract_session_id(&value), &mut out);
        match self.kind {
            ProviderKind::Codex => self.parse_codex(&value, &mut out),
            ProviderKind::Claude => self.parse_claude(&value, &mut out),
            ProviderKind::OpenCode => self.parse_opencode(&value, &mut out),
        }
        out
    }

    // -- Codex: `codex exec --json` -------------------------------------
    //
    // Top-level `type`: thread.started {thread_id}, turn.started,
    // turn.completed {usage}, turn.failed {error:{message}},
    // item.{started,updated,completed} {item:{id,type,...}}, error {message}.

    fn parse_codex(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        match str_field(value, "type").unwrap_or_default() {
            "turn.started" => out.push(AgentEvent::Status("turn started".to_string())),
            "turn.completed" => {
                let usage = value.get("usage");
                let input = usage.and_then(|u| u.get("input_tokens")).and_then(json_u64);
                let output = usage
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(json_u64);
                let cached = usage
                    .and_then(|u| u.get("cached_input_tokens"))
                    .and_then(json_u64)
                    .unwrap_or(0);
                let reasoning = usage
                    .and_then(|u| u.get("reasoning_output_tokens"))
                    .and_then(json_u64)
                    .unwrap_or(0);
                if let (Some(input), Some(output)) = (input, output) {
                    out.push(AgentEvent::Usage {
                        uncached_input_tokens: input.saturating_sub(cached),
                        cached_input_tokens: cached,
                        cache_creation_tokens: 0,
                        output_tokens: output,
                        reasoning_tokens: reasoning,
                    });
                }
                let status = match (input, output) {
                    (Some(input), Some(output)) => {
                        format!("turn completed ({input} input / {output} output tokens)")
                    }
                    _ => "turn completed".to_string(),
                };
                out.push(AgentEvent::Status(status));
            }
            "turn.failed" => {
                let message = value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        value
                            .pointer("/error")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| "codex turn failed".to_string());
                self.set_terminal_error(message.clone());
                out.push(AgentEvent::Status(format!("error: {message}")));
            }
            "error" => {
                // Includes transient streaming reconnect notices; these are
                // progress, not terminal failures.
                if let Some(message) = str_field(value, "message")
                    && !message.trim().is_empty()
                {
                    out.push(AgentEvent::Status(message.to_string()));
                }
            }
            "item.started" | "item.updated" | "item.completed" => {
                if let Some(item) = value.get("item") {
                    self.parse_codex_item(value, item, out);
                }
            }
            _ => {}
        }
    }

    fn parse_codex_item(&mut self, value: &Value, item: &Value, out: &mut Vec<AgentEvent>) {
        let phase = str_field(value, "type").unwrap_or_default();
        let item_type = str_field(item, "type").unwrap_or_default();
        match (phase, item_type) {
            ("item.completed", "agent_message") => {
                if let Some(text) = str_field(item, "text")
                    && !text.is_empty()
                {
                    out.push(AgentEvent::Text(text.to_string()));
                }
            }
            ("item.completed", "reasoning") => {
                if let Some(text) = str_field(item, "text")
                    && !text.trim().is_empty()
                {
                    out.push(AgentEvent::Status(format!(
                        "thinking: {}",
                        truncate_chars(text.trim(), 1_000)
                    )));
                }
            }
            (_, "command_execution") if phase != "item.updated" => {
                out.push(AgentEvent::Tool(codex_command_description(
                    item,
                    phase == "item.completed",
                )));
            }
            (_, "mcp_tool_call") if phase != "item.updated" => {
                out.push(AgentEvent::Tool(codex_mcp_description(item)));
            }
            (_, "web_search") if phase != "item.updated" => {
                out.push(AgentEvent::Tool(codex_web_search_description(item)));
            }
            ("item.completed", "file_change") => {
                out.push(AgentEvent::Tool(codex_file_change_description(item)));
            }
            ("item.completed", "todo_list") => {
                if let Some(status) = codex_todo_description(item) {
                    out.push(AgentEvent::Status(status));
                }
            }
            ("item.completed", "error") => {
                if let Some(message) = str_field(item, "message")
                    && !message.trim().is_empty()
                {
                    out.push(AgentEvent::Status(format!("error: {message}")));
                }
            }
            _ => {}
        }
    }

    // -- Claude Code: `claude -p --output-format stream-json --verbose` -
    //
    // system {subtype:"init",session_id}, assistant/user {message:{content:[…]}},
    // result {subtype,is_error,result,session_id,num_turns,errors?}.

    fn parse_claude(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        match str_field(value, "type").unwrap_or_default() {
            "assistant" => {
                if let Some(content) = value.pointer("/message/content") {
                    match content {
                        Value::String(text) => {
                            if !text.is_empty() {
                                self.claude_text_this_turn = true;
                                out.push(AgentEvent::Text(text.clone()));
                            }
                        }
                        Value::Array(blocks) => {
                            for block in blocks {
                                self.claude_assistant_block(block, out);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                if let Some(Value::Array(blocks)) = value.pointer("/message/content") {
                    for block in blocks {
                        if str_field(block, "type") == Some("tool_result")
                            && let Some(event) = claude_tool_result_description(block)
                        {
                            out.push(event);
                        }
                    }
                }
            }
            "result" => self.parse_claude_result(value, out),
            // system init (session already captured), stream_event partials
            // (not requested; complete assistant messages carry the text),
            // hook/keep-alive frames: nothing to emit.
            _ => {}
        }
    }

    fn claude_assistant_block(&mut self, block: &Value, out: &mut Vec<AgentEvent>) {
        match str_field(block, "type").unwrap_or_default() {
            "text" => {
                if let Some(text) = str_field(block, "text")
                    && !text.is_empty()
                {
                    self.claude_text_this_turn = true;
                    out.push(AgentEvent::Text(text.to_string()));
                }
            }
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
            "tool_use" | "server_tool_use" => {
                let name = str_field(block, "name").unwrap_or("tool");
                let summary = block
                    .get("input")
                    .map(summarize_tool_input)
                    .unwrap_or_default();
                out.push(AgentEvent::Tool(describe_tool(name, &summary)));
            }
            _ => {}
        }
    }

    fn parse_claude_result(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        let subtype = str_field(value, "subtype").unwrap_or_default();
        let is_error =
            value.get("is_error") == Some(&Value::Bool(true)) || subtype.starts_with("error");
        let result_text = str_field(value, "result").unwrap_or_default();
        let num_turns = value.get("num_turns").and_then(json_u64);

        // Zero-turn notification/results carry no user-visible content.
        if !is_error && result_text.is_empty() && num_turns == Some(0) {
            self.claude_text_this_turn = false;
            return;
        }

        if let Some(usage) = value.get("usage") {
            let get = |key: &str| usage.get(key).and_then(json_u64).unwrap_or(0);
            let (input, output) = (get("input_tokens"), get("output_tokens"));
            if input + output > 0 {
                out.push(AgentEvent::Usage {
                    uncached_input_tokens: input,
                    cached_input_tokens: get("cache_read_input_tokens"),
                    cache_creation_tokens: get("cache_creation_input_tokens"),
                    output_tokens: output,
                    reasoning_tokens: 0,
                });
            }
        }

        if is_error {
            let mut message = collect_string_array(value.get("errors"));
            if message.is_empty() {
                message = str_field(value, "error").unwrap_or_default().to_string();
            }
            if message.is_empty() {
                message = result_text.to_string();
            }
            if message.trim().is_empty() {
                message = format!("claude run failed ({subtype})");
            }
            self.set_terminal_error(message.clone());
            out.push(AgentEvent::Status(format!("error: {message}")));
        } else {
            if !self.claude_text_this_turn && !result_text.is_empty() {
                out.push(AgentEvent::Text(result_text.to_string()));
            }
            out.push(AgentEvent::Status("turn completed".to_string()));
        }
        self.claude_text_this_turn = false;
    }

    // -- OpenCode: `opencode run --format json` --------------------------
    //
    // {type,timestamp,sessionID,part} with type in
    // step_start/step_finish/text/reasoning/tool_use/error.
    // v1 error: error:{name,data:{message}}; v2: error:{type,message}.

    fn parse_opencode(&mut self, value: &Value, out: &mut Vec<AgentEvent>) {
        let part = value.get("part");
        match str_field(value, "type").unwrap_or_default() {
            "text" => {
                if let Some(text) = part.and_then(|p| str_field(p, "text"))
                    && !text.is_empty()
                {
                    out.push(AgentEvent::Text(text.to_string()));
                }
            }
            "reasoning" => {
                if let Some(text) = part.and_then(|p| str_field(p, "text"))
                    && !text.trim().is_empty()
                {
                    out.push(AgentEvent::Status(format!(
                        "thinking: {}",
                        truncate_chars(text.trim(), 1_000)
                    )));
                }
            }
            "tool_use" => {
                let part = part.cloned().unwrap_or(Value::Null);
                let name = str_field(&part, "tool").unwrap_or("tool");
                let mut summary = part
                    .pointer("/state/input")
                    .map(summarize_tool_input)
                    .unwrap_or_default();
                if summary.is_empty() {
                    // state.title is a human title like "Print hello to stdout".
                    summary = part
                        .pointer("/state/title")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                }
                out.push(AgentEvent::Tool(describe_tool(name, &summary)));
            }
            "step_finish" => {
                if let Some(tokens) = part.and_then(|p| p.get("tokens")) {
                    let get = |key: &str| tokens.get(key).and_then(json_u64).unwrap_or(0);
                    let cache = tokens.get("cache");
                    let (input, output) = (get("input"), get("output"));
                    if input + output > 0 {
                        out.push(AgentEvent::Usage {
                            uncached_input_tokens: input,
                            cached_input_tokens: cache
                                .and_then(|c| c.get("read"))
                                .and_then(json_u64)
                                .unwrap_or(0),
                            cache_creation_tokens: cache
                                .and_then(|c| c.get("write"))
                                .and_then(json_u64)
                                .unwrap_or(0),
                            output_tokens: output,
                            reasoning_tokens: get("reasoning"),
                        });
                    }
                }
                let reason = part
                    .and_then(|p| str_field(p, "reason"))
                    .unwrap_or_default();
                if reason == "stop" {
                    out.push(AgentEvent::Status("turn completed".to_string()));
                }
            }
            "error" => {
                let message = opencode_error_message(value);
                self.set_terminal_error(message.clone());
                out.push(AgentEvent::Status(format!("error: {message}")));
            }
            // step_start, retry, background_wait, unknown future types:
            // session already captured; nothing user-visible to add.
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Parser helpers
// ---------------------------------------------------------------------------

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
}

/// First session/thread id carried by a provider line, across the spellings
/// the three CLIs use (`sessionID`/`session_id`/`sessionId`, Codex's
/// `thread_id`, and OpenCode's nested `part.sessionID`).
fn extract_session_id(value: &Value) -> Option<String> {
    for key in ["sessionID", "session_id", "sessionId", "thread_id"] {
        if let Some(id) = str_field(value, key)
            && !id.trim().is_empty()
        {
            return Some(id.to_string());
        }
    }
    if let Some(part) = value.get("part") {
        for key in ["sessionID", "session_id", "sessionId"] {
            if let Some(id) = str_field(part, key)
                && !id.trim().is_empty()
            {
                return Some(id.to_string());
            }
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
/// string field (shell command, file path, pattern, …), else compact JSON.
/// Always capped so a single Tool event stays a single display line.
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
                "pattern",
                "query",
                "url",
                "prompt",
                "description",
                "title",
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

fn collect_string_array(value: Option<&Value>) -> String {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("; "),
        _ => String::new(),
    }
}

fn codex_command_description(item: &Value, completed: bool) -> String {
    let command = str_field(item, "command").unwrap_or_default().trim();
    let status = str_field(item, "status").unwrap_or_default();
    if !completed {
        return format!("$ {command}");
    }
    let exit_code = item.get("exit_code").and_then(|v| {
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

fn codex_mcp_description(item: &Value) -> String {
    let server = str_field(item, "server").unwrap_or_default();
    let tool = str_field(item, "tool").unwrap_or_default();
    match (server.trim().is_empty(), tool.trim().is_empty()) {
        (false, false) => format!("mcp {server}: {tool}"),
        (false, true) => format!("mcp {server}"),
        (true, false) => format!("mcp {tool}"),
        (true, true) => "mcp tool call".to_string(),
    }
}

fn codex_web_search_description(item: &Value) -> String {
    let query = item
        .pointer("/action/query")
        .and_then(Value::as_str)
        .or_else(|| str_field(item, "query"))
        .unwrap_or_default()
        .trim();
    if query.is_empty() {
        "web search".to_string()
    } else {
        format!("web search: {}", truncate_chars(query, 240))
    }
}

fn codex_file_change_description(item: &Value) -> String {
    let Some(Value::Array(changes)) = item.get("changes") else {
        return "file change".to_string();
    };
    let parts: Vec<String> = changes
        .iter()
        .filter_map(|change| {
            let path = str_field(change, "path")?;
            let kind = match change.get("kind") {
                Some(Value::String(kind)) => kind.clone(),
                Some(kind) => str_field(kind, "type").unwrap_or_default().to_string(),
                None => String::new(),
            };
            Some(if kind.is_empty() {
                path.to_string()
            } else {
                format!("{kind} {path}")
            })
        })
        .collect();
    if parts.is_empty() {
        "file change".to_string()
    } else {
        format!("file change: {}", truncate_chars(&parts.join(", "), 1_000))
    }
}

fn codex_todo_description(item: &Value) -> Option<String> {
    let Value::Array(items) = item.get("items")? else {
        return None;
    };
    let parts: Vec<String> = items
        .iter()
        .filter_map(|entry| {
            let text = str_field(entry, "text")?;
            let done = entry.get("completed") == Some(&Value::Bool(true));
            Some(format!(
                "{} {}",
                if done { "[x]" } else { "[ ]" },
                text.trim()
            ))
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

fn claude_tool_result_description(block: &Value) -> Option<AgentEvent> {
    let content = match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.clone()),
                _ => str_field(part, "text").map(str::to_string),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if content.trim().is_empty() {
        return None;
    }
    let prefix = if block.get("is_error") == Some(&Value::Bool(true)) {
        "tool result (error)"
    } else {
        "tool result"
    };
    Some(AgentEvent::Tool(format!(
        "{prefix}: {}",
        truncate_chars(content.trim(), 240)
    )))
}

/// Handles both OpenCode error shapes:
/// v1 `error:{name:"APIError",data:{message:"…"}}` and
/// v2 `error:{type:"provider.no-route",message:"…"}`.
fn opencode_error_message(value: &Value) -> String {
    let Some(error) = value.get("error") else {
        return "opencode error".to_string();
    };
    let label = str_field(error, "name")
        .or_else(|| str_field(error, "type"))
        .unwrap_or_default();
    let detail = error
        .pointer("/data/message")
        .and_then(Value::as_str)
        .or_else(|| str_field(error, "message"))
        .unwrap_or_default();
    match (label.trim().is_empty(), detail.trim().is_empty()) {
        (false, false) if label != detail => format!("{label}: {detail}"),
        (false, _) => label.to_string(),
        (_, false) => detail.to_string(),
        (true, true) => "opencode error".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Child process lifecycle: stderr draining and termination
// ---------------------------------------------------------------------------

/// Drains provider stderr to EOF so the child can never block on a full
/// pipe. Every non-empty line is logged and forwarded as a capped
/// `Status("stderr: …")`; the last [`STDERR_TAIL_LINES`] capped lines are
/// returned for inclusion in failure messages. Draining continues even if
/// the event receiver has been dropped.
const STDERR_TAIL_LINES: usize = 50;

async fn bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok((!buf.is_empty() || too_long).then_some(too_long));
        }
        let newline = available.iter().position(|&byte| byte == b'\n');
        let length = newline.map_or(available.len(), |index| index + 1);
        let copied = length.min(max_bytes - buf.len());
        buf.extend_from_slice(&available[..copied]);
        too_long |= copied < length;
        reader.consume(length);
        if newline.is_some() {
            return Ok(Some(too_long));
        }
    }
}

async fn drain_stderr(
    stderr: tokio::process::ChildStderr,
    events: Sender<AgentEvent>,
    provider: &'static str,
) -> Vec<String> {
    let mut reader = BufReader::with_capacity(8 * 1024, stderr);
    let mut buf: Vec<u8> = Vec::new();
    let mut tail: VecDeque<String> = VecDeque::new();
    let mut send_open = true;
    loop {
        match bounded_line(&mut reader, &mut buf, 8 * 1024).await {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(err) => {
                tracing::warn!(provider, error = %err, "reading provider stderr failed");
                break;
            }
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        let capped = truncate_chars(line.trim(), 500);
        tracing::warn!(provider, stderr = %capped, "provider stderr");
        tail.push_back(capped.clone());
        while tail.len() > STDERR_TAIL_LINES {
            tail.pop_front();
        }
        if send_open {
            let event = AgentEvent::Status(format!("stderr: {capped}"));
            if events.send(event).await.is_err() {
                send_open = false;
            }
        }
    }
    tail.into_iter().collect()
}

/// Awaits the stderr drain task briefly; aborts it if a grandchild process
/// is holding the pipe open past child exit.
async fn finish_stderr(mut handle: tokio::task::JoinHandle<Vec<String>>) -> Vec<String> {
    match tokio::time::timeout(Duration::from_secs(2), &mut handle).await {
        Ok(Ok(lines)) => lines,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            handle.abort();
            Vec::new()
        }
    }
}

/// Sends a signal to the child's whole process group on Unix (the child is
/// spawned with `process_group(0)`, so the group id is the child pid and
/// provider-spawned grandchildren are included). Elsewhere this is a no-op
/// and `terminate_and_reap` falls back to killing the child directly.
#[cfg(unix)]
fn signal_group(child: &Child, signal: i32) {
    if let Some(pid) = child.id() {
        // SAFETY: pid is our just-spawned direct child; negative pid targets
        // its process group. A raced exit simply makes kill() return ESRCH.
        unsafe {
            libc::kill(-(pid as libc::pid_t), signal);
        }
    }
}

#[cfg(not(unix))]
fn signal_group(_child: &Child, _signal: i32) {}

/// Terminates the child (SIGTERM to the group, grace period, then SIGKILL)
/// and reaps it. Bounded: returns after at most ~4s even for a stuck child,
/// with `kill_on_drop` as the final backstop when `child` is dropped.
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

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| p.to_string()).collect()
    }

    // -- catalogues ------------------------------------------------------

    #[test]
    fn codex_catalogue_keeps_listed_models_in_the_clis_priority_order() {
        let raw = r#"{"models":[
            {"slug":"gpt-6.3-astra","display_name":"GPT-6.3-Astra","visibility":"list","priority":1},
            {"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide","priority":5},
            {"slug":"gpt-6.2-sol","display_name":"GPT-6.2-Sol","visibility":"list","priority":2},
            {"slug":"codex-auto-review","display_name":"Codex Auto Review","visibility":"hide","priority":13}
        ]}"#;
        let models = parse_codex_catalogue(raw).expect("a listed catalogue");
        let slugs: Vec<&str> = models.iter().map(|model| model.slug.as_str()).collect();
        assert_eq!(slugs, ["gpt-6.3-astra", "gpt-6.2-sol"]);
        assert_eq!(models[0].name, "GPT-6.3-Astra");
        assert!(models[0].is_default);
        assert!(!models[1].is_default);
    }

    #[test]
    fn codex_catalogue_with_nothing_listed_is_not_a_catalogue() {
        assert!(parse_codex_catalogue(r#"{"models":[{"slug":"x","visibility":"hide"}]}"#).is_none());
        assert!(parse_codex_catalogue(r#"{"total":3}"#).is_none());
        assert!(parse_codex_catalogue("not json").is_none());
    }

    #[test]
    fn contract_catalogue_answers_for_a_provider_with_no_probe() {
        let claude = contract_models("claude");
        assert_eq!(claude.first().map(|model| model.slug.as_str()), Some("claude-opus-5-5"));
        assert!(claude[0].is_default);
        assert!(contract_models("acp").is_empty());
    }

    // -- providers() / naming -------------------------------------------

    #[test]
    fn providers_include_native_clis_and_acp() {
        let providers = providers();
        let expected = [
            ("codex", "Codex", "codex"),
            ("claude", "Claude Code", "claude"),
            ("opencode", "OpenCode", "opencode"),
            ("acp", "ACP agent", "WORKBENCH_ACP_COMMAND"),
            ("codex-app", "Codex with approvals", "codex"),
            ("cursor", "Cursor Agent", "cursor-agent"),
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
        }
        // Serializes with exactly the documented field names.
        let value = serde_json::to_value(&providers[0]).unwrap();
        assert_eq!(value["id"], "codex");
        assert_eq!(value["label"], "Codex");
        assert_eq!(value["command"], "codex");
        assert!(value["available"].is_boolean());
    }

    #[test]
    fn provider_aliases_normalize() {
        for alias in ["codex", "Codex", " CODEX "] {
            assert_eq!(
                parse_provider(alias).unwrap(),
                ProviderKind::Codex,
                "{alias:?}"
            );
        }
        for alias in [
            "claude",
            "Claude Code",
            "claude-code",
            "claude_code",
            "CLAUDECODE",
        ] {
            assert_eq!(
                parse_provider(alias).unwrap(),
                ProviderKind::Claude,
                "{alias:?}"
            );
        }
        for alias in ["opencode", "OpenCode", "open-code", "OPEN_CODE"] {
            assert_eq!(
                parse_provider(alias).unwrap(),
                ProviderKind::OpenCode,
                "{alias:?}"
            );
        }
        let err = parse_provider("gemini").unwrap_err().to_string();
        assert!(err.contains("unknown provider"), "{err}");
        assert!(err.contains("codex, claude, opencode"), "{err}");
    }

    #[test]
    fn validation_rejects_flag_like_and_control_values() {
        assert!(validate_model("--dangerously-bypass-approvals-and-sandbox").is_err());
        assert!(validate_model("-m").is_err());
        assert!(validate_model("gpt-5\n--flag").is_err());
        assert!(validate_model("openai/gpt-5#high").is_ok());
        assert!(validate_model("claude-sonnet-4-5").is_ok());

        assert!(validate_session_id("--resume").is_err());
        assert!(validate_session_id("ses_abc\ndef").is_err());
        assert!(validate_session_id("550e8400-e29b-41d4-a716-446655440000").is_ok());
        assert!(validate_session_id("/tmp/my session/transcript.jsonl").is_ok());
    }

    #[test]
    fn clean_opt_treats_blank_as_absent() {
        assert_eq!(clean_opt(None), None);
        assert_eq!(clean_opt(Some("  ".to_string())), None);
        assert_eq!(clean_opt(Some(" x ".to_string())), Some("x".to_string()));
    }

    #[test]
    fn truncate_chars_respects_char_budget() {
        assert_eq!(truncate_chars("abc", 3), "abc");
        assert_eq!(truncate_chars("abc", 0), "");
        let cut = truncate_chars("héllo wörld", 5);
        assert_eq!(cut.chars().count(), 5);
        assert!(cut.ends_with('…'));
    }

    #[test]
    fn summarize_tool_input_picks_recognizable_field() {
        let bash = serde_json::json!({"command": "ls -la", "description": "list"});
        assert_eq!(summarize_tool_input(&bash), "ls -la");
        let read = serde_json::json!({"file_path": "/src/main.rs", "offset": 3});
        assert_eq!(summarize_tool_input(&read), "/src/main.rs");
        let plain = serde_json::json!("raw text");
        assert_eq!(summarize_tool_input(&plain), "raw text");
        let opaque = serde_json::json!({"zzz": 1});
        assert_eq!(summarize_tool_input(&opaque), "{\"zzz\":1}");
        // Long values are capped at 240 chars.
        let long = serde_json::json!({"command": "x".repeat(500)});
        assert_eq!(summarize_tool_input(&long).chars().count(), 240);
    }

    // -- argv construction ------------------------------------------------

    #[test]
    fn codex_carries_the_environments_servers_as_config_overrides() {
        let mut args = build_command(
            ProviderKind::Codex,
            Path::new("/work"),
            "hi",
            None,
            None,
            false,
        )
        .args;
        let servers = vec![
            json!({
                "name": "files",
                "command": "npx",
                "args": ["-y", "srv"],
                "env": [{"name": "ROOT", "value": "/work"}],
            }),
            json!({
                "type": "http",
                "name": "search",
                "url": "https://mcp.example.com/mcp",
                "headers": [{"name": "X-Tenant", "value": "acme"}],
            }),
        ];
        insert_mcp_args(ProviderKind::Codex, &mut args, &servers);
        let at = args.iter().position(|arg| arg == "-c").expect("-c override");
        let payload = args[at + 1]
            .strip_prefix("mcp_servers=")
            .expect("mcp_servers table");
        let parsed: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(parsed["files"]["command"], "npx");
        assert_eq!(parsed["files"]["args"], json!(["-y", "srv"]));
        assert_eq!(parsed["files"]["env"]["ROOT"], "/work");
        assert_eq!(parsed["search"]["url"], "https://mcp.example.com/mcp");
        assert_eq!(parsed["search"]["http_headers"]["X-Tenant"], "acme");
        // Ahead of the `--` that ends option parsing, so codex reads it as a flag.
        let separator = args.iter().position(|arg| arg == "--").unwrap();
        assert!(at < separator, "args: {args:?}");
        assert_eq!(args.last().unwrap(), "hi");
    }

    #[test]
    fn claude_carries_the_environments_servers_as_mcp_config() {
        let mut args = build_command(
            ProviderKind::Claude,
            Path::new("/work"),
            "hi",
            None,
            None,
            false,
        )
        .args;
        let servers = vec![
            json!({
                "name": "files",
                "command": "npx",
                "args": ["-y", "srv"],
                "env": [{"name": "ROOT", "value": "/work"}],
            }),
            json!({
                "type": "http",
                "name": "search",
                "url": "https://mcp.example.com/mcp",
                "headers": [{"name": "X-Tenant", "value": "acme"}],
            }),
        ];
        insert_mcp_args(ProviderKind::Claude, &mut args, &servers);
        let at = args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .expect("--mcp-config");
        let parsed: Value = serde_json::from_str(&args[at + 1]).unwrap();
        assert_eq!(parsed["mcpServers"]["files"]["type"], "stdio");
        assert_eq!(parsed["mcpServers"]["files"]["command"], "npx");
        assert_eq!(parsed["mcpServers"]["files"]["env"]["ROOT"], "/work");
        assert_eq!(parsed["mcpServers"]["search"]["type"], "http");
        assert_eq!(parsed["mcpServers"]["search"]["headers"]["X-Tenant"], "acme");
        assert!(at < args.iter().position(|arg| arg == "--").unwrap());
        assert_eq!(args.last().unwrap(), "hi");
    }

    #[test]
    fn no_servers_adds_no_flags() {
        for kind in [ProviderKind::Codex, ProviderKind::Claude, ProviderKind::OpenCode] {
            let mut args = build_command(kind, Path::new("/work"), "hi", None, None, false).args;
            let before = args.clone();
            insert_mcp_args(kind, &mut args, &[]);
            assert_eq!(args, before);
        }
    }


    #[test]
    fn codex_fresh_readonly_args() {
        let built = build_command(
            ProviderKind::Codex,
            Path::new("/work/proj"),
            "explain - this",
            Some("gpt-5"),
            None,
            false,
        );
        assert_eq!(built.program, "codex");
        assert_eq!(
            built.args,
            argv(&[
                "exec",
                "--json",
                "--color",
                "never",
                "-C",
                "/work/proj",
                "--sandbox",
                "read-only",
                "--skip-git-repo-check",
                "-m",
                "gpt-5",
                "--",
                "explain - this",
            ])
        );
    }

    #[test]
    fn codex_fresh_writable_args_use_workspace_sandbox() {
        let built = build_command(
            ProviderKind::Codex,
            Path::new("/work"),
            "hi",
            None,
            None,
            true,
        );
        assert!(
            built
                .args
                .windows(2)
                .any(|w| w == ["--sandbox", "workspace-write"])
        );
        assert!(!built.args.iter().any(|a| a == "danger-full-access"));
        assert!(!built.args.iter().any(|a| a.contains("dangerously-bypass")));
    }

    #[test]
    fn codex_resume_args() {
        let built = build_command(
            ProviderKind::Codex,
            Path::new("/work"),
            "continue please",
            Some("gpt-5"),
            Some("0199a213-81c0-7800-8aa1-bbab2a035a53"),
            false,
        );
        assert_eq!(
            built.args,
            argv(&[
                "exec",
                "resume",
                "--json",
                "-m",
                "gpt-5",
                "--skip-git-repo-check",
                "--",
                "0199a213-81c0-7800-8aa1-bbab2a035a53",
                "continue please",
            ])
        );
        // Resume inherits the session sandbox: no sandbox flag is (or can
        // be) passed by `exec resume`.
        assert!(!built.args.iter().any(|a| a == "--sandbox"));
    }

    #[test]
    fn claude_fresh_writable_args() {
        let built = build_command(
            ProviderKind::Claude,
            Path::new("/work"),
            "-starts with dash",
            Some("sonnet"),
            None,
            true,
        );
        assert_eq!(built.program, "claude");
        assert_eq!(
            built.args,
            argv(&[
                "--print",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "sonnet",
                "--permission-mode",
                "acceptEdits",
                "--",
                "-starts with dash",
            ])
        );
        assert!(!built.args.iter().any(|a| a.contains("dangerously")));
        assert!(!built.args.iter().any(|a| a == "bypassPermissions"));
    }

    #[test]
    fn claude_resume_readonly_args() {
        let built = build_command(
            ProviderKind::Claude,
            Path::new("/work"),
            "again",
            None,
            Some("550e8400-e29b-41d4-a716-446655440000"),
            false,
        );
        assert_eq!(
            built.args,
            argv(&[
                "--print",
                "--output-format",
                "stream-json",
                "--verbose",
                "--resume",
                "550e8400-e29b-41d4-a716-446655440000",
                "--permission-mode",
                "dontAsk",
                "--",
                "again",
            ])
        );
    }

    #[test]
    fn opencode_args_writable_and_readonly() {
        let writable = build_command(
            ProviderKind::OpenCode,
            Path::new("/work"),
            "hello",
            Some("anthropic/claude-sonnet#high"),
            Some("ses_abc123"),
            true,
        );
        assert_eq!(writable.program, "opencode");
        assert_eq!(
            writable.args,
            argv(&[
                "run",
                "--format",
                "json",
                "--model",
                "anthropic/claude-sonnet#high",
                "--session",
                "ses_abc123",
                "--auto",
                "--",
                "hello",
            ])
        );

        let readonly = build_command(
            ProviderKind::OpenCode,
            Path::new("/work"),
            "hello",
            None,
            None,
            false,
        );
        assert_eq!(
            readonly.args,
            argv(&["run", "--format", "json", "--", "hello"])
        );
        assert!(!readonly.args.iter().any(|a| a == "--auto"));
    }

    // -- Codex parser ------------------------------------------------------

    #[test]
    fn codex_parser_maps_stream() {
        let mut parser = LineParser::new(ProviderKind::Codex);
        assert_eq!(
            parser.parse_line(r#"{"type":"thread.started","thread_id":"t-1"}"#),
            vec![AgentEvent::Session("t-1".to_string())]
        );
        assert_eq!(
            parser.parse_line(r#"{"type":"turn.started"}"#),
            vec![AgentEvent::Status("turn started".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"ls","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#
            ),
            vec![AgentEvent::Tool("$ ls".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"item.completed","item":{"id":"i1","type":"command_execution","command":"ls","aggregated_output":"docs\n","exit_code":0,"status":"completed"}}"#
            ),
            vec![AgentEvent::Tool("$ ls (exit 0)".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"Done."}}"#
            ),
            vec![AgentEvent::Text("Done.".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":4,"reasoning_output_tokens":0}}"#
            ),
            vec![
                AgentEvent::Usage {
                    uncached_input_tokens: 10,
                    cached_input_tokens: 0,
                    cache_creation_tokens: 0,
                    output_tokens: 4,
                    reasoning_tokens: 0,
                },
                AgentEvent::Status(
                    "turn completed (10 input / 4 output tokens)".to_string()
                ),
            ]
        );
        assert!(parser.terminal_error.is_none());
    }

    #[test]
    fn codex_parser_failures_and_transients() {
        let mut parser = LineParser::new(ProviderKind::Codex);
        // Transient reconnect error lines are progress, not terminal.
        assert_eq!(
            parser.parse_line(r#"{"type":"error","message":"Reconnecting... 1/5"}"#),
            vec![AgentEvent::Status("Reconnecting... 1/5".to_string())]
        );
        assert!(parser.terminal_error.is_none());

        assert_eq!(
            parser.parse_line(r#"{"type":"turn.failed","error":{"message":"model stream broke"}}"#),
            vec![AgentEvent::Status("error: model stream broke".to_string())]
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("model stream broke"));
    }

    #[test]
    fn codex_parser_ignores_updates_and_unknowns() {
        let mut parser = LineParser::new(ProviderKind::Codex);
        assert!(parser
            .parse_line(
                r#"{"type":"item.updated","item":{"id":"i1","type":"command_execution","command":"ls","aggregated_output":"partial","exit_code":null,"status":"in_progress"}}"#
            )
            .is_empty());
        assert!(
            parser
                .parse_line(r#"{"type":"some.future.event"}"#)
                .is_empty()
        );
        assert!(parser.parse_line("").is_empty());
        assert_eq!(
            parser.parse_line("plain diagnostic line"),
            vec![AgentEvent::Status("plain diagnostic line".to_string())]
        );
    }

    // -- Claude parser ------------------------------------------------------

    #[test]
    fn claude_parser_maps_stream_without_duplicate_result_text() {
        let mut parser = LineParser::new(ProviderKind::Claude);
        assert_eq!(
            parser.parse_line(
                r#"{"type":"system","subtype":"init","session_id":"sess-1","tools":["Bash","Read"]}"#
            ),
            vec![AgentEvent::Session("sess-1".to_string())]
        );
        // Same session id on following lines is not re-emitted.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","session_id":"sess-1","message":{"role":"assistant","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls -la"}}]}}"#
            ),
            vec![
                AgentEvent::Text("Looking.".to_string()),
                AgentEvent::Tool("Bash: ls -la".to_string()),
            ]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"user","session_id":"sess-1","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"total 0"}]}}"#
            ),
            vec![AgentEvent::Tool("tool result: total 0".to_string())]
        );
        // The result line repeats the final text; it must not duplicate it.
        assert_eq!(
            parser.parse_line(
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"sess-1","result":"Looking.","num_turns":2}"#
            ),
            vec![AgentEvent::Status("turn completed".to_string())]
        );
        assert!(parser.terminal_error.is_none());
    }

    #[test]
    fn claude_parser_result_text_used_when_no_assistant_text() {
        let mut parser = LineParser::new(ProviderKind::Claude);
        assert_eq!(
            parser.parse_line(
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s9","result":"Only in result.","num_turns":1}"#
            ),
            vec![
                AgentEvent::Session("s9".to_string()),
                AgentEvent::Text("Only in result.".to_string()),
                AgentEvent::Status("turn completed".to_string()),
            ]
        );
        // Empty zero-turn results are dropped entirely.
        assert!(parser
            .parse_line(
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"s9","result":"","num_turns":0}"#
            )
            .is_empty());
    }

    #[test]
    fn claude_parser_error_result_is_terminal() {
        let mut parser = LineParser::new(ProviderKind::Claude);
        let events = parser.parse_line(
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"s1","result":"API Error: slow down","num_turns":3}"#,
        );
        assert_eq!(
            parser.terminal_error.as_deref(),
            Some("API Error: slow down")
        );
        assert!(matches!(events.last(), Some(AgentEvent::Status(s)) if s.starts_with("error: ")));

        let mut parser = LineParser::new(ProviderKind::Claude);
        parser.parse_line(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s2","errors":["boom","kapow"],"num_turns":1}"#,
        );
        assert_eq!(parser.terminal_error.as_deref(), Some("boom; kapow"));
    }

    #[test]
    fn claude_parser_thinking_blocks_become_status() {
        let mut parser = LineParser::new(ProviderKind::Claude);
        assert_eq!(
            parser.parse_line(
                r#"{"type":"assistant","session_id":"s1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"weighing options"}]}}"#
            ),
            vec![
                AgentEvent::Session("s1".to_string()),
                AgentEvent::Status("thinking: weighing options".to_string()),
            ]
        );
    }

    // -- OpenCode parser -----------------------------------------------------

    #[test]
    fn opencode_parser_maps_stream() {
        let mut parser = LineParser::new(ProviderKind::OpenCode);
        assert_eq!(
            parser.parse_line(
                r#"{"type":"step_start","timestamp":1,"sessionID":"ses_1","part":{"id":"p1","sessionID":"ses_1","messageID":"m1","type":"step-start"}}"#
            ),
            vec![AgentEvent::Session("ses_1".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"tool_use","timestamp":2,"sessionID":"ses_1","part":{"id":"p2","callID":"c1","type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"echo hello"},"title":"Print hello to stdout"}}}"#
            ),
            vec![AgentEvent::Tool("bash: echo hello".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"step_finish","timestamp":3,"sessionID":"ses_1","part":{"type":"step-finish","reason":"tool-calls"}}"#
            ),
            Vec::<AgentEvent>::new()
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"text","timestamp":4,"sessionID":"ses_1","part":{"id":"p3","type":"text","text":"hi there"}}"#
            ),
            vec![AgentEvent::Text("hi there".to_string())]
        );
        assert_eq!(
            parser.parse_line(
                r#"{"type":"step_finish","timestamp":5,"sessionID":"ses_1","part":{"type":"step-finish","reason":"stop"}}"#
            ),
            vec![AgentEvent::Status("turn completed".to_string())]
        );
        assert!(parser.terminal_error.is_none());
    }

    #[test]
    fn opencode_parser_error_shapes_are_terminal() {
        // v1 shape
        let mut parser = LineParser::new(ProviderKind::OpenCode);
        let events = parser.parse_line(
            r#"{"type":"error","timestamp":1,"sessionID":"ses_9","error":{"name":"APIError","data":{"message":"Rate limit exceeded"}}}"#,
        );
        assert_eq!(
            events,
            vec![
                AgentEvent::Session("ses_9".to_string()),
                AgentEvent::Status("error: APIError: Rate limit exceeded".to_string()),
            ]
        );
        assert_eq!(
            parser.terminal_error.as_deref(),
            Some("APIError: Rate limit exceeded")
        );

        // v2 shape (observed from opencode 2.5.0)
        let mut parser = LineParser::new(ProviderKind::OpenCode);
        parser.parse_line(
            r#"{"type":"error","timestamp":1,"sessionID":"ses_8","error":{"type":"provider.no-route","message":"Model unavailable: x/y"}}"#,
        );
        assert_eq!(
            parser.terminal_error.as_deref(),
            Some("provider.no-route: Model unavailable: x/y")
        );
    }

    #[test]
    fn opencode_parser_reasoning_and_title_fallback() {
        let mut parser = LineParser::new(ProviderKind::OpenCode);
        assert_eq!(
            parser.parse_line(
                r#"{"type":"reasoning","sessionID":"ses_1","part":{"type":"reasoning","text":"hmm"}}"#
            ),
            vec![
                AgentEvent::Session("ses_1".to_string()),
                AgentEvent::Status("thinking: hmm".to_string()),
            ]
        );
        // Tool with no recognizable input falls back to the human title.
        let events = parser.parse_line(
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"read","state":{"status":"completed","input":{},"title":"Read main.rs"}}}"#
        );
        assert_eq!(
            events,
            vec![AgentEvent::Tool("read: Read main.rs".to_string())]
        );
    }

    // -- PATH availability ----------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn path_contains_executable_checks_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("t3-provider-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("plain-tool");
        std::fs::write(&plain, "echo hi\n").unwrap();
        let exec = dir.join("exec-tool");
        std::fs::write(&exec, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let empty = std::ffi::OsString::new();
        assert!(!path_contains_executable(&empty, "exec-tool"));
        let path_var = std::env::join_paths([&dir]).unwrap();
        assert!(path_contains_executable(&path_var, "exec-tool"));
        assert!(!path_contains_executable(&path_var, "plain-tool"));
        assert!(!path_contains_executable(&path_var, "missing-tool"));
        assert!(is_executable(&exec));
        assert!(!is_executable(&plain));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- run() validation (no processes spawned) -------------------------------

    #[tokio::test]
    async fn run_rejects_unknown_provider_empty_prompt_and_bad_cwd() {
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let err = run(req("nope", "hi"), tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown provider"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("codex", "   ");
        request.cwd = std::env::temp_dir();
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("prompt must not be empty"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("codex", "hi");
        request.cwd = PathBuf::from("/definitely/not/a/real/dir-xyz");
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("working directory"), "{err}");

        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut request = req("codex", "hi");
        request.cwd = std::env::temp_dir();
        request.model = Some("--dangerously-bypass-approvals-and-sandbox".to_string());
        let err = run(request, tx, CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid model"), "{err}");
    }

    #[tokio::test]
    async fn run_precancelled_returns_ok_without_spawning() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut request = req("codex", "hi");
        request.cwd = std::env::temp_dir();
        run(request, tx, cancel).await.unwrap();
        assert!(rx.try_recv().is_err());
    }

    // -- run() against stub binaries (no real model is ever invoked) ----------
    //
    // Stub binaries are injected via run_with_program, so this test never
    // mutates the process environment (unsafe to race in edition 2024 and
    // observable by parallel tests).

    #[cfg(unix)]
    #[tokio::test]
    async fn run_against_stub_binaries_streams_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("t3-provider-stub-test-{}", std::process::id()));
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
            let mut request = req("codex", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(16);
            let missing = root.join("no-such-codex").display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(missing))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("failed to spawn"), "{err}");
            assert!(err.contains("T3_CODEX_BIN"), "{err}");
        }

        // Codex stub: canned --json stream, one stderr line, argv recorded.
        let codex_args = root.join("codex.args");
        let codex_prompt = root.join("codex.prompt");
        let codex_stub = write_stub(
            "codex",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\n\
                 echo '{{\"type\":\"thread.started\",\"thread_id\":\"t-stub\"}}'\n\
                 echo '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"i1\",\"type\":\"agent_message\",\"text\":\"codex says hi\"}}}}'\n\
                 echo '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":3,\"output_tokens\":2}}}}'\n\
                 echo 'codex stub warning' >&2\n",
                codex_args.display(),
                codex_prompt.display(),
            ),
        );
        {
            let mut request = req("codex", "hello codex");
            request.cwd = work.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let program = codex_stub.display().to_string();
            run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap();
            let events = collect(rx);
            assert!(
                events.contains(&AgentEvent::Session("t-stub".to_string())),
                "{events:?}"
            );
            assert!(
                events.contains(&AgentEvent::Text("codex says hi".to_string())),
                "{events:?}"
            );
            assert!(
                events.iter().any(
                    |e| matches!(e, AgentEvent::Status(s) if s.contains("codex stub warning"))
                ),
                "{events:?}"
            );
            let seen_args = std::fs::read_to_string(&codex_args).unwrap();
            assert!(seen_args.contains("--json"), "{seen_args}");
            assert!(seen_args.contains("--sandbox\nread-only"), "{seen_args}");
            assert!(seen_args.ends_with("--\n-\n"), "{seen_args}");
            assert_eq!(
                std::fs::read_to_string(&codex_prompt).unwrap(),
                "hello codex"
            );
        }

        // Claude stub: init + assistant (result text must not duplicate).
        let claude_stub = write_stub(
            "claude",
            "#!/bin/sh\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"c-stub\"}'\n\
             echo '{\"type\":\"assistant\",\"session_id\":\"c-stub\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"claude answer\"}]}}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"c-stub\",\"result\":\"claude answer\",\"num_turns\":1}'\n",
        );
        {
            let mut request = req("claude", "hello claude");
            request.cwd = work.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let program = claude_stub.display().to_string();
            run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap();
            let events = collect(rx);
            assert_eq!(
                events
                    .iter()
                    .filter(|e| **e == AgentEvent::Text("claude answer".to_string()))
                    .count(),
                1,
                "{events:?}"
            );
            assert!(
                events.contains(&AgentEvent::Session("c-stub".to_string())),
                "{events:?}"
            );
        }

        // OpenCode stub, resumed: session id is passed through, first
        // streamed sessionID is reported back.
        let opencode_stub = write_stub(
            "opencode",
            "#!/bin/sh\n\
             echo '{\"type\":\"step_start\",\"sessionID\":\"ses_stub\",\"part\":{\"type\":\"step-start\"}}'\n\
             echo '{\"type\":\"text\",\"sessionID\":\"ses_stub\",\"part\":{\"type\":\"text\",\"text\":\"opencode answer\"}}'\n\
             echo '{\"type\":\"step_finish\",\"sessionID\":\"ses_stub\",\"part\":{\"type\":\"step-finish\",\"reason\":\"stop\"}}'\n",
        );
        {
            let mut request = req("opencode", "hello opencode");
            request.cwd = work.clone();
            request.session_id = Some("ses_stub".to_string());
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            let program = opencode_stub.display().to_string();
            run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap();
            let events = collect(rx);
            assert!(
                events.contains(&AgentEvent::Text("opencode answer".to_string())),
                "{events:?}"
            );
            assert!(
                events.contains(&AgentEvent::Session("ses_stub".to_string())),
                "{events:?}"
            );
        }

        // Non-zero exit: Err carries the exit status and the stderr tail.
        let failing_stub = write_stub(
            "codex-fail",
            "#!/bin/sh\necho 'fatal stub boom' >&2\nexit 3\n",
        );
        {
            let mut request = req("codex", "hi");
            request.cwd = work.clone();
            let (tx, _rx) = tokio::sync::mpsc::channel(64);
            let program = failing_stub.display().to_string();
            let err = run_with_program(request, tx, CancellationToken::new(), Some(program))
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("exited with"), "{err}");
            assert!(err.contains("fatal stub boom"), "{err}");
        }

        // Cancellation: a stub that emits one line then sleeps must be
        // terminated promptly (process group), not after its sleep ends.
        let sleepy_stub = write_stub(
            "codex-sleep",
            "#!/bin/sh\n\
             echo '{\"type\":\"thread.started\",\"thread_id\":\"t-sleep\"}'\n\
             sleep 60\n",
        );
        {
            let mut request = req("codex", "hi");
            request.cwd = work.clone();
            let cancel = CancellationToken::new();
            let cancel2 = cancel.clone();
            let (tx, mut rx) = tokio::sync::mpsc::channel(64);
            let started = std::time::Instant::now();
            let program = sleepy_stub.display().to_string();
            let handle =
                tokio::spawn(
                    async move { run_with_program(request, tx, cancel2, Some(program)).await },
                );
            // Wait until the first line arrived, then cancel.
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

#[cfg(test)]
mod opencode_status_tests {
    use super::{opencode_credential_count, strip_ansi};

    #[test]
    fn credential_count_reads_the_decorated_line() {
        let raw = "\u{1b}[0m\n\u{250c}  Credentials /home/x/.local/share/opencode/auth.json\n\u{2502}\n\u{25cf}  OpenCode Go api\n\u{2502}\n\u{2514}  2 credentials\n\n";
        assert_eq!(opencode_credential_count(&strip_ansi(raw)), Some(2));
    }

    #[test]
    fn zero_credentials_is_zero_not_unknown() {
        let raw = "\u{250c}  Credentials /tmp/a/auth.json\n\u{2502}\n\u{2514}  0 credentials\n";
        assert_eq!(opencode_credential_count(raw), Some(0));
    }

    #[test]
    fn one_credential_is_read_in_the_singular() {
        let raw = "\u{250c}  Credentials /tmp/run49/oc2/auth.json\n\u{2514}  1 credential\n";
        assert_eq!(opencode_credential_count(raw), Some(1));
    }

    #[test]
    fn a_path_with_digits_is_not_the_count() {
        let raw = "\u{250c}  Credentials /tmp/run49/oc2/auth.json\n\u{2514}  3 credentials\n";
        assert_eq!(opencode_credential_count(raw), Some(3));
    }
}
