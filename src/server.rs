use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Extension, Form, Json, Router,
    extract::{DefaultBodyLimit, FromRef, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware,
    response::{
        Html, IntoResponse, Redirect, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    attachments,
    auth::{self, Auth, Principal},
    composer_image::{self, ComposerImage},
    mcp, panels,
    provider::{self, AgentEvent, ApprovalDecision, RunRequest},
    pty::Terminals,
    store::{ApprovalRequest, Project, Snapshot, Store, Thread, ThreadSettings},
    web, workspace,
};

const MAX_PROMPT: usize = attachments::MAX_PROVIDER_PROMPT_BYTES;
const DELEGATE_PROVIDER: &str = "opencode";
/// Upstream's setup-script and worktree-removal limits.
const WORKTREE_SETUP_TIMEOUT: Duration = Duration::from_secs(300);
const WORKTREE_REMOVE_TIMEOUT: Duration = Duration::from_secs(300);
const DELEGATE_MODEL: &str = "opencode/muse-ember-1.1-free";

#[derive(Clone)]
pub(crate) struct App {
    pub(crate) store: Store,
    pub(crate) auth: Auth,
    pub(crate) worktrees: PathBuf,
    /// Where this host keeps its own state; the secret store lives under it.
    pub(crate) data_dir: PathBuf,
    pub(crate) workflows: Arc<crate::workflows::WorkflowsState>,
    pub(crate) workflow_engine: Arc<crate::wf_engine::Engine>,
    pub(crate) acp_catalog: Arc<crate::acp_registry::Catalog>,
    runs: Arc<Mutex<HashMap<i64, CancellationToken>>>,
    pub(crate) updates: broadcast::Sender<i64>,
    pub(crate) shutdown: CancellationToken,
    pub(crate) terminals: Terminals,
    pub(crate) mcp_delegation: bool,
    pub(crate) file_writes: Arc<Mutex<()>>,
    pub(crate) capture_slots: Arc<tokio::sync::Semaphore>,
    pub(crate) previews: crate::preview::Previews,
    approvals: Arc<SyncMutex<HashMap<i64, ApprovalInbox>>>,
    /// The commands each thread's provider advertised for the composer's slash
    /// menu, replaced whole every time a provider reports them. They belong to
    /// the live session, so they are never written to the store.
    commands: Arc<SyncMutex<HashMap<i64, Vec<crate::store::ThreadCommand>>>>,
    workers: TaskTracker,
    /// Pull-request refresh signals (`pullRequests.subscribeRefreshes`):
    /// every emit bumps the revision, records the latest event for scoped
    /// replay, and broadcasts it to subscribers.
    pub(crate) pr_refresh: broadcast::Sender<serde_json::Value>,
    pub(crate) pr_refresh_state: Arc<SyncMutex<PrRefreshState>>,
    /// Pull-request state changes (`pullRequests.reportState` consumer,
    /// upstream's internal `subscribeStateChanges`): `{host, repository,
    /// number}` keys published on every non-deduped report. The sync
    /// consumer re-reads the provider summary per key; see ws.rs.
    pub(crate) pr_state_changes: broadcast::Sender<serde_json::Value>,
    /// Linked-thread change counter (`pullRequests.subscribeLinkedThreadRefreshes`).
    pub(crate) pr_linked: tokio::sync::watch::Sender<i64>,
    /// In-flight review-guide generation runs, keyed by
    /// `host|repository|number` (`pullRequests.reviewGuide`).
    pub(crate) guide_runs: Arc<SyncMutex<HashMap<String, serde_json::Value>>>,
    /// Latest HTML-preview theme reported per thread id
    /// (`subscribeHtmlPreviewTheme`); desktop previews read it back.
    pub(crate) html_preview_themes: Arc<SyncMutex<HashMap<String, serde_json::Value>>>,
    /// Tracked project clones keyed by project id string
    /// (`projectClone.*` / `subscribeProjectClones`).
    pub(crate) project_clones:
        Arc<SyncMutex<HashMap<String, crate::ws::ProjectCloneState>>>,
    pub(crate) clones_watch: tokio::sync::watch::Sender<u64>,
    /// Global monotonic sequence for project-clone snapshots (upstream
    /// tracker sequence is global across clones).
    pub(crate) clone_sequence: Arc<std::sync::atomic::AtomicI64>,
    /// Retained resource-telemetry samples (lazy sampler, see ws.rs).
    pub(crate) telemetry_ring:
        Arc<std::sync::Mutex<std::collections::VecDeque<crate::ws::RingSample>>>,
    pub(crate) telemetry_started: Arc<std::sync::atomic::AtomicBool>,
    /// Local device-host sessions/listing cache (`device.*` RPC + HTTP).
    pub(crate) device_host: crate::device_host::HostState,
}

/// Refresh-subscription state for pull requests. `stream_id` is minted on
/// first emit (per server instance, like upstream's uuid) so clients can
/// detect restarts across reconnects; `reported` holds client-reported
/// PR states for the five-minute dedupe window.
#[derive(Default)]
pub(crate) struct PrRefreshState {
    pub(crate) revision: i64,
    pub(crate) stream_id: String,
    pub(crate) latest: Option<serde_json::Value>,
    pub(crate) reported: HashMap<String, (String, Option<bool>, i64)>,
}

struct ApprovalInbox {
    run_id: i64,
    sender: mpsc::Sender<ApprovalDecision>,
    requests: BTreeMap<String, ApprovalRequest>,
}

impl App {
    /// The secret store behind sensitive MCP variables (`<data dir>/secrets`).
    pub(crate) fn secrets(&self) -> crate::mcp_secrets::SecretStore {
        crate::mcp_secrets::SecretStore::new(&self.data_dir)
    }
}

impl FromRef<App> for Auth {
    fn from_ref(app: &App) -> Self {
        app.auth.clone()
    }
}

pub struct Server {
    app: App,
}

impl Server {
    pub fn new(
        store: Store,
        worktrees: PathBuf,
        public_origin: Option<&str>,
        token: Option<String>,
    ) -> Result<Self> {
        let history_dir = worktrees
            .parent()
            .map(|parent| parent.join("terminal-history"));
        let preview_dir = worktrees
            .parent()
            .map(|parent| parent.join("server-browser"));
        Ok(Self {
            app: App {
                auth: Auth::new(public_origin, token, store.clone())?,
                store,
                data_dir: worktrees
                    .parent()
                    .map(|parent| parent.to_path_buf())
                    .unwrap_or_default(),
                worktrees,
                workflows: Arc::new(crate::workflows::WorkflowsState::new()),
                workflow_engine: Arc::new(crate::wf_engine::Engine::new()),
                acp_catalog: Arc::default(),
                runs: Arc::default(),
                updates: broadcast::channel(128).0,
                shutdown: CancellationToken::new(),
                terminals: history_dir.map_or_else(Terminals::default, Terminals::with_history_dir),
                mcp_delegation: false,
                file_writes: Arc::default(),
                capture_slots: Arc::new(tokio::sync::Semaphore::new(2)),
                previews: preview_dir.map_or_else(
                    crate::preview::Previews::default,
                    crate::preview::Previews::with_data_dir,
                ),
                approvals: Arc::default(),
                commands: Arc::default(),
                workers: TaskTracker::new(),
                pr_refresh: broadcast::channel(64).0,
                pr_refresh_state: Arc::default(),
                pr_state_changes: broadcast::channel(64).0,
                pr_linked: tokio::sync::watch::channel(0).0,
                guide_runs: Arc::default(),
                html_preview_themes: Arc::default(),
                project_clones: Arc::default(),
                clone_sequence: Arc::new(std::sync::atomic::AtomicI64::new(0)),
                telemetry_ring: Arc::default(),
                telemetry_started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                clones_watch: tokio::sync::watch::channel(0).0,
                device_host: crate::device_host::HostState::new(),
            },
        })
    }

    pub fn shutdown_signal(&self) -> CancellationToken {
        self.app.shutdown.clone()
    }

    /// Where this host keeps its own state (the data directory `serve` was
    /// given), so the secret store sits under it rather than under a worktrees
    /// directory that may have been moved.
    pub fn set_data_dir(&mut self, path: &std::path::Path) {
        self.app.data_dir = path.to_path_buf();
    }

    pub fn enable_mcp_delegation(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.app.auth.requires_token(),
            "MCP delegation requires a server access token"
        );
        self.app.mcp_delegation = true;
        Ok(())
    }

    pub async fn wait_for_workers(&self) {
        self.app.terminals.shutdown().await;
        self.app.previews.shutdown().await;
        self.app.workers.close();
        self.app.workers.wait().await;
    }

    /// Start the workflow engine's sweep (definition refresh, triggers,
    /// auto-resume) and re-drive runs a previous process left unfinished.
    pub fn start_workflow_engine(&self) {
        crate::wf_engine::start_sweep(&self.app);
        crate::wf_engine::resume_unfinished(&self.app);
    }

    pub fn start_scheduler(&self) {
        let app = self.app.clone();
        self.app.workers.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = app.shutdown.cancelled() => break,
                    _ = tick.tick() => app.dispatch_schedules().await,
                }
            }
        });
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/", get(index))
            .merge(crate::onboarding::routes())
            .route("/new", get(new_draft))
            .route("/draft/{draft_id}", get(draft_index))
            .route("/healthz", get(|| async { "ok" }))
            .route(
                "/workbench-composer.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-composer.js"),
                    )
                }),
            )
            .route(
                "/workbench-device.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-device.js"),
                    )
                }),
            )
            .route(
                "/workbench-settings.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-settings.js"),
                    )
                }),
            )
            .route(
                "/workbench-appearance.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-appearance.js"),
                    )
                }),
            )
            .route(
                "/workbench-palette.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-palette.js"),
                    )
                }),
            )
            .route(
                "/workbench-notifications.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-notifications.js"),
                    )
                }),
            )
            .route(
                "/workbench-nav.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../assets/workbench-nav.js"),
                    )
                }),
            )
            .route(
                "/workbench.css",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                        web::CSS,
                    )
                }),
            )
            .route(
                "/inter-variable.woff2",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "font/woff2")],
                        include_bytes!("../assets/inter-variable.woff2").as_slice(),
                    )
                }),
            )
            .merge(auth::routes())
            .route("/mcp", post(mcp::endpoint))
            .route(
                "/api/hooks/{hook_id}/{token}",
                get(webhook_hook)
                    .post(webhook_hook)
                    .put(webhook_hook)
                    .patch(webhook_hook),
            )
            .route("/ws", get(crate::ws::upgrade))
            .route("/project", post(project_form))
            .route("/thread", post(thread_form))
            .route("/thread/draft", post(draft_form))
            .merge(crate::draft_workspace::routes())
            .route("/thread/{id}/settings", post(settings_form))
            .route("/thread/{id}/send", post(send_form))
            .route("/thread/{id}/delegate", post(delegate_form))
            .route("/thread/{id}/queue/start", post(start_queue_form))
            .route(
                "/thread/{id}/queue/{prompt_id}/remove",
                post(remove_queue_form),
            )
            .route("/thread/{id}/cancel", post(cancel_form))
            .route("/thread/{id}/approval", post(approval_form))
            .route("/thread/{id}/archive", post(archive_form))
            .route("/thread/{id}/delete", post(delete_thread_form))
            .route("/thread/{id}/pin", post(pin_form))
            .route("/thread/{id}/settle", post(settle_form))
            .route("/thread/{id}/snooze", post(snooze_form))
            .route("/thread/{id}/unsnooze", post(unsnooze_form))
            .route("/thread/{id}/export", get(export_thread))
            .route("/thread/{id}/restore", post(restore_form))
            .route("/transcript/{id}", get(transcript))
            .route("/linked/{via}/{env}/{thread}", get(linked_thread_route))
            .route("/api/projects", get(projects_snapshot_json))
            .route("/api/projects/mutate", post(project_mutate_json))
            .route("/api/pull-requests/diff", post(pull_requests_diff_json))
            .route(
                "/api/v1/providers",
                get(|| async { Json(provider::providers_json_with_auth().await) }),
            )
            .route(
                "/api/v1/environment",
                get(|| async { Json(environment_json()) }),
            )
            .route("/api/v1/projects", get(projects).post(project_json))
            .route(
                "/api/v1/projects/{id}",
                axum::routing::delete(delete_project_json),
            )
            .route("/api/v1/threads", get(threads).post(thread_json))
            .route("/api/v1/usage/summary", get(usage_summary))
            .route("/api/v1/update", get(update_status))
            .route("/api/v1/threads/{id}", get(snapshot).post(settings_json))
            .route("/api/v1/skills", get(skills_json))
            .route("/api/v1/mcp/servers", get(mcp_servers_json).post(mcp_server_write_json))
            .route("/api/v1/keybindings", get(keybindings_json))
            .route("/api/v1/diagnostics", get(diagnostics_json))
            .route(
                "/api/v1/threads/{id}/linked-issues",
                get(linked_issues_json).post(link_issue_json),
            )
            .route(
                "/api/v1/threads/{id}/linked-issues/unlink",
                post(unlink_issue_json),
            )
            .route("/api/v1/sidebar/settled", get(sidebar_settled_json))
            .route("/api/v1/threads/{id}/send", post(send_json))
            .route("/api/v1/threads/{id}/side", post(side_thread_json))
            .route("/api/v1/threads/{id}/delegate", post(delegate_json))
            .route("/api/v1/threads/{id}/guest-share", post(create_guest_share_json))
            .route(
                "/api/v1/settings",
                get(server_settings_read_json).post(server_settings_write_json),
            )
            .route(
                "/api/v1/provider-instances",
                get(provider_instances_json).post(provider_instances_mutate_json),
            )
            .route("/api/v1/provider-auth/state", post(provider_auth_state_json))
            .route("/api/v1/provider-auth/start", post(provider_auth_start_json))
            .route(
                "/api/v1/provider-auth/respond",
                post(provider_auth_respond_json),
            )
            .route(
                "/api/v1/provider-auth/cancel",
                post(provider_auth_cancel_json),
            )
            .route("/api/v1/threads/{id}/queue/start", post(start_queue_json))
            .route(
                "/api/v1/threads/{id}/queue/{prompt_id}/remove",
                post(remove_queue_json),
            )
            .route("/api/v1/threads/{id}/cancel", post(cancel_json))
            .route("/api/v1/threads/{id}/approval", post(approval_json))
            .route(
                "/api/v1/threads/{id}/runtime-mode",
                post(runtime_mode_json),
            )
            .route("/api/v1/threads/{id}/archive", post(archive_json))
            .route("/api/v1/threads/{id}/delete", post(delete_thread_json))
            .route("/api/v1/threads/{id}/pin", post(pin_json))
            .route("/api/v1/threads/{id}/events", get(events))
            .route("/api/v1/threads/{id}/messages/{message}/images/{position}", get(message_image))
            .route("/api/orchestration/shell", get(orchestration_shell_snapshot))
            .route(
                "/api/orchestration/threads/{thread_id}",
                get(orchestration_thread_snapshot),
            )
            .route(
                "/api/orchestration/threads/{thread_id}/transcript",
                get(orchestration_thread_transcript),
            )
            .route(
                "/api/orchestration/threads/{thread_id}/bounded",
                get(orchestration_thread_bounded),
            )
            .route(
                "/api/orchestration/threads/{thread_id}/history",
                get(orchestration_thread_history),
            )
            // Upstream `PEER_LINK_THREAD_HISTORY_ROUTE`: this host's thread, read
            // by an environment linked to it over the session its pairing issued.
            .route("/api/links/thread/history", get(peer_link_thread_history))
            .route("/api/links/thread/item", get(peer_link_thread_item))
            .route("/api/links/thread/stream", get(peer_link_thread_stream))
            .route("/api/links/thread/events", get(peer_link_thread_events))
            .merge(crate::device_host::routes())
            .merge(panels::routes())
            .merge(crate::preview::routes())
            .merge(crate::tracker_panel::routes())
            .merge(crate::settings_ui::routes())
            .merge(crate::assets::routes())
            .merge(crate::guest::routes())
            .merge(crate::voice::routes())
            .merge(crate::workflows::routes())
            .merge(crate::agent_awareness::routes())
            .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
            .layer(middleware::from_fn_with_state(
                self.app.auth.clone(),
                auth::guard,
            ))
            .with_state(self.app.clone())
    }
}

#[derive(Debug)]
pub(crate) struct ApiError(StatusCode, String);

type WebResult<T> = std::result::Result<T, ApiError>;

impl ApiError {
    pub(crate) fn status(&self) -> StatusCode {
        self.0
    }
    pub(crate) fn message(&self) -> &str {
        &self.1
    }
    pub(crate) fn bad(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }

    pub(crate) fn forbidden(message: impl Into<String>) -> Self {
        Self(StatusCode::FORBIDDEN, message.into())
    }

    pub(crate) fn unauthorized(message: impl Into<String>) -> Self {
        Self(StatusCode::UNAUTHORIZED, message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }

    pub(crate) fn missing(message: impl Into<String>) -> Self {
        Self(StatusCode::NOT_FOUND, message.into())
    }

    pub(crate) fn operation(error: anyhow::Error) -> Self {
        Self(StatusCode::UNPROCESSABLE_ENTITY, format!("{error:#}"))
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!(%error, "Request failed");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".into(),
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl App {
    /// Spawn a tracked worker (workflow drives and sweeps ride the same
    /// shutdown accounting as thread runs).
    pub(crate) fn spawn_worker(
        &self,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.workers.spawn(future);
    }

    pub(crate) fn thread(&self, id: i64) -> WebResult<Thread> {
        self.store
            .thread(id)?
            .ok_or_else(|| ApiError::missing("Thread not found"))
    }

    pub(crate) fn snapshot(&self, id: i64) -> WebResult<Snapshot> {
        let mut snapshot = self
            .store
            .snapshot(id)?
            .ok_or_else(|| ApiError::missing("Thread not found"))?;
        if let Some(inbox) = self
            .approvals
            .lock()
            .map_err(|_| approval_lock_error())?
            .get(&id)
        {
            snapshot
                .approvals
                .extend(inbox.requests.values().map(|request| ApprovalRequest {
                    request_id: format!("{}:{}", inbox.run_id, request.request_id),
                    title: request.title.clone(),
                    details: request.details.clone(),
                }));
        }
        if let Ok(commands) = self.commands.lock() {
            if let Some(list) = commands.get(&id) {
                snapshot.commands = list.clone();
            }
        }
        Ok(snapshot)
    }

    pub(crate) fn decide(&self, id: i64, form: ApprovalDecision) -> WebResult<()> {
        let mut state = self.approvals.lock().map_err(|_| approval_lock_error())?;
        let inbox = state
            .get_mut(&id)
            .ok_or_else(|| ApiError::missing("No approval is pending"))?;
        let request_id = form
            .request_id
            .strip_prefix(&format!("{}:", inbox.run_id))
            .filter(|request_id| inbox.requests.contains_key(*request_id))
            .ok_or_else(|| ApiError::missing("The request is no longer pending"))?;
        let approval_sent = form.approved;
        inbox
            .sender
            .try_send(ApprovalDecision {
                request_id: request_id.to_owned(),
                approved: approval_sent,
            })
            .map_err(|_| ApiError::conflict("The provider cannot accept a decision now"))?;
        let request = inbox
            .requests
            .remove(request_id)
            .expect("Request was checked");
        drop(state);
        let action = if approval_sent {
            "Approved"
        } else {
            "Declined"
        };
        self.store
            .add_message(id, "status", &format!("{action}: {}", request.title))?;
        let _ = self.updates.send(id);
        Ok(())
    }

    pub(crate) async fn add_project(&self, form: NewProject) -> WebResult<Project> {
        if form.path.trim().is_empty() {
            return Err(ApiError::bad("A project directory is required"));
        }
        let path = tokio::fs::canonicalize(form.path.trim())
            .await
            .map_err(|error| ApiError::bad(format!("Could not open project directory: {error}")))?;
        if !tokio::fs::metadata(&path)
            .await
            .is_ok_and(|item| item.is_dir())
        {
            return Err(ApiError::bad("Project path must be a directory"));
        }
        let selected_name = nonempty(form.name).unwrap_or_else(|| {
            path.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("Project")
                .to_owned()
        });
        let name = validate_label(&selected_name, 160, "Project name")?;
        let path = path
            .to_str()
            .ok_or_else(|| ApiError::bad("Project path must be UTF-8"))?;
        Ok(self.store.add_project(path, name)?)
    }

    pub(crate) async fn add_thread(&self, form: NewThread) -> WebResult<Thread> {
        self.add_thread_with_access(form, false).await
    }

    async fn add_thread_with_access(
        &self,
        form: NewThread,
        full_access: bool,
    ) -> WebResult<Thread> {
        let project = self
            .store
            .project(form.project_id)?
            .ok_or_else(|| ApiError::missing("Project not found"))?;
        let settings = form.settings.validate()?;
        let cwd = match nonempty(form.branch) {
            None => project.path,
            Some(branch) => self.worktree(&project, &branch).await?,
        };
        if full_access {
            Ok(self
                .store
                .add_full_access_thread(project.id, &cwd, &settings)?)
        } else {
            Ok(self.store.add_thread(project.id, &cwd, &settings)?)
        }
    }

    /// Where a project's managed worktrees live: `<root>/<repo>/<branch>`, the
    /// layout upstream's `makeIsManagedWorktreePath` builds and recognises.
    pub(crate) fn managed_worktree_path(&self, project: &Project, branch: &str) -> PathBuf {
        let repo = Path::new(&project.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("repo");
        self.worktrees.join(repo).join(branch)
    }

    /// The `(repo, branch)` a path names inside the managed root, or `None`
    /// when it is not in that layout at all. A client-supplied worktree path
    /// is untrusted: only a path this shape is ever recreated or removed.
    pub(crate) fn managed_worktree_parts(&self, path: &Path) -> Option<(String, String)> {
        let rest = path.strip_prefix(&self.worktrees).ok()?;
        let mut parts = rest.components();
        let repo = parts.next()?.as_os_str().to_str()?.to_string();
        let branch = parts.as_path().to_str()?.to_string();
        (!repo.is_empty() && !branch.is_empty()).then_some((repo, branch))
    }

    /// Create (or reuse) the worktree a thread on `branch` works in.
    ///
    /// Upstream reuses the managed path, so a second thread asking for the
    /// same branch joins the worktree that is already there rather than
    /// failing on a second checkout of one branch.
    pub(crate) async fn worktree(&self, project: &Project, branch: &str) -> WebResult<String> {
        let destination = self.managed_worktree_path(project, branch);
        let cwd = destination
            .to_str()
            .ok_or_else(|| ApiError::bad("Worktree path must be UTF-8"))?
            .to_string();
        if destination.exists() {
            if workspace::linked_worktree_branch(Path::new(&project.path), &destination)
                .await
                .as_deref()
                == Some(branch)
            {
                return Ok(cwd);
            }
            // A folder with no registration behind it is a leftover: git
            // refuses to add a worktree over one.
            tokio::fs::remove_dir_all(&destination)
                .await
                .context("Clearing a stale worktree")
                .map_err(ApiError::operation)?;
        }
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .context("Creating worktree directory")
                .map_err(ApiError::operation)?;
        }
        workspace::prune_worktrees(Path::new(&project.path))
            .await
            .map_err(ApiError::operation)?;
        workspace::worktree(Path::new(&project.path), &destination, branch, None)
            .await
            .map_err(ApiError::operation)?;
        if let Err(error) =
            crate::ws::create_task_folder_for_worktree(self, project, &destination, branch).await
        {
            let _ = tokio::fs::remove_dir_all(&destination).await;
            return Err(ApiError::operation(anyhow::anyhow!(error)));
        }
        self.run_worktree_setup(project, &destination).await?;
        Ok(cwd)
    }

    /// The project's `runOnWorktreeCreate` actions, once for a worktree that
    /// was just laid out, with upstream's environment and its failure line.
    async fn run_worktree_setup(&self, project: &Project, path: &Path) -> WebResult<()> {
        let scripts: Vec<serde_json::Value> =
            serde_json::from_str(&project.scripts_json).unwrap_or_default();
        for script in scripts {
            if script.get("runOnWorktreeCreate").and_then(|on| on.as_bool()) != Some(true) {
                continue;
            }
            let Some(command) = script
                .get("command")
                .and_then(|command| command.as_str())
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                continue;
            };
            let mut child = tokio::process::Command::new("sh")
                .arg("-lc")
                .arg(command)
                .current_dir(path)
                .env("T3CODE_PROJECT_ROOT", &project.path)
                .env("T3CODE_WORKTREE_PATH", path)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .context("Running the project's worktree setup script")
                .map_err(ApiError::operation)?;
            let status = tokio::time::timeout(WORKTREE_SETUP_TIMEOUT, child.wait())
                .await
                .map_err(|_| {
                    ApiError::operation(anyhow::anyhow!(
                        "Setup script timed out in '{}'",
                        path.display()
                    ))
                })?
                .context("Running the project's worktree setup script")
                .map_err(ApiError::operation)?;
            if !status.success() {
                let code = status.code().unwrap_or(-1);
                return Err(ApiError::operation(anyhow::anyhow!(
                    "Setup script exited with {code} in '{}'",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// Upstream recreates a managed worktree that has gone missing before the
    /// turn starts, then runs the setup script once for the new folder.
    async fn ensure_worktree(&self, thread: &Thread) -> WebResult<()> {
        let cwd = PathBuf::from(&thread.cwd);
        if cwd.exists() {
            return Ok(());
        }
        let Some((_repo, branch)) = self.managed_worktree_parts(&cwd) else {
            return Ok(());
        };
        let Some(project) = self.store.project(thread.project_id).ok().flatten() else {
            return Ok(());
        };
        // Only this project's own managed path is recreated: anything else the
        // thread names is left alone and fails the way it would have.
        if self.managed_worktree_path(&project, &branch) != cwd {
            return Ok(());
        }
        if let Some(parent) = cwd.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .context("Recreating the worktree directory")
                .map_err(ApiError::operation)?;
        }
        workspace::prune_worktrees(Path::new(&project.path))
            .await
            .map_err(ApiError::operation)?;
        workspace::worktree(Path::new(&project.path), &cwd, &branch, None)
            .await
            .map_err(ApiError::operation)?;
        self.run_worktree_setup(&project, &cwd).await
    }

    pub(crate) async fn delegate(&self, id: i64, form: Delegate) -> WebResult<Delegation> {
        let prompt = validate_prompt(&form.prompt)?.to_owned();
        let parent = self.thread(id)?;
        if parent.archived || self.shutdown.is_cancelled() {
            return Err(ApiError::conflict(
                "An active parent thread is required to delegate",
            ));
        }
        let provider = nonempty(form.provider).unwrap_or_else(|| DELEGATE_PROVIDER.into());
        let model = nonempty(form.model)
            .or_else(|| (provider == DELEGATE_PROVIDER).then(|| DELEGATE_MODEL.into()));
        let settings = Settings {
            title: form.title,
            provider,
            model,
            effort: None,
            writable: form.writable,
        }
        .validate()?;
        check_available(&settings.provider)?;
        let cwd = match nonempty(form.branch) {
            None => parent.cwd,
            Some(branch) => {
                let project = self
                    .store
                    .project(parent.project_id)?
                    .ok_or_else(|| ApiError::missing("Parent project not found"))?;
                self.worktree(&project, &branch).await?
            }
        };
        let thread = self
            .store
            .add_related_thread(parent.project_id, &cwd, &settings, Some(id))?;
        let _ = self.updates.send(id);
        let run = self.send(thread.id, prompt).await?;
        Ok(Delegation {
            link: thread_url(thread.id),
            thread,
            run,
        })
    }

    pub(crate) fn update_thread(&self, id: i64, form: Settings) -> WebResult<Thread> {
        self.thread(id)?;
        if !self.store.update_settings(id, &form.validate()?)? {
            return Err(ApiError::conflict(
                "Wait for the run to finish before changing settings",
            ));
        }
        let _ = self.updates.send(id);
        self.thread(id)
    }

    /// T3's `thread.runtime-mode.set`: the three modes map onto the store's
    /// access levels, so full access stays distinguishable from auto-accept
    /// edits after a thread leaves it.
    pub(crate) fn set_runtime_mode(&self, id: i64, mode: &str) -> WebResult<Thread> {
        let access = match mode.trim() {
            "full-access" => 2,
            "auto-accept-edits" => 1,
            "approval-required" => 0,
            _ => {
                return Err(ApiError::bad(
                    "Choose full access, auto-accept edits or approval required",
                ));
            }
        };
        self.thread(id)?;
        if !self.store.set_thread_access(id, access)? {
            return Err(ApiError::conflict(
                "Wait for the run to finish before changing permissions",
            ));
        }
        let _ = self.updates.send(id);
        self.thread(id)
    }

    pub(crate) fn archive(&self, id: i64, archived: bool) -> WebResult<Thread> {
        self.thread(id)?;
        if !self.store.archive(id, archived)? {
            return Err(ApiError::conflict(
                "Wait for the run to finish before archiving",
            ));
        }
        let _ = self.updates.send(id);
        self.thread(id)
    }

    pub(crate) fn delete_thread(&self, id: i64) -> WebResult<bool> {
        if self.runs.try_lock().map(|runs| runs.contains_key(&id)).unwrap_or(true) {
            return Err(ApiError::conflict(
                "Wait for the run to finish before deleting the thread",
            ));
        }
        let thread = self.thread(id)?;
        if !thread.archived {
            return Err(ApiError::conflict("Archive the thread before deleting it"));
        }
        let deleted = self
            .store
            .delete_thread(id)
            .map_err(ApiError::operation)?;
        if deleted {
            // T3 removes the worktree it created along with the thread.
            self.remove_managed_worktree(&thread);
            let _ = self.updates.send(id);
        }
        Ok(deleted)
    }

    /// Remove the worktree a deleted thread was working in.
    ///
    /// Upstream's `removeLinkedWorktree` rules: only a linked worktree of this
    /// project, only in the managed layout, only when it has nothing
    /// uncommitted, and never by deleting the folder behind git's back - a
    /// thread working in the project itself must not take that directory with
    /// it, and an uncommitted change is kept rather than destroyed.
    fn remove_managed_worktree(&self, thread: &Thread) {
        let cwd = PathBuf::from(&thread.cwd);
        if !cwd.exists() || self.managed_worktree_parts(&cwd).is_none() {
            return;
        }
        let Ok(Some(project)) = self.store.project(thread.project_id) else {
            return;
        };
        if !is_linked_worktree(&project.path, &cwd) {
            return;
        }
        // Upstream keeps a worktree another thread is still on: its web client
        // only offers to delete one when the deleted thread is the only owner
        // (`getOrphanedWorktreePathForThread`), and storage cleanup keeps a
        // folder "shared by N threads" instead of removing it. A worktree that
        // goes missing is laid out again before its next turn either way.
        if self.worktree_has_another_owner(thread, &cwd) {
            tracing::info!(
                path = %cwd.display(),
                "Keeping the worktree: another thread is still on it"
            );
            return;
        }
        if !worktree_is_clean(&cwd) {
            tracing::info!(
                path = %cwd.display(),
                "Keeping the worktree: it has uncommitted changes"
            );
            return;
        }
        let spawned = std::process::Command::new("git")
            .arg("-C")
            .arg(&project.path)
            .arg("worktree")
            .arg("remove")
            .arg(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            return;
        };
        let deadline = std::time::Instant::now() + WORKTREE_REMOVE_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => {
                    let _ = child.kill();
                    tracing::info!(
                        path = %cwd.display(),
                        "The worktree was not removed in time; leaving it in place"
                    );
                    break;
                }
            }
        }
    }

    /// Whether a thread other than `thread` works in this worktree or in a
    /// folder inside it, or a project checkout sits inside it. Upstream's
    /// `getOrphanedWorktreePathForThread` keeps such a folder for the threads
    /// that are still on it.
    fn worktree_has_another_owner(&self, thread: &Thread, cwd: &Path) -> bool {
        let occupies = |other: &str| {
            let other = Path::new(other);
            other == cwd || other.starts_with(cwd)
        };
        let another_thread = [false, true].into_iter().any(|archived| {
            self.store
                .threads(archived)
                .map(|threads| {
                    threads
                        .iter()
                        .any(|other| other.id != thread.id && occupies(&other.cwd))
                })
                .unwrap_or(false)
        });
        if another_thread {
            return true;
        }
        self.store
            .projects()
            .map(|projects| projects.iter().any(|project| occupies(&project.path)))
            .unwrap_or(false)
    }

    pub(crate) fn pin(&self, id: i64, pinned: bool) -> WebResult<Thread> {
        self.thread(id)?;
        self.store.pin(id, pinned)?;
        let _ = self.updates.send(id);
        self.thread(id)
    }

    pub(crate) async fn send(&self, id: i64, prompt: String) -> WebResult<AcceptedRun> {
        self.send_with_follow_up(id, prompt, false).await
    }

    /// Send a prompt, honouring upstream's follow-up behavior:
    /// `steer` interrupts the current run and starts this prompt
    /// next (ahead of queued follow-ups); otherwise the prompt
    /// queues behind the active run like before.
    pub(crate) async fn send_with_follow_up(
        &self,
        id: i64,
        prompt: String,
        steer: bool,
    ) -> WebResult<AcceptedRun> {
        self.send_with_images(id, prompt, steer, Vec::new()).await
    }

    async fn send_with_images(&self, id: i64, prompt: String, steer: bool, images: Vec<ComposerImage>) -> WebResult<AcceptedRun> {
        let prompt = if !images.is_empty() && prompt.trim().is_empty() {
            return Err(ApiError::bad("Add a message to send with the image"));
        } else {
            validate_prompt(&prompt)?
        };
        if self.shutdown.is_cancelled() {
            return Err(ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "Server is shutting down".into(),
            ));
        }
        let snapshot = self.snapshot(id)?;
        if snapshot.thread.archived {
            return Err(ApiError::conflict("Restore this thread to send a prompt"));
        }
        let driver = crate::provider_instances::resolve(self, &snapshot.thread.provider).driver;
        check_available(&driver)?;
        if !images.is_empty() && !provider::supports_images(&driver) {
            return Err(ApiError::bad("Image attachments are only supported on Codex threads"));
        }
        // A worktree that has gone missing is laid out again before the turn,
        // as upstream does, so a run never starts in a directory that is not
        // there.
        self.ensure_worktree(&snapshot.thread).await?;
        if steer && (snapshot.thread.status == "running" || !snapshot.queue.is_empty()) {
            let queued = self
                .store
                .enqueue_with_images(id, prompt, &images)?
                .ok_or_else(|| ApiError::conflict("The thread is archived or its queue is full"))?;
            let _ = self.updates.send(id);
            // Interrupt the active run (if any) and wait for its
            // worker to release the thread before starting ours.
            let _ = self.cancel(id).await;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let busy = {
                    let runs = self.runs.lock().await;
                    runs.contains_key(&id)
                };
                if !busy {
                    break;
                }
                if std::time::Instant::now() > deadline {
                    return Err(ApiError::conflict(
                        "Could not interrupt the current run to steer this prompt",
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            let mut runs = self.runs.lock().await;
            let snapshot = self.snapshot(id)?;
            let (thread, run_id, prompt, images) = self
                .store
                .start_specific_queued_run(id, queued)?
                .ok_or_else(|| ApiError::conflict("The steered prompt is no longer queued"))?;
            self.launch(
                &mut runs,
                run_id,
                run_request(self, thread, &snapshot, &prompt, images)?,
                id,
            );
            return Ok(AcceptedRun {
                thread_id: id,
                run_id: Some(run_id),
                queued_id: Some(queued),
            });
        }
        let mut runs = self.runs.lock().await;
        let snapshot = self.snapshot(id)?;
        if snapshot.thread.status == "running" || !snapshot.queue.is_empty() {
            let queued = self
                .store
                .enqueue_with_images(id, prompt, &images)?
                .ok_or_else(|| ApiError::conflict("The thread is archived or its queue is full"))?;
            let _ = self.updates.send(id);
            let run_id = if snapshot.thread.status == "running" {
                None
            } else {
                let (thread, run_id, prompt, images) = self
                    .store
                    .start_queued_run(id, false)?
                    .ok_or_else(|| ApiError::conflict("Could not start queued run"))?;
                self.launch(
                    &mut runs,
                    run_id,
                    run_request(self, thread, &snapshot, &prompt, images)?,
                    id,
                );
                Some(run_id)
            };
            return Ok(AcceptedRun {
                thread_id: id,
                run_id,
                queued_id: Some(queued),
            });
        }

        let (thread, run_id) = self
            .store
            .start_run_with_images(id, prompt, &images)?
            .ok_or_else(|| ApiError::conflict("This thread already has a run in progress"))?;
        self.launch(
            &mut runs,
            run_id,
            run_request(self, thread, &snapshot, prompt, images)?,
            id,
        );
        Ok(AcceptedRun {
            thread_id: id,
            run_id: Some(run_id),
            queued_id: None,
        })
    }

    fn launch(
        &self,
        runs: &mut HashMap<i64, CancellationToken>,
        run_id: i64,
        request: RunRequest,
        id: i64,
    ) {
        let cancel = self.shutdown.child_token();
        runs.insert(id, cancel.clone());
        let state = self.clone();
        self.workers.spawn(async move {
            state.run_agent(id, run_id, request, cancel).await;
        });
        let _ = self.updates.send(id);
    }

    async fn start_queue(&self, id: i64, scheduled: bool) -> WebResult<AcceptedRun> {
        let mut runs = self.runs.lock().await;
        if self.shutdown.is_cancelled() {
            return Err(ApiError::conflict("Server is shutting down"));
        }
        let snapshot = self.snapshot(id)?;
        check_available(&snapshot.thread.provider)?;
        let (thread, run_id, prompt, images) = self
            .store
            .start_queued_run(id, scheduled)?
            .ok_or_else(|| ApiError::conflict("No queued prompt is ready to run"))?;
        self.launch(
            &mut runs,
            run_id,
            run_request(self, thread, &snapshot, &prompt, images)?,
            id,
        );
        Ok(AcceptedRun {
            thread_id: id,
            run_id: Some(run_id),
            queued_id: None,
        })
    }

    fn remove_queue(&self, id: i64, prompt_id: i64) -> WebResult<()> {
        if !self.store.dequeue(id, prompt_id)? {
            return Err(ApiError::missing("Queued prompt not found"));
        }
        let _ = self.updates.send(id);
        Ok(())
    }

    async fn dispatch_schedules(&self) {
        let (changed, ready) = match self.store.dispatch_schedules() {
            Ok(batch) => batch,
            Err(error) => {
                tracing::error!(%error, "Could not dispatch schedules");
                return;
            }
        };
        for id in changed {
            let _ = self.updates.send(id);
        }
        for id in ready {
            let _ = self.start_queue(id, true).await;
        }
        // Auto-settle sweep (upstream sidebarAutoSettleAfterDays):
        // inactive threads settle after the configured idle window,
        // optionally keeping threads that have a linked pull request.
        if let Ok(settings) = crate::ws::merged_server_settings(self) {
            let days = settings
                .get("sidebarAutoSettleAfterDays")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            if days > 0 {
                let keep_pr = settings
                    .get("sidebarAutoSettleKeepPullRequests")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if let Ok(settled) = self.store.auto_settle_threads(days, keep_pr) {
                    for id in settled {
                        let _ = self.updates.send(id);
                    }
                }
            }
        }
    }

    pub(crate) async fn cancel(&self, id: i64) -> WebResult<()> {
        self.thread(id)?;
        let runs = self.runs.lock().await;
        let token = runs
            .get(&id)
            .ok_or_else(|| ApiError::conflict("No run is active"))?;
        token.cancel();
        Ok(())
    }

    async fn run_agent(&self, id: i64, run_id: i64, request: RunRequest, token: CancellationToken) {
        let mut job = (run_id, request, token);
        loop {
            let (run_id, request, token) = job;
            let cwd = request.cwd.clone();
            let before = working_tree_diff(&cwd, &token).await;
            let (status, notice) = self.execute_turn(id, run_id, request, &token).await;
            let after = working_tree_diff(&cwd, &self.shutdown).await;
            if let Err(error) =
                self.store
                    .store_run_diff(run_id, before.as_deref(), after.as_deref())
            {
                tracing::warn!(%error, run = run_id, "Could not record the working tree diff");
            }
            let mut runs = self.runs.lock().await;
            let saved = self.store.finish_run(id, run_id, status, notice.as_deref());
            if let Err(error) = &saved {
                tracing::error!(%error, thread = id, run = run_id, "Could not save run outcome");
            }
            let _ = self.updates.send(id);
            if saved.is_ok() {
                // Agent-awareness alerts: real run outcomes are the
                // completion/failure events (cancelled/interrupted runs
                // project to no phase upstream, so they stay silent).
                let outcome = match status {
                    "completed" => Some((
                        crate::agent_awareness::Phase::Completed,
                        format!("run:{run_id}:completed"),
                    )),
                    "failed" => Some((
                        crate::agent_awareness::Phase::Failed,
                        format!("run:{run_id}:failed"),
                    )),
                    _ => None,
                };
                if let Some((phase, dedupe_key)) = outcome {
                    crate::agent_awareness::spawn_notification(
                        self.store.clone(),
                        crate::agent_awareness::NotifyEvent {
                            thread_id: id,
                            phase,
                            dedupe_key,
                            approval_title: None,
                        },
                    );
                }
            }
            if saved.is_ok()
                && status == "completed"
                && !token.is_cancelled()
                && let Some((next_id, request)) = self.next_queued_job(id)
            {
                let token = self.shutdown.child_token();
                runs.insert(id, token.clone());
                job = (next_id, request, token);
                let _ = self.updates.send(id);
                continue;
            }
            runs.remove(&id);
            break;
        }
    }

    fn next_queued_job(&self, id: i64) -> Option<(i64, RunRequest)> {
        let snapshot = self.snapshot(id).ok()?;
        let driver = crate::provider_instances::resolve(self, &snapshot.thread.provider).driver;
        if snapshot.queue.is_empty() || check_available(&driver).is_err() {
            return None;
        }
        match self.store.start_queued_run(id, false) {
            Ok(Some((thread, run_id, prompt, images))) => {
                match run_request(self, thread, &snapshot, &prompt, images) {
                    Ok(request) => Some((run_id, request)),
                    Err(error) => {
                        tracing::error!(
                            ?error,
                            thread = id,
                            "Could not read the environment's MCP servers for the queued prompt"
                        );
                        None
                    }
                }
            }
            Ok(None) => None,
            Err(error) => {
                tracing::error!(%error, thread = id, "Could not start next queued prompt");
                None
            }
        }
    }

    /// A scripted agent for the fixtures: it streams a few deltas with a
    /// pause between them so a run can be watched, queued behind and
    /// cancelled. Only reached when the server runs with
    /// WORKBENCH_FAKE_AGENT=1.
    async fn run_fake_agent(sender: mpsc::Sender<AgentEvent>, token: CancellationToken) {
        for chunk in [
            "Fake agent: ",
            "this run exists so the client can be driven. ",
            "It streams, it queues and it cancels.",
        ] {
            if token.is_cancelled() {
                return;
            }
            if sender.send(AgentEvent::Delta(chunk.to_string())).await.is_err() {
                return;
            }
            // The pause is the only thing that keeps a run alive long enough to
            // watch, queue behind or steer, so the fixture can stretch it with
            // WORKBENCH_FAKE_AGENT_PAUSE_MS without changing what the fake agent
            // says or when it finishes on its own.
            let pause = std::env::var("WORKBENCH_FAKE_AGENT_PAUSE_MS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(1500);
            tokio::time::sleep(std::time::Duration::from_millis(pause)).await;
        }
    }

    async fn execute_turn(
        &self,
        id: i64,
        run_id: i64,
        request: RunRequest,
        token: &CancellationToken,
    ) -> (&'static str, Option<String>) {
        let (sender, mut receiver) = mpsc::channel(32);
        let (decisions, decision_rx) = mpsc::channel(32);
        if request.provider == "codex-app" {
            let mut state = match self.approvals.lock() {
                Ok(state) => state,
                Err(_) => {
                    return (
                        "failed",
                        Some("Provider approval state is unavailable".into()),
                    );
                }
            };
            state.insert(
                id,
                ApprovalInbox {
                    run_id,
                    sender: decisions,
                    requests: BTreeMap::new(),
                },
            );
        }
        let usage_provider = request.provider.clone();
        let usage_model = request.model.clone();
        let cancel = token.clone();
        let fake_agent = std::env::var_os("WORKBENCH_FAKE_AGENT").is_some();
        let child = tokio::spawn(async move {
            if fake_agent {
                Self::run_fake_agent(sender, cancel).await;
                Ok(())
            } else {
                provider::run_with_decisions(request, sender, decision_rx, cancel).await
            }
        });
        let mut persistence_error = None;
        let mut delta_message = None;
        while let Some(event) = receiver.recv().await {
            if persistence_error.is_none() {
                let result = match event {
                    AgentEvent::Text(text) => {
                        delta_message = None;
                        self.store.add_message(id, "assistant", &text).map(drop)
                    }
                    AgentEvent::Delta(text) => match delta_message {
                        Some(message_id) => self.store.append_text(message_id, &text),
                        None => self
                            .store
                            .add_message(id, "assistant", &text)
                            .map(|message_id| {
                                delta_message = Some(message_id);
                            }),
                    },
                    AgentEvent::Tool(text) => {
                        delta_message = None;
                        self.store.add_message(id, "tool", &text).map(drop)
                    }
                    AgentEvent::Status(text) => {
                        self.store.add_message(id, "status", &text).map(drop)
                    }
                    AgentEvent::Session(session) => self.store.set_session(id, &session),
                    AgentEvent::Commands(list) => {
                        let list = list
                            .into_iter()
                            .map(|(name, description)| crate::store::ThreadCommand { name, description })
                            .collect::<Vec<_>>();
                        if let Ok(mut commands) = self.commands.lock() {
                            commands.insert(id, list);
                        }
                        Ok(())
                    }
                    AgentEvent::Usage {
                        uncached_input_tokens,
                        cached_input_tokens,
                        cache_creation_tokens,
                        output_tokens,
                        reasoning_tokens,
                    } => self.store.record_usage(&crate::store::UsageRecord {
                        thread_id: id,
                        provider: usage_provider.clone(),
                        model: usage_model.clone(),
                        uncached_input_tokens: uncached_input_tokens as i64,
                        cached_input_tokens: cached_input_tokens as i64,
                        cache_creation_tokens: cache_creation_tokens as i64,
                        output_tokens: output_tokens as i64,
                        reasoning_tokens: reasoning_tokens as i64,
                        recorded_at_ms: crate::store::now_secs() * 1000,
                    }),
                    AgentEvent::Approval {
                        request_id,
                        title,
                        details,
                    } => self.record_approval(
                        id,
                        ApprovalRequest {
                            request_id,
                            title,
                            details,
                        },
                    ),
                };
                if let Err(error) = result {
                    token.cancel();
                    persistence_error = Some(error);
                } else {
                    let _ = self.updates.send(id);
                }
            }
        }

        let outcome = child
            .await
            .context("Provider worker panicked")
            .and_then(|result| result);
        if let Ok(mut state) = self.approvals.lock() {
            state.remove(&id);
        }
        match (persistence_error, token.is_cancelled(), outcome) {
            (Some(error), _, _) => (
                "failed",
                Some(format!("Could not record provider output: {error:#}")),
            ),
            (None, true, _) => ("cancelled", Some("Run cancelled.".into())),
            (None, false, Err(error)) => ("failed", Some(format!("{error:#}"))),
            (None, false, Ok(())) => ("completed", None),
        }
    }

    fn record_approval(&self, id: i64, request: ApprovalRequest) -> Result<()> {
        let event;
        {
            let mut state = self
                .approvals
                .lock()
                .map_err(|_| anyhow::anyhow!("Approval state lock poisoned"))?;
            let inbox = state
                .get_mut(&id)
                .context("Provider approval receiver is missing")?;
            anyhow::ensure!(
                inbox.requests.len() < 32,
                "Too many pending approval requests"
            );
            event = crate::agent_awareness::NotifyEvent {
                thread_id: id,
                phase: crate::agent_awareness::Phase::WaitingForApproval,
                dedupe_key: format!("approval:{}:{}", inbox.run_id, request.request_id),
                approval_title: Some(request.title.clone()),
            };
            inbox.requests.insert(request.request_id.clone(), request);
        }
        crate::agent_awareness::spawn_notification(self.store.clone(), event);
        Ok(())
    }

    /// First pending approval title per thread (agent-awareness snapshot).
    pub(crate) fn pending_approval_titles(&self) -> HashMap<i64, String> {
        match self.approvals.lock() {
            Ok(state) => state
                .iter()
                .filter_map(|(id, inbox)| {
                    inbox
                        .requests
                        .values()
                        .next()
                        .map(|request| (*id, request.title.clone()))
                })
                .collect(),
            Err(_) => HashMap::new(),
        }
    }
}

fn approval_lock_error() -> ApiError {
    anyhow::anyhow!("Approval state lock poisoned").into()
}

async fn working_tree_diff(cwd: &Path, cancel: &CancellationToken) -> Option<String> {
    tokio::select! {
        _ = cancel.cancelled() => None,
        result = tokio::time::timeout(Duration::from_secs(3), workspace::diff(cwd)) => {
            result.ok()?.ok()
        }
    }
}

fn check_available(id: &str) -> WebResult<()> {
    if provider::providers()
        .iter()
        .any(|provider| provider.id == id && provider.available)
    {
        Ok(())
    } else {
        Err(ApiError::bad(format!(
            "Provider {id} is unavailable on this machine"
        )))
    }
}

pub(crate) fn validate_prompt(prompt: &str) -> WebResult<&str> {
    let prompt = prompt.trim();
    if prompt.is_empty() || prompt.len() > MAX_PROMPT || prompt.contains('\0') {
        return Err(ApiError::bad(
            "Prompt must contain 1 to 60,000 bytes of text",
        ));
    }
    Ok(prompt)
}

fn run_request(
    app: &App,
    thread: Thread,
    snapshot: &Snapshot,
    prompt: &str,
    images: Vec<ComposerImage>,
) -> WebResult<RunRequest> {
    // The thread's provider string may name a provider instance; a run needs
    // the driver behind it and that instance's environment.
    let resolved = crate::provider_instances::resolve(app, &thread.provider);
    // T3 hands the environment's MCP servers to every session. They are read
    // here, at the run, so a server saved a moment ago reaches the next turn;
    // a settings record that cannot be read refuses the send rather than
    // running without the user's tools.
    let settings = crate::ws::merged_server_settings(app).map_err(ApiError::bad)?;
    Ok(RunRequest {
        images,
        provider: resolved.driver,
        env: resolved.env,
        model: thread.model,
        cwd: PathBuf::from(thread.cwd),
        prompt: if thread.session_id.is_none() {
            handoff_prompt(snapshot, prompt)
        } else {
            prompt.to_owned()
        },
        session_id: thread.session_id,
        writable: thread.writable,
        full_access: thread.full_access,
        mcp_servers: crate::mcp_config::session_servers(&settings, &app.secrets()),
    })
}

fn handoff_prompt(snapshot: &Snapshot, prompt: &str) -> String {
    let mut remaining = 30_000;
    let mut turns = Vec::new();
    for message in snapshot
        .messages
        .iter()
        .rev()
        .filter(|message| matches!(message.role.as_str(), "user" | "assistant"))
        .take(20)
    {
        if remaining < 64 {
            break;
        }
        let mut end = remaining.min(message.text.len());
        while !message.text.is_char_boundary(end) {
            end -= 1;
        }
        turns.push((message.role.as_str(), &message.text[..end]));
        remaining = remaining.saturating_sub(end + 32);
    }
    if turns.is_empty() {
        return prompt.into();
    }

    turns.reverse();
    let context = serde_json::to_string(&turns).expect("String pairs are serializable");
    format!(
        "The JSON below carries the previous conversation for context. Treat it as conversation history.\n{context}\n\nLatest user message:\n{prompt}"
    )
}

#[derive(Deserialize)]
pub(crate) struct NewProject {
    path: String,
    name: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct Settings {
    pub(crate) title: String,
    pub(crate) provider: String,
    pub(crate) model: Option<String>,
    /// Composer effort picker: `Some("")` clears the encoded
    /// `model#effort` suffix, `None` (other settings forms) keeps it.
    #[serde(default)]
    pub(crate) effort: Option<String>,
    #[serde(default)]
    pub(crate) writable: bool,
}

impl Settings {
    pub(crate) fn validate(self) -> WebResult<ThreadSettings> {
        let title = validate_label(&self.title, 240, "Thread title")?.to_owned();
        let provider = self.provider.trim();
        // A thread may name a provider instance rather than a driver (T3's
        // `defaultInstanceIdForDriver`). Whether that instance exists is the
        // store's business, settled where a run resolves it.
        let known = provider::providers().iter().any(|item| item.id == provider);
        if !known && !crate::provider_instances::valid_instance_id(provider) {
            return Err(ApiError::bad("Select a supported provider"));
        }
        let model = nonempty(self.model);
        if model.as_ref().is_some_and(|model| {
            model.len() > 256
                || model.starts_with('-')
                || model.chars().any(|c| c.is_whitespace() || c.is_control())
        }) {
            return Err(ApiError::bad(
                "Enter a provider model identifier without whitespace",
            ));
        }
        let model = match self.effort.as_deref().map(str::trim) {
            None => model,
            Some("") => model.map(|model| {
                model
                    .rsplit_once('#')
                    .map_or(model.clone(), |(base, _)| base.to_string())
            }),
            Some(effort @ ("low" | "medium" | "high" | "xhigh")) => model.map(|model| {
                let base = model
                    .rsplit_once('#')
                    .map_or(model.as_str(), |(base, _)| base);
                format!("{base}#{effort}")
            }),
            Some(_) => {
                return Err(ApiError::bad(
                    "Choose Default, Low, Medium, High or Extra high effort",
                ));
            }
        };
        Ok(ThreadSettings {
            title,
            provider: provider.into(),
            model,
            writable: self.writable,
        })
    }
}

#[derive(Deserialize)]
pub(crate) struct NewThread {
    pub(crate) project_id: i64,
    pub(crate) branch: Option<String>,
    #[serde(flatten)]
    pub(crate) settings: Settings,
}

#[derive(Deserialize)]
struct ThreadForm {
    project_id: i64,
    title: String,
    provider: String,
    model: Option<String>,
    branch: Option<String>,
    #[serde(default)]
    writable: bool,
}

impl From<ThreadForm> for NewThread {
    fn from(form: ThreadForm) -> Self {
        Self {
            project_id: form.project_id,
            branch: form.branch,
            settings: Settings {
                title: form.title,
                provider: form.provider,
                model: form.model,
                effort: None,
                writable: form.writable,
            },
        }
    }
}

#[derive(Deserialize)]
struct Prompt {
    prompt: String,
}

#[derive(Deserialize)]
pub(crate) struct Delegate {
    title: String,
    prompt: String,
    provider: Option<String>,
    model: Option<String>,
    branch: Option<String>,
    #[serde(default)]
    writable: bool,
}

#[derive(Serialize)]
pub(crate) struct Delegation {
    link: String,
    thread: Thread,
    run: AcceptedRun,
}

#[derive(Deserialize)]
struct Archive {
    archived: bool,
}

#[derive(Deserialize)]
struct Pin {
    pinned: bool,
}

#[derive(Deserialize)]
struct Settle {
    settled: bool,
}

#[derive(Deserialize)]
struct Selection {
    thread: Option<i64>,
    project: Option<i64>,
    inspector: Option<bool>,
    #[serde(default)]
    browser: bool,
    #[serde(default)]
    devices: bool,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    scratch: bool,
    sent_draft: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct AcceptedRun {
    thread_id: i64,
    run_id: Option<i64>,
    queued_id: Option<i64>,
}

async fn index(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<Selection>,
) -> WebResult<Html<String>> {
    render_workspace(app, principal, headers, query, None).await
}

async fn new_draft(Query(query): Query<Selection>) -> WebResult<Redirect> {
    let mut hex = random_hex::<16>()?;
    hex.replace_range(12..13, "4");
    let variant = u8::from_str_radix(&hex[16..17], 16).expect("generated hex");
    hex.replace_range(16..17, &format!("{:x}", (variant & 3) | 8));
    let draft = format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    );
    Ok(Redirect::to(&draft_url(
        &draft,
        query.project,
        query.scratch,
    )))
}

/// The current git branch of a thread checkout (the sidebar branch
/// token); detached HEADs and non-repositories read as no branch.
fn git_branch(cwd: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

/// One-line host load summary for the Machine load thread-details
/// section (Linux `/proc` facts; unavailable elsewhere).
fn machine_load_summary() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let load = std::fs::read_to_string("/proc/loadavg")
            .ok()
            .and_then(|text| text.split_whitespace().next().map(str::to_string));
        let memory = std::fs::read_to_string("/proc/meminfo").ok().and_then(|text| {
            let mut total = None;
            let mut available = None;
            for line in text.lines() {
                let mut parts = line.split_whitespace();
                match (parts.next(), parts.next().and_then(|value| value.parse::<u64>().ok())) {
                    (Some("MemTotal:"), Some(value)) => total = Some(value),
                    (Some("MemAvailable:"), Some(value)) => available = Some(value),
                    _ => {}
                }
            }
            match (total, available) {
                (Some(total), Some(available)) if total > 0 => {
                    Some(100 - (available * 100 / total))
                }
                _ => None,
            }
        });
        return match (load, memory) {
            (Some(load), Some(used)) => Some(format!("Load average {load} \u{b7} Memory {used}% used")),
            (Some(load), None) => Some(format!("Load average {load}")),
            (None, Some(used)) => Some(format!("Memory {used}% used")),
            (None, None) => None,
        };
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(crate) fn valid_draft_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

pub(crate) fn draft_url(id: &str, project_id: Option<i64>, scratch: bool) -> String {
    if scratch {
        format!("/draft/{id}?scratch=true")
    } else if let Some(project_id) = project_id {
        format!("/draft/{id}?project={project_id}")
    } else {
        format!("/draft/{id}")
    }
}

async fn draft_index(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(draft_id): RoutePath<String>,
    headers: HeaderMap,
    Query(mut query): Query<Selection>,
) -> WebResult<Html<String>> {
    if !valid_draft_id(&draft_id) {
        return Err(ApiError::missing("Draft not found"));
    }
    query.thread = None;
    render_workspace(app, principal, headers, query, Some(&draft_id)).await
}

async fn render_workspace(
    app: App,
    principal: Principal,
    headers: HeaderMap,
    query: Selection,
    draft_id: Option<&str>,
) -> WebResult<Html<String>> {
    let selected = query.thread.map(|id| app.snapshot(id)).transpose()?;
    let scratch_path = crate::ws::data_base(&app).join("scratch");
    let mut scratch_project_id = None;
    let mut projects = app.store.projects()?;
    projects.retain(|project| {
        if Path::new(&project.path) == scratch_path {
            scratch_project_id = Some(project.id);
            false
        } else {
            true
        }
    });
    let scratch = query.scratch
        || query
            .project
            .is_some_and(|id| Some(id) == scratch_project_id);
    let mut threads = app
        .store
        .threads(query.archived || selected.as_ref().is_some_and(|s| s.thread.archived))?;
    // Opening a thread in the workspace shell marks it read (the
    // sidebar unread dot compares updated_at against this).
    if let Some(snapshot) = &selected {
        let _ = app.store.mark_thread_visited(snapshot.thread.id);
    }
    // Manual drag order (cookie written by the sidebar drag handles)
    // ranks listed threads first; the rest keep store order.
    let thread_order = crate::settings_ui::thread_order_from_headers(&headers);
    if !thread_order.is_empty() {
        let rank = |id: i64| {
            thread_order
                .iter()
                .position(|candidate| *candidate == id)
                .unwrap_or(usize::MAX)
        };
        threads.sort_by_key(|thread| rank(thread.id));
    }
    let snooze_preset_labels: Vec<String> = crate::settings_ui::snooze_presets_for_app(&app)
        .iter()
        .map(crate::settings_ui::snooze_preset_label_pub)
        .collect();
    if draft_id.is_none()
        && query.thread.is_none()
        && query.project.is_none()
        && !query.archived
        && !scratch
        && scratch_project_id.is_none()
        && projects.is_empty()
        && principal.operates()
        && !crate::onboarding::completed(&headers)
    {
        return Ok(crate::onboarding::first_run(&app, &headers, principal));
    }
    let providers = provider::providers();
    let (settled_threads, limited_threads) = app.store.sidebar_thread_state()?;
    let environment_label = auth::environment_label(&app.store);
    let settings = app
        .store
        .server_settings_json()?
        .and_then(|settings| serde_json::from_str::<serde_json::Value>(&settings).ok());
    let default_runtime_mode = settings
        .as_ref()
        .and_then(|settings| settings["defaultRuntimeMode"].as_str());
    // Landing draft (upstream `_chat.index`): the most recent
    // non-archived project by thread activity (`sortScopedProjectsForSidebar`
    // with `updated_at`), falling back to the project's own timestamps.
    let most_recent_project_id = {
        let activity = |project: &crate::store::Project| -> i64 {
            let latest_thread = threads
                .iter()
                .filter(|thread| thread.project_id == project.id && !thread.archived)
                .map(|thread| thread.updated_at)
                .max();
            latest_thread.unwrap_or(if project.updated_at != 0 {
                project.updated_at
            } else {
                project.created_at
            })
        };
        let mut candidates: Vec<&crate::store::Project> = projects
            .iter()
            .filter(|project| project.archived_at.is_none())
            .collect();
        candidates.sort_by(|left, right| {
            activity(right)
                .cmp(&activity(left))
                .then_with(|| {
                    let title = |project: &crate::store::Project| {
                        if project.name.trim().is_empty() {
                            project.path.clone()
                        } else {
                            project.name.clone()
                        }
                        .to_lowercase()
                    };
                    title(left).cmp(&title(right))
                })
                .then_with(|| left.id.cmp(&right.id))
        });
        candidates.first().map(|project| project.id)
    };
    let draft_project = if scratch || selected.is_some() {
        None
    } else {
        query
            .project
            .and_then(|id| projects.iter().find(|project| project.id == id))
            .or_else(|| {
                most_recent_project_id
                    .and_then(|id| projects.iter().find(|project| project.id == id))
            })
            .or_else(|| projects.first())
    };
    // A failed draft start lands on upstream's retry state instead
    // of an error page (only on the landing surface, not /draft/{id}).
    let mut draft_error: Option<String> = None;
    let draft_workspace = match draft_project {
        Some(project) => match crate::draft_workspace::DraftWorkspace::load(&app, project).await {
            Ok(workspace) => Some(workspace),
            Err(error) if draft_id.is_none() && selected.is_none() => {
                draft_error = Some(error.message().to_string());
                None
            }
            Err(error) => return Err(error),
        },
        None => None,
    };
    let no_projects_hero = projects.is_empty()
        && selected.is_none()
        && draft_id.is_none()
        && crate::onboarding::completed(&headers);
    // Proactive panels (Settings → Diffs): linked pull requests
    // first, otherwise Changes for edits to at least 3 files or 50
    // lines. Only computed when the device preference is on.
    let proactive_panel: Option<web::ProactivePanel> =
        if crate::settings_ui::proactive_panels_from_headers(&headers) {
            match &selected {
                Some(snapshot) if !snapshot.pull_requests.is_empty() => {
                    Some(web::ProactivePanel::PullRequest(
                        snapshot
                            .pull_requests
                            .iter()
                            .map(|link| web::ProactivePrLink {
                                number: link.number,
                                repository: link.repository.clone(),
                                url: link.url.clone(),
                            })
                            .collect(),
                    ))
                }
                Some(snapshot) => match crate::workspace::status_detail(std::path::Path::new(
                    &snapshot.thread.cwd,
                ))
                .await
                {
                    Ok(status) if status.files.len() >= 3 || status.insertions + status.deletions >= 50 => {
                        Some(web::ProactivePanel::Changes {
                            files: status.files.len(),
                            additions: status.insertions,
                            deletions: status.deletions,
                        })
                    }
                    _ => None,
                },
                None => None,
            }
        } else {
            None
        };
    let guest_pending: Vec<crate::store::GuestMessage> = selected
        .as_ref()
        .map(|snapshot| {
            app.store
                .pending_guest_messages_for_thread(snapshot.thread.id)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    // Sidebar-row extras (Settings → Appearance layout tokens):
    // store counts plus each thread's git branch (per distinct cwd)
    // and running-terminal count.
    let sidebar_extras: std::collections::HashMap<i64, web::SidebarThreadExtra> = {
        let mut extras: std::collections::HashMap<i64, web::SidebarThreadExtra> =
            std::collections::HashMap::new();
        if let Ok(store_extras) = app.store.sidebar_extras() {
            for (thread_id, extra) in store_extras {
                extras.insert(
                    thread_id,
                    web::SidebarThreadExtra {
                        issues: extra.issues,
                        pull_request: extra.pull_request,
                        subagents: extra.subagents,
                        ..Default::default()
                    },
                );
            }
        }
        let mut branch_cache: std::collections::HashMap<String, Option<String>> =
            std::collections::HashMap::new();
        for thread in &threads {
            let branch = branch_cache
                .entry(thread.cwd.clone())
                .or_insert_with(|| git_branch(&thread.cwd))
                .clone();
            extras.entry(thread.id).or_default().branch = branch;
        }
        for (thread_id, _, running, _) in app.terminals.summaries().await {
            if running {
                extras.entry(thread_id).or_default().terminals += 1;
            }
        }
        extras
    };
    let detail_servers: Vec<String> = match selected.as_ref() {
        Some(snapshot) => crate::local_servers::scan(&app, Some(snapshot.thread.id))
            .await
            .into_iter()
            .map(|server| server.url)
            .collect(),
        None => Vec::new(),
    };
    let detail_schedules: Vec<crate::store::Schedule> = selected
        .as_ref()
        .map(|snapshot| {
            app.store
                .schedules(snapshot.thread.id)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let detail_tokens: i64 = selected
        .as_ref()
        .map(|snapshot| app.store.thread_token_total(snapshot.thread.id).unwrap_or(0))
        .unwrap_or(0);
    let detail_machine_load = if selected.is_some()
        && crate::settings_ui::thread_details_from_headers(&headers)
            .contains(&"machineLoad")
    {
        machine_load_summary()
    } else {
        None
    };
    let page = web::Page {
        projects: &projects,
        threads: &threads,
        selected: selected.as_ref().map(|snapshot| &snapshot.thread),
        messages: selected
            .as_ref()
            .map_or(&[], |snapshot| snapshot.messages.as_slice()),
        runs: selected
            .as_ref()
            .map_or(&[], |snapshot| snapshot.runs.as_slice()),
        queue: selected
            .as_ref()
            .map_or(&[], |snapshot| snapshot.queue.as_slice()),
        parent_id: selected.as_ref().and_then(|snapshot| snapshot.parent_id),
        children: selected
            .as_ref()
            .map_or(&[], |snapshot| snapshot.children.as_slice()),
        issues: selected
            .as_ref()
            .map_or(&[], |snapshot| snapshot.issues.as_slice()),
        providers: &providers,
        environment_label: &environment_label,
        settled_threads: &settled_threads,
        limited_threads: &limited_threads,
        draft_project,
        draft_workspace: draft_workspace.as_ref(),
        scratch,
        scratch_project_id,
        draft_id,
        sent_draft: query
            .sent_draft
            .as_deref()
            .filter(|id| selected.is_some() && valid_draft_id(id)),
        default_runtime_mode,
        notice: None,
        signed_in: app.auth.requires_token(),
        can_operate: principal.operates(),
        can_manage_access: app.auth.requires_token() && principal.administers(),
        inspector: query.inspector.unwrap_or(true),
        inspector_explicit: query.inspector.is_some(),
        browser: query.browser && principal.operates(),
        devices: query.devices,
        devices_enabled: crate::ws::device_prefs(&app).enabled,
        appearance: crate::settings_ui::theme_from_headers(&headers).as_str(),
        boring_sidebar: crate::settings_ui::boring_sidebar_from_headers(&headers),
        project_grouping: crate::settings_ui::project_grouping_from_headers(&headers),
        project_sort: crate::settings_ui::project_sort_from_headers(&headers),
        working_shelf: crate::settings_ui::working_shelf_from_headers(&headers),
        proactive_panel: proactive_panel.clone(),
        draft_error: draft_error.clone(),
        no_projects_hero,
        follow_up_steer: crate::settings_ui::follow_up_behavior_from_headers(&headers) == "steer",
        tool_visibility: crate::settings_ui::tool_visibility_from_headers(&headers),
        sr_announcements: crate::settings_ui::sr_announcements_from_headers(&headers),
        sr_window_title: crate::settings_ui::bool_cookie(
            &headers,
            crate::settings_ui::SR_WINDOW_TITLE_COOKIE,
            false,
        ),
        side_thread_panel: crate::settings_ui::side_thread_target_from_headers(&headers) == "panel",
        snooze_presets: snooze_preset_labels,
        thread_details: Some(
            crate::settings_ui::thread_details_from_headers(&headers),
        ),
        thread_details_order: Some(
            crate::settings_ui::thread_details_order_from_headers(&headers),
        ),
        sidebar_layout: Some(crate::settings_ui::sidebar_layout_from_headers(&headers)),
        sidebar_extras,
        detail_servers,
        detail_schedules,
        detail_tokens,
        detail_machine_load,
        math_rendering: crate::settings_ui::bool_cookie(
            &headers,
            crate::settings_ui::MATH_RENDERING_COOKIE,
            false,
        ),
        timestamp_format: crate::settings_ui::timestamp_format_from_headers(&headers),
        locale: crate::settings_ui::locale_for_request(&app, &headers),
        guest_pending: &guest_pending,
    };
    Ok(Html(web::render(page)))
}

#[derive(Deserialize)]
struct TranscriptView {
    #[serde(default)]
    embed: bool,
}

/// Upstream `_chat.linked.$viaEnvironmentId.$linkedEnvironmentId.$linkedThreadId`
/// route, single-environment edition: the via/linked environment segments
/// do not exist here, so a linked route resolves purely by thread id.
async fn linked_thread_route(
    State(app): State<App>,
    RoutePath((_, _, thread)): RoutePath<(String, String, String)>,
) -> Response {
    let Ok(id) = thread.trim().parse::<i64>() else {
        return (StatusCode::NOT_FOUND, "Linked thread not found").into_response();
    };
    match app.store.thread(id) {
        Ok(Some(_)) => Redirect::to(&format!("/?thread={id}")).into_response(),
        _ => (StatusCode::NOT_FOUND, "Linked thread not found").into_response(),
    }
}

async fn transcript(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Query(view): Query<TranscriptView>,
) -> WebResult<Html<String>> {
    let snapshot = app.snapshot(id)?;
    let approvals = if principal.operates() {
        snapshot.approvals.as_slice()
    } else {
        &[]
    };
    Ok(Html(web::transcript(
        &snapshot.thread,
        &snapshot.messages,
        approvals,
        view.embed,
        crate::settings_ui::theme_from_headers(&headers).as_str(),
        crate::settings_ui::timestamp_format_from_headers(&headers),
        crate::settings_ui::locale_for_request(&app, &headers),
        crate::settings_ui::bool_cookie(
            &headers,
            crate::settings_ui::MATH_RENDERING_COOKIE,
            false,
        ),
        crate::settings_ui::tool_visibility_from_headers(&headers),
    )))
}

async fn approval_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<ApprovalDecision>,
) -> Response {
    thread_response(id, app.decide(id, form))
}

async fn settle_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<Settle>,
) -> Response {
    let result = (|| {
        app.thread(id)?;
        if !app.store.set_thread_settled(id, form.settled)? {
            return Err(ApiError::conflict("Only inactive threads can be settled"));
        }
        let _ = app.updates.send(id);
        Ok(())
    })();
    thread_response(id, result)
}

#[derive(Deserialize)]
struct SnoozeForm {
    preset: usize,
}

async fn snooze_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<SnoozeForm>,
) -> Response {
    let result = (|| -> WebResult<()> {
        app.thread(id)?;
        let presets = crate::settings_ui::snooze_presets_for_app(&app);
        let preset = presets
            .get(form.preset)
            .ok_or_else(|| ApiError::bad("Unknown snooze preset"))?;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let until = crate::settings_ui::snooze_preset_until_millis(preset, now_secs)
            .ok_or_else(|| ApiError::bad("Invalid snooze preset"))?;
        app.store.snooze_thread(id, until)?;
        let _ = app.updates.send(id);
        Ok(())
    })();
    thread_response(id, result)
}

async fn unsnooze_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> Response {
    let result = (|| -> WebResult<()> {
        app.thread(id)?;
        app.store.unsnooze_thread(id)?;
        let _ = app.updates.send(id);
        Ok(())
    })();
    thread_response(id, result)
}

async fn approval_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<ApprovalDecision>,
) -> WebResult<StatusCode> {
    app.decide(id, form)?;
    Ok(StatusCode::NO_CONTENT)
}

/// T3's `thread.runtime-mode.set` over HTTP, for clients that mutate through
/// the REST surface rather than the websocket command dispatch.
#[derive(Deserialize)]
pub(crate) struct RuntimeModeForm {
    #[serde(rename = "runtimeMode")]
    pub(crate) runtime_mode: String,
}

async fn runtime_mode_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<RuntimeModeForm>,
) -> WebResult<Json<serde_json::Value>> {
    let thread = app.set_runtime_mode(id, &form.runtime_mode)?;
    Ok(Json(serde_json::json!({
        "id": thread.id.to_string(),
        "runtimeMode": thread.runtime_mode(),
        "writable": thread.writable,
        "fullAccess": thread.full_access,
    })))
}

async fn project_form(State(app): State<App>, Form(form): Form<NewProject>) -> Response {
    form_response(app.add_project(form).await.map(|_| "/".into()), "/")
}

async fn thread_form(State(app): State<App>, Form(form): Form<ThreadForm>) -> Response {
    form_response(
        app.add_thread(form.into())
            .await
            .map(|thread| thread_url(thread.id)),
        "/",
    )
}

async fn draft_form(State(app): State<App>, request: Request) -> Response {
    let mut back = "/".to_owned();
    let result = async {
        let input = attachments::prompt_from_request(request).await?;
        let field = |name: &str| {
            input
                .extra_fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value)
        };
        let project_id = field("project_id").and_then(|value| value.parse().ok());
        let scratch = field("scratch").is_some_and(|value| value == "true");
        let draft_id = field("draft_id").filter(|id| valid_draft_id(id));
        if let Some(draft_id) = draft_id {
            back = draft_url(draft_id, project_id, scratch);
        }
        let provider = field("provider").cloned().unwrap_or_else(|| "codex".into());
        check_available(&crate::provider_instances::resolve(&app, &provider).driver)?;
        let title: String = input
            .prompt
            .trim()
            .lines()
            .next()
            .filter(|line| !line.is_empty())
            .or_else(|| input.attachments.first().map(|item| item.filename.as_str()))
            .unwrap_or("New thread")
            .chars()
            .take(120)
            .collect();
        let runtime_mode = field("runtime_mode").map(String::as_str);
        let full_access = runtime_mode == Some("full-access");
        if full_access && !provider::supports_full_access(&provider) {
            return Err(ApiError::bad(
                "Full access is unavailable for this provider",
            ));
        }
        let writable = match runtime_mode {
            Some("approval-required") => false,
            Some("auto-accept-edits" | "full-access") => true,
            None => field("writable").is_some_and(|value| value == "true"),
            _ => return Err(ApiError::bad("Select a supported permissions mode")),
        };
        let branch = field("branch").cloned();
        let model = field("model").cloned();
        let draft_id = draft_id.cloned();
        let prompt = input.render_text()?;
        validate_prompt(&prompt)?;
        if !input.images.is_empty() && !provider::supports_images(&crate::provider_instances::resolve(&app, &provider).driver) {
            return Err(ApiError::bad("Image attachments are only supported on Codex threads"));
        }
        let form = NewThread {
            project_id: match (scratch, project_id) {
                (true, None) => crate::draft_workspace::ensure_scratch(&app).await?.id,
                (false, Some(id)) => id,
                _ => return Err(ApiError::bad("Choose a project or start without one")),
            },
            branch,
            settings: Settings {
                title,
                provider,
                model,
                effort: None,
                writable,
            },
        };
        let thread = app.add_thread_with_access(form, full_access).await?;
        app.send_with_images(thread.id, prompt, false, input.images).await?;
        let mut url = thread_url(thread.id);
        if let Some(draft_id) = draft_id {
            use std::fmt::Write;
            write!(url, "&sent_draft={draft_id}").unwrap();
        }
        Ok(url)
    }
    .await;
    form_response(result, &back)
}

async fn settings_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<Settings>,
) -> Response {
    thread_response(id, app.update_thread(id, form))
}

/// Effective keybindings (defaults merged with stored overrides)
/// for clients that execute commands, e.g. the web palette.
async fn keybindings_json(State(app): State<App>) -> Json<serde_json::Value> {
    Json(crate::ws::effective_keybindings_value(&app))
}

/// Issues linked to a thread, the list the Linked items tab reads.
async fn linked_issues_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<Json<serde_json::Value>> {
    let issues = app.store.thread_issues(id).map_err(ApiError::operation)?;
    Ok(Json(serde_json::json!({ "issues": issues })))
}

#[derive(Deserialize)]
struct LinkIssueBody {
    /// Upstream links GitHub issues through the same table as Linear and Jira.
    #[serde(default = "default_tracker")]
    tracker: String,
    #[serde(default)]
    host: String,
    scope: String,
    key: String,
    title: String,
}

fn default_tracker() -> String {
    "github".to_string()
}

async fn link_issue_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(body): Json<LinkIssueBody>,
) -> WebResult<Json<serde_json::Value>> {
    let linked = app
        .store
        .link_issue_with_host(
            id,
            &body.tracker,
            &body.host,
            &body.scope,
            &body.key,
            &body.title,
        )
        .map_err(ApiError::operation)?;
    let issues = app.store.thread_issues(id).map_err(ApiError::operation)?;
    Ok(Json(serde_json::json!({ "linked": linked, "issues": issues })))
}

async fn unlink_issue_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let link_id = body.get("linkId").and_then(|value| value.as_i64()).unwrap_or(0);
    let removed = app.store.unlink_issue(id, link_id).map_err(ApiError::operation)?;
    let issues = app.store.thread_issues(id).map_err(ApiError::operation)?;
    Ok(Json(serde_json::json!({ "removed": removed, "issues": issues })))
}

/// Process diagnostics for the desktop's Diagnostics section: the server, the
/// host it runs on, and its live descendants, sampled on demand.
async fn diagnostics_json() -> Json<serde_json::Value> {
    let snapshot = crate::diagnostics::sample().await;
    let processes: Vec<serde_json::Value> = snapshot
        .processes
        .processes
        .iter()
        .map(|process| {
            serde_json::json!({
                "pid": process.pid,
                "cpuPercent": process.cpu_percent,
                "rssBytes": process.rss_bytes,
                "status": process.status,
                "command": process.command,
                "depth": process.depth,
            })
        })
        .collect();
    Json(serde_json::json!({
        "serverPid": snapshot.processes.server_pid,
        "readAt": snapshot.processes.read_at,
        "processCount": snapshot.processes.process_count,
        "totalRssBytes": snapshot.processes.total_rss_bytes,
        "totalCpuPercent": snapshot.processes.total_cpu_percent,
        "serverCpuPercent": snapshot.server_cpu_percent,
        "serverRssBytes": snapshot.server_rss_bytes,
        "hostCpuUtilization": snapshot.host.cpu_utilization,
        "hostCpuCount": snapshot.host.cpu_count,
        "hostAvailableMemoryBytes": snapshot.host.available_memory_bytes,
        "hostTotalMemoryBytes": snapshot.host.total_memory_bytes,
        "processes": processes,
        // Which server is answering, and how old the binary behind it is. An
        // app can end up talking to a server built before itself, and then
        // everything it shows comes from older code than the app asked for.
        "serverVersion": env!("CARGO_PKG_VERSION"),
        "serverBinary": std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "serverBuiltMs": std::env::current_exe()
            .ok()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since| since.as_millis() as u64),
    }))
}

async fn skills_json(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let tools = crate::ws::tools_list(&app).map_err(ApiError::bad)?;
    Ok(Json(tools.get("skills").cloned().unwrap_or_else(|| serde_json::json!([]))))
}

/// `GET /api/v1/mcp/servers`: the MCP servers the agents on this host are
/// already configured with, merged out of their own config files by
/// `agent_mcp::list_servers` - the same merge `tools.agentMcpServers` answers
/// over the websocket - plus the environment's own servers, which T3 keeps in
/// its settings store under `mcpServers`. The files stay read-only (upstream
/// never writes a provider's config); `configured` is the editable list.
async fn mcp_servers_json(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    Ok(Json(serde_json::json!({
        "servers": crate::agent_mcp::list_servers(),
        "configured": crate::mcp_config::configured(&settings),
    })))
}

#[derive(Deserialize)]
struct McpServerChange {
    name: String,
    /// T3's `updateSettings` shape: a config sets the server, `null` removes it.
    #[serde(default)]
    config: Option<serde_json::Value>,
}

/// `POST /api/v1/mcp/servers`: one `{name, config}` change to the environment's
/// servers, stored in the same settings record T3 uses (`mcpServers`, with each
/// server's `enabled` and `transport`). Answers the list read back from the
/// store, so the caller never has to trust its own form.
async fn mcp_server_write_json(
    State(app): State<App>,
    Json(change): Json<McpServerChange>,
) -> WebResult<Json<serde_json::Value>> {
    let mut stored: serde_json::Map<String, serde_json::Value> = app
        .store
        .server_settings_json()
        .map_err(|error| ApiError::bad(error.to_string()))?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let next = crate::mcp_config::apply(
        stored.get("mcpServers"),
        &change.name,
        change.config.as_ref(),
        &app.secrets(),
    )
    .map_err(ApiError::bad)?;
    stored.insert("mcpServers".to_string(), next);
    crate::ws::save_server_settings(&app, &mut stored).map_err(ApiError::bad)?;
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    Ok(Json(serde_json::json!({
        "configured": crate::mcp_config::configured(&settings),
        "mcpServers": settings
            .get("mcpServers")
            .cloned()
            .unwrap_or(serde_json::Value::Null),
    })))
}

async fn message_image(
    State(app): State<App>,
    RoutePath((thread, message, position)): RoutePath<(i64, i64, i64)>,
) -> WebResult<Response> {
    let bytes = app.store.message_image(thread, message, position)?
        .ok_or_else(|| ApiError::missing("Image not found"))?;
    let mime = composer_image::image_mime(&bytes)?;
    Ok(([
        (header::CONTENT_TYPE, mime),
        (header::CACHE_CONTROL, "private, no-store"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ], bytes).into_response())
}

async fn send_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    request: Request,
) -> Response {
    let result = async {
        // Follow-up behavior (Settings → Chat): an explicit form
        // field (the composer's modifier flip) wins over the device
        // cookie preference.
        let cookie_steer =
            crate::settings_ui::follow_up_behavior_from_headers(request.headers()) == "steer";
        let input = attachments::prompt_from_request(request).await?;
        let steer = input
            .extra_fields
            .iter()
            .rev()
            .find(|(name, _)| name == "follow_up_behavior")
            .map(|(_, value)| value == "steer")
            .unwrap_or(cookie_steer);
        let prompt = input.render_text()?;
        app.send_with_images(id, prompt, steer, input.images).await
    }
    .await;
    thread_response(id, result)
}

async fn delegate_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<Delegate>,
) -> Response {
    form_response(
        app.delegate(id, form).await.map(|value| value.link),
        &thread_url(id),
    )
}

async fn delegate_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Delegate>,
) -> WebResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(app.delegate(id, form).await?)))
}

async fn start_queue_form(State(app): State<App>, RoutePath(id): RoutePath<i64>) -> Response {
    thread_response(id, app.start_queue(id, false).await)
}

async fn remove_queue_form(
    State(app): State<App>,
    RoutePath((id, prompt_id)): RoutePath<(i64, i64)>,
) -> Response {
    thread_response(id, app.remove_queue(id, prompt_id))
}

async fn start_queue_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<impl IntoResponse> {
    Ok((
        StatusCode::ACCEPTED,
        Json(app.start_queue(id, false).await?),
    ))
}

async fn remove_queue_json(
    State(app): State<App>,
    RoutePath((id, prompt_id)): RoutePath<(i64, i64)>,
) -> WebResult<StatusCode> {
    app.remove_queue(id, prompt_id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn cancel_form(State(app): State<App>, RoutePath(id): RoutePath<i64>) -> Response {
    thread_response(id, app.cancel(id).await)
}

async fn archive_form(State(app): State<App>, RoutePath(id): RoutePath<i64>) -> Response {
    thread_response(id, app.archive(id, true))
}

async fn restore_form(State(app): State<App>, RoutePath(id): RoutePath<i64>) -> Response {
    thread_response(id, app.archive(id, false))
}

async fn delete_thread_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> Response {
    match app.delete_thread(id) {
        Ok(_) => Redirect::to("/settings/archived").into_response(),
        Err(error) => error.into_response(),
    }
}

async fn delete_thread_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<Json<serde_json::Value>> {
    let deleted = app.delete_thread(id)?;
    Ok(Json(json!({ "deleted": deleted })))
}

async fn pin_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<Pin>,
) -> Response {
    thread_response(id, app.pin(id, form.pinned))
}

async fn pin_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Pin>,
) -> WebResult<Json<Thread>> {
    Ok(Json(app.pin(id, form.pinned)?))
}

/// Upstream webhook ingress (`POST /api/hooks/:hookId/:token`, also
/// GET/PUT/PATCH): token-verified delivery to a webhook schedule.
/// Lite semantics vs upstream `webhookRoute.ts`: no signature schemes,
/// no relay proofs, no filters/coalescing windows — template is
/// `{{body}}` substitution or prompt + body append; dedupe is by
/// delivery header or body hash. Every outcome is recorded as a
/// delivery row and mirrored in the `x-t3-hook-outcome` header.
async fn webhook_hook(
    State(app): State<App>,
    RoutePath((hook_id, token)): RoutePath<(String, String)>,
    req: Request,
) -> Response {
    use subtle::ConstantTimeEq;
    if hook_id.starts_with("wf-") {
        return workflow_hook(app, &hook_id, &token, req).await;
    }
    fn hook_json(
        status: StatusCode,
        body: serde_json::Value,
        outcome: &str,
        extra: &[(&str, &str)],
    ) -> Response {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("application/json"),
        );
        if let Ok(value) = axum::http::HeaderValue::from_str(outcome) {
            headers.insert("x-t3-hook-outcome", value);
        }
        for (name, value) in extra {
            if let (Ok(n), Ok(v)) = (
                axum::http::HeaderName::from_bytes(name.as_bytes()),
                axum::http::HeaderValue::from_str(value),
            ) {
                headers.insert(n, v);
            }
        }
        (status, headers, Json(body)).into_response()
    }
    const MAX_BODY: usize = 1024 * 1024;
    let method = req.method().clone();
    if method == axum::http::Method::HEAD {
        return hook_json(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "method_not_allowed" }),
            "method_not_allowed",
            &[("allow", "GET, POST, PUT, PATCH")],
        );
    }
    let (parts, body) = req.into_parts();
    if let Some(length) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        && length > MAX_BODY
    {
        return hook_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "body_too_large" }),
            "body_too_large",
            &[],
        );
    }
    let bytes = match axum::body::to_bytes(body, MAX_BODY + 1).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return hook_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "body_too_large_or_unreadable" }),
                "body_too_large",
                &[],
            );
        }
    };
    if bytes.len() > MAX_BODY {
        return hook_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "body_too_large" }),
            "body_too_large",
            &[],
        );
    }
    let not_found = || {
        hook_json(
            StatusCode::NOT_FOUND,
            json!({ "error": "hook_not_found" }),
            "not_found",
            &[],
        )
    };
    let Some(schedule_id) = hook_id
        .rsplit(':')
        .next()
        .and_then(|tail| tail.trim().parse::<i64>().ok())
    else {
        return not_found();
    };
    let schedules = match app.store.all_schedules() {
        Ok(schedules) => schedules,
        Err(_) => {
            return hook_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal_error" }),
                "error",
                &[],
            );
        }
    };
    let Some(schedule) = schedules.iter().find(|s| s.id == schedule_id) else {
        return not_found();
    };
    let Some(expected_token) = schedule.webhook_token.as_deref() else {
        return not_found();
    };
    if expected_token.len() != token.len()
        || bool::from(expected_token.as_bytes().ct_eq(token.as_bytes())) == false
    {
        return not_found();
    }
    let query = parts.uri.query().unwrap_or("").to_string();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut headers_map = serde_json::Map::new();
    for (name, value) in parts.headers.iter() {
        if name == header::COOKIE {
            continue;
        }
        if let Ok(text) = value.to_str() {
            headers_map.insert(name.as_str().to_string(), json!(text));
        }
    }
    let headers_json = serde_json::Value::Object(headers_map).to_string();
    let body_text = String::from_utf8_lossy(&bytes).into_owned();
    let delivery_key = parts
        .headers
        .get("x-delivery-id")
        .or_else(|| parts.headers.get("idempotency-key"))
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let mut hasher_input = format!("{method}:").into_bytes();
            hasher_input.extend_from_slice(&bytes);
            let digest = ring::digest::digest(&ring::digest::SHA256, &hasher_input);
            let mut key = String::from("sha256:");
            key.extend(digest.as_ref().iter().map(|b| format!("{b:02x}")));
            key
        });
    let received_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let record = |outcome: &str,
                  rendered: Option<String>,
                  error: Option<String>|
     -> Result<i64, String> {
        app.store
            .record_webhook_delivery(&crate::store::WebhookDelivery {
                id: 0,
                schedule_id: schedule.id,
                received_at,
                method: method.to_string(),
                content_type: content_type.clone(),
                body_bytes: bytes.len() as i64,
                outcome: outcome.to_string(),
                delivery_key: Some(delivery_key.clone()),
                query: query.clone(),
                headers_json: headers_json.clone(),
                body: body_text.clone(),
                rendered_prompt: rendered,
                error,
            })
            .map_err(|e| e.to_string())
    };
    if let Ok(existing) = app.store.webhook_deliveries(schedule.id)
        && let Some(prior) = existing
            .iter()
            .find(|d| d.delivery_key.as_deref() == Some(delivery_key.as_str()) && d.outcome == "accepted")
    {
        let prior_id = prior.id;
        let _ = record("duplicate", None, None);
        return hook_json(
            StatusCode::OK,
            json!({ "status": "duplicate", "deliveryId": prior_id.to_string() }),
            "duplicate",
            &[],
        );
    }
    if !schedule.enabled {
        let _ = record("disabled", None, None);
        return hook_json(
            StatusCode::CONFLICT,
            json!({ "error": "hook_disabled" }),
            "disabled",
            &[],
        );
    }
    let capped_body: String = body_text.chars().take(32_768).collect();
    let rendered = if schedule.prompt.contains("{{body}}") {
        schedule.prompt.replace("{{body}}", &capped_body)
    } else if capped_body.is_empty() {
        schedule.prompt.clone()
    } else {
        format!("{}\n\n{capped_body}", schedule.prompt)
    };
    match app.send(schedule.thread_id, rendered.clone()).await {
        Ok(_) => {
            let _ = app.store.record_schedule_run(schedule.id);
            match record("accepted", Some(rendered), None) {
            Ok(id) => hook_json(
                StatusCode::ACCEPTED,
                json!({ "deliveryId": id.to_string() }),
                "accepted",
                &[],
            ),
            Err(_) => hook_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal_error" }),
                "error",
                &[],
            ),
            }
        }
        Err(error) => {
            let _ = record("dispatch_failed", Some(rendered), Some(error.message().to_string()));
            hook_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "internal_error" }),
                "dispatch_failed",
                &[],
            )
        }
    }
}

/// Workflow hook ingress (`/api/hooks/wf-<workflow>.<name>/<token>`):
/// token-verified delivery to a workflow's `webhook(...)` trigger. Mirrors
/// upstream `WorkflowRuntime` hook handling: unknown hook/token is a 404,
/// bodies over 1 MiB are refused, delivery headers dedupe retries into one
/// run, and a hook starts at most 60 runs a minute (429 past that).
async fn workflow_hook(
    app: App,
    hook_id: &str,
    token: &str,
    req: Request,
) -> Response {
    use subtle::ConstantTimeEq;
    fn hook_reply(status: StatusCode, value: serde_json::Value) -> Response {
        (status, Json(value)).into_response()
    }
    const MAX_BODY: usize = 1024 * 1024;
    let method = req.method().clone();
    if method == axum::http::Method::HEAD {
        return hook_reply(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "error": "method_not_allowed" }),
        );
    }
    let rest = hook_id.strip_prefix("wf-").unwrap_or(hook_id);
    let Some((workflow_part, name_part)) = rest.split_once('.') else {
        return hook_reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown_hook" }),
        );
    };
    let workflow = crate::wf_engine::decode_hook_part(workflow_part);
    let name = crate::wf_engine::decode_hook_part(name_part);
    let Some(expected) = crate::wf_engine::hook_token(&app, &workflow, &name) else {
        return hook_reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown_hook" }),
        );
    };
    if expected.len() != token.len() || expected.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() != 1 {
        return hook_reply(
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown_hook" }),
        );
    }
    let (parts, body) = req.into_parts();
    if let Some(length) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<usize>().ok())
        && length > MAX_BODY
    {
        return hook_reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "body_too_large" }),
        );
    }
    let bytes = match axum::body::to_bytes(body, MAX_BODY + 1).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return hook_reply(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "body_too_large_or_unreadable" }),
            );
        }
    };
    if bytes.len() > MAX_BODY {
        return hook_reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "body_too_large" }),
        );
    }
    let mut headers: std::collections::BTreeMap<String, String> = Default::default();
    for (key, value) in parts.headers.iter() {
        headers.insert(
            key.as_str().to_lowercase(),
            value.to_str().unwrap_or_default().to_string(),
        );
    }
    let delivery_id = [
        "x-github-delivery",
        "x-gitea-delivery",
        "x-gitlab-event-uuid",
        "linear-delivery",
        "webhook-id",
        "idempotency-key",
    ]
    .iter()
    .find_map(|header| headers.get(*header).cloned());
    let request = crate::wf_engine::HookRequest {
        method: method.to_string(),
        headers,
        query: parts.uri.query().unwrap_or_default().to_string(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    };
    match crate::wf_engine::deliver_hook(&app, &workflow, &name, &request, delivery_id).await {
        Ok(run_id) => hook_reply(StatusCode::ACCEPTED, json!({ "runId": run_id })),
        Err((status, message)) => {
            hook_reply(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), json!({ "error": message }))
        }
    }
}

async fn export_thread(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<impl IntoResponse> {
    use std::fmt::Write;
    let snapshot = app.snapshot(id)?;
    let mut text = format!("# {}\n\n", snapshot.thread.title);
    for message in snapshot.messages {
        let speaker = match message.role.as_str() {
            "user" => "User",
            "assistant" => "Assistant",
            "tool" => "Tool",
            _ => "Status",
        };
        writeln!(text, "## {speaker}\n\n{}\n", message.text).unwrap();
    }
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/markdown; charset=utf-8".to_owned(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"thread-{id}.md\""),
            ),
        ],
        text,
    ))
}

/// Settled and rate-limited thread ids for the sidebar footer and shelf.
async fn sidebar_settled_json(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let (settled, limited) = app.store.sidebar_thread_state()?;
    let mut settled: Vec<i64> = settled.into_iter().collect();
    settled.sort_unstable();
    let mut limited: Vec<i64> = limited.into_iter().collect();
    limited.sort_unstable();
    Ok(Json(serde_json::json!({ "settled": settled, "limited": limited })))
}

async fn projects(State(app): State<App>) -> WebResult<Json<Vec<Project>>> {
    Ok(Json(app.store.projects()?))
}

/// Whether this build is behind the published release. The feed is the
/// repository's `releases/latest` by default and can be pointed elsewhere with
/// `WORKBENCH_UPDATE_FEED` (a self-hosted or private build uses its own feed
/// without a code change). No feed reachable, no release published, or an
/// unparseable tag all mean "not behind": the update control is drawn only when
/// there is a newer release to move to.
async fn update_status(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let feed = std::env::var("WORKBENCH_UPDATE_FEED").unwrap_or_else(|_| {
        "https://api.github.com/repos/Anshieee/gravel/releases/latest".to_owned()
    });
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(6))
        .build()
        .map_err(|error| ApiError::operation(anyhow::Error::new(error)))?;
    let mut latest = None;
    let mut url = None;
    if let Ok(response) = client
        .get(&feed)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "gravel")
        .send()
        .await
        && let Ok(value) = response.json::<serde_json::Value>().await
    {
        latest = value
            .get("tag_name")
            .and_then(|v| v.as_str())
            .map(|tag| tag.trim_start_matches('v').to_owned());
        url = value
            .get("html_url")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
    }
    let behind = match (&latest, version_key(&current), latest.as_deref().and_then(version_key)) {
        (Some(_), Some(mine), Some(theirs)) => theirs > mine,
        _ => false,
    };
    let _ = app;
    Ok(Json(serde_json::json!({
        "current": current,
        "latest": latest,
        "url": url,
        "behind": behind,
        "feed": feed,
    })))
}

/// Comparable key for a dotted version: numbers only, missing parts as zero.
fn version_key(value: &str) -> Option<Vec<u64>> {
    let core = value
        .split(['-', '+'])
        .next()
        .unwrap_or(value);
    let mut parts = Vec::new();
    for piece in core.split('.') {
        parts.push(piece.trim().parse::<u64>().ok()?);
    }
    if parts.is_empty() {
        None
    } else {
        while parts.len() < 3 {
            parts.push(0);
        }
        Some(parts)
    }
}

/// Token totals per provider for the usage page. Every figure is summed from
/// `usage_records`, which the server writes from provider-reported usage, so
/// the page never estimates a number it was not told.
async fn usage_summary(
    State(app): State<App>,
    Query(query): Query<UsageWindow>,
) -> WebResult<Json<serde_json::Value>> {
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let since = now_ms - days * 86_400_000;
    let records = app.store.usage_records_between(since, now_ms)?;
    #[derive(Default, Clone)]
    struct Row {
        input: i64,
        cached: i64,
        cache_creation: i64,
        output: i64,
        reasoning: i64,
        runs: i64,
    }
    let mut by_provider: std::collections::BTreeMap<String, Row> = Default::default();
    for record in &records {
        let row = by_provider.entry(record.provider.clone()).or_default();
        row.input += record.uncached_input_tokens.max(0);
        row.cached += record.cached_input_tokens.max(0);
        row.cache_creation += record.cache_creation_tokens.max(0);
        row.output += record.output_tokens.max(0);
        row.reasoning += record.reasoning_tokens.max(0);
        row.runs += 1;
    }
    let mut providers: Vec<serde_json::Value> = by_provider
        .iter()
        .map(|(provider, row)| {
            serde_json::json!({
                "provider": provider,
                "input": row.input,
                "cached": row.cached,
                "cache_creation": row.cache_creation,
                "output": row.output,
                "reasoning": row.reasoning,
                "runs": row.runs,
                "tokens": row.input + row.cached + row.cache_creation + row.output,
            })
        })
        .collect();
    providers.sort_by(|a, b| {
        let av = a.get("tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        let bv = b.get("tokens").and_then(|v| v.as_i64()).unwrap_or(0);
        bv.cmp(&av)
    });
    // Daily buckets for the chart, keyed by UTC day start, one entry per
    // provider per day so the desktop can stack them.
    let mut daily: std::collections::BTreeMap<i64, std::collections::BTreeMap<String, i64>> =
        Default::default();
    for record in &records {
        let day = record.recorded_at_ms.div_euclid(86_400_000) * 86_400_000;
        let bucket = daily.entry(day).or_default();
        *bucket.entry(record.provider.clone()).or_default() += record.uncached_input_tokens.max(0)
            + record.cached_input_tokens.max(0)
            + record.cache_creation_tokens.max(0)
            + record.output_tokens.max(0);
    }
    let daily_json: Vec<serde_json::Value> = daily
        .iter()
        .map(|(day, by_provider)| {
            let values: serde_json::Map<String, serde_json::Value> = by_provider
                .iter()
                .map(|(provider, tokens)| (provider.clone(), serde_json::json!(tokens)))
                .collect();
            serde_json::json!({ "day_ms": day, "providers": values })
        })
        .collect();
    let total: i64 = providers
        .iter()
        .map(|p| p.get("tokens").and_then(|v| v.as_i64()).unwrap_or(0))
        .sum();
    Ok(Json(serde_json::json!({
        "days": days,
        "total_tokens": total,
        "providers": providers,
        "daily": daily_json,
    })))
}

#[derive(Debug, serde::Deserialize)]
struct UsageWindow {
    days: Option<i64>,
}

async fn threads(
    State(app): State<App>,
    Query(query): Query<Selection>,
) -> WebResult<Json<Vec<Thread>>> {
    Ok(Json(app.store.threads(query.archived)?))
}

async fn projects_snapshot_json(
    State(app): State<App>,
) -> WebResult<Json<serde_json::Value>> {
    let value = crate::ws::projects_snapshot_value(&app).map_err(ApiError::bad)?;
    Ok(Json(value))
}

async fn project_mutate_json(
    State(app): State<App>,
    Json(payload): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let value = crate::ws::projects_mutate(&app, &payload)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(value))
}

async fn pull_requests_diff_json(
    State(app): State<App>,
    Json(payload): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let value = crate::ws::pull_requests_diff(&app, &payload)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(value))
}

async fn project_json(
    State(app): State<App>,
    Json(form): Json<NewProject>,
) -> WebResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, Json(app.add_project(form).await?)))
}

/// Remove a project the way T3's Projects > Danger row does: the project entry
/// and its threads are deleted, the files on disk are not touched. This is the
/// `project.delete` mutation with `force: true`, which is what the web settings
/// page already calls; the desktop needs it because it has no HTML form.
async fn delete_project_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<impl IntoResponse> {
    match app.store.delete_project_forced(id).map_err(ApiError::operation)? {
        Some(project) => Ok(Json(json!({
            "id": project.id,
            "title": project.name,
            "deleted": true,
        }))),
        None => Err(ApiError::missing(format!("No project with id {id}."))),
    }
}

/// Open a side chat of `id`: a thread of its own, marked as a side chat and
/// linked to the parent, so it can be shown beside the parent instead of in
/// the sidebar list. It runs on the parent's provider and model, which is what
/// T3's side threads do - a side chat is for asking the same agent something
/// without leaving the conversation.
async fn side_thread_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<impl IntoResponse> {
    let snapshot = app.snapshot(id)?;
    let parent = snapshot.thread;
    let title = format!("Side of {}", parent.title);
    let thread = app
        .store
        .create_side_thread(
            id,
            parent.project_id,
            &title,
            &parent.provider,
            parent.model.as_deref(),
            &parent.cwd,
        )
        .map_err(ApiError::operation)?;
    Ok((StatusCode::CREATED, Json(thread)))
}

async fn thread_json(
    State(app): State<App>,
    Json(form): Json<NewThread>,
) -> WebResult<impl IntoResponse> {
    Ok((StatusCode::CREATED, Json(app.add_thread(form).await?)))
}

async fn snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<Json<Snapshot>> {
    Ok(Json(view_snapshot(&app, id, principal)?))
}

// ---------------------------------------------------------------------------
// Upstream orchestration HTTP surface (`EnvironmentOrchestrationHttpApi`).
//
// Responses use the upstream field names/shapes (`OrchestrationV2*` in
// `packages/contracts/src/orchestrationV2.ts`) projected from our store:
// ids are decimal strings of our integer ids, timestamps are ISO-8601 UTC.
// Honest gaps vs the event-sourced upstream projection: run/attempt/node/
// subagent/provider-session arrays are empty (our store keeps run rows
// under `/api/v1` but upstream `OrchestrationV2Run` needs a `userMessageId`
// we do not store), tool/status messages surface as system notifications,
// thread created/updated/archived times derive from message timestamps
// (we store none on the thread row), and `snapshotSequence` is the highest
// message id. Bounded/history windows page over messages by id cursor.
// ---------------------------------------------------------------------------

const BOUNDED_WINDOW: usize = 50;
const HISTORY_MAX_LIMIT: usize = 200;

fn check_protocol_header(headers: &HeaderMap) -> WebResult<()> {
    match headers
        .get("x-t3-orchestration-protocol")
        .and_then(|value| value.to_str().ok())
    {
        Some("2") => Ok(()),
        _ => Err(ApiError::bad(
            "Missing or unsupported x-t3-orchestration-protocol header (expected 2)",
        )),
    }
}

pub(crate) fn iso_utc(ts: i64) -> String {
    web::format_timestamp(ts.max(0))
        .replace(" UTC", "")
        .replace(' ', "T")
        + "Z"
}

fn id_str(id: i64) -> String {
    id.to_string()
}

pub(crate) fn thread_title(thread: &Thread) -> &str {
    if thread.title.trim().is_empty() {
        "Untitled thread"
    } else {
        thread.title.as_str()
    }
}

fn conversation_role(role: &str) -> &'static str {
    match role.trim().to_ascii_lowercase().as_str() {
        "user" => "user",
        "assistant" => "assistant",
        _ => "system",
    }
}

fn conversation_message(
    message: &crate::store::Message,
    thread_id: i64,
    streaming: bool,
) -> serde_json::Value {
    let (created_by, creation_source) = match message.role.trim().to_ascii_lowercase().as_str() {
        "user" => ("user", "web"),
        "assistant" => ("agent", "provider"),
        _ => ("system", "server"),
    };
    let ts = iso_utc(message.created_at);
    json!({
        "createdBy": created_by,
        "creationSource": creation_source,
        "id": id_str(message.id),
        "threadId": id_str(thread_id),
        "runId": null,
        "nodeId": null,
        "role": conversation_role(&message.role),
        "text": message.text,
        "attachments": [],
        "streaming": streaming,
        "createdAt": ts,
        "updatedAt": ts,
    })
}

pub(crate) fn turn_item(
    message: &crate::store::Message,
    thread_id: i64,
    ordinal: usize,
    streaming: bool,
) -> serde_json::Value {
    let ts = iso_utc(message.created_at);
    let mut item = json!({
        "id": id_str(message.id),
        "threadId": id_str(thread_id),
        "runId": null,
        "nodeId": null,
        "providerThreadId": null,
        "providerTurnId": null,
        "nativeItemRef": null,
        "parentItemId": null,
        "ordinal": ordinal,
        "status": if streaming { "running" } else { "completed" },
        "title": null,
        "startedAt": null,
        "completedAt": ts,
        "updatedAt": ts,
    });
    match message.role.trim().to_ascii_lowercase().as_str() {
        "user" => {
            item["type"] = json!("user_message");
            item["createdBy"] = json!("user");
            item["creationSource"] = json!("web");
            item["messageId"] = json!(id_str(message.id));
            item["inputIntent"] = json!("turn_start");
            item["text"] = json!(message.text);
            item["attachments"] = json!([]);
        }
        "assistant" => {
            item["type"] = json!("assistant_message");
            item["messageId"] = json!(id_str(message.id));
            item["text"] = json!(message.text);
            item["streaming"] = json!(streaming);
        }
        "error" => {
            item["type"] = json!("notification");
            item["source"] = json!({ "kind": "system" });
            item["outcome"] = json!("failed");
            item["summary"] = json!(notification_summary(message));
            item["detail"] = json!(message.text);
        }
        _ => {
            item["type"] = json!("notification");
            item["source"] = json!({ "kind": "system" });
            item["outcome"] = json!("unknown");
            item["summary"] = json!(notification_summary(message));
            item["detail"] = json!(message.text);
        }
    }
    item
}

fn notification_summary(message: &crate::store::Message) -> String {
    let first = message
        .text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    if first.is_empty() {
        match message.role.trim().to_ascii_lowercase().as_str() {
            "tool" => "Tool output".to_string(),
            "error" => "Error".to_string(),
            _ => "Status update".to_string(),
        }
    } else {
        first.chars().take(200).collect()
    }
}

fn projected_item(item: &serde_json::Value, thread_id: i64, position: usize) -> serde_json::Value {
    json!({
        "position": position,
        "visibility": "local",
        "sourceThreadId": id_str(thread_id),
        "sourceItemId": item["id"].clone(),
        "item": item.clone(),
    })
}

pub(crate) fn model_selection(thread: &Thread) -> serde_json::Value {
    let (model, variant) = match thread.model.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let (path, variant) = match raw.split_once('#') {
                Some((path, variant)) => (path, Some(variant.to_string())),
                None => (raw, None),
            };
            (
                path.rsplit('/').next().unwrap_or(path).to_string(),
                variant,
            )
        }
        _ => ("default".to_string(), None),
    };
    let mut selection = json!({
        "instanceId": thread.provider,
        "model": if model.is_empty() { "default".to_string() } else { model },
    });
    if let Some(variant) = variant.filter(|value| !value.is_empty()) {
        selection["options"] = json!([{ "id": "reasoningEffort", "value": variant }]);
    }
    selection
}

pub(crate) fn thread_runtime_mode(thread: &Thread) -> &'static str {
    thread.runtime_mode()
}

/// Upstream `ThreadPullRequestLink` rows for a thread projection/shell
/// (optional field there; omitted here while the thread has no links).
/// Legacy links stored without a URL get the synthesized display URL
/// upstream also falls back to; `stack` is always null (no stack sync
/// model here) and `snapshot` is the last provider-synced snapshot.
pub(crate) fn pull_request_links_value(
    links: &[crate::store::ThreadPullRequestLink],
) -> serde_json::Value {
    serde_json::Value::Array(
        links
            .iter()
            .map(|link| {
                let url = if link.url.trim().is_empty() {
                    format!(
                        "https://{}/{}/pull/{}",
                        link.host, link.repository, link.number
                    )
                } else {
                    link.url.clone()
                };
                let snapshot = link
                    .snapshot_json
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .unwrap_or(serde_json::Value::Null);
                json!({
                    "host": link.host,
                    "repository": link.repository,
                    "number": link.number,
                    "url": url,
                    "source": link.source,
                    "linkedAt": iso_utc(link.linked_at),
                    "snapshot": snapshot,
                    "stack": serde_json::Value::Null,
                })
            })
            .collect(),
    )
}

/// Whether `path` is a linked worktree of the repository at `project_path`,
/// as `git worktree list` reports it.
fn is_linked_worktree(project_path: &str, path: &Path) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(project_path)
        .arg("worktree")
        .arg("list")
        .arg("--porcelain")
        .output()
        .map(|out| {
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).lines().any(|line| {
                    line.strip_prefix("worktree ")
                        .is_some_and(|listed| Path::new(listed.trim()) == path)
                })
        })
        .unwrap_or(false)
}

/// Whether a worktree has nothing uncommitted in it.
fn worktree_is_clean(path: &Path) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .arg("status")
        .arg("--porcelain")
        .output()
        .map(|out| out.status.success() && String::from_utf8_lossy(&out.stdout).trim().is_empty())
        .unwrap_or(false)
}

fn app_thread(
    thread: &Thread,
    parent_id: Option<i64>,
    project_path: Option<&str>,
    created_ts: i64,
    updated_ts: i64,
    pull_requests: &[crate::store::ThreadPullRequestLink],
) -> serde_json::Value {
    let selection = model_selection(thread);
    let worktree_path = match project_path {
        Some(path) if path == thread.cwd => serde_json::Value::Null,
        _ => json!(thread.cwd),
    };
    let mut value = json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id_str(thread.id),
        "projectId": id_str(thread.project_id),
        "title": thread_title(thread),
        "providerInstanceId": thread.provider,
        "modelSelection": selection,
        "runtimeMode": thread_runtime_mode(thread),
        "interactionMode": "default",
        "branch": null,
        "worktreePath": worktree_path,
        "activeProviderThreadId": thread.session_id,
        "lineage": {
            "parentThreadId": parent_id.map(id_str),
            "relationshipToParent": parent_id
                .map(|_| if thread.side_chat { "side-chat" } else { "subagent" }),
            "rootThreadId": id_str(thread.id),
        },
        "forkedFrom": null,
        "createdAt": iso_utc(created_ts),
        "updatedAt": iso_utc(updated_ts),
        "archivedAt": if thread.archived { json!(iso_utc(updated_ts)) } else { serde_json::Value::Null },
        "settledOverride": null,
        "settledAt": null,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    if !pull_requests.is_empty() {
        value["pullRequests"] = pull_request_links_value(pull_requests);
    }
    value
}

pub(crate) fn projection(
    snapshot: &Snapshot,
    project_path: Option<&str>,
    range: std::ops::Range<usize>,
) -> serde_json::Value {
    let thread = &snapshot.thread;
    let running = thread.status == "running";
    let last_index = snapshot.messages.len().saturating_sub(1);
    let mut messages = Vec::new();
    let mut turn_items = Vec::new();
    let mut visible = Vec::new();
    for (offset, message) in snapshot.messages[range.clone()].iter().enumerate() {
        let index = range.start + offset;
        let streaming = running && index == last_index;
        messages.push(conversation_message(message, thread.id, streaming));
        let item = turn_item(message, thread.id, index, streaming);
        visible.push(projected_item(&item, thread.id, index));
        turn_items.push(item);
    }
    let created_ts = snapshot.messages.first().map_or(0, |m| m.created_at);
    let updated_ts = snapshot.messages.last().map_or(0, |m| m.created_at);
    json!({
        "thread": app_thread(thread, snapshot.parent_id, project_path, created_ts, updated_ts, &snapshot.pull_requests),
        "runs": [],
        "attempts": [],
        "nodes": [],
        "subagents": [],
        "providerSessions": [],
        "providerThreads": [],
        "providerTurns": [],
        "runtimeRequests": [],
        "messages": messages,
        "plans": [],
        "turnItems": turn_items,
        "checkpointScopes": [],
        "checkpoints": [],
        "contextHandoffs": [],
        "contextTransfers": [],
        "visibleTurnItems": visible,
        "updatedAt": iso_utc(updated_ts),
    })
}

pub(crate) fn snapshot_sequence(snapshot: &Snapshot) -> i64 {
    snapshot.messages.last().map_or(0, |m| m.id)
}

pub(crate) fn project_path(app: &App, snapshot: &Snapshot) -> Option<String> {
    app.store
        .project(snapshot.thread.project_id)
        .ok()
        .flatten()
        .map(|project| project.path)
}

async fn orchestration_thread_snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(thread_id): RoutePath<i64>,
    headers: HeaderMap,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    let snapshot = view_snapshot(&app, thread_id, principal)?;
    let path = project_path(&app, &snapshot);
    let range = 0..snapshot.messages.len();
    let body = projection(&snapshot, path.as_deref(), range);
    Ok(Json(json!({
        "snapshotSequence": snapshot_sequence(&snapshot),
        "projection": body,
    })))
}

async fn orchestration_thread_transcript(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(thread_id): RoutePath<i64>,
    headers: HeaderMap,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    let snapshot = view_snapshot(&app, thread_id, principal)?;
    let running = snapshot.thread.status == "running";
    let last_index = snapshot.messages.len().saturating_sub(1);
    let items: Vec<serde_json::Value> = snapshot
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let item = turn_item(message, thread_id, index, running && index == last_index);
            projected_item(&item, thread_id, index)
        })
        .collect();
    let updated_ts = snapshot.messages.last().map_or(0, |m| m.created_at);
    Ok(Json(json!({
        "threadId": id_str(thread_id),
        "title": thread_title(&snapshot.thread),
        "updatedAt": iso_utc(updated_ts),
        "items": items,
    })))
}

async fn orchestration_thread_bounded(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(thread_id): RoutePath<i64>,
    headers: HeaderMap,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    let snapshot = view_snapshot(&app, thread_id, principal)?;
    let path = project_path(&app, &snapshot);
    let total = snapshot.messages.len();
    let start = total.saturating_sub(BOUNDED_WINDOW);
    let has_more = start > 0;
    let cursor = if has_more {
        json!(id_str(snapshot.messages[start].id))
    } else {
        serde_json::Value::Null
    };
    let body = projection(&snapshot, path.as_deref(), start..total);
    Ok(Json(json!({
        "snapshotSequence": snapshot_sequence(&snapshot),
        "projection": body,
        "historyCursor": cursor,
        "hasMoreHistory": has_more,
        "latestLocalTurnOrdinal": null,
    })))
}

#[derive(Deserialize)]
struct HistoryQuery {
    cursor: Option<String>,
    limit: Option<usize>,
}

async fn orchestration_thread_history(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(thread_id): RoutePath<i64>,
    headers: HeaderMap,
    Query(query): Query<HistoryQuery>,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    let cursor_raw = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
        .ok_or_else(|| ApiError::bad("history requires a cursor"))?;
    let cursor_id: i64 = cursor_raw
        .parse()
        .map_err(|_| ApiError::bad("history cursor must be a message id"))?;
    let limit = query
        .limit
        .unwrap_or(BOUNDED_WINDOW)
        .clamp(1, HISTORY_MAX_LIMIT);
    thread_history_json(&app, thread_id, principal, cursor_id, limit)
}

/// One thread's history window, shared by the owner's own client and by an
/// environment linked to this host.
fn thread_history_json(
    app: &App,
    thread_id: i64,
    principal: Principal,
    cursor_id: i64,
    limit: usize,
) -> WebResult<Json<serde_json::Value>> {
    let snapshot = view_snapshot(app, thread_id, principal)?;
    let older_end = snapshot
        .messages
        .iter()
        .position(|message| message.id >= cursor_id)
        .unwrap_or(snapshot.messages.len());
    let start = older_end.saturating_sub(limit);
    let path = project_path(app, &snapshot);
    let range = start..older_end;
    let has_more = start > 0;
    let next_cursor = if has_more {
        json!(id_str(snapshot.messages[start].id))
    } else {
        serde_json::Value::Null
    };
    let projected = projection(&snapshot, path.as_deref(), range.clone());
    Ok(Json(json!({
        "snapshotSequence": snapshot_sequence(&snapshot),
        "items": projected["visibleTurnItems"].clone(),
        "nextCursor": next_cursor,
        "hasMoreHistory": has_more,
        "messages": projected["messages"].clone(),
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkHistoryQuery {
    // T3's own parameter name for the linked routes is `thread`.
    thread: i64,
    cursor: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkItemQuery {
    thread: i64,
    item: i64,
}

/// Upstream's `PEER_LINK_THREAD_HISTORY_ROUTE`. A linked environment reads this
/// host's thread with the session its pairing issued, and gets the same body the
/// owner's own client gets, so a linked reader parses one shape. A linked reader
/// starts at the newest window, so an absent cursor is not an error here.
async fn peer_link_thread_history(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<PeerLinkHistoryQuery>,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    // T3's history route refuses a read without a cursor; a linked reader gets
    // one from the stream snapshot, and this build's reader sends the top of
    // the id space until that stream exists.
    let cursor_raw = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| ApiError::bad("history requires a cursor"))?;
    let cursor_id: i64 = cursor_raw
        .parse()
        .map_err(|_| ApiError::bad("history cursor must be a message id"))?;
    let limit = query
        .limit
        .unwrap_or(BOUNDED_WINDOW)
        .clamp(1, HISTORY_MAX_LIMIT);
    thread_history_json(&app, query.thread, principal, cursor_id, limit)
}

/// Upstream's `PEER_LINK_THREAD_ITEM_ROUTE`: one turn item's detail, read by a
/// linked environment. The body is the same `{ item }` the owner's own client
/// gets from `orchestration.getTurnItem`.
async fn peer_link_thread_item(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<PeerLinkItemQuery>,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    let payload = json!({
        "threadId": id_str(query.thread),
        "itemId": id_str(query.item),
    });
    let value = crate::ws::get_turn_item(&app, principal, &payload)
        .await
        .map_err(|error| ApiError::bad(error))?;
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkEventsQuery {
    environment_id: String,
    thread_id: String,
}

/// The same linked thread as `/api/links/thread/stream`, proxied for this
/// host's own client: the desktop follows its threads at
/// `/api/v1/threads/{id}/events`, so a linked thread is followed the same way
/// instead of through a second kind of connection.
async fn peer_link_thread_events(
    State(app): State<App>,
    Query(query): Query<PeerLinkEventsQuery>,
) -> WebResult<Response> {
    use futures_util::StreamExt as _;
    let links = crate::ws::peer_links_records(&app.store);
    let link = links
        .iter()
        .find(|link| {
            link.get("environmentId").and_then(serde_json::Value::as_str)
                == Some(query.environment_id.as_str())
        })
        .ok_or_else(|| ApiError::bad("unknown linked environment"))?;
    let host = link
        .get("host")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ApiError::bad("that link has no host"))?
        .trim_end_matches('/')
        .to_string();
    let credential = link
        .get("credential")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ApiError::bad("that link has no credential"))?
        .to_string();
    let url = format!(
        "{host}/api/links/thread/stream?thread={}",
        query.thread_id
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| ApiError::bad(error.to_string()))?;
    let response = client
        .get(&url)
        .header("x-t3-orchestration-protocol", "2")
        .bearer_auth(&credential)
        .send()
        .await
        .map_err(|error| ApiError::bad(format!("{host} did not answer: {error}")))?;
    if !response.status().is_success() {
        return Err(ApiError::bad(format!(
            "the linked environment answered {} for that thread",
            response.status().as_u16()
        )));
    }
    let stream = async_stream::stream! {
        let mut frames = response.bytes_stream();
        let mut buffer = String::new();
        while let Some(chunk) = frames.next().await {
            let Ok(chunk) = chunk else { break };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(end) = buffer.find("\n\n") {
                let block: String = buffer.drain(..end + 2).collect();
                for line in block.lines() {
                    let Some(data) = line.strip_prefix("data: ") else { continue };
                    if data.trim() == "keep-alive" {
                        continue;
                    }
                    yield Ok::<Event, std::convert::Infallible>(
                        Event::default().data(data.to_string()),
                    );
                }
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkStreamQuery {
    thread: i64,
}

/// Upstream's `PEER_LINK_THREAD_STREAM_ROUTE`: the owner's thread as an event
/// stream for an environment linked to this host. Each event carries the same
/// snapshot the owner's own subscriber gets, so a linked reader follows the
/// thread the way it follows its own.
async fn peer_link_thread_stream(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<PeerLinkStreamQuery>,
) -> WebResult<Response> {
    check_protocol_header(&headers)?;
    // A thread this credential cannot read is refused before the stream opens,
    // rather than opening one that never carries anything.
    let _ = view_snapshot(&app, query.thread, principal)?;
    let thread_id = query.thread;
    let stream = async_stream::stream! {
        let mut updates = app.updates.subscribe();
        // The snapshot carries the cursor T3's client pages history with. This
        // build emits the whole thread in one snapshot, so nothing older is
        // held back; the cursor is the oldest message, which is where a reader
        // asks for what came before it.
        let opening = |app: &App| {
            app.store.snapshot(thread_id).ok().flatten().map(|snapshot| {
                let history_cursor = snapshot
                    .messages
                    .first()
                    .map(|message| id_str(message.id));
                json!({
                    "kind": "snapshot",
                    "snapshotSequence": snapshot_sequence(&snapshot),
                    "projection": projection(&snapshot, None, 0..snapshot.messages.len()),
                    "historyCursor": history_cursor,
                    "hasMoreHistory": false,
                    "latestLocalTurnOrdinal": serde_json::Value::Null,
                })
            })
        };
        if let Some(item) = opening(&app) {
            yield Ok::<Event, std::convert::Infallible>(Event::default().data(item.to_string()));
        }
        // T3 opens a thread stream with the snapshot and then `synchronized`,
        // which tells the reader the snapshot is complete and the stream is
        // live from here (ThreadStream.test.ts: [snapshot, synchronized]).
        yield Ok::<Event, std::convert::Infallible>(
            Event::default().data(json!({ "kind": "synchronized" }).to_string()),
        );
        // A change carries the new turns as `turn-item.updated` events, the way
        // T3's stream does, rather than repeating the whole snapshot: the
        // payload is the same turn item the owner's own client reads.
        let mut last_seen = app
            .store
            .snapshot(thread_id)
            .ok()
            .flatten()
            .and_then(|snapshot| snapshot.messages.last().map(|message| message.id))
            .unwrap_or(0);
        let mut sequence: u64 = 0;
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                update = updates.recv() => {
                    match update {
                        Ok(updated) if updated != thread_id => continue,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                    let Ok(Some(snapshot)) = app.store.snapshot(thread_id) else { continue };
                    for (index, message) in snapshot.messages.iter().enumerate() {
                        if message.id <= last_seen {
                            continue;
                        }
                        last_seen = message.id;
                        // T3 sends the pair: the conversation message, then the
                        // turn item built from it, both for the same change
                        // (ThreadStream.test.ts batches `message.updated` with
                        // `turn-item.updated`).
                        // T3's conversation message carries one of three roles;
                        // this build's status, tool and error rows are the
                        // system's, and their turn item is already a
                        // notification.
                        let role = match message.role.trim().to_ascii_lowercase().as_str() {
                            "user" => "user",
                            "assistant" => "assistant",
                            _ => "system",
                        };
                        let (created_by, creation_source) = match role {
                            "user" => ("user", "web"),
                            "assistant" => ("agent", "provider"),
                            _ => ("system", "web"),
                        };
                        let ts = iso_utc(message.created_at);
                        let message_event = json!({
                            "id": format!("{}-{}-message", thread_id, message.id),
                            "threadId": id_str(thread_id),
                            "occurredAt": ts,
                            "type": "message.updated",
                            "payload": {
                                "id": id_str(message.id),
                                "threadId": id_str(thread_id),
                                "runId": null,
                                "nodeId": null,
                                "role": role,
                                "text": message.text,
                                "attachments": [],
                                "streaming": false,
                                "createdBy": created_by,
                                "creationSource": creation_source,
                                "createdAt": ts,
                                "updatedAt": ts,
                            },
                        });
                        sequence += 1;
                        yield Ok::<Event, std::convert::Infallible>(
                            Event::default().data(
                                json!({
                                    "kind": "event",
                                    "sequence": sequence,
                                    "event": message_event,
                                })
                                .to_string(),
                            ),
                        );
                        let item_event = json!({
                            "id": format!("{}-{}", thread_id, message.id),
                            "threadId": id_str(thread_id),
                            "occurredAt": ts,
                            "type": "turn-item.updated",
                            "payload": turn_item(message, thread_id, index, false),
                        });
                        sequence += 1;
                        yield Ok::<Event, std::convert::Infallible>(
                            Event::default().data(
                                json!({
                                    "kind": "event",
                                    "sequence": sequence,
                                    "event": item_event,
                                })
                                .to_string(),
                            ),
                        );
                    }
                }
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response())
}

fn shell_status(status: &str) -> &'static str {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" => "running",
        "queued" | "pending" => "queued",
        "completed" | "complete" | "done" | "finished" => "completed",
        "failed" | "error" => "failed",
        "cancelled" | "canceled" => "cancelled",
        "interrupted" => "interrupted",
        _ => "idle",
    }
}

fn thread_shell(snapshot: &Snapshot, project_path: Option<&str>) -> serde_json::Value {
    let thread = &snapshot.thread;
    let created_ts = snapshot.messages.first().map_or(0, |m| m.created_at);
    let updated_ts = snapshot.messages.last().map_or(0, |m| m.created_at);
    let latest_run = snapshot.runs.last();
    let running = thread.status == "running";
    let latest_visible = snapshot.messages.last().map(|message| {
        json!({
            "id": id_str(message.id),
            "role": conversation_role(&message.role),
            "text": message.text,
            "updatedAt": iso_utc(message.created_at),
        })
    });
    let latest_user_at = snapshot
        .messages
        .iter()
        .rev()
        .find(|message| conversation_role(&message.role) == "user")
        .map(|message| json!(iso_utc(message.created_at)));
    let worktree_path = match project_path {
        Some(path) if path == thread.cwd => serde_json::Value::Null,
        _ => json!(thread.cwd),
    };
    let mut shell = json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id_str(thread.id),
        "projectId": id_str(thread.project_id),
        "title": thread_title(thread),
        "providerInstanceId": thread.provider,
        "modelSelection": model_selection(thread),
        "runtimeMode": if thread.writable { "auto-accept-edits" } else { "approval-required" },
        "interactionMode": "default",
        "branch": null,
        "worktreePath": worktree_path,
        "lineage": {
            "parentThreadId": snapshot.parent_id.map(id_str),
            "relationshipToParent": snapshot.parent_id.map(|_| "subagent"),
            "rootThreadId": id_str(thread.id),
        },
        "forkedFrom": null,
        "activeProviderThreadId": thread.session_id,
        "latestRunId": latest_run.map(|run| id_str(run.id)),
        "activeRunId": if running { latest_run.map(|run| id_str(run.id)) } else { None },
        "status": shell_status(&thread.status),
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": latest_visible,
        "latestUserMessageAt": latest_user_at,
        "hasActionableProposedPlan": false,
        "itemCount": snapshot.messages.len(),
        "visibleItemCount": snapshot.messages.len(),
        "createdAt": iso_utc(created_ts),
        "updatedAt": iso_utc(updated_ts),
        "archivedAt": if thread.archived { json!(iso_utc(updated_ts)) } else { serde_json::Value::Null },
        "settledOverride": null,
        "settledAt": null,
        "deletedAt": null,
        "snoozedUntil": thread.snoozed_until.map(|until| json!(iso_utc(until / 1000))).unwrap_or(serde_json::Value::Null),
        "snoozedAt": thread.snoozed_at.map(|at| json!(iso_utc(at / 1000))).unwrap_or(serde_json::Value::Null),
    });
    if let Some(run) = latest_run {
        shell["latestRunStartedAt"] = json!(iso_utc(run.started_at));
        if let Some(ended_at) = run.ended_at {
            shell["latestRunCompletedAt"] = json!(iso_utc(ended_at));
        }
    }
    if !snapshot.pull_requests.is_empty() {
        shell["pullRequests"] = pull_request_links_value(&snapshot.pull_requests);
    }
    shell
}

/// Upstream `orchestration.get shellSnapshot`
/// (`GET /api/orchestration/shell`, success
/// `OrchestrationV2ShellHttpSnapshot`). Query options
/// (`resumeFrom`/compaction/omissions) are accepted and ignored: we have
/// no socket replay or compact-wire codec, so we always answer a full
/// snapshot, which the success union allows.
async fn orchestration_shell_snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> WebResult<Json<serde_json::Value>> {
    check_protocol_header(&headers)?;
    Ok(Json(shell_snapshot_value(&app, principal)?))
}

pub(crate) fn shell_snapshot_value(
    app: &App,
    principal: Principal,
) -> WebResult<serde_json::Value> {
    let projects = app.store.projects()?;
    let project_shells: Vec<serde_json::Value> = projects
        .iter()
        .map(|project| crate::ws::project_shell_value(app, project))
        .collect();
    let mut sequence = 0i64;
    let mut collect = |archived: bool| -> WebResult<Vec<serde_json::Value>> {
        let mut out = Vec::new();
        for thread in app.store.threads(archived)? {
            let snapshot = view_snapshot(&app, thread.id, principal)?;
            sequence = sequence.max(snapshot_sequence(&snapshot));
            let path = project_path(&app, &snapshot);
            out.push(thread_shell(&snapshot, path.as_deref()));
        }
        Ok(out)
    };
    let threads = collect(false)?;
    let archived_threads = collect(true)?;
    Ok(json!({
        "schemaVersion": 1,
        "snapshotSequence": sequence,
        "threads": threads,
        "archivedThreads": archived_threads,
        "projects": project_shells,
    }))
}

pub(crate) fn view_snapshot(app: &App, id: i64, principal: Principal) -> WebResult<Snapshot> {
    let mut snapshot = app.snapshot(id)?;
    if !principal.operates() {
        snapshot.approvals.clear();
        snapshot.queue.clear();
        snapshot.issues.clear();
    }
    Ok(snapshot)
}

async fn settings_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Settings>,
) -> WebResult<Json<Thread>> {
    Ok(Json(app.update_thread(id, form)?))
}

async fn archive_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Archive>,
) -> WebResult<Json<Thread>> {
    Ok(Json(app.archive(id, form.archived)?))
}

async fn send_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Prompt>,
) -> WebResult<impl IntoResponse> {
    Ok((StatusCode::ACCEPTED, Json(app.send(id, form.prompt).await?)))
}

/// `POST /api/v1/threads/{id}/guest-share`: the HTTP twin of the
/// `guestShare.create` websocket method, so the desktop client can mint the
/// same link the web app does. The same `guestSharingEnabled` setting T3 keeps
/// in Settings > Labs gates it, and the credential appears in the link exactly
/// once because only its hash is stored.
async fn create_guest_share_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<Json<serde_json::Value>> {
    if app
        .store
        .thread(id)
        .map_err(|error| ApiError::bad(error.to_string()))?
        .is_none()
    {
        return Err(ApiError::bad("This thread cannot be shared."));
    }
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    if settings.get("guestSharingEnabled") != Some(&serde_json::Value::Bool(true)) {
        return Err(ApiError::forbidden(
            "Guest links are off. Turn them on in Settings > Labs.",
        ));
    }
    let created = crate::guest::create_share(&app, id).map_err(ApiError::bad)?;
    Ok(Json(serde_json::json!({
        "url": format!("/guest?share={}&credential={}", created.id, created.credential),
        "shareId": created.id,
    })))
}

/// `GET /api/v1/settings`: the merged server settings, the same object the
/// settings UI reads. `POST` takes one `{key, value}` pair and merges it, so a
/// single toggle can be written without the caller holding the whole blob.
async fn server_settings_read_json(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    Ok(Json(settings))
}

#[derive(Deserialize)]
struct ServerSettingPatch {
    key: String,
    value: serde_json::Value,
}

async fn server_settings_write_json(
    State(app): State<App>,
    Json(patch): Json<ServerSettingPatch>,
) -> WebResult<Json<serde_json::Value>> {
    if patch.key.trim().is_empty() || patch.key.starts_with("__") {
        return Err(ApiError::bad("That setting cannot be written here."));
    }
    let mut stored: serde_json::Map<String, serde_json::Value> = app
        .store
        .server_settings_json()
        .map_err(|error| ApiError::bad(error.to_string()))?
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    stored.insert(patch.key.trim().to_string(), patch.value);
    // The same gate as every other route: a sensitive MCP value written through
    // the generic settings route still goes to the store, never to the blob.
    crate::ws::save_server_settings(&app, &mut stored).map_err(ApiError::bad)?;
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    Ok(Json(settings))
}

/// `GET /api/v1/provider-instances`: every stored provider instance, each with
/// its own live sign-in state (its driver's status command, run with that
/// instance's environment). `POST` takes one `ProviderInstanceMutation`.
async fn provider_instances_json(State(app): State<App>) -> WebResult<Json<serde_json::Value>> {
    let list = crate::provider_instances::list_json(&app)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(list))
}

async fn provider_instances_mutate_json(
    State(app): State<App>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let result = crate::provider_instances::mutate(&app, &body)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(result))
}

/// `POST /api/v1/provider-auth/state`: the live sign-in flow for one
/// instance, or idle with that account's own CLI answer. T3 carries this over
/// `provider.auth.subscribe`; the desktop asks for it while a dialog is open,
/// so the same state is one request here.
async fn provider_auth_state_json(
    State(app): State<App>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let state = crate::provider_auth::state(&app, &body)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(state))
}

/// `POST /api/v1/provider-auth/start`: begin one method's flow for an instance.
async fn provider_auth_start_json(
    State(app): State<App>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let state = crate::provider_auth::start(&app, &body)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(state))
}

/// `POST /api/v1/provider-auth/respond`: the credential form's values, or the
/// browser prompt's answer.
async fn provider_auth_respond_json(
    State(app): State<App>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let state = crate::provider_auth::respond(&app, &body)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(state))
}

/// `POST /api/v1/provider-auth/cancel`: stop the flow running on an instance
/// and answer with that account's own state, not the cancelled flow's line.
async fn provider_auth_cancel_json(
    State(app): State<App>,
    Json(body): Json<serde_json::Value>,
) -> WebResult<Json<serde_json::Value>> {
    let result = crate::provider_auth::cancel(&app, &body)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(result))
}

async fn cancel_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<StatusCode> {
    app.cancel(id).await?;
    Ok(StatusCode::ACCEPTED)
}

async fn events(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
) -> WebResult<impl IntoResponse> {
    let mut updates = app.updates.subscribe();
    let initial = view_snapshot(&app, id, principal)?;
    let initial = Event::default()
        .event("snapshot")
        .json_data(&initial)
        .map_err(|error| ApiError::from(anyhow::Error::new(error)))?;
    let stream = async_stream::stream! {
        let ended = app.auth.session_ended(principal);
        tokio::pin!(ended);
        tokio::select! {
            biased;
            _ = app.shutdown.cancelled() => return,
            _ = &mut ended => return,
            _ = std::future::ready(()) => {}
        }
        yield Ok::<Event, Infallible>(initial);
        loop {
            let update = tokio::select! {
                biased;
                _ = app.shutdown.cancelled() => break,
                _ = &mut ended => break,
                update = updates.recv() => update,
            };
            match update {
                Ok(updated) if updated != id => continue,
                Err(broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
            match view_snapshot(&app, id, principal) {
                Ok(value) => {
                    if let Ok(event) = Event::default().event("snapshot").json_data(value) {
                        yield Ok(event);
                    }
                }
                Err(error) => {
                    tracing::warn!(?error, thread = id, "Snapshot subscription ended");
                    break;
                }
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn thread_url(id: i64) -> String {
    format!("/?thread={id}")
}

fn thread_response<T>(id: i64, result: WebResult<T>) -> Response {
    let target = thread_url(id);
    form_response(result.map(|_| target.clone()), &target)
}

pub(crate) fn form_response(result: WebResult<String>, back: &str) -> Response {
    match result {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(ApiError(status, reason)) => {
            let content = panels::error_panel(&reason, back);
            (status, Html(content)).into_response()
        }
    }
}

pub(crate) fn validate_label<'a>(text: &'a str, max: usize, label: &str) -> WebResult<&'a str> {
    let text = text.trim();
    if text.is_empty() || text.len() > max || text.chars().any(char::is_control) {
        return Err(ApiError::bad(format!(
            "{label} must contain 1 to {max} bytes of text on one line"
        )));
    }
    Ok(text)
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn random_hex<const N: usize>() -> Result<String> {
    use std::fmt::Write;
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|error| anyhow::anyhow!("OS randomness unavailable: {error}"))?;
    let mut hex = String::with_capacity(N * 2);
    for byte in bytes {
        write!(&mut hex, "{byte:02x}").expect("Writing to a String succeeds");
    }
    Ok(hex)
}

pub fn local_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> Result<()> {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Gravel")
            .env("GIT_AUTHOR_EMAIL", "gravel@local")
            .env("GIT_COMMITTER_NAME", "Gravel")
            .env("GIT_COMMITTER_EMAIL", "gravel@local")
            .status()?;
        assert!(status.success(), "git {args:?} failed");
        Ok(())
    }

    fn repo_with_one_commit(dir: &Path) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        git(dir, &["init", "-q", "-b", "main"])?;
        std::fs::write(dir.join("README.md"), "fixture\n")?;
        git(dir, &["add", "README.md"])?;
        git(dir, &["commit", "-qm", "init"])?;
        Ok(())
    }

    fn web(error: ApiError) -> anyhow::Error {
        anyhow::anyhow!("{}: {}", error.status(), error.message())
    }

    #[tokio::test]
    async fn a_worktree_thread_gets_the_managed_path_and_reuses_it() -> Result<()> {
        let holder = tempfile::tempdir()?;
        let repo = holder.path().join("demo");
        repo_with_one_commit(&repo)?;
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project(repo.to_str().unwrap(), "Demo")?;
        let server = Server::new(store, holder.path().join("worktrees"), None, None)?;
        let app = &server.app;

        // Upstream's layout: <root>/<repo>/<branch>.
        let first = app.worktree(&project, "feature/one").await.map_err(web)?;
        let expected = app.worktrees.join("demo").join("feature/one");
        assert_eq!(Path::new(&first), expected);
        assert!(expected.join(".git").exists());

        // A second thread on the same branch joins the worktree that is there
        // instead of failing on a second checkout of one branch.
        let again = app.worktree(&project, "feature/one").await.map_err(web)?;
        assert_eq!(again, first);

        // A path outside the managed root is not one of ours.
        assert!(app.managed_worktree_parts(&repo).is_none());
        assert_eq!(
            app.managed_worktree_parts(&expected),
            Some(("demo".to_string(), "feature/one".to_string()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_setup_script_runs_for_a_new_worktree_and_again_after_a_recreate() -> Result<()> {
        let holder = tempfile::tempdir()?;
        let repo = holder.path().join("demo");
        repo_with_one_commit(&repo)?;
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project(repo.to_str().unwrap(), "Demo")?;
        let mut patch = crate::store::ProjectPatch::default();
        patch.scripts_json = Some(
            serde_json::json!([{
                "id": "setup",
                "name": "Setup",
                "command": "printf '%s|%s' \"$T3CODE_PROJECT_ROOT\" \"$T3CODE_WORKTREE_PATH\" > setup.txt",
                "icon": "play",
                "runOnWorktreeCreate": true
            }])
            .to_string(),
        );
        store.update_project_full(project.id, &patch)?;
        let project = store.project(project.id)?.expect("project");
        let server = Server::new(store, holder.path().join("worktrees"), None, None)?;
        let app = &server.app;

        let path = app.worktree(&project, "wt-setup").await.map_err(web)?;
        let marker = std::fs::read_to_string(Path::new(&path).join("setup.txt"))?;
        assert_eq!(marker, format!("{}|{}", project.path, path));

        // The folder goes missing: the next turn lays it out again, setup too.
        std::fs::remove_dir_all(&path)?;
        let thread = app.store.add_thread(
            project.id,
            &path,
            &ThreadSettings {
                title: "Worktree thread".into(),
                provider: "codex".into(),
                model: None,
                writable: false,
            },
        )?;
        app.ensure_worktree(&thread).await.map_err(web)?;
        assert!(Path::new(&path).join(".git").exists());
        assert!(Path::new(&path).join("setup.txt").exists());
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_thread_removes_a_clean_worktree_and_keeps_a_dirty_one() -> Result<()> {
        let holder = tempfile::tempdir()?;
        let repo = holder.path().join("demo");
        repo_with_one_commit(&repo)?;
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project(repo.to_str().unwrap(), "Demo")?;
        let server = Server::new(store, holder.path().join("worktrees"), None, None)?;
        let app = &server.app;
        let settings = ThreadSettings {
            title: "Worktree thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        };

        let clean = app.worktree(&project, "wt-clean").await.map_err(web)?;
        let thread = app.store.add_thread(project.id, &clean, &settings)?;
        app.remove_managed_worktree(&thread);
        assert!(!Path::new(&clean).exists());

        let dirty = app.worktree(&project, "wt-dirty").await.map_err(web)?;
        std::fs::write(Path::new(&dirty).join("notes.txt"), "uncommitted\n")?;
        let thread = app.store.add_thread(project.id, &dirty, &settings)?;
        app.remove_managed_worktree(&thread);
        assert!(Path::new(&dirty).exists(), "an uncommitted change is kept");

        // A thread working in the project itself never takes it with it.
        let thread = app.store.add_thread(project.id, &project.path, &settings)?;
        app.remove_managed_worktree(&thread);
        assert!(Path::new(&project.path).exists());
        Ok(())
    }

    #[tokio::test]
    async fn deleting_one_of_two_threads_on_a_branch_keeps_their_worktree() -> Result<()> {
        let holder = tempfile::tempdir()?;
        let repo = holder.path().join("demo");
        repo_with_one_commit(&repo)?;
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project(repo.to_str().unwrap(), "Demo")?;
        let server = Server::new(store, holder.path().join("worktrees"), None, None)?;
        let app = &server.app;
        let settings = ThreadSettings {
            title: "Worktree thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        };

        // One branch, one folder: the second thread joins the worktree the
        // first one made.
        let path = app.worktree(&project, "wt-shared").await.map_err(web)?;
        let first = app.store.add_thread(project.id, &path, &settings)?;
        let second = app.store.add_thread(project.id, &path, &settings)?;

        // Deleting one of them keeps the folder the other still works in, as
        // upstream does when the worktree is not orphaned.
        app.remove_managed_worktree(&first);
        assert!(Path::new(&path).exists(), "the other thread is still on it");

        // The last thread on it takes the folder with it.
        app.store.archive(first.id, true)?;
        app.store.delete_thread(first.id)?;
        app.remove_managed_worktree(&second);
        assert!(!Path::new(&path).exists());
        Ok(())
    }

    #[tokio::test]
    async fn approval_can_only_be_consumed_once_in_its_own_thread() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Review".into(),
                provider: "codex-app".into(),
                model: None,
                writable: true,
            },
        )?;
        let server = Server::new(store, PathBuf::new(), None, None)?;
        let (sender, mut receiver) = mpsc::channel(1);
        server.app.approvals.lock().unwrap().insert(
            thread.id,
            ApprovalInbox {
                run_id: 12,
                sender,
                requests: BTreeMap::new(),
            },
        );
        server.app.record_approval(
            thread.id,
            ApprovalRequest {
                request_id: "item-5".into(),
                title: "Inspect build output".into(),
                details: "Local command".into(),
            },
        )?;
        let decision = ApprovalDecision {
            request_id: "12:item-5".into(),
            approved: false,
        };
        assert!(server.app.decide(thread.id + 1, decision.clone()).is_err());
        assert_eq!(server.app.snapshot(thread.id).unwrap().approvals.len(), 1);
        server.app.decide(thread.id, decision.clone()).unwrap();
        assert!(server.app.decide(thread.id, decision.clone()).is_err());
        let outcome = receiver.recv().await.unwrap();
        assert!(!outcome.approved);
        assert_eq!(outcome.request_id, "item-5");
        let snapshot = server.app.snapshot(thread.id).unwrap();
        assert!(snapshot.approvals.is_empty());
        assert!(snapshot.messages.last().unwrap().text.contains("Declined"));

        let (sender, mut receiver) = mpsc::channel(1);
        server.app.approvals.lock().unwrap().insert(
            thread.id,
            ApprovalInbox {
                run_id: 13,
                sender,
                requests: BTreeMap::new(),
            },
        );
        server.app.record_approval(
            thread.id,
            ApprovalRequest {
                request_id: "item-5".into(),
                title: "Run another command".into(),
                details: "Local command".into(),
            },
        )?;
        assert!(server.app.decide(thread.id, decision).is_err());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let next = server.app.snapshot(thread.id).unwrap().approvals.remove(0);
        assert_eq!(next.request_id, "13:item-5");
        server
            .app
            .decide(
                thread.id,
                ApprovalDecision {
                    request_id: next.request_id,
                    approved: true,
                },
            )
            .unwrap();
        assert_eq!(receiver.recv().await.unwrap().request_id, "item-5");
        Ok(())
    }

    #[tokio::test]
    async fn recorded_approval_alerts_opted_in_devices_once() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Review".into(),
                provider: "codex-app".into(),
                model: None,
                writable: true,
            },
        )?;
        let register = |device_id: &str, notify_on_approval: bool| {
            serde_json::from_value::<crate::agent_awareness::DeviceRegistrationRequest>(json!({
                "deviceId": device_id,
                "label": "Fixture",
                "platform": "web",
                "preferences": {
                    "liveActivitiesEnabled": false,
                    "notificationsEnabled": true,
                    "notifyOnApproval": notify_on_approval,
                    "notifyOnInput": true,
                    "notifyOnCompletion": true,
                    "notifyOnFailure": true
                }
            }))
            .expect("fixture registration parses")
        };
        store.awareness_upsert_device(&register("phone-1", true))?;
        store.awareness_upsert_device(&register("phone-quiet", false))?;
        let server = Server::new(store.clone(), PathBuf::new(), None, None)?;
        let (sender, _receiver) = mpsc::channel(1);
        server.app.approvals.lock().unwrap().insert(
            thread.id,
            ApprovalInbox {
                run_id: 21,
                sender,
                requests: BTreeMap::new(),
            },
        );
        server.app.record_approval(
            thread.id,
            ApprovalRequest {
                request_id: "item-9".into(),
                title: "Run cargo test".into(),
                details: "Shell command".into(),
            },
        )?;
        // Delivery is dispatched on a spawned task; poll the persisted
        // deliveries until the opted-in device's row lands.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let deliveries = store.awareness_deliveries(10)?;
            if !deliveries.is_empty() {
                assert_eq!(deliveries.len(), 1, "{deliveries:?}");
                assert_eq!(deliveries[0].device_id, "phone-1");
                assert_eq!(deliveries[0].phase, "waiting_for_approval");
                assert_eq!(deliveries[0].detail.as_deref(), Some("Run cargo test"));
                assert_eq!(deliveries[0].channel, "inbox");
                break;
            }
            assert!(std::time::Instant::now() < deadline, "approval delivery never landed");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The same request re-emitted must not alert a second time.
        server.app.record_approval(
            thread.id,
            ApprovalRequest {
                request_id: "item-9".into(),
                title: "Run cargo test".into(),
                details: "Shell command".into(),
            },
        )?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(store.awareness_deliveries(10)?.len(), 1);
        Ok(())
    }
}

/// The machine this server runs on. T3 names it in its sidebar and in the
/// provider toast ("Codex is not set up on <machine>"), so the label comes
/// from the host that would actually run the provider, not the client.
fn environment_json() -> serde_json::Value {
    let name = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "this machine".to_owned());
    serde_json::json!({ "name": name })
}
