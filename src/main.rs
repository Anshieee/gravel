use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use directories::ProjectDirs;
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;
use workbench::{
    provider,
    server::{Server, local_url, random_hex},
    store::Store,
};

mod service;
mod tunnel;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[arg(long, global = true, env = "WORKBENCH_DATA_DIR")]
    data_dir: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "WORKBENCH_URL",
        default_value = "http://127.0.0.1:7878"
    )]
    url: String,
    #[arg(long, global = true, env = "WORKBENCH_TOKEN_FILE")]
    token_file: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the workspace server.
    Serve(Serve),
    /// Manage the background workspace server for this user.
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
    /// Create or print the local access token.
    Token,
    /// Create, redeem, or revoke a one-time device pairing.
    Pair {
        #[command(subcommand)]
        action: PairAction,
    },
    /// List or revoke device sessions on the host.
    Devices {
        #[command(subcommand)]
        action: Option<DeviceAction>,
    },
    /// Connect a client or publish a host through an authenticated SSH connection.
    Tunnel {
        #[command(subcommand)]
        direction: tunnel::Direction,
    },
    /// Inspect provider availability on this machine.
    Doctor,
    /// Import projects and transcripts from a local T3 Code SQLite database.
    ImportT3 { source: PathBuf },
    /// List projects registered with a running server.
    Projects,
    /// Register a project directory on the server.
    AddProject {
        path: PathBuf,
        #[arg(long)]
        name: Option<String>,
    },
    /// List threads on a running server.
    Threads {
        #[arg(long)]
        archived: bool,
    },
    /// Create a thread in a project.
    NewThread(NewThread),
    /// Print the thread, transcript and run history.
    Show { id: i64 },
    /// Start a provider turn.
    Send { id: i64, prompt: String },
    /// Cancel the active turn in a thread.
    Cancel { id: i64 },
    /// Decide a pending provider request by its ID from `show`.
    Approval {
        id: i64,
        request_id: String,
        decision: ApprovalAction,
    },
    /// Archive a thread.
    Archive { id: i64 },
    /// Restore an archived thread.
    Restore { id: i64 },
    /// Show status, diff and recent commits.
    Git { id: i64 },
    /// Read or create issues and reviews on the checkout's source-control service.
    Forge {
        id: i64,
        #[command(subcommand)]
        action: Option<ForgeAction>,
    },
    /// Browse Linear and Jira or link an issue to a thread.
    Issues {
        #[command(subcommand)]
        action: Option<IssueAction>,
    },
    /// Save a PNG of a workspace HTML file or a standalone HTML recording.
    Preview(Preview),
    /// Start a task in a linked child thread.
    Delegate(Delegate),
    /// Get the output or control a persistent terminal session.
    Terminal {
        id: i64,
        #[command(subcommand)]
        action: Option<TerminalAction>,
    },
    /// List or add scheduled prompts in a thread.
    Schedule {
        id: i64,
        #[command(subcommand)]
        action: Option<ScheduleAction>,
    },
    /// Start, inspect and drive workflow runs on a running server.
    Workflow {
        #[command(subcommand)]
        action: WorkflowAction,
    },
}

#[derive(Subcommand)]
enum WorkflowAction {
    /// Start a run: `workflow start <name> --input '<json>' --key <key>`
    Start {
        name: String,
        #[arg(long)]
        input: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        version: Option<i64>,
    },
    /// List runs: `workflow list [--status paused] [--tag x] [--subject url]`
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        tag: Option<String>,
        #[arg(long)]
        subject: Option<String>,
    },
    /// Show one run with its steps: `workflow show <run>`
    Show { run: String },
    /// Resume a paused run.
    Resume { run: String },
    /// Cancel a run: `workflow cancel <run> [--reason '<why>']`
    Cancel {
        run: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// List open questions: `workflow questions [--kind <kind>]`
    Questions {
        #[arg(long)]
        kind: Option<String>,
    },
    /// Signal a wait: `workflow signal '<json>' --run <run> --wait <name>`
    /// or `--workflow <name> --channel <channel>`.
    Signal {
        value: String,
        #[arg(long)]
        run: Option<String>,
        #[arg(long)]
        wait: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long = "id")]
        signal_id: Option<String>,
    },
    /// Withdraw an open question so its `ask` returns None.
    Withdraw {
        #[arg(long)]
        run: String,
        #[arg(long)]
        wait: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Print webhook hook paths.
    Hooks,
    /// Read and write the shared workflow store.
    Store {
        #[command(subcommand)]
        action: StoreAction,
    },
}

#[derive(Subcommand)]
enum StoreAction {
    List {
        prefix: Option<String>,
    },
    Set {
        key: String,
        value: String,
    },
    Delete {
        key: String,
    },
}

#[derive(Args)]
struct Serve {
    #[arg(long, env = "WORKBENCH_LISTEN", default_value = "127.0.0.1:7878")]
    listen: SocketAddr,
    #[arg(long, env = "WORKBENCH_PUBLIC_ORIGIN")]
    public_origin: Option<String>,
    #[arg(long, env = "WORKBENCH_REQUIRE_TOKEN")]
    require_token: bool,
    #[arg(long, env = "WORKBENCH_MCP_DELEGATION")]
    mcp_delegation: bool,
}

impl Default for Serve {
    fn default() -> Self {
        Self {
            listen: "127.0.0.1:7878"
                .parse()
                .expect("Static socket address is valid"),
            public_origin: None,
            require_token: false,
            mcp_delegation: false,
        }
    }
}

#[derive(Args)]
struct NewThread {
    project_id: i64,
    title: String,
    #[arg(long, default_value = "codex")]
    provider: String,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    writable: bool,
    #[arg(long)]
    branch: Option<String>,
}

#[derive(Args)]
struct Delegate {
    id: i64,
    title: String,
    prompt: String,
    #[arg(long)]
    provider: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    branch: Option<String>,
    #[arg(long)]
    writable: bool,
}

#[derive(Args)]
struct Preview {
    id: i64,
    /// Path to an HTML file relative to this thread's checkout.
    path: String,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=4096))]
    width: Option<u32>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=4096))]
    height: Option<u32>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(0..=10000))]
    delay_ms: Option<u32>,
    /// Record this many milliseconds of the preview.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=10000))]
    duration_ms: Option<u32>,
}

#[derive(Subcommand)]
enum ForgeAction {
    Reviews,
    Issues,
    CreateReview {
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        draft: bool,
    },
    CreateIssue {
        title: String,
        #[arg(long, default_value = "")]
        body: String,
    },
}

#[derive(Clone, ValueEnum)]
enum ApprovalAction {
    Approve,
    Decline,
}

#[derive(Clone, ValueEnum)]
enum IssueTracker {
    Linear,
    Jira,
}

impl IssueTracker {
    fn id(&self) -> &'static str {
        match self {
            Self::Linear => "linear",
            Self::Jira => "jira",
        }
    }
}

#[derive(Subcommand)]
enum IssueAction {
    Scopes {
        tracker: IssueTracker,
    },
    List {
        tracker: IssueTracker,
        scope: String,
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        cursor: Option<String>,
    },
    Show {
        tracker: IssueTracker,
        key: String,
    },
    Link {
        id: i64,
        tracker: IssueTracker,
        key: String,
    },
    Unlink {
        id: i64,
        link_id: i64,
    },
}

#[derive(Subcommand)]
enum TerminalAction {
    Open,
    Input { text: String },
    Interrupt,
    Resize { rows: u16, columns: u16 },
    Close,
}

#[derive(Subcommand)]
enum ScheduleAction {
    Add {
        prompt: String,
        #[arg(long, default_value_t = 300)]
        delay_seconds: i64,
        #[arg(long, default_value_t = 0)]
        interval_seconds: i64,
    },
    Stop {
        schedule_id: i64,
    },
}

#[derive(Subcommand)]
enum PairAction {
    /// Create a code for a new device.
    Create {
        label: String,
        /// Allow the new device to operate the workspace.
        #[arg(long)]
        operator: bool,
    },
    /// List outstanding codes by label and expiration.
    List,
    /// Revoke an outstanding code by ID.
    Revoke { id: i64 },
    /// Read a pairing code from stdin and write a new device token file.
    Redeem {
        #[arg(long)]
        out: PathBuf,
        /// Request a read-only device even if the code permits operator access.
        #[arg(long)]
        read_only: bool,
    },
}

#[derive(Subcommand)]
enum DeviceAction {
    Revoke { id: i64 },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let data_dir = data_dir(cli.data_dir)?;
    let token_file = cli
        .token_file
        .unwrap_or_else(|| data_dir.join("access-token"));
    match cli.command {
        Some(Command::Serve(options)) => serve(options, &data_dir, &token_file).await,
        Some(Command::Service { action }) => service::run(action, &data_dir, &token_file).await,
        None => serve(Serve::default(), &data_dir, &token_file).await,
        Some(Command::Token) => {
            println!("{}", open_or_create_token(&token_file)?);
            Ok(())
        }
        Some(Command::Pair {
            action: PairAction::Redeem { out, read_only },
        }) => redeem_pairing(&cli.url, &out, read_only).await,
        Some(Command::Tunnel { direction }) => tunnel::run(direction).await,
        Some(Command::Doctor) => {
            for provider in provider::providers() {
                let status = if provider.available {
                    "available"
                } else {
                    "missing"
                };
                println!("{} ({})  {status}", provider.label, provider.command);
            }
            Ok(())
        }
        Some(Command::ImportT3 { source }) => {
            let source = workbench::import_t3::read(&source)?;
            let (_, _lock, store) = open_database(&data_dir)?;
            let imported = store.import_t3(source)?;
            println!("{}", serde_json::to_string_pretty(&imported)?);
            Ok(())
        }
        Some(command) => execute(command, &cli.url, &token_file).await,
    }
}

/// Managed-worktrees root: the `worktreesDirectory` server setting
/// when configured (empty means the default under the data dir),
/// with `~` expanded against HOME; relative values resolve under
/// the data directory.
fn resolve_worktrees_dir(store: &workbench::store::Store, data_dir: &Path) -> PathBuf {
    let configured = store
        .server_settings_json()
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("worktreesDirectory")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    let Some(configured) = configured.map(|value| value.trim().to_string()).filter(|value| !value.is_empty()) else {
        return data_dir.join("worktrees");
    };
    let path = PathBuf::from(&configured);
    if path.is_absolute() {
        return path;
    }
    if configured == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("worktrees"));
    }
    if let Some(rest) = configured.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            return home.join(rest);
        }
    }
    data_dir.join(path)
}

#[cfg(test)]
mod worktrees_dir_tests {
    use super::*;

    #[test]
    fn resolve_worktrees_dir_honors_setting_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let store = workbench::store::Store::open(&dir.path().join("state.sqlite")).unwrap();
        // Unset: default under the data dir.
        assert_eq!(
            resolve_worktrees_dir(&store, dir.path()),
            dir.path().join("worktrees")
        );
        // Absolute override wins.
        let custom = dir.path().join("custom-wts");
        store
            .set_server_settings_json(&format!(
                "{{\"worktreesDirectory\":{}}}",
                serde_json::to_string(custom.to_str().unwrap()).unwrap()
            ))
            .unwrap();
        assert_eq!(resolve_worktrees_dir(&store, dir.path()), custom);
        // Relative resolves under the data dir.
        store
            .set_server_settings_json("{\"worktreesDirectory\":\"rel-wts\"}")
            .unwrap();
        assert_eq!(
            resolve_worktrees_dir(&store, dir.path()),
            dir.path().join("rel-wts")
        );
        // Blank falls back to the default.
        store
            .set_server_settings_json("{\"worktreesDirectory\":\"  \"}")
            .unwrap();
        assert_eq!(
            resolve_worktrees_dir(&store, dir.path()),
            dir.path().join("worktrees")
        );
    }
}

fn data_dir(configured: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = configured {
        return Ok(path);
    }
    let dirs =
        ProjectDirs::from("", "", "Workbench").context("Could not determine data directory")?;
    Ok(dirs.data_local_dir().to_path_buf())
}

async fn serve(options: Serve, data_dir: &Path, token_file: &Path) -> Result<()> {
    ensure!(
        options.listen.ip().is_loopback() || options.public_origin.is_some(),
        "Binding beyond loopback requires --public-origin and an HTTPS reverse proxy",
    );
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    let (data_dir, _lock, store) = open_database(data_dir)?;
    let token =
        if options.require_token || options.public_origin.is_some() || options.mcp_delegation {
            Some(open_or_create_token(token_file)?)
        } else {
            None
        };
    store.recover_interrupted_runs()?;
    let worktrees_dir = resolve_worktrees_dir(&store, &data_dir);
    let mut server = Server::new(
        store,
        worktrees_dir,
        options.public_origin.as_deref(),
        token,
    )?;
    server.set_data_dir(&data_dir);
    if options.mcp_delegation {
        server.enable_mcp_delegation()?;
    }
    let listener = TcpListener::bind(options.listen)
        .await
        .context("Could not bind HTTP listener")?;
    let public = options.public_origin.clone();
    let local = listener.local_addr()?;
    #[cfg(target_os = "linux")]
    service::notify_ready()?;
    println!(
        "Workbench is listening at {}",
        public.unwrap_or_else(|| format!("http://{local}"))
    );
    watch_parent_process();
    server.start_scheduler();
    server.start_workflow_engine();

    let shutdown = server.shutdown_signal();
    let result = axum::serve(listener, server.router())
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown.cancel();
        })
        .await;
    server.shutdown_signal().cancel();
    server.wait_for_workers().await;
    result.context("HTTP server failed")
}

/// Exits this process when the desktop client that started it has gone.
///
/// The managed local server start passes `WORKBENCH_PARENT_PID`; a server
/// started by hand has no such variable and is left alone. Without this, a
/// client that dies without running its drop path (a crash, a kill, a logout)
/// leaves a server behind on the port: a stray process the person cannot see
/// and did not ask for, and one that a later app can adopt and then run
/// against code older than itself.
fn watch_parent_process() {
    let Some(parent) = std::env::var("WORKBENCH_PARENT_PID")
        .ok()
        .and_then(|value| value.trim().parse::<i32>().ok())
    else {
        return;
    };
    // The pid alone is not enough: pids are reused, and a reused pid would
    // read as a parent that is still there. The client names itself so the
    // check can tell its process from whatever inherits the number.
    let parent_comm = std::env::var("WORKBENCH_PARENT_COMM").unwrap_or_default();
    #[cfg(unix)]
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            // SAFETY: signal 0 performs the existence and permission checks
            // without delivering anything.
            let mut alive = unsafe { libc::kill(parent, 0) } == 0;
            if alive && !parent_comm.is_empty() {
                alive = std::fs::read_to_string(format!("/proc/{parent}/comm"))
                    .map(|comm| comm.trim() == parent_comm)
                    .unwrap_or(false);
            }
            if !alive {
                // The client that started this server is gone. `_exit` rather
                // than `exit`: there is nothing to flush and nobody left to
                // read it, and the ordinary exit path can block on a stdio
                // lock when another thread is mid-write - which is exactly the
                // state a server with a dead stderr pipe is in.
                unsafe { libc::_exit(0) };
            }
        }
    });
}

fn open_database(data_dir: &Path) -> Result<(PathBuf, fs::File, Store)> {
    private_directory(data_dir)?;
    let data_dir = fs::canonicalize(data_dir)?;
    let lock = private_file(&data_dir.join("server.lock"))?;
    lock.try_lock()
        .context("Could not lock data directory. Is Workbench already running?")?;
    let database = data_dir.join("workbench.sqlite");
    drop(private_file(&database).context("Could not open the Workbench database")?);
    let store = Store::open(&database)?;
    Ok((data_dir, lock, store))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = terminate.recv() => {},
                }
            }
            Err(error) => {
                tracing::warn!(%error, "Could not install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

async fn execute(command: Command, url: &str, token_file: &Path) -> Result<()> {
    let base = server_url(url)?;
    let local = local_url(&base);
    let (method, route, body) = match command {
        Command::Projects => (Method::GET, "/projects".into(), None),
        Command::AddProject { path, name } => {
            let path = if path.is_relative() && local {
                std::env::current_dir()?.join(path)
            } else {
                path
            };
            let path = path.to_str().context("Project path must be UTF-8")?;
            (
                Method::POST,
                "/projects".into(),
                Some(json!({ "path": path, "name": name })),
            )
        }
        Command::Threads { archived } => {
            (Method::GET, format!("/threads?archived={archived}"), None)
        }
        Command::NewThread(thread) => (
            Method::POST,
            "/threads".into(),
            Some(json!({
                "project_id": thread.project_id,
                "title": thread.title,
                "provider": thread.provider,
                "model": thread.model,
                "writable": thread.writable,
                "branch": thread.branch,
            })),
        ),
        Command::Show { id } => (Method::GET, format!("/threads/{id}"), None),
        Command::Send { id, prompt } => (
            Method::POST,
            format!("/threads/{id}/send"),
            Some(json!({ "prompt": prompt })),
        ),
        Command::Cancel { id } => (Method::POST, format!("/threads/{id}/cancel"), None),
        Command::Approval {
            id,
            request_id,
            decision,
        } => (
            Method::POST,
            format!("/threads/{id}/approval"),
            Some(
                json!({"request_id": request_id, "approved": matches!(decision, ApprovalAction::Approve)}),
            ),
        ),
        Command::Archive { id } => (
            Method::POST,
            format!("/threads/{id}/archive"),
            Some(json!({ "archived": true })),
        ),
        Command::Restore { id } => (
            Method::POST,
            format!("/threads/{id}/archive"),
            Some(json!({ "archived": false })),
        ),
        Command::Git { id } => (Method::GET, format!("/threads/{id}/git"), None),
        Command::Forge { id, action } => {
            let route = format!("/threads/{id}/forge");
            match action {
                None => (Method::GET, route, None),
                Some(ForgeAction::Reviews) => (Method::GET, format!("{route}/pull-requests"), None),
                Some(ForgeAction::Issues) => (Method::GET, format!("{route}/issues"), None),
                Some(ForgeAction::CreateReview {
                    title,
                    body,
                    base,
                    draft,
                }) => (
                    Method::POST,
                    format!("{route}/pull-requests"),
                    Some(json!({ "title": title, "body": body, "base": base, "draft": draft })),
                ),
                Some(ForgeAction::CreateIssue { title, body }) => (
                    Method::POST,
                    format!("{route}/issues"),
                    Some(json!({ "title": title, "body": body })),
                ),
            }
        }
        Command::Preview(options) => return save_preview(&base, token_file, options).await,
        Command::Issues { action } => issue_request(action)?,
        Command::Delegate(form) => (
            Method::POST,
            format!("/threads/{}/delegate", form.id),
            Some(json!({
                "title": form.title, "prompt": form.prompt, "provider": form.provider,
                "model": form.model, "branch": form.branch, "writable": form.writable,
            })),
        ),
        Command::Terminal { id, action } => {
            let route = format!("/threads/{id}/terminal/session");
            let body = match action {
                None => None,
                Some(TerminalAction::Open) => Some(json!({ "operation": "open" })),
                Some(TerminalAction::Input { text }) => {
                    Some(json!({ "operation": "input", "input": text }))
                }
                Some(TerminalAction::Interrupt) => Some(json!({ "operation": "interrupt" })),
                Some(TerminalAction::Resize { rows, columns }) => Some(json!({
                    "operation": "resize", "rows": rows, "columns": columns,
                })),
                Some(TerminalAction::Close) => Some(json!({ "operation": "close" })),
            };
            let method = if body.is_some() {
                Method::POST
            } else {
                Method::GET
            };
            (method, route, body)
        }
        Command::Schedule { id, action } => {
            let route = format!("/threads/{id}/schedules");
            match action {
                None => (Method::GET, route, None),
                Some(ScheduleAction::Add {
                    prompt,
                    delay_seconds,
                    interval_seconds,
                }) => (
                    Method::POST,
                    route,
                    Some(json!({
                        "prompt": prompt, "delay_seconds": delay_seconds, "interval_seconds": interval_seconds,
                    })),
                ),
                Some(ScheduleAction::Stop { schedule_id }) => {
                    (Method::POST, format!("{route}/{schedule_id}/stop"), None)
                }
            }
        }
        Command::Workflow { action } => match action {
            WorkflowAction::Start {
                name,
                input,
                key,
                version,
            } => {
                let input: Value = match &input {
                    Some(text) => serde_json::from_str(text)
                        .context("--input must be a JSON value")?,
                    None => json!({}),
                };
                (
                    Method::POST,
                    "/workflows/runs".into(),
                    Some(json!({
                        "workflow": name, "input": input, "key": key, "version": version,
                    })),
                )
            }
            WorkflowAction::List {
                status,
                tag,
                subject,
            } => {
                let mut route = Url::parse("http://localhost/workflows/runs")?;
                {
                    let mut params = route.query_pairs_mut();
                    if let Some(status) = &status {
                        params.append_pair("status", status);
                    }
                    if let Some(tag) = &tag {
                        params.append_pair("tag", tag);
                    }
                    if let Some(subject) = &subject {
                        params.append_pair("subject", subject);
                    }
                }
                let query = route
                    .query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default();
                let route = format!("{}{query}", route.path());
                (Method::GET, route, None)
            }
            WorkflowAction::Show { run } => {
                (Method::GET, format!("/workflows/runs/{run}"), None)
            }
            WorkflowAction::Resume { run } => (
                Method::POST,
                format!("/workflows/runs/{run}/resume"),
                Some(json!({})),
            ),
            WorkflowAction::Cancel { run, reason } => (
                Method::POST,
                format!("/workflows/runs/{run}/cancel"),
                Some(json!({ "reason": reason })),
            ),
            WorkflowAction::Questions { kind } => {
                let mut route = Url::parse("http://localhost/workflows/questions")?;
                if let Some(kind) = &kind {
                    route.query_pairs_mut().append_pair("kind", kind);
                }
                let query = route
                    .query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default();
                let route = format!("{}{query}", route.path());
                (Method::GET, route, None)
            }
            WorkflowAction::Signal {
                value,
                run,
                wait,
                workflow,
                channel,
                signal_id,
            } => {
                let value: Value = serde_json::from_str(&value)
                    .context("signal value must be a JSON value")?;
                (
                    Method::POST,
                    "/workflows/signal".into(),
                    Some(json!({
                        "value": value, "runId": run, "wait": wait,
                        "workflow": workflow, "channel": channel, "id": signal_id,
                    })),
                )
            }
            WorkflowAction::Withdraw {
                run,
                wait,
                reason,
            } => (
                Method::POST,
                format!("/workflows/runs/{run}/withdraw"),
                Some(json!({ "name": wait, "reason": reason })),
            ),
            WorkflowAction::Hooks => (Method::GET, "/workflows/hooks".into(), None),
            WorkflowAction::Store { action } => match action {
                StoreAction::List { prefix } => {
                    let mut route = Url::parse("http://localhost/workflows/store")?;
                    if let Some(prefix) = &prefix {
                        route.query_pairs_mut().append_pair("prefix", prefix);
                    }
                    let query = route
                        .query()
                        .map(|query| format!("?{query}"))
                        .unwrap_or_default();
                    let route = format!("{}{query}", route.path());
                    (Method::GET, route, None)
                }
                StoreAction::Set { key, value } => {
                    let value: Value = serde_json::from_str(&value)
                        .context("store value must be a JSON value")?;
                    (
                        Method::POST,
                        "/workflows/store/set".into(),
                        Some(json!({ "key": key, "value": value })),
                    )
                }
                StoreAction::Delete { key } => (
                    Method::POST,
                    "/workflows/store/delete".into(),
                    Some(json!({ "key": key })),
                ),
            },
        },
        Command::Pair { action } => match action {
            PairAction::Create { label, operator } => (
                Method::POST,
                "/auth/pairings".into(),
                Some(json!({
                    "label": label, "access": if operator { "operator" } else { "read-only" }
                })),
            ),
            PairAction::List => (Method::GET, "/auth/pairings".into(), None),
            PairAction::Revoke { id } => {
                (Method::POST, format!("/auth/pairings/{id}/revoke"), None)
            }
            PairAction::Redeem { .. } => unreachable!(),
        },
        Command::Devices { action } => match action {
            None => (Method::GET, "/auth/devices".into(), None),
            Some(DeviceAction::Revoke { id }) => {
                (Method::POST, format!("/auth/devices/{id}/revoke"), None)
            }
        },
        Command::Serve(_)
        | Command::Service { .. }
        | Command::Token
        | Command::Doctor
        | Command::ImportT3 { .. }
        | Command::Tunnel { .. } => {
            unreachable!()
        }
    };
    let response = send_request(&base, token_file, method, &route, body).await?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        bail!("Server returned {status}: {text}");
    }
    if !text.is_empty() {
        let value: Value = serde_json::from_str(&text)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}

fn issue_request(action: Option<IssueAction>) -> Result<(Method, String, Option<Value>)> {
    let root = "/issue-trackers";
    let request = match action {
        None => (Method::GET, root.to_owned(), None),
        Some(IssueAction::Scopes { tracker }) => {
            (Method::GET, format!("{root}/{}", tracker.id()), None)
        }
        Some(IssueAction::List {
            tracker,
            scope,
            query,
            all,
            cursor,
        }) => {
            let scope = issue_identifier(&scope)?;
            let mut route = Url::parse(&format!(
                "http://localhost{root}/{}/scopes/{scope}/issues",
                tracker.id()
            ))?;
            {
                let mut params = route.query_pairs_mut();
                params.append_pair("state", if all { "all" } else { "open" });
                if let Some(query) = &query {
                    params.append_pair("q", query);
                }
                if let Some(cursor) = &cursor {
                    params.append_pair("cursor", cursor);
                }
            }
            (
                Method::GET,
                format!("{}?{}", route.path(), route.query().unwrap_or_default()),
                None,
            )
        }
        Some(IssueAction::Show { tracker, key }) => {
            let key = issue_identifier(&key)?;
            (
                Method::GET,
                format!("{root}/{}/issues/{key}", tracker.id()),
                None,
            )
        }
        Some(IssueAction::Link { id, tracker, key }) => (
            Method::POST,
            format!("/threads/{id}/issues"),
            Some(json!({ "kind": tracker.id(), "key": key })),
        ),
        Some(IssueAction::Unlink { id, link_id }) => (
            Method::POST,
            format!("/threads/{id}/issues/{link_id}/remove"),
            None,
        ),
    };
    Ok(request)
}

fn issue_identifier(value: &str) -> Result<&str> {
    ensure!(
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "Use an issue or project key such as ENG or ENG-42"
    );
    Ok(value)
}

async fn send_request(
    base: &Url,
    token_file: &Path,
    method: Method,
    route: &str,
    body: Option<Value>,
) -> Result<reqwest::Response> {
    let mut request = http_client()?.request(method, base.join(&format!("/api/v1{route}"))?);
    match fs::read_to_string(token_file) {
        Ok(token) => request = request.bearer_auth(token.trim()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not read access token"),
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    request
        .send()
        .await
        .context("Could not reach the Workbench server")
}

async fn save_preview(base: &Url, token_file: &Path, options: Preview) -> Result<()> {
    let out = &options.out;
    ensure!(
        !out.try_exists()?,
        "Preview output already exists at {}",
        out.display()
    );
    let directory = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .context("Could not prepare the preview output")?;
    let (action, content_type) = if options.duration_ms.is_some() {
        ("record", "text/html; charset=utf-8")
    } else {
        ("capture", "image/png")
    };
    let mut response = send_request(
        base,
        token_file,
        Method::POST,
        &format!("/threads/{}/preview/{action}", options.id),
        Some(json!({
            "path": options.path, "width": options.width, "height": options.height,
            "delay_ms": options.delay_ms, "duration_ms": options.duration_ms,
        })),
    )
    .await?;
    let status = response.status();
    if !status.is_success() {
        let detail = response.chunk().await?.unwrap_or_default();
        let detail = String::from_utf8_lossy(&detail[..detail.len().min(16384)]);
        bail!("Preview request failed with {status}: {detail}");
    }
    ensure!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .is_some_and(|header| header == content_type),
        "Server returned an unexpected preview format"
    );
    let mut written = 0;
    while let Some(chunk) = response.chunk().await? {
        written += chunk.len();
        ensure!(
            written <= 72 * 1024 * 1024,
            "Preview exceeds the download limit"
        );
        file.write_all(&chunk)?;
    }
    ensure!(written != 0, "Server returned an empty preview");
    file.as_file().sync_all()?;
    file.persist_noclobber(out)
        .context("Could not save the preview")?;
    println!("Saved preview to {}", out.display());
    Ok(())
}

fn server_url(url: &str) -> Result<Url> {
    let url = Url::parse(url).context("Invalid server URL")?;
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Server URL cannot contain credentials"
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local_url(&url)),
        "Remote server URLs must use HTTPS"
    );
    Ok(url)
}

fn http_client() -> Result<Client> {
    Ok(Client::builder()
        .timeout(Duration::from_secs(75))
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

async fn redeem_pairing(url: &str, out: &Path, read_only: bool) -> Result<()> {
    let url = server_url(url)?.join("/api/v1/auth/pair/redeem")?;
    ensure!(
        !out.try_exists()?,
        "Token file already exists at {}",
        out.display()
    );
    let directory = out
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(directory)
        .context("Could not prepare a device token file")?;
    let mut code = String::new();
    std::io::stdin()
        .lock()
        .take(128)
        .read_to_string(&mut code)?;
    ensure!(!code.trim().is_empty(), "Read a pairing code from stdin");
    let response = http_client()?
        .post(url)
        .json(&json!({
            "code": code.trim(),
            "access": read_only.then_some("read-only"),
        }))
        .send()
        .await
        .context("Could not reach the Workbench server")?;
    if !response.status().is_success() {
        bail!("Pairing failed with {}", response.status());
    }
    let value: Value = response.json().await?;
    let token = value["token"]
        .as_str()
        .context("Pairing response did not contain a device token")?;
    ensure!(
        token.strip_prefix("wbd_").is_some_and(
            |suffix| suffix.len() == 64 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        ),
        "Pairing response contained an invalid device token"
    );
    writeln!(file, "{token}")?;
    file.as_file().sync_all()?;
    file.persist_noclobber(out)
        .context("Could not save device token")?;
    println!("Saved the device token to {}", out.display());
    Ok(())
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .with_context(|| format!("Could not create {}", path.display()))
}

fn private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).truncate(false).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn open_or_create_token(path: &Path) -> Result<String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    private_directory(parent)?;
    let file = private_file(path).context("Could not open access token file")?;
    file.lock().context("Could not lock access token file")?;
    let mut token = String::new();
    (&file)
        .read_to_string(&mut token)
        .context("Could not read access token file")?;
    if !token.is_empty() {
        let token = token.trim();
        ensure!(
            token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Access token file contains an invalid token"
        );
        return Ok(token.to_owned());
    }
    let token = random_hex::<32>()?;
    writeln!(&file, "{token}").context("Could not write access token")?;
    file.sync_all()
        .context("Could not synchronize access token")?;
    Ok(token)
}
