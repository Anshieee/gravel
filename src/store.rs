use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;

use crate::{composer_image::{self, ComposerImage}, import_t3::LegacyDb};

#[derive(Clone)]
pub struct Store(Arc<Mutex<Connection>>);

fn delete_thread_rows(tx: &rusqlite::Transaction<'_>, id: i64) -> Result<()> {
    for table in [
        "run_diffs WHERE run_id IN (SELECT id FROM runs WHERE thread_id = ?1)",
        "runs WHERE thread_id = ?1",
        "prompt_queue WHERE thread_id = ?1",
        "schedules WHERE thread_id = ?1",
        "delegations WHERE child_id = ?1 OR parent_id = ?1",
        "thread_pins WHERE thread_id = ?1",
        "thread_settlements WHERE thread_id = ?1",
        "imported_t3_threads WHERE thread_id = ?1",
        "thread_issues WHERE thread_id = ?1",
        "thread_pull_requests WHERE thread_id = ?1",
        "agent_awareness_deliveries WHERE thread_id = ?1",
        "workflow_agent_starts WHERE thread_id = ?1",
        "guest_messages WHERE share_id IN (SELECT id FROM guest_shares WHERE thread_id = ?1)",
        "guest_shares WHERE thread_id = ?1",
        "messages WHERE thread_id = ?1",
    ] {
        tx.execute(&format!("DELETE FROM {table}"), [id])?;
    }
    tx.execute("DELETE FROM threads WHERE id = ?1", [id])?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct Project {
    pub id: i64,
    pub name: String,
    pub path: String,
    /// JSON `ModelSelection` (`{instanceId, model, options?}`) as stored upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_selection_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_thread_env_mode: Option<String>,
    #[serde(default)]
    pub auto_pull: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_path: Option<String>,
    /// JSON `ProjectIconOverride` as stored upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_icon_json: Option<String>,
    /// JSON array of upstream `ProjectScript` objects.
    pub scripts_json: String,
    /// JSON array of caller-added `{path, name}` tracked folders (discovered
    /// folders are merged in at read time, never stored here).
    pub tracked_folders_json: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    /// Epoch seconds; `0` only for rows predating the column before backfill.
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<i64>,
    #[serde(default)]
    pub has_custom_title: bool,
}

pub(crate) struct ProjectScript {
    pub id: i64,
    pub name: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Thread {
    pub id: i64,
    pub project_id: i64,
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    pub status: String,
    pub writable: bool,
    #[serde(skip)]
    pub(crate) full_access: bool,
    pub cwd: String,
    pub archived: bool,
    pub pinned: bool,
    /// True when this thread is a side chat of another thread (T3's
    /// `lineage.sideChat`): a conversation kept out of the sidebar list and
    /// shown beside its parent rather than in place of it.
    #[serde(default)]
    pub side_chat: bool,
    pub updated_at: i64,
    pub created_at: Option<i64>,
    pub archived_at: Option<i64>,
    #[serde(skip)]
    pub session_id: Option<String>,
    /// Snooze expiry (epoch millis) while snoozed; None = not snoozed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snoozed_at: Option<i64>,
    /// Last time the thread was opened in the workspace shell
    /// (epoch millis); the sidebar unread dot compares against it.
    #[serde(default)]
    pub last_visited_at: i64,
}

/// Per-thread sidebar-row extras (Settings → Appearance sidebar thread
/// rows): linked-issue count, first linked pull request number and
/// child-agent (subagent) count. Branch and running-terminal counts are
/// host facts the web layer adds at render time.
#[derive(Debug, Clone, Default)]
pub struct ThreadSidebarExtra {
    pub issues: usize,
    pub pull_request: Option<i64>,
    pub subagents: usize,
}

#[derive(Clone)]
pub struct ThreadSettings {
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    pub writable: bool,
}

impl Thread {
    /// The thread's runtime mode, named the way T3's `RuntimeMode` union
    /// names it: the permissions chip's value and the value the snapshot
    /// serves.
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

#[derive(Debug, Clone, Serialize)]
pub struct MessageImage {
    pub position: i64,
    pub filename: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: i64,
    pub thread_id: i64,
    pub role: String,
    pub text: String,
    pub created_at: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<MessageImage>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub id: i64,
    pub thread_id: i64,
    pub status: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunDiff {
    pub run_id: i64,
    pub before: Option<String>,
    pub after: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct ImportSummary {
    pub projects: usize,
    pub threads: usize,
    pub messages: usize,
    pub skipped_threads: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueuedPrompt {
    pub id: i64,
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub thread_id: i64,
    pub title: String,
    pub project: String,
    pub archived: bool,
    pub message_id: Option<i64>,
    pub excerpt: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Schedule {
    pub id: i64,
    pub thread_id: i64,
    pub title: String,
    pub prompt: String,
    pub next_at: i64,
    pub interval_seconds: Option<i64>,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_token: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_run_at: Option<i64>,
    pub run_count: i64,
    /// Upstream schedule type beyond interval/once/webhook:
    /// `"fixed_time"` for daily/weekly wall-clock schedules (UTC on
    /// this host), empty for the derived interval/once/webhook kinds.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schedule_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub time_of_day: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub weekdays: Vec<i64>,
}

/// One recorded webhook delivery for a schedule.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookDelivery {
    pub id: i64,
    pub schedule_id: i64,
    pub received_at: i64,
    pub method: String,
    pub content_type: Option<String>,
    pub body_bytes: i64,
    pub outcome: String,
    pub delivery_key: Option<String>,
    pub query: String,
    pub headers_json: String,
    pub body: String,
    pub rendered_prompt: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub title: String,
    pub details: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ThreadIssue {
    pub id: i64,
    pub tracker: String,
    pub scope: String,
    pub key: String,
    pub title: String,
    /// Tracker host the link was read through (upstream `ThreadIssueKey.host`);
    /// empty for rows predating host capture.
    #[serde(default)]
    pub host: String,
}

#[derive(Debug, Clone)]
pub struct GuestShare {
    pub id: String,
    pub thread_id: i64,
    pub credential_hash: String,
    pub host: String,
    pub created_at: i64,
    pub expires_at: i64,
    pub guest_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct GuestMessage {
    pub id: String,
    pub share_id: String,
    pub text: String,
    pub status: String,
    pub submitted_at: i64,
    pub attachments_json: String,
}

fn guest_message_row(row: &Row<'_>) -> rusqlite::Result<GuestMessage> {
    Ok(GuestMessage {
        id: row.get(0)?,
        share_id: row.get(1)?,
        text: row.get(2)?,
        status: row.get(3)?,
        submitted_at: row.get(4)?,
        attachments_json: row.get(5)?,
    })
}

/// One pull request linked to a thread, with the latest provider
/// snapshot synced onto it (upstream `ThreadPullRequestLink`): the
/// snapshot is refreshed by `pullRequests.reportState`'s consumer
/// re-reading the provider summary, never from the reported state
/// itself.
#[derive(Debug, Clone, Serialize)]
pub struct ThreadPullRequestLink {
    pub host: String,
    pub repository: String,
    pub number: i64,
    pub url: String,
    pub source: String,
    pub linked_at: i64,
    pub snapshot_json: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub thread: Thread,
    pub messages: Vec<Message>,
    pub runs: Vec<Run>,
    pub queue: Vec<QueuedPrompt>,
    pub parent_id: Option<i64>,
    pub children: Vec<i64>,
    pub approvals: Vec<ApprovalRequest>,
    pub issues: Vec<ThreadIssue>,
    pub pull_requests: Vec<ThreadPullRequestLink>,
    /// Commands the running provider advertised for the composer's slash
    /// menu. They belong to the live session, so the store never writes them:
    /// `App::snapshot` fills them in from the run's own report.
    #[serde(default)]
    pub commands: Vec<ThreadCommand>,
}

/// One command a provider advertises for the composer's slash menu, in T3's
/// shape: the word a person types after `/`, and what it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ThreadCommand {
    pub name: String,
    pub description: String,
}

const THREAD_COLUMNS: &str =
    "id, project_id, title, provider, model, status, writable, cwd, archived, session_id,
    EXISTS(SELECT 1 FROM thread_pins WHERE thread_id = threads.id) AS pinned, updated_at,
    snoozed_until, snoozed_at, last_visited_at, created_at, archived_at, side_chat";

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
        let tx = conn.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS projects (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                path TEXT NOT NULL UNIQUE,
                default_model_selection_json TEXT,
                default_thread_env_mode TEXT,
                auto_pull INTEGER NOT NULL DEFAULT 0,
                favicon_path TEXT,
                project_icon_json TEXT,
                scripts_json TEXT NOT NULL DEFAULT '[]',
                tracked_folders_json TEXT NOT NULL DEFAULT '[]',
                pinned_at INTEGER,
                archived_at INTEGER,
                created_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0,
                deleted_at INTEGER,
                has_custom_title INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS task_folders (
                root TEXT PRIMARY KEY,
                real_root TEXT,
                project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                project_root TEXT NOT NULL,
                anchor TEXT NOT NULL,
                project_path TEXT NOT NULL,
                project_is_worktree INTEGER NOT NULL DEFAULT 0,
                repositories_json TEXT NOT NULL DEFAULT '[]',
                created_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS project_commands (
                command_id TEXT PRIMARY KEY,
                mutation_type TEXT NOT NULL,
                result_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS usage_records (
                id INTEGER PRIMARY KEY,
                thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                provider TEXT NOT NULL,
                model TEXT,
                uncached_input_tokens INTEGER NOT NULL DEFAULT 0,
                cached_input_tokens INTEGER NOT NULL DEFAULT 0,
                cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                recorded_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS usage_records_time
                ON usage_records(recorded_at_ms, provider);
            CREATE TABLE IF NOT EXISTS threads (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL REFERENCES projects(id),
                title TEXT NOT NULL,
                provider TEXT NOT NULL,
                model TEXT,
                status TEXT NOT NULL DEFAULT 'idle',
                writable INTEGER NOT NULL DEFAULT 0,
                cwd TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0,
                session_id TEXT,
                updated_at INTEGER NOT NULL,
                created_at INTEGER,
                archived_at INTEGER,
                snoozed_until INTEGER,
                snoozed_at INTEGER,
                last_visited_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS project_scripts (
                id INTEGER PRIMARY KEY,
                project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                name TEXT NOT NULL,
                command TEXT NOT NULL,
                UNIQUE(project_id, name)
            );
            CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY,
                thread_id INTEGER NOT NULL REFERENCES threads(id),
                role TEXT NOT NULL,
                text TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS thread_pins (
                thread_id INTEGER PRIMARY KEY REFERENCES threads(id)
            );
            CREATE TABLE IF NOT EXISTS thread_settlements (
                thread_id INTEGER PRIMARY KEY REFERENCES threads(id)
            );
            CREATE TABLE IF NOT EXISTS imported_t3_threads (
                original_id TEXT PRIMARY KEY,
                thread_id INTEGER NOT NULL REFERENCES threads(id)
            );
            CREATE INDEX IF NOT EXISTS messages_thread ON messages(thread_id, id);
            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY,
                thread_id INTEGER NOT NULL REFERENCES threads(id),
                status TEXT NOT NULL,
                started_at INTEGER NOT NULL,
                ended_at INTEGER
            );
            CREATE INDEX IF NOT EXISTS runs_thread ON runs(thread_id, id);
            CREATE UNIQUE INDEX IF NOT EXISTS one_active_run ON runs(thread_id)
                WHERE status = 'running';
            CREATE TABLE IF NOT EXISTS run_diffs (
                run_id INTEGER PRIMARY KEY REFERENCES runs(id),
                before TEXT,
                after TEXT
            );
            CREATE TABLE IF NOT EXISTS prompt_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id INTEGER NOT NULL REFERENCES threads(id),
                prompt TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS prompt_queue_thread ON prompt_queue(thread_id, id);
            CREATE TABLE IF NOT EXISTS message_images (
                parent INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                filename TEXT NOT NULL,
                bytes BLOB NOT NULL,
                PRIMARY KEY(parent, position)
            );
            CREATE TABLE IF NOT EXISTS queued_images (
                parent INTEGER NOT NULL REFERENCES prompt_queue(id) ON DELETE CASCADE,
                position INTEGER NOT NULL,
                filename TEXT NOT NULL,
                bytes BLOB NOT NULL,
                PRIMARY KEY(parent, position)
            );
            CREATE TABLE IF NOT EXISTS delegations (
                child_id INTEGER PRIMARY KEY REFERENCES threads(id),
                parent_id INTEGER NOT NULL REFERENCES threads(id)
            );
            CREATE INDEX IF NOT EXISTS delegation_parent ON delegations(parent_id, child_id);
            CREATE TABLE IF NOT EXISTS thread_issues (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                tracker TEXT NOT NULL CHECK (tracker IN ('linear', 'jira', 'github')),
                scope TEXT NOT NULL,
                issue_key TEXT NOT NULL,
                title TEXT NOT NULL,
                host TEXT NOT NULL DEFAULT '',
                UNIQUE (thread_id, tracker, scope, issue_key)
            );
            CREATE TABLE IF NOT EXISTS thread_pull_requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                host TEXT NOT NULL,
                repository TEXT NOT NULL,
                number INTEGER NOT NULL,
                url TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT 'created',
                linked_at INTEGER NOT NULL DEFAULT 0,
                snapshot_json TEXT,
                UNIQUE (thread_id, host, repository, number)
            );
            CREATE TABLE IF NOT EXISTS pull_request_review_guides (
                host TEXT NOT NULL,
                repository TEXT NOT NULL,
                number INTEGER NOT NULL,
                head_sha TEXT NOT NULL,
                guide_json TEXT NOT NULL,
                generated_at TEXT NOT NULL,
                PRIMARY KEY (host, repository, number)
            );
            CREATE TABLE IF NOT EXISTS layout_command_approvals (
                project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
                kind TEXT NOT NULL,
                command_hash TEXT NOT NULL,
                approved_at TEXT NOT NULL,
                PRIMARY KEY (project_id, kind)
            );
            CREATE TABLE IF NOT EXISTS guest_shares (
                id TEXT PRIMARY KEY,
                thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                credential_hash TEXT NOT NULL,
                host TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                guest_name TEXT
            );
            CREATE TABLE IF NOT EXISTS guest_messages (
                id TEXT PRIMARY KEY,
                share_id TEXT NOT NULL REFERENCES guest_shares(id) ON DELETE CASCADE,
                text TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                submitted_at INTEGER NOT NULL,
                attachments_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS schedules (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                thread_id INTEGER NOT NULL REFERENCES threads(id),
                title TEXT NOT NULL DEFAULT '',
                prompt TEXT NOT NULL,
                next_at INTEGER NOT NULL,
                interval_seconds INTEGER,
                enabled INTEGER NOT NULL DEFAULT 1,
                webhook_token TEXT,
                created_at INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0,
                last_run_at INTEGER,
                run_count INTEGER NOT NULL DEFAULT 0,
                schedule_type TEXT NOT NULL DEFAULT '',
                time_of_day TEXT NOT NULL DEFAULT '',
                weekdays_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS oauth_clients (
                client_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                redirect_uris TEXT NOT NULL,
                software_id TEXT
            );
            CREATE TABLE IF NOT EXISTS oauth_codes (
                code TEXT PRIMARY KEY,
                client_id TEXT NOT NULL,
                redirect_uri TEXT NOT NULL,
                access TEXT NOT NULL,
                challenge TEXT NOT NULL,
                expires_at INTEGER NOT NULL,
                used INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS webhook_deliveries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                schedule_id INTEGER NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
                received_at INTEGER NOT NULL,
                method TEXT NOT NULL,
                content_type TEXT,
                body_bytes INTEGER NOT NULL,
                outcome TEXT NOT NULL,
                delivery_key TEXT,
                query TEXT NOT NULL DEFAULT '',
                headers_json TEXT NOT NULL DEFAULT '{}',
                body TEXT NOT NULL DEFAULT '',
                rendered_prompt TEXT,
                error TEXT
            );
            CREATE INDEX IF NOT EXISTS webhook_deliveries_schedule ON webhook_deliveries(schedule_id, id DESC);
            CREATE INDEX IF NOT EXISTS schedules_due ON schedules(next_at) WHERE enabled;
            CREATE TABLE IF NOT EXISTS server_settings (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS scheduled_dispatches (
                prompt_id INTEGER PRIMARY KEY REFERENCES prompt_queue(id) ON DELETE CASCADE,
                schedule_id INTEGER NOT NULL REFERENCES schedules(id),
                dispatched_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS schedule_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                schedule_id INTEGER NOT NULL REFERENCES schedules(id),
                prompt_id INTEGER NOT NULL DEFAULT 0,
                dispatched_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS schedule_runs_schedule
                ON schedule_runs(schedule_id, id);
            CREATE TABLE IF NOT EXISTS device_pairings (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                digest BLOB NOT NULL UNIQUE,
                label TEXT NOT NULL,
                access TEXT NOT NULL CHECK (access IN ('read-only', 'operator')),
                expires_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS device_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                digest BLOB NOT NULL UNIQUE,
                label TEXT NOT NULL,
                access TEXT NOT NULL CHECK (access IN ('read-only', 'operator', 'admin')),
                proof_key_thumbprint TEXT,
                created_at INTEGER NOT NULL,
                last_seen_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS dpop_replays (
                replay_key TEXT PRIMARY KEY,
                expires_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ws_tickets (
                digest BLOB PRIMARY KEY,
                use_ TEXT NOT NULL,
                device_id INTEGER,
                admin INTEGER NOT NULL DEFAULT 0,
                expires_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workflow_runs (
                run_id TEXT PRIMARY KEY,
                workflow TEXT NOT NULL,
                version INTEGER NOT NULL,
                idempotency_key TEXT NOT NULL,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                detail TEXT,
                result_json TEXT,
                pauses INTEGER NOT NULL DEFAULT 0,
                held INTEGER NOT NULL DEFAULT 0,
                parent_run_id TEXT,
                parent_step TEXT,
                input_json TEXT NOT NULL DEFAULT 'null',
                tags_json TEXT NOT NULL DEFAULT '[]',
                subject_json TEXT,
                started_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                ended_at TEXT,
                UNIQUE(workflow, idempotency_key)
            );
            CREATE INDEX IF NOT EXISTS workflow_runs_started ON workflow_runs(started_at DESC);
            CREATE TABLE IF NOT EXISTS workflow_steps (
                run_id TEXT NOT NULL,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                status TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                detail TEXT,
                thread_id TEXT,
                result_json TEXT,
                said TEXT,
                started_at TEXT NOT NULL,
                ended_at TEXT,
                PRIMARY KEY(run_id, name)
            );
            CREATE TABLE IF NOT EXISTS workflow_journal (
                run_id TEXT NOT NULL,
                action TEXT NOT NULL,
                value_json TEXT NOT NULL,
                PRIMARY KEY(run_id, action)
            );
            CREATE TABLE IF NOT EXISTS workflow_waits (
                run_id TEXT NOT NULL,
                name TEXT NOT NULL,
                kind TEXT NOT NULL,
                workflow TEXT NOT NULL,
                channel TEXT,
                token TEXT NOT NULL,
                request_json TEXT,
                schema_json TEXT,
                deadline TEXT,
                status TEXT NOT NULL DEFAULT 'open',
                answer_json TEXT,
                answered_by TEXT,
                created_at TEXT NOT NULL,
                PRIMARY KEY(run_id, name)
            );
            CREATE TABLE IF NOT EXISTS workflow_mail (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                signal_id TEXT NOT NULL UNIQUE,
                addr_kind TEXT NOT NULL,
                run_id TEXT,
                wait_name TEXT,
                workflow TEXT,
                channel TEXT,
                value_json TEXT NOT NULL,
                sender_json TEXT,
                delivered INTEGER NOT NULL DEFAULT 0,
                expires_at TEXT,
                created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workflow_kv (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workflow_agent_starts (
                key TEXT PRIMARY KEY,
                run_id TEXT NOT NULL,
                thread_id INTEGER NOT NULL,
                since_message_id INTEGER NOT NULL DEFAULT 0,
                created_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS workflow_references (
                run_id TEXT NOT NULL,
                kind TEXT NOT NULL,
                ref_key TEXT NOT NULL,
                address_json TEXT NOT NULL,
                state TEXT,
                title TEXT,
                url TEXT,
                steps_json TEXT NOT NULL DEFAULT '[]',
                origin TEXT NOT NULL,
                PRIMARY KEY(run_id, kind, ref_key)
            );
            CREATE TABLE IF NOT EXISTS workflow_pool_places (
                run_id TEXT NOT NULL,
                step_name TEXT NOT NULL,
                pool TEXT NOT NULL,
                place_limit INTEGER NOT NULL,
                granted INTEGER NOT NULL DEFAULT 0,
                priority INTEGER NOT NULL DEFAULT 0,
                requested_at TEXT NOT NULL,
                PRIMARY KEY(run_id, step_name)
            );
            CREATE TABLE IF NOT EXISTS workflow_hooks (
                workflow TEXT NOT NULL,
                name TEXT NOT NULL,
                token TEXT NOT NULL,
                PRIMARY KEY(workflow, name)
            );
            CREATE TABLE IF NOT EXISTS workflow_trigger_state (
                trigger_id TEXT PRIMARY KEY,
                workflow TEXT NOT NULL,
                next_at TEXT,
                state_json TEXT NOT NULL DEFAULT '{}',
                updated_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS agent_awareness_devices (
                device_id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                platform TEXT NOT NULL,
                ios_major_version INTEGER,
                android_api_level INTEGER,
                app_version TEXT,
                bundle_id TEXT,
                aps_environment TEXT,
                push_token TEXT,
                push_to_start_token TEXT,
                activity_push_token TEXT,
                endpoint_url TEXT,
                notifications_enabled INTEGER NOT NULL,
                notify_on_approval INTEGER NOT NULL,
                notify_on_input INTEGER NOT NULL,
                notify_on_completion INTEGER NOT NULL,
                notify_on_failure INTEGER NOT NULL,
                live_activities_enabled INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS agent_awareness_deliveries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                device_id TEXT NOT NULL,
                thread_id INTEGER NOT NULL REFERENCES threads(id),
                phase TEXT NOT NULL,
                headline TEXT NOT NULL,
                detail TEXT,
                deep_link TEXT NOT NULL,
                channel TEXT NOT NULL,
                status TEXT NOT NULL,
                provider_detail TEXT,
                http_status INTEGER,
                error TEXT,
                dedupe_key TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                UNIQUE(device_id, dedupe_key, channel)
            );
            CREATE INDEX IF NOT EXISTS agent_awareness_deliveries_device
                ON agent_awareness_deliveries(device_id, id DESC);",
        )?;
        tx.commit()?;
        // Older databases: schedules gained webhook_token after creation.
        let has_webhook_token = {
            let mut stmt = conn.prepare("PRAGMA table_info(schedules)")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            cols.iter().any(|col| col == "webhook_token")
        };
        if !has_webhook_token {
            conn.execute("ALTER TABLE schedules ADD COLUMN webhook_token TEXT", [])?;
        }
        for column in [
            "title TEXT NOT NULL DEFAULT ''",
            "created_at INTEGER NOT NULL DEFAULT 0",
            "updated_at INTEGER NOT NULL DEFAULT 0",
            "last_run_at INTEGER",
            "run_count INTEGER NOT NULL DEFAULT 0",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists = {
                let mut stmt = conn.prepare("PRAGMA table_info(schedules)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == name)
            };
            if !exists {
                conn.execute(&format!("ALTER TABLE schedules ADD COLUMN {column}"), [])?;
            }
        }
        // Older databases: a dispatch did not record when it fired, so there
        // was nothing to show as a schedule's run history.
        let has_dispatched_at = {
            let mut stmt = conn.prepare("PRAGMA table_info(scheduled_dispatches)")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            cols.iter().any(|col| col == "dispatched_at")
        };
        if !has_dispatched_at {
            conn.execute(
                "ALTER TABLE scheduled_dispatches ADD COLUMN dispatched_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Older databases: schedules gained fixed-time recurrence fields.
        for column in [
            "schedule_type TEXT NOT NULL DEFAULT ''",
            "time_of_day TEXT NOT NULL DEFAULT ''",
            "weekdays_json TEXT NOT NULL DEFAULT '[]'",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists = {
                let mut stmt = conn.prepare("PRAGMA table_info(schedules)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == name)
            };
            if !exists {
                conn.execute(
                    &format!("ALTER TABLE schedules ADD COLUMN {column}"),
                    [],
                )?;
            }
        }
        // Older databases: device sessions gained a DPoP proof-key binding.
        let has_proof_key = {
            let mut stmt = conn.prepare("PRAGMA table_info(device_sessions)")?;
            let cols = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            cols.iter().any(|col| col == "proof_key_thumbprint")
        };
        if !has_proof_key {
            conn.execute(
                "ALTER TABLE device_sessions ADD COLUMN proof_key_thumbprint TEXT",
                [],
            )?;
        }
        // Older databases: projects gained the upstream model fields + timestamps.
        for column in [
            "default_model_selection_json TEXT",
            "default_thread_env_mode TEXT",
            "auto_pull INTEGER NOT NULL DEFAULT 0",
            "favicon_path TEXT",
            "project_icon_json TEXT",
            "scripts_json TEXT NOT NULL DEFAULT '[]'",
            "tracked_folders_json TEXT NOT NULL DEFAULT '[]'",
            "pinned_at INTEGER",
            "archived_at INTEGER",
            "created_at INTEGER NOT NULL DEFAULT 0",
            "updated_at INTEGER NOT NULL DEFAULT 0",
            "deleted_at INTEGER",
            "has_custom_title INTEGER NOT NULL DEFAULT 0",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists = {
                let mut stmt = conn.prepare("PRAGMA table_info(projects)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == name)
            };
            if !exists {
                conn.execute(&format!("ALTER TABLE projects ADD COLUMN {column}"), [])?;
            }
        }
        // Older databases: threads gained snooze + last-visited columns.
        for column in [
            "snoozed_until INTEGER",
            "snoozed_at INTEGER",
            "last_visited_at INTEGER NOT NULL DEFAULT 0",
            "created_at INTEGER",
            "archived_at INTEGER",
            "side_chat INTEGER NOT NULL DEFAULT 0",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists = {
                let mut stmt = conn.prepare("PRAGMA table_info(threads)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == name)
            };
            if !exists {
                conn.execute(&format!("ALTER TABLE threads ADD COLUMN {column}"), [])?;
                if name == "side_chat" {
                    // A thread created before this column existed is never a
                    // side chat: the mark only ever arrives with a new thread.
                    conn.execute("UPDATE threads SET side_chat = 0", [])?;
                }
                if name == "last_visited_at" {
                    // Legacy threads start read at their last activity.
                    conn.execute(
                        "UPDATE threads SET last_visited_at = updated_at WHERE last_visited_at = 0",
                        [],
                    )?;
                }
            }
        }
        // Older databases: thread issues gained a host column.
        {
            let has_host = {
                let mut stmt = conn.prepare("PRAGMA table_info(thread_issues)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == "host")
            };
            if !has_host {
                conn.execute(
                    "ALTER TABLE thread_issues ADD COLUMN host TEXT NOT NULL DEFAULT ''",
                    [],
                )?;
            }
        }
        // Older databases: thread issues only accepted the Linear and Jira
        // trackers. A GitHub issue links the same way, and SQLite cannot widen
        // a CHECK in place, so the table is rebuilt once when its stored SQL
        // predates 'github'.
        {
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'thread_issues'",
                    [],
                    |row| row.get(0),
                )
                .unwrap_or_default();
            if !sql.is_empty() && !sql.contains("'github'") {
                conn.execute_batch(
                    "ALTER TABLE thread_issues RENAME TO thread_issues_old;
                     CREATE TABLE thread_issues (
                         id INTEGER PRIMARY KEY AUTOINCREMENT,
                         thread_id INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
                         tracker TEXT NOT NULL CHECK (tracker IN ('linear', 'jira', 'github')),
                         scope TEXT NOT NULL,
                         issue_key TEXT NOT NULL,
                         title TEXT NOT NULL,
                         host TEXT NOT NULL DEFAULT '',
                         UNIQUE (thread_id, tracker, scope, issue_key)
                     );
                     INSERT INTO thread_issues (id, thread_id, tracker, scope, issue_key, title, host)
                         SELECT id, thread_id, tracker, scope, issue_key, title, host
                         FROM thread_issues_old;
                     DROP TABLE thread_issues_old;",
                )?;
            }
        }
        // Older databases: thread pull requests gained the upstream
        // link fields (url/source/linkedAt) plus the synced snapshot.
        for column in [
            "url TEXT NOT NULL DEFAULT ''",
            "source TEXT NOT NULL DEFAULT 'created'",
            "linked_at INTEGER NOT NULL DEFAULT 0",
            "snapshot_json TEXT",
        ] {
            let name = column.split(' ').next().unwrap_or_default();
            let exists = {
                let mut stmt = conn.prepare("PRAGMA table_info(thread_pull_requests)")?;
                let cols = stmt
                    .query_map([], |row| row.get::<_, String>(1))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                cols.iter().any(|col| col == name)
            };
            if !exists {
                conn.execute(
                    &format!("ALTER TABLE thread_pull_requests ADD COLUMN {column}"),
                    [],
                )?;
            }
        }
        // Backfill creation timestamps for rows that predate the columns and
        // fold the legacy draft-inspector scripts into the upstream scripts list.
        let migrated_at = now_secs();
        conn.execute(
            "UPDATE projects SET created_at = ?1, updated_at = ?1
             WHERE created_at = 0 AND updated_at = 0",
            [migrated_at],
        )?;
        {
            let legacy: Vec<(i64, String, String)> = {
                let mut stmt = conn.prepare(
                    "SELECT project_id, name, command FROM project_scripts ORDER BY project_id, id",
                )?;
                stmt.query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut by_project: std::collections::HashMap<i64, Vec<String>> =
                std::collections::HashMap::new();
            for (project_id, name, command) in legacy {
                let slug = slugify_script_id(&name);
                let entry = format!(
                    "{{\"id\":{slug_json},\"name\":{name_json},\"command\":{cmd_json},\"icon\":\"play\",\"runOnWorktreeCreate\":false}}",
                    slug_json = serde_json::to_string(&slug).unwrap_or_else(|_| "\"script\"".into()),
                    name_json = serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".into()),
                    cmd_json = serde_json::to_string(&command).unwrap_or_else(|_| "\"\"".into()),
                );
                by_project.entry(project_id).or_default().push(entry);
            }
            for (project_id, entries) in by_project {
                conn.execute(
                    "UPDATE projects SET scripts_json = ?2 WHERE id = ?1 AND scripts_json = '[]'",
                    params![project_id, format!("[{}]", entries.join(","))],
                )?;
            }
        }
        Ok(Self(Arc::new(Mutex::new(conn))))
    }

    pub(crate) fn query<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut conn = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Database lock poisoned"))?;
        f(&mut conn)
    }

    pub fn recover_interrupted_runs(&self) -> Result<()> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO messages(thread_id, role, text, created_at)
                SELECT thread_id, 'status', 'Run interrupted by a server restart.', ?1
                FROM runs WHERE status = 'running'",
                [timestamp()],
            )?;
            tx.execute(
                "UPDATE runs SET status = 'interrupted', ended_at = ?1 WHERE status = 'running'",
                [timestamp()],
            )?;
            tx.execute(
                "UPDATE threads SET status = 'interrupted', updated_at = ?1 WHERE status = 'running'",
                [timestamp()],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    /// Active projects (soft-deleted rows excluded), upstream order
    /// `created_at ASC, id ASC`.
    pub fn projects(&self) -> Result<Vec<Project>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {PROJECT_COLUMNS} FROM projects WHERE deleted_at IS NULL \
                 ORDER BY created_at, id"
            ))?;
            Ok(stmt
                .query_map([], project_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn project(&self, id: i64) -> Result<Option<Project>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {PROJECT_COLUMNS} FROM projects \
                         WHERE id = ?1 AND deleted_at IS NULL"
                    ),
                    [id],
                    project_row,
                )
                .optional()?)
        })
    }

    /// Fetch a project including a soft-deleted tombstone (delete receipts).
    pub fn project_including_deleted(&self, id: i64) -> Result<Option<Project>> {
        self.query(|conn| {
            Ok(conn
                .query_row(&format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"), [id], project_row)
                .optional()?)
        })
    }

    pub fn update_project(
        &self,
        id: i64,
        name: Option<&str>,
        path: Option<&str>,
    ) -> Result<Option<Project>> {
        let mut patch = ProjectPatch::default();
        patch.title = name.map(str::to_string);
        patch.workspace_root = path.map(str::to_string);
        self.update_project_full(id, &patch)
    }

    /// Apply an upstream `project.update` patch. Present fields only; explicit
    /// nulls clear. `pinned`/`archived` keep their original timestamp when
    /// repeated; `updated_at` always advances. Returns the hydrated row.
    pub fn update_project_full(&self, id: i64, patch: &ProjectPatch) -> Result<Option<Project>> {
        self.query(|conn| {
            let Some(existing) = conn
                .query_row(
                    &format!(
                        "SELECT {PROJECT_COLUMNS} FROM projects \
                         WHERE id = ?1 AND deleted_at IS NULL"
                    ),
                    [id],
                    project_row,
                )
                .optional()?
            else {
                return Ok(None);
            };
            let now = now_secs();
            let pinned_at = match patch.pinned {
                Some(true) => Some(existing.pinned_at.unwrap_or(now)),
                Some(false) => None,
                None => existing.pinned_at,
            };
            let archived_at = match patch.archived {
                Some(true) => Some(existing.archived_at.unwrap_or(now)),
                Some(false) => None,
                None => existing.archived_at,
            };
            let name = patch.title.clone().unwrap_or_else(|| existing.name.clone());
            let has_custom_title = existing.has_custom_title || patch.title.is_some();
            conn.execute(
                "UPDATE projects SET name = ?2, path = ?3, \
                 default_model_selection_json = ?4, default_thread_env_mode = ?5, \
                 auto_pull = ?6, favicon_path = ?7, project_icon_json = ?8, \
                 scripts_json = ?9, tracked_folders_json = ?10, pinned_at = ?11, \
                 archived_at = ?12, updated_at = ?13, has_custom_title = ?14 WHERE id = ?1",
                params![
                    id,
                    name,
                    patch.workspace_root.clone().unwrap_or_else(|| existing.path.clone()),
                    match &patch.default_model_selection_json {
                        None => existing.default_model_selection_json.clone(),
                        Some(v) => v.clone(),
                    },
                    match &patch.default_thread_env_mode {
                        None => existing.default_thread_env_mode.clone(),
                        Some(v) => v.clone(),
                    },
                    patch.auto_pull.unwrap_or(existing.auto_pull),
                    match &patch.favicon_path {
                        None => existing.favicon_path.clone(),
                        Some(v) => v.clone(),
                    },
                    match &patch.project_icon_json {
                        None => existing.project_icon_json.clone(),
                        Some(v) => v.clone(),
                    },
                    patch.scripts_json.clone().unwrap_or_else(|| existing.scripts_json.clone()),
                    patch
                        .tracked_folders_json
                        .clone()
                        .unwrap_or_else(|| existing.tracked_folders_json.clone()),
                    pinned_at,
                    archived_at,
                    now,
                    has_custom_title,
                ],
            )?;
            // A scripts mutation via the project API replaces the legacy
            // draft-inspector list so the two never disagree afterwards.
            if patch.scripts_json.is_some() {
                conn.execute(
                    "DELETE FROM project_scripts WHERE project_id = ?1",
                    [id],
                )?;
            }
            Ok(Some(conn.query_row(
                &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"),
                [id],
                project_row,
            )?))
        })
    }

    /// Create a project with upstream defaults (`createdAt == updatedAt`).
    /// Refuses a root already owned by another active project; a soft-deleted
    /// tombstone at the same root is purged first so the root can be reused.
    #[allow(clippy::too_many_arguments)]
    pub fn create_project_full(
        &self,
        path: &str,
        name: &str,
        default_model_selection_json: Option<String>,
        default_thread_env_mode: Option<String>,
        auto_pull: bool,
        favicon_path: Option<String>,
        project_icon_json: Option<String>,
        scripts_json: &str,
        tracked_folders_json: &str,
    ) -> Result<Project> {
        self.query(|conn| {
            let owner = conn
                .query_row(
                    &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE path = ?1"),
                    [path],
                    project_row,
                )
                .optional()?;
            if let Some(owner) = owner {
                anyhow::ensure!(
                    owner.deleted_at.is_some(),
                    "another project already uses this workspace root"
                );
                conn.execute("DELETE FROM projects WHERE id = ?1", [owner.id])?;
            }
            let now = now_secs();
            conn.execute(
                "INSERT INTO projects (name, path, default_model_selection_json, \
                 default_thread_env_mode, auto_pull, favicon_path, project_icon_json, \
                 scripts_json, tracked_folders_json, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
                params![
                    name,
                    path,
                    default_model_selection_json,
                    default_thread_env_mode,
                    auto_pull,
                    favicon_path,
                    project_icon_json,
                    scripts_json,
                    tracked_folders_json,
                    now,
                ],
            )?;
            let id = conn.last_insert_rowid();
            Ok(conn.query_row(
                &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"),
                [id],
                project_row,
            )?)
        })
    }

    /// Upstream `commandId` idempotency: `(mutation_type, result_json)` receipt.
    pub(crate) fn project_command(&self, command_id: &str) -> Result<Option<(String, String)>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    "SELECT mutation_type, result_json FROM project_commands WHERE command_id = ?1",
                    [command_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    pub(crate) fn save_project_command(
        &self,
        command_id: &str,
        mutation_type: &str,
        result_json: &str,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO project_commands (command_id, mutation_type, result_json) \
                 VALUES (?1, ?2, ?3)",
                params![command_id, mutation_type, result_json],
            )?;
            Ok(())
        })
    }

    pub fn record_usage(&self, record: &UsageRecord) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO usage_records (thread_id, provider, model, uncached_input_tokens, \
                 cached_input_tokens, cache_creation_tokens, output_tokens, reasoning_tokens, \
                 recorded_at_ms) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    record.thread_id,
                    record.provider,
                    record.model,
                    record.uncached_input_tokens.max(0),
                    record.cached_input_tokens.max(0),
                    record.cache_creation_tokens.max(0),
                    record.output_tokens.max(0),
                    record.reasoning_tokens.max(0),
                    record.recorded_at_ms,
                ],
            )?;
            Ok(())
        })
    }

    pub fn usage_records_between(
        &self,
        since_ms: i64,
        until_ms: i64,
    ) -> Result<Vec<UsageRecord>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT thread_id, provider, model, uncached_input_tokens, cached_input_tokens, \
                 cache_creation_tokens, output_tokens, reasoning_tokens, recorded_at_ms \
                 FROM usage_records WHERE recorded_at_ms >= ?1 AND recorded_at_ms <= ?2 \
                 ORDER BY recorded_at_ms, id",
            )?;
            Ok(stmt
                .query_map(params![since_ms, until_ms], |row| {
                    Ok(UsageRecord {
                        thread_id: row.get(0)?,
                        provider: row.get(1)?,
                        model: row.get(2)?,
                        uncached_input_tokens: row.get(3)?,
                        cached_input_tokens: row.get(4)?,
                        cache_creation_tokens: row.get(5)?,
                        output_tokens: row.get(6)?,
                        reasoning_tokens: row.get(7)?,
                        recorded_at_ms: row.get(8)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub(crate) fn upsert_task_folder(&self, folder: &TaskFolder) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO task_folders (root, real_root, project_id, project_root, anchor, \
                 project_path, project_is_worktree, repositories_json, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
                 ON CONFLICT(root) DO UPDATE SET real_root = excluded.real_root, \
                 project_path = excluded.project_path, \
                 project_is_worktree = excluded.project_is_worktree, \
                 repositories_json = excluded.repositories_json",
                params![
                    folder.root,
                    folder.real_root,
                    folder.project_id,
                    folder.project_root,
                    folder.anchor,
                    folder.project_path,
                    folder.project_is_worktree,
                    folder.repositories_json,
                    folder.created_at,
                ],
            )?;
            Ok(())
        })
    }

    /// Every managed task-folder checkout recorded for one project
    /// (Settings → Projects checkouts list).
    pub(crate) fn task_folders_for_project(&self, project_id: i64) -> Result<Vec<TaskFolder>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT root, real_root, project_id, project_root, anchor, project_path, \
                 project_is_worktree, repositories_json, created_at FROM task_folders \
                 WHERE project_id = ?1 ORDER BY root",
            )?;
            let folders = stmt
                .query_map([project_id], task_folder_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(folders)
        })
    }

    pub(crate) fn delete_task_folder(&self, root: &str) -> Result<()> {
        self.query(|conn| {
            conn.execute("DELETE FROM task_folders WHERE root = ?1", [root])?;
            Ok(())
        })
    }

    /// Longest stored task-folder root that is-or-contains `path` (upstream
    /// lookup tries the named path; callers also try the canonical path).
    pub(crate) fn task_folder_containing(&self, path: &str) -> Result<Option<TaskFolder>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT root, real_root, project_id, project_root, anchor, project_path, \
                 project_is_worktree, repositories_json, created_at FROM task_folders",
            )?;
            let all = stmt
                .query_map([], task_folder_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let target = std::path::Path::new(path);
            Ok(all
                .into_iter()
                .filter(|folder| {
                    let root = std::path::Path::new(&folder.root);
                    target == root || target.starts_with(root)
                })
                .max_by_key(|folder| folder.root.len()))
        })
    }

    /// Soft-delete a project with no threads (`deletedAt == updatedAt`);
    /// returns the tombstone row. Deleted projects leave every listing.
    pub fn delete_project(&self, id: i64) -> Result<Option<Project>> {
        self.query(|conn| {
            let threads: i64 = conn.query_row(
                "SELECT COUNT(*) FROM threads WHERE project_id = ?1",
                [id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(threads == 0, "project still has threads");
            let project = conn
                .query_row(
                    &format!(
                        "SELECT {PROJECT_COLUMNS} FROM projects \
                         WHERE id = ?1 AND deleted_at IS NULL"
                    ),
                    [id],
                    project_row,
                )
                .optional()?;
            let Some(_project) = project else {
                return Ok(None);
            };
            let now = now_secs();
            conn.execute(
                "UPDATE projects SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            Ok(Some(conn.query_row(
                &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"),
                [id],
                project_row,
            )?))
        })
    }

    pub fn add_project(&self, path: &str, name: &str) -> Result<Project> {
        self.query(|conn| upsert_project(conn, path, name).map(|(project, _)| project))
    }

    pub fn threads(&self, archived: bool) -> Result<Vec<Thread>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {THREAD_COLUMNS} FROM threads WHERE archived = ?1
                ORDER BY pinned DESC, updated_at DESC, id DESC",
            ))?;
            Ok(stmt
                .query_map([archived], thread_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn project_scripts(&self, project_id: i64) -> Result<Vec<ProjectScript>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, name, command FROM project_scripts WHERE project_id = ?1 ORDER BY id",
            )?;
            Ok(stmt
                .query_map([project_id], |row| {
                    Ok(ProjectScript {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        command: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn add_project_script(
        &self,
        project_id: i64,
        name: &str,
        command: &str,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "INSERT INTO project_scripts (project_id, name, command) VALUES (?1, ?2, ?3)
                 ON CONFLICT(project_id, name) DO NOTHING",
                params![project_id, name, command],
            )? == 1)
        })
    }

    pub(crate) fn delete_project_script(&self, project_id: i64, id: i64) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "DELETE FROM project_scripts WHERE project_id = ?1 AND id = ?2",
                params![project_id, id],
            )?;
            Ok(())
        })
    }

    pub(crate) fn sidebar_thread_state(
        &self,
    ) -> Result<(
        std::collections::HashSet<i64>,
        std::collections::HashSet<i64>,
    )> {
        self.query(|conn| {
            let settled = conn
                .prepare("SELECT thread_id FROM thread_settlements")?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let limited = conn
                .prepare(
                    "SELECT t.id, m.text FROM threads t
                    JOIN messages m ON m.id = (
                        SELECT id FROM messages WHERE thread_id = t.id ORDER BY id DESC LIMIT 1
                    )
                    WHERE t.status = 'failed' AND m.role = 'status'",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
                .into_iter()
                .filter_map(|(id, text)| {
                    let text = text.to_ascii_lowercase();
                    [
                        "rate limit",
                        "usage limit",
                        "quota exceeded",
                        "exceeded your current quota",
                        "too many requests",
                        "insufficient_quota",
                    ]
                    .iter()
                    .any(|phrase| text.contains(phrase))
                    .then_some(id)
                })
                .collect();
            Ok((settled, limited))
        })
    }

    /// Sidebar-row extras for every thread (linked issues, first linked
    /// pull request, child-agent count) in three grouped queries.
    pub(crate) fn sidebar_extras(
        &self,
    ) -> Result<std::collections::HashMap<i64, ThreadSidebarExtra>> {
        self.query(|conn| {
            let mut extras: std::collections::HashMap<i64, ThreadSidebarExtra> =
                std::collections::HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT thread_id, COUNT(*) FROM thread_issues GROUP BY thread_id",
                )?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (thread_id, count) in rows {
                    extras.entry(thread_id).or_default().issues = count.max(0) as usize;
                }
            }
            {
                let mut stmt = conn.prepare(
                    "SELECT thread_id, number FROM thread_pull_requests \
                     ORDER BY thread_id, linked_at, id",
                )?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (thread_id, number) in rows {
                    let entry = extras.entry(thread_id).or_default();
                    if entry.pull_request.is_none() {
                        entry.pull_request = Some(number);
                    }
                }
            }
            {
                let mut stmt = conn.prepare(
                    "SELECT parent_id, COUNT(*) FROM delegations GROUP BY parent_id",
                )?;
                let rows = stmt
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (thread_id, count) in rows {
                    extras.entry(thread_id).or_default().subagents = count.max(0) as usize;
                }
            }
            Ok(extras)
        })
    }

    /// Total recorded provider tokens for one thread (the thread-details
    /// Usage limits / Context window surfaces).
    pub(crate) fn thread_token_total(&self, thread_id: i64) -> Result<i64> {
        self.query(|conn| {
            let total: i64 = conn.query_row(
                "SELECT COALESCE(SUM(uncached_input_tokens + cached_input_tokens \
                 + cache_creation_tokens + output_tokens + reasoning_tokens), 0) \
                 FROM usage_records WHERE thread_id = ?1",
                [thread_id],
                |row| row.get(0),
            )?;
            Ok(total)
        })
    }

    pub(crate) fn set_thread_settled(&self, id: i64, settled: bool) -> Result<bool> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let eligible = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?1 AND NOT archived AND status != 'running')",
                [id],
                |row| row.get::<_, bool>(0),
            )?;
            if !eligible {
                return Ok(false);
            }
            if settled {
                tx.execute(
                    "INSERT OR IGNORE INTO thread_settlements (thread_id) VALUES (?1)",
                    [id],
                )?;
            } else {
                tx.execute("DELETE FROM thread_settlements WHERE thread_id = ?1", [id])?;
            }
            tx.commit()?;
            Ok(true)
        })
    }

    /// Auto-settle sweep (upstream `sidebarAutoSettleAfterDays`):
    /// settle inactive threads untouched for `after_days`, optionally
    /// keeping threads that have a linked pull request. Returns the
    /// newly settled thread ids.
    pub fn auto_settle_threads(&self, after_days: i64, keep_pull_requests: bool) -> Result<Vec<i64>> {
        if after_days <= 0 {
            return Ok(Vec::new());
        }
        self.query(|conn| {
            let tx = conn.transaction()?;
            let cutoff = timestamp() / 1000 - after_days * 86_400;
            let mut stmt = tx.prepare(
                "SELECT t.id FROM threads t
                 WHERE NOT t.archived AND t.status != 'running' AND t.updated_at <= ?1
                   AND NOT EXISTS (SELECT 1 FROM thread_settlements s WHERE s.thread_id = t.id)
                   AND (?2 = 0 OR NOT EXISTS (
                       SELECT 1 FROM thread_pull_requests p WHERE p.thread_id = t.id))
                 ORDER BY t.id",
            )?;
            let ids = stmt
                .query_map(params![cutoff, keep_pull_requests as i64], |row| row.get::<_, i64>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            for id in &ids {
                tx.execute(
                    "INSERT OR IGNORE INTO thread_settlements (thread_id) VALUES (?1)",
                    params![id],
                )?;
            }
            tx.commit()?;
            Ok(ids)
        })
    }

    pub fn thread(&self, id: i64) -> Result<Option<Thread>> {
        self.query(|conn| thread_from(conn, id))
    }

    pub fn search(&self, query: &str) -> Result<Vec<SearchHit>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "WITH hits AS (
                    SELECT t.id, t.title, p.name, t.archived, NULL AS message_id,
                        '' AS excerpt, t.updated_at
                    FROM threads t JOIN projects p ON p.id = t.project_id
                    WHERE instr(lower(t.title), lower(?1)) > 0
                    UNION ALL
                    SELECT t.id, t.title, p.name, t.archived, m.id,
                        substr(m.text, max(1, instr(lower(m.text), lower(?1)) - 45), 180),
                        t.updated_at
                    FROM messages m JOIN threads t ON t.id = m.thread_id
                    JOIN projects p ON p.id = t.project_id
                    WHERE m.role IN ('user', 'assistant') AND instr(lower(m.text), lower(?1)) > 0
                )
                SELECT id, title, name, archived, message_id, excerpt FROM hits
                ORDER BY updated_at DESC, id DESC, message_id DESC LIMIT 80",
            )?;
            let rows = stmt.query_map([query], |row| {
                Ok(SearchHit {
                    thread_id: row.get(0)?,
                    title: row.get(1)?,
                    project: row.get(2)?,
                    archived: row.get(3)?,
                    message_id: row.get(4)?,
                    excerpt: row.get(5)?,
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn import_t3(&self, source: LegacyDb) -> Result<ImportSummary> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let mut summary = ImportSummary::default();
            let mut projects = HashMap::new();
            for project in source.projects {
                let (registered, created) = upsert_project(&tx, &project.path, &project.title)?;
                summary.projects += usize::from(created);
                projects.insert(project.id, registered);
            }
            for thread in source.threads {
                let exists = tx.query_row(
                    "SELECT 1 FROM imported_t3_threads WHERE original_id = ?1", [&thread.id],
                    |_| Ok(()),
                ).optional()?.is_some();
                if exists {
                    summary.skipped_threads += 1;
                    continue;
                }
                let cwd = thread.cwd.as_deref().filter(|value| !value.is_empty());
                let scratch_project;
                let project = if let Some(project) = projects.get(&thread.project_id) {
                    project
                } else if let Some(path) = cwd {
                    let name = Path::new(path).file_name().and_then(|name| name.to_str()).unwrap_or("Imported workspace");
                    let (registered, created) = upsert_project(&tx, path, name)?;
                    summary.projects += usize::from(created);
                    scratch_project = registered;
                    &scratch_project
                } else {
                    summary.skipped_threads += 1;
                    continue;
                };
                let cwd = cwd.unwrap_or(&project.path);
                let provider = legacy_provider(&thread.provider);
                tx.execute(
                    "INSERT INTO threads (project_id, title, provider, model, cwd, archived, updated_at)
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![project.id, thread.title, provider, thread.model, cwd, thread.archived,
                        thread.updated_at.saturating_mul(1000)],
                )?;
                let id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO imported_t3_threads (original_id, thread_id) VALUES (?1, ?2)",
                    params![thread.id, id],
                )?;
                if thread.pinned {
                    tx.execute("INSERT INTO thread_pins (thread_id) VALUES (?1)", [id])?;
                }
                for message in thread.messages {
                    tx.execute(
                        "INSERT INTO messages (thread_id, role, text, created_at) VALUES (?1, ?2, ?3, ?4)",
                        params![id, message.role, message.text, message.created_at],
                    )?;
                    summary.messages += 1;
                }
                summary.threads += 1;
            }
            tx.commit()?;
            Ok(summary)
        })
    }

    pub fn add_thread(
        &self,
        project_id: i64,
        cwd: &str,
        settings: &ThreadSettings,
    ) -> Result<Thread> {
        self.insert_thread(project_id, cwd, settings, None, false)
    }

    pub(crate) fn add_full_access_thread(
        &self,
        project_id: i64,
        cwd: &str,
        settings: &ThreadSettings,
    ) -> Result<Thread> {
        self.insert_thread(project_id, cwd, settings, None, true)
    }

    pub fn add_related_thread(
        &self,
        project_id: i64,
        cwd: &str,
        settings: &ThreadSettings,
        parent_id: Option<i64>,
    ) -> Result<Thread> {
        self.insert_thread(project_id, cwd, settings, parent_id, false)
    }

    fn insert_thread(
        &self,
        project_id: i64,
        cwd: &str,
        settings: &ThreadSettings,
        parent_id: Option<i64>,
        full_access: bool,
    ) -> Result<Thread> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO threads (project_id, title, provider, model, writable, cwd, updated_at, created_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    project_id,
                    settings.title,
                    settings.provider,
                    settings.model,
                    if full_access { 2 } else { i64::from(settings.writable) },
                    cwd,
                    timestamp(),
                    Some(timestamp()),
                ],
            )?;
            let child_id = tx.last_insert_rowid();
            if let Some(parent_id) = parent_id {
                tx.execute(
                    "INSERT INTO delegations (child_id, parent_id) VALUES (?1, ?2)",
                    params![child_id, parent_id],
                )?;
            }
            let thread = thread_from(&tx, child_id)?.context("Created thread disappeared")?;
            tx.commit()?;
            Ok(thread)
        })
    }

    /// Create a side chat of `parent_id`: its own thread row, marked
    /// `side_chat`, linked to the parent through the same delegation edge a
    /// subagent thread uses. The caller decides the provider and model - a
    /// side chat runs on whatever its parent runs on.
    pub fn create_side_thread(
        &self,
        parent_id: i64,
        project_id: i64,
        title: &str,
        provider: &str,
        model: Option<&str>,
        cwd: &str,
    ) -> Result<Thread> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "INSERT INTO threads (project_id, title, provider, model, writable, cwd, updated_at, created_at, side_chat)
                VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7, 1)",
                params![project_id, title, provider, model, cwd, timestamp(), Some(timestamp())],
            )?;
            let child_id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO delegations (child_id, parent_id) VALUES (?1, ?2)",
                params![child_id, parent_id],
            )?;
            let thread = thread_from(&tx, child_id)?.context("Created side thread disappeared")?;
            tx.commit()?;
            Ok(thread)
        })
    }

    pub fn update_settings(&self, id: i64, settings: &ThreadSettings) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE threads SET title = ?1,
                    session_id = CASE WHEN provider IS NOT ?2 OR model IS NOT ?3 OR (writable != 0) IS NOT ?4
                        THEN NULL ELSE session_id END,
                    writable = CASE WHEN writable = 2 AND provider = ?2 AND ?4 THEN 2 ELSE ?4 END,
                    provider = ?2, model = ?3, updated_at = ?5
                WHERE id = ?6 AND status != 'running'",
                params![
                    settings.title,
                    settings.provider,
                    settings.model,
                    settings.writable,
                    timestamp(),
                    id,
                ],
            )? == 1)
        })
    }

    /// Set a thread's access level - 0 approval-required, 1 auto-accept
    /// edits, 2 full access - the three runtime modes the composer's
    /// permissions chip offers. The `writable` column carries all three.
    pub fn set_thread_access(&self, id: i64, access: i64) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE threads SET writable = ?1, updated_at = ?2
                WHERE id = ?3 AND status != 'running'",
                params![access, timestamp(), id],
            )? == 1)
        })
    }

    pub fn archive(&self, id: i64, archived: bool) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE threads SET archived = ?1, updated_at = ?2,
                    archived_at = CASE WHEN ?1 THEN ?2 ELSE NULL END
                WHERE id = ?3 AND status != 'running'",
                params![archived, timestamp(), id],
            )? == 1)
        })
    }

    /// Hard-delete an archived thread and every row that belongs to it.
    pub fn delete_thread(&self, id: i64) -> Result<bool> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let archived: Option<bool> = tx
                .query_row("SELECT archived FROM threads WHERE id = ?1", [id], |row| {
                    Ok(row.get::<_, i64>(0)? != 0)
                })
                .optional()?;
            let Some(archived) = archived else {
                return Ok(false);
            };
            if !archived {
                anyhow::bail!("Archive the thread before deleting it");
            }
            delete_thread_rows(&tx, id)?;
            tx.commit()?;
            Ok(true)
        })
    }

    /// Delete a project and all of its threads in one transaction (`force`).
    /// Like upstream, the project row is soft-deleted (tombstone retained);
    /// its threads are removed durably first.
    pub fn delete_project_forced(&self, id: i64) -> Result<Option<Project>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let project = tx
                .query_row(
                    &format!(
                        "SELECT {PROJECT_COLUMNS} FROM projects \
                         WHERE id = ?1 AND deleted_at IS NULL"
                    ),
                    [id],
                    project_row,
                )
                .optional()?;
            let Some(_project) = project else {
                return Ok(None);
            };
            let thread_ids: Vec<i64> = tx
                .prepare("SELECT id FROM threads WHERE project_id = ?1")?
                .query_map([id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for thread_id in thread_ids {
                delete_thread_rows(&tx, thread_id)?;
            }
            let now = now_secs();
            tx.execute(
                "UPDATE projects SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            let tombstone = tx.query_row(
                &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE id = ?1"),
                [id],
                project_row,
            )?;
            tx.commit()?;
            Ok(Some(tombstone))
        })
    }

    /// Snooze a thread until the given epoch millis (upstream
    /// `thread.snooze`): stamps `snoozed_at` at the same instant.
    pub fn snooze_thread(&self, id: i64, until_millis: i64) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "UPDATE threads SET snoozed_until = ?2, snoozed_at = ?3 WHERE id = ?1 AND NOT archived",
                params![id, until_millis, timestamp()],
            )?;
            Ok(())
        })
    }

    /// Wake a snoozed thread now (upstream `thread.unsnooze`).
    pub fn unsnooze_thread(&self, id: i64) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "UPDATE threads SET snoozed_until = NULL, snoozed_at = NULL WHERE id = ?1",
                [id],
            )?;
            Ok(())
        })
    }

    /// Record a workspace-shell visit (sidebar unread tracking):
    /// only ever moves forward.
    pub fn mark_thread_visited(&self, id: i64) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "UPDATE threads SET last_visited_at = MAX(last_visited_at, ?2) WHERE id = ?1",
                params![id, timestamp()],
            )?;
            Ok(())
        })
    }

    pub fn pin(&self, id: i64, pinned: bool) -> Result<()> {
        self.query(|conn| {
            if pinned {
                conn.execute(
                    "INSERT OR IGNORE INTO thread_pins (thread_id) VALUES (?1)",
                    [id],
                )?;
            } else {
                conn.execute("DELETE FROM thread_pins WHERE thread_id = ?1", [id])?;
            }
            Ok(())
        })
    }

    pub fn snapshot(&self, id: i64) -> Result<Option<Snapshot>> {
        self.query(|conn| {
            let Some(thread) = thread_from(conn, id)? else {
                return Ok(None);
            };
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, role, text, created_at
                FROM messages WHERE thread_id = ?1 ORDER BY id",
            )?;
            let mut messages = stmt
                .query_map([id], message_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut stmt = conn.prepare(
                "SELECT i.parent, i.position, i.filename FROM message_images i
                 JOIN messages m ON m.id = i.parent WHERE m.thread_id = ?1
                 ORDER BY i.parent, i.position",
            )?;
            for image in stmt.query_map([id], |row| {
                Ok((row.get::<_, i64>(0)?, MessageImage {
                    position: row.get(1)?, filename: row.get(2)?,
                }))
            })? {
                let (parent, meta) = image?;
                if let Ok(index) = messages.binary_search_by_key(&parent, |m| m.id) {
                    messages[index].images.push(meta);
                }
            }
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, status, started_at, ended_at
                FROM runs WHERE thread_id = ?1 ORDER BY id",
            )?;
            let runs = stmt
                .query_map([id], run_row)?
                .collect::<rusqlite::Result<_>>()?;
            let mut stmt = conn
                .prepare("SELECT id, prompt FROM prompt_queue WHERE thread_id = ?1 ORDER BY id")?;
            let queue = stmt
                .query_map([id], queued_prompt_row)?
                .collect::<rusqlite::Result<_>>()?;
            let parent_id = conn
                .query_row(
                    "SELECT parent_id FROM delegations WHERE child_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            let mut stmt = conn.prepare(
                "SELECT child_id FROM delegations WHERE parent_id = ?1 ORDER BY child_id",
            )?;
            let children = stmt
                .query_map([id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut stmt = conn.prepare(
                "SELECT id, tracker, scope, issue_key, title, host FROM thread_issues WHERE thread_id = ?1 ORDER BY id",
            )?;
            let issues = stmt.query_map([id], |row| {
                Ok(ThreadIssue {
                    id: row.get(0)?, tracker: row.get(1)?, scope: row.get(2)?,
                    key: row.get(3)?, title: row.get(4)?, host: row.get(5)?,
                })
            })?.collect::<rusqlite::Result<_>>()?;
            let mut stmt = conn.prepare(
                "SELECT host, repository, number, url, source, linked_at, snapshot_json \
                 FROM thread_pull_requests WHERE thread_id = ?1 ORDER BY linked_at, id",
            )?;
            let pull_requests = stmt.query_map([id], |row| {
                Ok(ThreadPullRequestLink {
                    host: row.get(0)?,
                    repository: row.get(1)?,
                    number: row.get(2)?,
                    url: row.get(3)?,
                    source: row.get(4)?,
                    linked_at: row.get(5)?,
                    snapshot_json: row.get(6)?,
                })
            })?.collect::<rusqlite::Result<_>>()?;
            Ok(Some(Snapshot {
                thread,
                messages,
                runs,
                queue,
                parent_id,
                children,
                approvals: Vec::new(),
                issues,
                pull_requests,
                commands: Vec::new(),
            }))
        })
    }

    /// Issues linked to one thread, oldest link first.
    pub fn thread_issues(&self, thread_id: i64) -> Result<Vec<ThreadIssue>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, tracker, scope, issue_key, title, host FROM thread_issues \
                 WHERE thread_id = ?1 ORDER BY id",
            )?;
            let issues = stmt
                .query_map([thread_id], |row| {
                    Ok(ThreadIssue {
                        id: row.get(0)?,
                        tracker: row.get(1)?,
                        scope: row.get(2)?,
                        key: row.get(3)?,
                        title: row.get(4)?,
                        host: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(issues)
        })
    }

    pub fn link_issue(
        &self,
        thread_id: i64,
        tracker: &str,
        scope: &str,
        key: &str,
        title: &str,
    ) -> Result<bool> {
        self.link_issue_with_host(thread_id, tracker, "", scope, key, title)
    }

    pub fn link_issue_with_host(
        &self,
        thread_id: i64,
        tracker: &str,
        host: &str,
        scope: &str,
        key: &str,
        title: &str,
    ) -> Result<bool> {
        self.query(|conn| Ok(conn.execute(
            "INSERT INTO thread_issues (thread_id, tracker, scope, issue_key, title, host)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6
             WHERE (SELECT COUNT(*) FROM thread_issues WHERE thread_id = ?1) < 100
                OR EXISTS (SELECT 1 FROM thread_issues
                           WHERE thread_id = ?1 AND tracker = ?2 AND scope = ?3 AND issue_key = ?4)
             ON CONFLICT(thread_id, tracker, scope, issue_key) DO UPDATE SET title = excluded.title, host = excluded.host",
            params![thread_id, tracker, scope, key, title, host],
        )? != 0))
    }

    /// Record that `thread_id` works on pull request `number` of
    /// `repository` on `host` (the local half of upstream's
    /// `pullRequests.linkedThreads`). Returns whether a new row appeared.
    pub fn link_pull_request(
        &self,
        thread_id: i64,
        host: &str,
        repository: &str,
        number: i64,
    ) -> Result<bool> {
        self.link_pull_request_with_url(thread_id, host, repository, number, "")
    }

    /// Like `link_pull_request`, recording the pull request's URL (the
    /// `created` source: this thread's own review creation).
    pub fn link_pull_request_with_url(
        &self,
        thread_id: i64,
        host: &str,
        repository: &str,
        number: i64,
        url: &str,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "INSERT INTO thread_pull_requests \
                    (thread_id, host, repository, number, url, source, linked_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, 'created', ?6) \
                 ON CONFLICT(thread_id, host, repository, number) DO NOTHING",
                params![thread_id, host, repository, number, url, now_secs()],
            )? != 0)
        })
    }

    /// Store a freshly read provider snapshot on every link of one pull
    /// request, returning the thread ids whose snapshot actually changed
    /// (compared field-wise, ignoring `syncedAt`, like upstream's
    /// `snapshotFieldsEqual`). Unchanged links keep their old row so
    /// `syncedAt` does not churn on identical re-reads.
    pub fn sync_pull_request_snapshot(
        &self,
        host: &str,
        repository: &str,
        number: i64,
        snapshot_json: &str,
    ) -> Result<Vec<i64>> {
        let next: serde_json::Value = serde_json::from_str(snapshot_json)
            .unwrap_or(serde_json::Value::Null);
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT thread_id, snapshot_json FROM thread_pull_requests \
                 WHERE host = ?1 COLLATE NOCASE AND repository = ?2 COLLATE NOCASE \
                   AND number = ?3",
            )?;
            let rows = stmt
                .query_map(params![host, repository, number], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            let mut changed = Vec::new();
            for (thread_id, existing) in rows {
                let previous: serde_json::Value = existing
                    .as_deref()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or(serde_json::Value::Null);
                let mut a = previous.clone();
                let mut b = next.clone();
                if let serde_json::Value::Object(map) = &mut a {
                    map.remove("syncedAt");
                }
                if let serde_json::Value::Object(map) = &mut b {
                    map.remove("syncedAt");
                }
                if a != b {
                    conn.execute(
                        "UPDATE thread_pull_requests SET snapshot_json = ?1 \
                         WHERE thread_id = ?2 AND host = ?3 COLLATE NOCASE \
                           AND repository = ?4 COLLATE NOCASE AND number = ?5",
                        params![snapshot_json, thread_id, host, repository, number],
                    )?;
                    changed.push(thread_id);
                }
            }
            Ok(changed)
        })
    }

    /// Threads linked to one pull request, most recently updated first
    /// (upstream orders its linked threads that way). Host and repository
    /// match case-insensitively, as forge identities are case-folded.
    pub fn pull_request_threads(
        &self,
        host: &str,
        repository: &str,
        number: i64,
    ) -> Result<Vec<Thread>> {
        self.query(|conn| {
            // Qualified twin of THREAD_COLUMNS: the join would make bare
            // `id` ambiguous, and the pin subquery must use the alias.
            let mut stmt = conn.prepare(
                "SELECT t.id, t.project_id, t.title, t.provider, t.model, t.status,
                        t.writable, t.cwd, t.archived, t.session_id,
                        EXISTS(SELECT 1 FROM thread_pins WHERE thread_id = t.id) AS pinned,
                        t.updated_at
                 FROM threads t
                 JOIN thread_pull_requests l ON l.thread_id = t.id
                 WHERE l.host = ?1 COLLATE NOCASE AND l.repository = ?2 COLLATE NOCASE
                   AND l.number = ?3
                 ORDER BY t.updated_at DESC, t.id ASC",
            )?;
            let threads = stmt
                .query_map(params![host, repository, number], thread_row)?
                .collect::<rusqlite::Result<_>>()?;
            Ok(threads)
        })
    }

    /// The stored review guide for one pull request, as its JSON text,
    /// when one was generated for a head commit.
    pub fn review_guide(
        &self,
        host: &str,
        repository: &str,
        number: i64,
    ) -> Result<Option<(String, String)>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    "SELECT head_sha, guide_json FROM pull_request_review_guides
                     WHERE host = ?1 AND repository = ?2 AND number = ?3",
                    params![host, repository, number],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?)
        })
    }

    /// Persist (or replace) the review guide for one pull request.
    pub fn save_review_guide(
        &self,
        host: &str,
        repository: &str,
        number: i64,
        head_sha: &str,
        guide_json: &str,
        generated_at: &str,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO pull_request_review_guides
                    (host, repository, number, head_sha, guide_json, generated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(host, repository, number) DO UPDATE SET
                    head_sha = excluded.head_sha,
                    guide_json = excluded.guide_json,
                    generated_at = excluded.generated_at",
                params![host, repository, number, head_sha, guide_json, generated_at],
            )?;
            Ok(())
        })
    }

    /// Stored SHA-256 hash of the approved worktree layout command text
    /// for one project/kind, when approved.
    pub fn layout_command_approval_hash(
        &self,
        project_id: i64,
        kind: &str,
    ) -> Result<Option<String>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    "SELECT command_hash FROM layout_command_approvals
                     WHERE project_id = ?1 AND kind = ?2",
                    params![project_id, kind],
                    |row| row.get(0),
                )
                .optional()?)
        })
    }

    /// Record (`Some(hash)`) or withdraw (`None`) a layout-command
    /// approval for one project/kind.
    pub fn set_layout_command_approval(
        &self,
        project_id: i64,
        kind: &str,
        hash: Option<&str>,
        approved_at: &str,
    ) -> Result<()> {
        self.query(|conn| {
            match hash {
                Some(hash) => {
                    conn.execute(
                        "INSERT INTO layout_command_approvals
                            (project_id, kind, command_hash, approved_at)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(project_id, kind) DO UPDATE SET
                            command_hash = excluded.command_hash,
                            approved_at = excluded.approved_at",
                        params![project_id, kind, hash, approved_at],
                    )?;
                }
                None => {
                    conn.execute(
                        "DELETE FROM layout_command_approvals
                         WHERE project_id = ?1 AND kind = ?2",
                        params![project_id, kind],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn create_guest_share(
        &self,
        id: &str,
        thread_id: i64,
        credential_hash: &str,
        host: &str,
        created_at: i64,
        expires_at: i64,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO guest_shares (id, thread_id, credential_hash, host, created_at, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, thread_id, credential_hash, host, created_at, expires_at],
            )?;
            Ok(())
        })
    }

    pub fn guest_share(&self, id: &str) -> Result<Option<GuestShare>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, thread_id, credential_hash, host, created_at, expires_at, guest_name
                     FROM guest_shares WHERE id = ?1",
                    params![id],
                    |row| {
                        Ok(GuestShare {
                            id: row.get(0)?,
                            thread_id: row.get(1)?,
                            credential_hash: row.get(2)?,
                            host: row.get(3)?,
                            created_at: row.get(4)?,
                            expires_at: row.get(5)?,
                            guest_name: row.get(6)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    /// Set the guest display name once (first redeem wins, like upstream).
    pub fn redeem_guest_share(&self, id: &str, guest_name: &str) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE guest_shares SET guest_name = ?2
                 WHERE id = ?1 AND guest_name IS NULL",
                params![id, guest_name],
            )? != 0)
        })
    }

    pub fn add_guest_message(
        &self,
        id: &str,
        share_id: &str,
        text: &str,
        submitted_at: i64,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO guest_messages (id, share_id, text, status, submitted_at)
                 VALUES (?1, ?2, ?3, 'pending', ?4)",
                params![id, share_id, text, submitted_at],
            )?;
            Ok(())
        })
    }

    pub fn guest_messages(&self, share_id: &str) -> Result<Vec<GuestMessage>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, share_id, text, status, submitted_at, attachments_json
                 FROM guest_messages WHERE share_id = ?1 ORDER BY submitted_at ASC, id ASC",
            )?;
            Ok(stmt
                .query_map(params![share_id], guest_message_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Pending guest messages for one thread across its shares (owner UI).
    pub fn pending_guest_messages_for_thread(
        &self,
        thread_id: i64,
    ) -> Result<Vec<GuestMessage>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT m.id, m.share_id, m.text, m.status, m.submitted_at, m.attachments_json
                 FROM guest_messages m
                 JOIN guest_shares s ON s.id = m.share_id
                 WHERE s.thread_id = ?1 AND m.status = 'pending'
                 ORDER BY m.submitted_at ASC, m.id ASC",
            )?;
            Ok(stmt
                .query_map(params![thread_id], guest_message_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn set_guest_message_status(&self, id: &str, status: &str) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE guest_messages SET status = ?2 WHERE id = ?1 AND status = 'pending'",
                params![id, status],
            )? != 0)
        })
    }

    pub(crate) fn unlink_issue(&self, thread_id: i64, link_id: i64) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "DELETE FROM thread_issues WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, link_id],
            )? != 0)
        })
    }

    pub fn start_run(&self, thread_id: i64, prompt: &str) -> Result<Option<(Thread, i64)>> {
        self.start_run_with_images(thread_id, prompt, &[])
    }

    pub(crate) fn message_image(&self, thread: i64, message: i64, position: i64) -> Result<Option<Vec<u8>>> {
        self.query(|conn| Ok(conn.query_row(
            "SELECT i.bytes FROM message_images i JOIN messages m ON m.id = i.parent
             WHERE m.thread_id = ?1 AND m.id = ?2 AND i.position = ?3",
            params![thread, message, position], |row| row.get(0),
        ).optional()?))
    }

    pub(crate) fn start_run_with_images(&self, thread_id: i64, prompt: &str, images: &[ComposerImage]) -> Result<Option<(Thread, i64)>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let started = start_run(&tx, thread_id, prompt, images)?;
            tx.commit()?;
            Ok(started)
        })
    }

    pub fn enqueue(&self, thread_id: i64, prompt: &str) -> Result<Option<i64>> {
        self.enqueue_with_images(thread_id, prompt, &[])
    }

    pub(crate) fn enqueue_with_images(&self, thread_id: i64, prompt: &str, images: &[ComposerImage]) -> Result<Option<i64>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let inserted = tx.execute(
                "INSERT INTO prompt_queue (thread_id, prompt)
                SELECT id, ?2 FROM threads WHERE id = ?1 AND NOT archived
                    AND (SELECT COUNT(*) FROM prompt_queue WHERE thread_id = ?1) < 20",
                params![thread_id, prompt],
            )?;
            if inserted == 0 { return Ok(None); }
            let id = tx.last_insert_rowid();
            insert_images(&tx, "queued_images", id, images)?;
            tx.commit()?;
            Ok(Some(id))
        })
    }

    pub fn dequeue(&self, thread_id: i64, prompt_id: i64) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "DELETE FROM prompt_queue WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, prompt_id],
            )? == 1)
        })
    }

    pub fn start_queued_run(
        &self,
        thread_id: i64,
        scheduled: bool,
    ) -> Result<Option<(Thread, i64, String, Vec<ComposerImage>)>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let entry = tx
                .query_row(
                    "SELECT id, prompt FROM prompt_queue WHERE id = (
                        SELECT id FROM prompt_queue WHERE thread_id = ?1 ORDER BY id LIMIT 1
                    ) AND (NOT ?2 OR id IN (SELECT prompt_id FROM scheduled_dispatches))",
                    params![thread_id, scheduled],
                    queued_prompt_row,
                )
                .optional()?;
            let Some(entry) = entry else { return Ok(None) };
            let images = read_queued_images(&tx, entry.id)?;
            let Some((thread, run_id)) = start_run(&tx, thread_id, &entry.prompt, &images)? else {
                return Ok(None);
            };
            tx.execute("DELETE FROM prompt_queue WHERE id = ?1", [entry.id])?;
            tx.commit()?;
            Ok(Some((thread, run_id, entry.prompt, images)))
        })
    }

    /// Start one specific queued prompt (steering jumps the queue:
    /// the steered prompt runs next, ahead of older queued prompts).
    pub fn start_specific_queued_run(
        &self,
        thread_id: i64,
        prompt_id: i64,
    ) -> Result<Option<(Thread, i64, String, Vec<ComposerImage>)>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let entry = tx
                .query_row(
                    "SELECT id, prompt FROM prompt_queue WHERE thread_id = ?1 AND id = ?2",
                    params![thread_id, prompt_id],
                    queued_prompt_row,
                )
                .optional()?;
            let Some(entry) = entry else { return Ok(None) };
            let images = read_queued_images(&tx, entry.id)?;
            let Some((thread, run_id)) = start_run(&tx, thread_id, &entry.prompt, &images)? else {
                return Ok(None)
            };
            tx.execute("DELETE FROM prompt_queue WHERE id = ?1", [entry.id])?;
            tx.commit()?;
            Ok(Some((thread, run_id, entry.prompt, images)))
        })
    }

    pub fn schedules(&self, thread_id: i64) -> Result<Vec<Schedule>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules WHERE thread_id = ?1 ORDER BY enabled DESC, next_at DESC",
            )?;
            Ok(stmt
                .query_map([thread_id], schedule_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn add_schedule(
        &self,
        thread_id: i64,
        prompt: &str,
        delay_seconds: i64,
        interval_seconds: Option<i64>,
    ) -> Result<Schedule> {
        let title = schedule_title(prompt);
        self.add_schedule_titled(thread_id, &title, prompt, delay_seconds, interval_seconds)
    }

    pub fn add_schedule_titled(
        &self,
        thread_id: i64,
        title: &str,
        prompt: &str,
        delay_seconds: i64,
        interval_seconds: Option<i64>,
    ) -> Result<Schedule> {
        self.query(|conn| {
            let now = timestamp() / 1000;
            let title = if title.trim().is_empty() {
                schedule_title(prompt)
            } else {
                title.trim().to_string()
            };
            conn.execute(
                "INSERT INTO schedules (thread_id, title, prompt, next_at, interval_seconds, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![
                    thread_id,
                    title,
                    prompt,
                    now + delay_seconds,
                    interval_seconds,
                    now
                ],
            )?;
            Ok(conn.query_row(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules WHERE id = ?1",
                [conn.last_insert_rowid()],
                schedule_row,
            )?)
        })
    }

    /// Create a fixed-time (daily/weekly wall-clock, UTC) schedule.
    pub fn add_schedule_fixed_titled(
        &self,
        thread_id: i64,
        title: &str,
        prompt: &str,
        time_of_day: &str,
        weekdays: &[i64],
    ) -> Result<Schedule> {
        self.query(|conn| {
            let now = timestamp() / 1000;
            let next_at = next_fixed_time_epoch(time_of_day, weekdays, now)
                .ok_or_else(|| anyhow::anyhow!("invalid fixed time of day: {time_of_day}"))?;
            let title = if title.trim().is_empty() {
                schedule_title(prompt)
            } else {
                title.trim().to_string()
            };
            conn.execute(
                "INSERT INTO schedules (thread_id, title, prompt, next_at, interval_seconds, created_at, updated_at, schedule_type, time_of_day, weekdays_json)
                VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?5, 'fixed_time', ?6, ?7)",
                params![
                    thread_id,
                    title,
                    prompt,
                    next_at,
                    now,
                    time_of_day,
                    serde_json::to_string(weekdays).unwrap_or_else(|_| "[]".into())
                ],
            )?;
            Ok(conn.query_row(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules WHERE id = ?1",
                [conn.last_insert_rowid()],
                schedule_row,
            )?)
        })
    }

    /// Retarget an existing schedule onto a fixed-time recurrence.
    pub fn update_schedule_fixed_titled(
        &self,
        id: i64,
        title: &str,
        prompt: &str,
        time_of_day: &str,
        weekdays: &[i64],
        enabled: bool,
    ) -> Result<Option<Schedule>> {
        self.query(|conn| {
            let now = timestamp() / 1000;
            let next_at = next_fixed_time_epoch(time_of_day, weekdays, now)
                .ok_or_else(|| anyhow::anyhow!("invalid fixed time of day: {time_of_day}"))?;
            let title = if title.trim().is_empty() {
                schedule_title(prompt)
            } else {
                title.trim().to_string()
            };
            let updated = conn.execute(
                "UPDATE schedules SET title = ?2, prompt = ?3, next_at = ?4, interval_seconds = NULL, enabled = ?5, updated_at = ?6, schedule_type = 'fixed_time', time_of_day = ?7, weekdays_json = ?8 WHERE id = ?1",
                params![
                    id,
                    title,
                    prompt,
                    next_at,
                    enabled as i64,
                    now,
                    time_of_day,
                    serde_json::to_string(weekdays).unwrap_or_else(|_| "[]".into())
                ],
            )? == 1;
            if !updated {
                return Ok(None);
            }
            Ok(Some(conn.query_row(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules WHERE id = ?1",
                [id],
                schedule_row,
            )?))
        })
    }

    pub fn disable_schedule(&self, thread_id: i64, id: i64) -> Result<bool> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let disabled = tx.execute(
                "UPDATE schedules SET enabled = 0 WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, id],
            )? == 1;
            if disabled {
                tx.execute(
                    "DELETE FROM prompt_queue WHERE thread_id = ?1 AND id IN (
                        SELECT prompt_id FROM scheduled_dispatches WHERE schedule_id = ?2
                    )",
                    params![thread_id, id],
                )?;
            }
            tx.commit()?;
            Ok(disabled)
        })
    }

    pub fn set_schedule_enabled(&self, thread_id: i64, id: i64, enabled: bool) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE schedules SET enabled = ?3 WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, id, enabled as i64],
            )? == 1)
        })
    }

    pub fn delete_schedule(&self, thread_id: i64, id: i64) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "DELETE FROM schedules WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, id],
            )? == 1)
        })
    }

    pub fn update_schedule(
        &self,
        id: i64,
        prompt: &str,
        next_at: i64,
        interval_seconds: Option<i64>,
        enabled: bool,
    ) -> Result<Option<Schedule>> {
        let title = schedule_title(prompt);
        self.update_schedule_titled(id, &title, prompt, next_at, interval_seconds, enabled)
    }

    pub fn update_schedule_titled(
        &self,
        id: i64,
        title: &str,
        prompt: &str,
        next_at: i64,
        interval_seconds: Option<i64>,
        enabled: bool,
    ) -> Result<Option<Schedule>> {
        self.query(|conn| {
            let title = if title.trim().is_empty() {
                schedule_title(prompt)
            } else {
                title.trim().to_string()
            };
            let updated = conn.execute(
                "UPDATE schedules SET title = ?2, prompt = ?3, next_at = ?4, interval_seconds = ?5, enabled = ?6, updated_at = ?7, schedule_type = '', time_of_day = '', weekdays_json = '[]' WHERE id = ?1",
                params![
                    id,
                    title,
                    prompt,
                    next_at,
                    interval_seconds,
                    enabled as i64,
                    timestamp() / 1000
                ],
            )? == 1;
            if !updated {
                return Ok(None);
            }
            Ok(Some(conn.query_row(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules WHERE id = ?1",
                [id],
                schedule_row,
            )?))
        })
    }

    /// Every schedule across all threads (for the global scheduled-tasks surface).
    pub fn all_schedules(&self) -> Result<Vec<Schedule>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, thread_id, title, prompt, next_at, interval_seconds, enabled, webhook_token, created_at, updated_at, last_run_at, run_count, schedule_type, time_of_day, weekdays_json
                FROM schedules ORDER BY enabled DESC, next_at ASC, id ASC",
            )?;
            Ok(stmt
                .query_map([], schedule_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    /// Sparse stored server settings JSON (only keys a client patch set).
    pub fn server_settings_json(&self) -> Result<Option<String>> {
        self.query(|conn| {
            let found = conn.query_row(
                "SELECT json FROM server_settings WHERE id = 1",
                [],
                |row| row.get::<_, String>(0),
            );
            match found {
                Ok(json) => Ok(Some(json)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
    }

    /// Merge a sparse patch into the stored server-settings JSON
    /// (the settings-form write path; WS `server.updateSettings`
    /// applies its own command semantics on top of the same store).
    pub fn patch_server_settings(&self, patch: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        self.query(|conn| {
            let mut merged: serde_json::Map<String, serde_json::Value> = conn
                .query_row("SELECT json FROM server_settings WHERE id = 1", [], |row| {
                    row.get::<_, String>(0)
                })
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text).ok())
                .unwrap_or_default();
            for (key, value) in patch {
                merged.insert(key.clone(), value.clone());
            }
            let json = serde_json::to_string(&serde_json::Value::Object(merged))?;
            conn.execute(
                "INSERT INTO server_settings (id, json) VALUES (1, ?1)
                 ON CONFLICT(id) DO UPDATE SET json = excluded.json",
                params![json],
            )?;
            Ok(())
        })
    }

    pub fn set_server_settings_json(&self, json: &str) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO server_settings (id, json) VALUES (1, ?1)
                ON CONFLICT(id) DO UPDATE SET json = excluded.json",
                [json],
            )?;
            Ok(())
        })
    }

    /// (databaseBytes, reclaimableBytes, incrementalVacuumEnabled):
    /// page counts from PRAGMAs, freelist pages are reclaimable.
    pub fn database_storage(&self) -> Result<(i64, i64, bool)> {
        self.query(|conn| {
            let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
            let freelist: i64 = conn.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            Ok((
                page_count * page_size,
                freelist * page_size,
                auto_vacuum == 2,
            ))
        })
    }

    pub fn reclaim_database_space(&self) -> Result<()> {
        self.query(|conn| {
            let auto_vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
            if auto_vacuum == 2 {
                conn.execute_batch("PRAGMA incremental_vacuum;")?;
            } else {
                conn.execute_batch("VACUUM;")?;
            }
            Ok(())
        })
    }

    pub fn update_thread_workspace(
        &self,
        thread_id: i64,
        project_id: Option<i64>,
        cwd: &str,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE threads SET project_id = COALESCE(?2, project_id), cwd = ?3, updated_at = ?4 WHERE id = ?1",
                params![thread_id, project_id, cwd, timestamp() / 1000],
            )? == 1)
        })
    }

    /// The last runs of one schedule, newest first: `(prompt_id,
    /// dispatched_at)`. Runs fired before this table existed have no row, and
    /// the caller shows what it has rather than inventing entries.
    pub fn schedule_runs(&self, schedule_id: i64) -> Result<Vec<(i64, i64)>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT prompt_id, dispatched_at FROM schedule_runs \
                 WHERE schedule_id = ?1 ORDER BY id DESC LIMIT 20",
            )?;
            Ok(stmt
                .query_map([schedule_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
    }

    pub fn record_schedule_run(&self, id: i64) -> Result<()> {
        self.query(|conn| {
            let now = timestamp() / 1000;
            conn.execute(
                "UPDATE schedules SET last_run_at = ?2, run_count = run_count + 1, updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            Ok(())
        })
    }

    pub fn set_schedule_webhook_token(
        &self,
        thread_id: i64,
        id: i64,
        token: Option<&str>,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE schedules SET webhook_token = ?3 WHERE thread_id = ?1 AND id = ?2",
                params![thread_id, id, token],
            )? == 1)
        })
    }

    pub fn record_webhook_delivery(&self, delivery: &WebhookDelivery) -> Result<i64> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO webhook_deliveries (schedule_id, received_at, method, content_type, body_bytes, outcome, delivery_key, query, headers_json, body, rendered_prompt, error)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    delivery.schedule_id,
                    delivery.received_at,
                    delivery.method,
                    delivery.content_type,
                    delivery.body_bytes,
                    delivery.outcome,
                    delivery.delivery_key,
                    delivery.query,
                    delivery.headers_json,
                    delivery.body,
                    delivery.rendered_prompt,
                    delivery.error,
                ],
            )?;
            Ok(conn.last_insert_rowid())
        })
    }

    pub fn webhook_deliveries(&self, schedule_id: i64) -> Result<Vec<WebhookDelivery>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, schedule_id, received_at, method, content_type, body_bytes, outcome, delivery_key, query, headers_json, body, rendered_prompt, error
                FROM webhook_deliveries WHERE schedule_id = ?1 ORDER BY id DESC LIMIT 100",
            )?;
            Ok(stmt
                .query_map([schedule_id], webhook_delivery_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub fn webhook_delivery(&self, id: i64) -> Result<Option<WebhookDelivery>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    "SELECT id, schedule_id, received_at, method, content_type, body_bytes, outcome, delivery_key, query, headers_json, body, rendered_prompt, error
                    FROM webhook_deliveries WHERE id = ?1",
                    [id],
                    webhook_delivery_row,
                )
                .optional()?)
        })
    }

    pub fn register_oauth_client(
        &self,
        client_id: &str,
        name: &str,
        redirect_uris_json: &str,
        software_id: Option<&str>,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO oauth_clients (client_id, name, redirect_uris, software_id) VALUES (?1, ?2, ?3, ?4)",
                params![client_id, name, redirect_uris_json, software_id],
            )?;
            Ok(())
        })
    }

    pub fn oauth_client(&self, client_id: &str) -> Result<Option<(String, Vec<String>, Option<String>)>> {
        self.query(|conn| {
            let found = conn.query_row(
                "SELECT name, redirect_uris, software_id FROM oauth_clients WHERE client_id = ?1",
                [client_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            );
            match found {
                Ok((name, uris_json, software)) => {
                    let uris: Vec<String> = serde_json::from_str(&uris_json).unwrap_or_default();
                    Ok(Some((name, uris, software)))
                }
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(error) => Err(error.into()),
            }
        })
    }

    pub fn store_oauth_code(
        &self,
        code: &str,
        client_id: &str,
        redirect_uri: &str,
        access: &str,
        challenge: &str,
        expires_at: i64,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO oauth_codes (code, client_id, redirect_uri, access, challenge, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![code, client_id, redirect_uri, access, challenge, expires_at],
            )?;
            Ok(())
        })
    }

    /// Atomically take an unused, unexpired code: (client_id, redirect_uri, access, challenge).
    pub fn take_oauth_code(
        &self,
        code: &str,
        now: i64,
    ) -> Result<Option<(String, String, String, String)>> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let found = tx
                .query_row(
                    "SELECT client_id, redirect_uri, access, challenge FROM oauth_codes WHERE code = ?1 AND used = 0 AND expires_at > ?2",
                    params![code, now],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    },
                )
                .optional()?;
            if found.is_none() {
                return Ok(None);
            }
            tx.execute("UPDATE oauth_codes SET used = 1 WHERE code = ?1", [code])?;
            tx.commit()?;
            Ok(found)
        })
    }

    /// Records a verified DPoP proof `jti` until its acceptance window ends.
    /// Returns false when the same proof was already consumed (a replay).
    pub(crate) fn consume_dpop_replay(&self, replay_key: &str, expires_at: i64) -> Result<bool> {
        self.query(|conn| {
            let now = timestamp() / 1000;
            conn.execute("DELETE FROM dpop_replays WHERE expires_at <= ?1", [now])?;
            Ok(conn.execute(
                "INSERT OR IGNORE INTO dpop_replays (replay_key, expires_at) VALUES (?1, ?2)",
                params![replay_key, expires_at],
            )? != 0)
        })
    }

    pub(crate) fn insert_ws_ticket(
        &self,
        digest: &[u8],
        use_: &str,
        device_id: Option<i64>,
        admin: bool,
        expires_at: i64,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute("DELETE FROM ws_tickets WHERE expires_at <= ?1", [expires_at])?;
            conn.execute(
                "INSERT INTO ws_tickets (digest, use_, device_id, admin, expires_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![digest, use_, device_id, admin as i64, expires_at],
            )?;
            Ok(())
        })
    }

    pub(crate) fn peek_ws_ticket(
        &self,
        digest: &[u8],
        now: i64,
    ) -> Result<Option<(String, Option<i64>, bool, i64)>> {
        self.query(|conn| {
            conn.execute("DELETE FROM ws_tickets WHERE expires_at <= ?1", [now])?;
            Ok(conn
                .query_row(
                    "SELECT use_, device_id, admin, expires_at FROM ws_tickets WHERE digest = ?1",
                    [digest],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get::<_, i64>(2)? != 0,
                            row.get(3)?,
                        ))
                    },
                )
                .optional()?)
        })
    }

    pub(crate) fn delete_ws_ticket(&self, digest: &[u8]) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute("DELETE FROM ws_tickets WHERE digest = ?1", [digest])? != 0)
        })
    }

    pub fn dispatch_schedules(&self) -> Result<(Vec<i64>, Vec<i64>)> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            let now = timestamp() / 1000;
            let due = {
                let mut stmt = tx.prepare(
                    "SELECT s.id, s.thread_id, s.title, s.prompt, s.next_at, s.interval_seconds, s.enabled, s.webhook_token, s.created_at, s.updated_at, s.last_run_at, s.run_count, s.schedule_type, s.time_of_day, s.weekdays_json
                    FROM schedules s JOIN threads t ON t.id = s.thread_id
                    WHERE s.enabled AND s.next_at <= ?1 AND NOT t.archived
                        AND (SELECT COUNT(*) FROM prompt_queue q WHERE q.thread_id = t.id) < 20
                        AND NOT EXISTS (SELECT 1 FROM scheduled_dispatches d WHERE d.schedule_id = s.id)
                    ORDER BY s.next_at, s.id LIMIT 64",
                )?;
                stmt.query_map([now], schedule_row)?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut changed = Vec::new();
            for item in due {
                if tx.execute(
                    "INSERT INTO prompt_queue (thread_id, prompt)
                    SELECT ?1, ?2 WHERE (SELECT COUNT(*) FROM prompt_queue WHERE thread_id = ?1) < 20",
                    params![item.thread_id, item.prompt],
                )? == 0 {
                    continue;
                }
                let prompt_id = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO scheduled_dispatches (prompt_id, schedule_id, dispatched_at) \
                     VALUES (?1, ?2, ?3)",
                    params![prompt_id, item.id, now],
                )?;
                // The dispatch row above is deleted with the queued prompt
                // once it is consumed, so the run itself is recorded here.
                tx.execute(
                    "INSERT INTO schedule_runs (schedule_id, prompt_id, dispatched_at) \
                     VALUES (?1, ?2, ?3)",
                    params![item.id, prompt_id, now],
                )?;
                tx.execute(
                    "UPDATE schedules SET last_run_at = ?2, run_count = run_count + 1, updated_at = ?2 WHERE id = ?1",
                    params![item.id, now],
                )?;
                if item.schedule_type == "fixed_time" {
                    match next_fixed_time_epoch(&item.time_of_day, &item.weekdays, item.next_at) {
                        Some(next) => {
                            tx.execute("UPDATE schedules SET next_at = ?1 WHERE id = ?2", params![next, item.id])?;
                        }
                        None => {
                            tx.execute("UPDATE schedules SET enabled = 0, updated_at = ?2 WHERE id = ?1", params![item.id, now])?;
                        }
                    }
                } else if let Some(interval) = item.interval_seconds.filter(|value| *value > 0) {
                    let intervals = (now - item.next_at) / interval + 1;
                    let next = item.next_at.saturating_add(intervals.saturating_mul(interval));
                    tx.execute("UPDATE schedules SET next_at = ?1 WHERE id = ?2", params![next, item.id])?;
                } else {
                    tx.execute("UPDATE schedules SET enabled = 0, updated_at = ?2 WHERE id = ?1", params![item.id, now])?;
                }
                changed.push(item.thread_id);
            }
            let ready = {
                let mut stmt = tx.prepare(
                    "SELECT t.id FROM threads t WHERE NOT t.archived AND t.status != 'running'
                    AND (SELECT id FROM prompt_queue q WHERE q.thread_id = t.id ORDER BY id LIMIT 1)
                        IN (SELECT prompt_id FROM scheduled_dispatches)
                    ORDER BY t.id",
                )?;
                stmt.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?
            };
            tx.commit()?;
            changed.sort_unstable();
            changed.dedup();
            Ok((changed, ready))
        })
    }

    pub fn add_message(&self, thread_id: i64, role: &str, text: &str) -> Result<i64> {
        self.query(|conn| insert_message(conn, thread_id, role, text))
    }

    pub fn append_text(&self, message_id: i64, text: &str) -> Result<()> {
        self.query(|conn| {
            anyhow::ensure!(
                conn.execute(
                    "UPDATE messages SET text = text || ?1 WHERE id = ?2 AND role = 'assistant'",
                    params![text, message_id]
                )? == 1,
                "Assistant message has disappeared"
            );
            Ok(())
        })
    }

    /// Set a thread's provider session id unconditionally (session
    /// import; `set_session` is the running-only variant).
    pub fn set_session_id(&self, thread_id: i64, session_id: &str) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "UPDATE threads SET session_id = ?1 WHERE id = ?2",
                params![session_id, thread_id],
            )?;
            Ok(())
        })
    }

    pub fn set_session(&self, thread_id: i64, session_id: &str) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "UPDATE threads SET session_id = ?1 WHERE id = ?2 AND status = 'running'",
                params![session_id, thread_id],
            )?;
            Ok(())
        })
    }

    pub fn finish_run(
        &self,
        thread_id: i64,
        run_id: i64,
        status: &str,
        notice: Option<&str>,
    ) -> Result<()> {
        self.query(|conn| {
            let tx = conn.transaction()?;
            if tx.execute(
                "UPDATE runs SET status = ?1, ended_at = ?2
                WHERE id = ?3 AND thread_id = ?4 AND status = 'running'",
                params![status, timestamp(), run_id, thread_id],
            )? == 0
            {
                return Ok(());
            }
            finish_thread(&tx, thread_id, status, notice)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn store_run_diff(
        &self,
        run_id: i64,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Result<()> {
        self.query(|conn| {
            conn.execute(
                "INSERT INTO run_diffs (run_id, before, after) VALUES (?1, ?2, ?3)
                ON CONFLICT(run_id) DO UPDATE SET before = excluded.before, after = excluded.after",
                params![run_id, before, after],
            )?;
            Ok(())
        })
    }

    pub fn run_diff(&self, thread_id: i64, run_id: i64) -> Result<Option<RunDiff>> {
        self.query(|conn| {
            Ok(conn.query_row(
                "SELECT r.id, d.before, d.after FROM runs r LEFT JOIN run_diffs d ON r.id = d.run_id
                WHERE r.thread_id = ?1 AND r.id = ?2",
                params![thread_id, run_id],
                |row| Ok(RunDiff { run_id: row.get(0)?, before: row.get(1)?, after: row.get(2)? }),
            ).optional()?)
        })
    }
}

fn insert_images(tx: &Transaction<'_>, table: &str, id: i64, images: &[ComposerImage]) -> Result<()> {
    if images.is_empty() {
        return Ok(());
    }
    let mut stmt = tx.prepare(&format!("INSERT INTO {table} (parent, position, filename, bytes) VALUES (?1, ?2, ?3, ?4)"))?;
    for (position, image) in images.iter().enumerate() {
        stmt.execute(params![id, position as i64, image.filename, image.bytes])?;
    }
    Ok(())
}

fn read_queued_images(tx: &Transaction<'_>, id: i64) -> Result<Vec<ComposerImage>> {
    let mut stmt = tx.prepare("SELECT filename, bytes FROM queued_images WHERE parent = ?1 ORDER BY position")?;
    stmt.query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))?
        .map(|row| {
            let (filename, bytes) = row?;
            Ok(ComposerImage { filename, mime: composer_image::image_mime(&bytes)?, bytes })
        }).collect()
}

fn start_run(tx: &Transaction<'_>, thread_id: i64, prompt: &str, images: &[ComposerImage]) -> Result<Option<(Thread, i64)>> {
    if tx.execute(
        "UPDATE threads SET status = 'running', updated_at = ?1
        WHERE id = ?2 AND status != 'running' AND NOT archived",
        params![timestamp(), thread_id],
    )? == 0
    {
        return Ok(None);
    }
    let thread = thread_from(tx, thread_id)?.context("Active thread disappeared")?;
    tx.execute(
        "DELETE FROM thread_settlements WHERE thread_id = ?1",
        [thread_id],
    )?;
    let message = insert_message(tx, thread_id, "user", prompt)?;
    insert_images(tx, "message_images", message, images)?;
    tx.execute(
        "INSERT INTO runs (thread_id, status, started_at) VALUES (?1, 'running', ?2)",
        params![thread_id, timestamp()],
    )?;
    Ok(Some((thread, tx.last_insert_rowid())))
}

fn finish_thread(
    tx: &Transaction<'_>,
    thread_id: i64,
    status: &str,
    notice: Option<&str>,
) -> Result<()> {
    if let Some(notice) = notice {
        insert_message(tx, thread_id, "status", notice)?;
    }
    tx.execute(
        "UPDATE threads SET status = ?1, updated_at = ?2 WHERE id = ?3",
        params![status, timestamp(), thread_id],
    )?;
    Ok(())
}

fn insert_message(conn: &Connection, thread_id: i64, role: &str, text: &str) -> Result<i64> {
    conn.execute(
        "INSERT INTO messages (thread_id, role, text, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![thread_id, role, text, timestamp() / 1000],
    )?;
    Ok(conn.last_insert_rowid())
}

fn project_row(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        path: row.get(2)?,
        default_model_selection_json: row.get(3)?,
        default_thread_env_mode: row.get(4)?,
        auto_pull: row.get::<_, i64>(5)? != 0,
        favicon_path: row.get(6)?,
        project_icon_json: row.get(7)?,
        scripts_json: row.get(8)?,
        tracked_folders_json: row.get(9)?,
        pinned_at: row.get(10)?,
        archived_at: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        deleted_at: row.get(14)?,
        has_custom_title: row.get::<_, i64>(15)? != 0,
    })
}

fn upsert_project(conn: &Connection, path: &str, name: &str) -> Result<(Project, bool)> {
    let now = now_secs();
    let created = conn.execute(
        "INSERT INTO projects (path, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?3) \
         ON CONFLICT(path) DO NOTHING",
        params![path, name, now],
    )? == 1;
    // A folder whose project entry was removed comes back when it is added
    // again. Without this the upsert hands back the tombstone, so the project
    // never reappears in a listing and its threads cannot be created: the
    // removal's soft delete has to be cleared on the way in.
    conn.execute(
        "UPDATE projects SET deleted_at = NULL, updated_at = ?2 \
         WHERE path = ?1 AND deleted_at IS NOT NULL",
        params![path, now],
    )?;
    let project = conn.query_row(
        &format!("SELECT {PROJECT_COLUMNS} FROM projects WHERE path = ?1"),
        [path],
        project_row,
    )?;
    Ok((project, created))
}

fn thread_row(row: &Row<'_>) -> rusqlite::Result<Thread> {
    let access: i64 = row.get(6)?;
    Ok(Thread {
        id: row.get(0)?,
        project_id: row.get(1)?,
        title: row.get(2)?,
        provider: row.get(3)?,
        model: row.get(4)?,
        status: row.get(5)?,
        writable: access != 0,
        full_access: access == 2,
        cwd: row.get(7)?,
        archived: row.get(8)?,
        session_id: row.get(9)?,
        pinned: row.get(10)?,
        updated_at: row.get(11).unwrap_or(0),
        snoozed_until: row.get(12).unwrap_or(None),
        snoozed_at: row.get(13).unwrap_or(None),
        last_visited_at: row.get(14).unwrap_or(0),
        created_at: row.get(15).unwrap_or(None),
        archived_at: row.get(16).unwrap_or(None),
        side_chat: row.get(17).unwrap_or(false),
    })
}

fn thread_from(conn: &Connection, id: i64) -> Result<Option<Thread>> {
    Ok(conn
        .query_row(
            &format!("SELECT {THREAD_COLUMNS} FROM threads WHERE id = ?1"),
            [id],
            thread_row,
        )
        .optional()?)
}

fn message_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        role: row.get(2)?,
        text: row.get(3)?,
        created_at: row.get(4)?,
        images: Vec::new(),
    })
}

fn run_row(row: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        status: row.get(2)?,
        started_at: row.get(3)?,
        ended_at: row.get(4)?,
    })
}

fn queued_prompt_row(row: &Row<'_>) -> rusqlite::Result<QueuedPrompt> {
    Ok(QueuedPrompt {
        id: row.get(0)?,
        prompt: row.get(1)?,
    })
}

fn webhook_delivery_row(row: &Row<'_>) -> rusqlite::Result<WebhookDelivery> {
    Ok(WebhookDelivery {
        id: row.get(0)?,
        schedule_id: row.get(1)?,
        received_at: row.get(2)?,
        method: row.get(3)?,
        content_type: row.get(4)?,
        body_bytes: row.get(5)?,
        outcome: row.get(6)?,
        delivery_key: row.get(7)?,
        query: row.get(8)?,
        headers_json: row.get(9)?,
        body: row.get(10)?,
        rendered_prompt: row.get(11)?,
        error: row.get(12)?,
    })
}

fn schedule_row(row: &Row<'_>) -> rusqlite::Result<Schedule> {
    let weekdays_json: String = row.get(14)?;
    let weekdays: Vec<i64> = serde_json::from_str(&weekdays_json).unwrap_or_default();
    Ok(Schedule {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        title: row.get(2)?,
        prompt: row.get(3)?,
        next_at: row.get(4)?,
        interval_seconds: row.get(5)?,
        enabled: row.get(6)?,
        webhook_token: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        last_run_at: row.get(10)?,
        run_count: row.get(11)?,
        schedule_type: row.get(12)?,
        time_of_day: row.get(13)?,
        weekdays,
    })
}

/// Next UTC epoch at which `time_of_day` (`HH:MM`) falls strictly after
/// `after`, restricted to `weekdays` (0 = Sunday; empty = every day).
pub(crate) fn next_fixed_time_epoch(
    time_of_day: &str,
    weekdays: &[i64],
    after: i64,
) -> Option<i64> {
    let (hour, minute) = time_of_day.split_once(':')?;
    let hour: i64 = hour.trim().parse().ok()?;
    let minute: i64 = minute.trim().parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let offset = hour * 3600 + minute * 60;
    let first_day = after.div_euclid(86_400);
    for add in 0..8 {
        let day = first_day + add;
        // 1970-01-01 was a Thursday (weekday 4, Sunday-first numbering).
        let weekday = (day + 4).rem_euclid(7);
        if !weekdays.is_empty() && !weekdays.contains(&weekday) {
            continue;
        }
        let candidate = day * 86_400 + offset;
        if candidate > after {
            return Some(candidate);
        }
    }
    None
}

fn schedule_title(prompt: &str) -> String {
    prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("Scheduled prompt")
        .chars()
        .take(200)
        .collect()
}

fn legacy_provider(provider: &str) -> &str {
    let lower = provider.to_ascii_lowercase();
    if lower.starts_with("codex") {
        "codex"
    } else if lower.starts_with("claude") {
        "claude"
    } else if lower.starts_with("opencode") {
        "opencode"
    } else {
        provider
    }
}

fn timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Epoch seconds for ISO-8601 project timestamps (`iso_utc` takes seconds).
pub(crate) fn now_secs() -> i64 {
    timestamp().div_euclid(1000)
}

/// Slug for legacy script ids: `^[a-z0-9][a-z0-9-]*$`, at most 24 chars.
pub(crate) fn slugify_script_id(name: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true; // suppress leading dashes
    for ch in name.trim().to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 24 {
            break;
        }
    }
    let slug = slug.trim_end_matches('-').to_string();
    if slug.is_empty() { "script".into() } else { slug }
}

pub(crate) const PROJECT_COLUMNS: &str = "id, name, path, default_model_selection_json, \
    default_thread_env_mode, auto_pull, favicon_path, project_icon_json, scripts_json, \
    tracked_folders_json, pinned_at, archived_at, created_at, updated_at, deleted_at, \
    has_custom_title";

/// Upstream `TaskFolder` row (see `packages/contracts/src/workspaceFolders.ts`).
#[derive(Debug, Clone)]
pub struct TaskFolder {
    pub root: String,
    pub real_root: Option<String>,
    pub project_id: i64,
    pub project_root: String,
    pub anchor: String,
    pub project_path: String,
    pub project_is_worktree: bool,
    /// JSON array of `{repositoryPath, worktreePath, name}`.
    pub repositories_json: String,
    pub created_at: i64,
}

fn task_folder_row(row: &Row<'_>) -> rusqlite::Result<TaskFolder> {
    Ok(TaskFolder {
        root: row.get(0)?,
        real_root: row.get(1)?,
        project_id: row.get(2)?,
        project_root: row.get(3)?,
        anchor: row.get(4)?,
        project_path: row.get(5)?,
        project_is_worktree: row.get::<_, i64>(6)? != 0,
        repositories_json: row.get(7)?,
        created_at: row.get(8)?,
    })
}

/// One provider-reported token-usage observation from a completed turn,
/// normalized across providers (uncached input excludes cache reads).
#[derive(Debug, Clone)]
pub struct UsageRecord {
    pub thread_id: i64,
    pub provider: String,
    pub model: Option<String>,
    pub uncached_input_tokens: i64,
    pub cached_input_tokens: i64,
    pub cache_creation_tokens: i64,
    pub output_tokens: i64,
    pub reasoning_tokens: i64,
    pub recorded_at_ms: i64,
}

/// Tri-state patch for `project.update` fields: outer `None` leaves the field,
/// `Some(None)` clears it (model/env-mode/icon/favicon), `Some(Some(v))` sets it.
#[derive(Debug, Default, Clone)]
pub struct ProjectPatch {
    pub title: Option<String>,
    pub workspace_root: Option<String>,
    pub default_model_selection_json: Option<Option<String>>,
    pub default_thread_env_mode: Option<Option<String>>,
    pub auto_pull: Option<bool>,
    pub favicon_path: Option<Option<String>>,
    pub project_icon_json: Option<Option<String>>,
    pub scripts_json: Option<String>,
    pub tracked_folders_json: Option<String>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_links_are_unique_per_thread_and_can_be_unlinked() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let settings = ThreadSettings {
            title: "Thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        };
        let first = store.add_thread(project.id, "/repo", &settings)?.id;
        let second = store.add_thread(project.id, "/repo", &settings)?.id;
        assert!(store.link_issue(first, "linear", "ENG", "ENG-42", "Initial title")?);
        assert!(store.link_issue(first, "linear", "ENG", "ENG-42", "Updated title")?);
        let snapshot = store.snapshot(first)?.unwrap();
        assert_eq!(snapshot.issues.len(), 1);
        let issue = &snapshot.issues[0];
        assert_eq!(issue.title, "Updated title");
        assert!(store.link_issue(second, "jira", "ENG", "ENG-42", "Another issue")?);
        assert!(!store.unlink_issue(second, issue.id)?);
        assert!(store.unlink_issue(first, issue.id)?);
        assert!(store.snapshot(first)?.unwrap().issues.is_empty());
        assert_eq!(store.snapshot(second)?.unwrap().issues.len(), 1);
        Ok(())
    }

    #[test]
    fn fixed_time_next_occurrence_honors_weekdays() {
        // 2026-12-13 is a Sunday (epoch day 20800; weekday (20800+4)%7=0).
        let sunday_midnight = 20_800 * 86_400;
        // Next Sunday 09:30 strictly after Sunday 09:30:00 sharp.
        assert_eq!(
            next_fixed_time_epoch("09:30", &[0], sunday_midnight + 9 * 3600 + 30 * 60),
            Some(sunday_midnight + 7 * 86_400 + 9 * 3600 + 30 * 60)
        );
        // Weekdays [Mon, Wed]: after Sunday, the next hit is Monday.
        assert_eq!(
            next_fixed_time_epoch("08:00", &[1, 3], sunday_midnight),
            Some(sunday_midnight + 86_400 + 8 * 3600)
        );
        // Empty = daily: later today still counts.
        assert_eq!(
            next_fixed_time_epoch("23:59", &[], sunday_midnight + 100),
            Some(sunday_midnight + 23 * 3600 + 59 * 60)
        );
        assert_eq!(next_fixed_time_epoch("24:00", &[], 0), None);
        assert_eq!(next_fixed_time_epoch("9am", &[], 0), None);
    }

    #[test]
    fn fixed_time_schedule_dispatches_and_advances_to_next_weekday() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Thread".into(),
                provider: "codex".into(),
                model: None,
                writable: false,
            },
        )?;
        let fixed =
            store.add_schedule_fixed_titled(thread.id, "Weekday", "Ping", "09:30", &[1, 3, 5])?;
        assert_eq!(fixed.schedule_type, "fixed_time");
        assert_eq!(fixed.time_of_day, "09:30");
        assert_eq!(fixed.weekdays, vec![1, 3, 5]);
        // Force the stored occurrence into the past, then dispatch.
        let past = fixed.next_at - 3 * 86_400;
        store.query(|conn| {
            conn.execute(
                "UPDATE schedules SET next_at = ?1 WHERE id = ?2",
                params![past, fixed.id],
            )?;
            Ok(())
        })?;
        let (changed, _ready) = store.dispatch_schedules()?;
        assert_eq!(changed, vec![thread.id]);
        let after = store
            .schedules(thread.id)?
            .into_iter()
            .find(|item| item.id == fixed.id)
            .expect("schedule");
        assert_eq!(after.run_count, 1);
        assert!(after.enabled);
        // Advanced strictly past the dispatched occurrence to a Mon/Wed/Fri.
        let weekday = (after.next_at.div_euclid(86_400) + 4).rem_euclid(7);
        assert!([1, 3, 5].contains(&weekday), "next weekday {weekday}");
        assert_eq!(after.next_at % 86_400, 9 * 3600 + 30 * 60);
        assert!(after.next_at > past);
        Ok(())
    }

    #[test]
    fn queued_image_moves_to_the_right_thread_message() -> Result<()> {
        use image::{ImageEncoder, codecs::png::PngEncoder};
        let disk = tempfile::tempdir()?;
        let path = disk.path().join("queue.db");
        let settings = ThreadSettings { title: "image".into(), provider: "codex".into(), model: None, writable: false };
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes).write_image(&[3, 7, 11], 1, 1, image::ExtendedColorType::Rgb8)?;
        let image = ComposerImage { filename: "sample.png".to_owned(), mime: "image/png", bytes };
        let (thread, other) = {
            let store = Store::open(&path)?;
            let project = store.add_project("/repo", "Repo")?;
            let thread = store.add_thread(project.id, "/repo", &settings)?.id;
            let other = store.add_thread(project.id, "/repo", &settings)?.id;
            store.enqueue_with_images(thread, "queued test", std::slice::from_ref(&image))?.unwrap();
            (thread, other)
        };
        let store = Store::open(&path)?;
        let (_, _, prompt, images) = store.start_queued_run(thread, false)?.unwrap();
        assert_eq!(prompt, "queued test");
        assert_eq!(images, vec![image.clone()]);
        let snapshot = store.snapshot(thread)?.unwrap();
        assert!(snapshot.queue.is_empty());
        let msg = &snapshot.messages[0];
        assert_eq!(msg.text, "queued test");
        assert_eq!(msg.images[0].filename, "sample.png");
        assert!(serde_json::to_value(msg)?["images"][0].get("bytes").is_none());
        assert_eq!(store.message_image(thread, msg.id, 0)?, Some(image.bytes));
        assert_eq!(store.message_image(other, msg.id, 0)?, None);
        Ok(())
    }

    #[test]
    fn auto_settle_sweeps_idle_threads_and_keeps_linked_prs() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let settings = || ThreadSettings {
            title: "T".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        };
        let idle = store.add_thread(project.id, "/repo", &settings())?;
        let linked = store.add_thread(project.id, "/repo", &settings())?;
        let running = store.add_thread(project.id, "/repo", &settings())?;
        store.link_pull_request(linked.id, "github.com", "example/repo", 42)?;
        store.start_run(running.id, "work")?;
        // Backdate updated_at past the idle window.
        let old = timestamp() / 1000 - 9 * 86_400;
        store.query(|conn| {
            conn.execute(
                "UPDATE threads SET updated_at = ?1 WHERE id IN (?2, ?3, ?4)",
                params![old, idle.id, linked.id, running.id],
            )?;
            Ok(())
        })?;
        // keepPR=true: only the unlinked idle thread settles.
        assert_eq!(store.auto_settle_threads(7, true)?, vec![idle.id]);
        let state = store.sidebar_thread_state()?;
        assert!(state.0.contains(&idle.id));
        assert!(!state.0.contains(&linked.id));
        assert!(!state.0.contains(&running.id));
        // keepPR=false: the linked thread settles too; running never does.
        assert_eq!(store.auto_settle_threads(7, false)?, vec![linked.id]);
        // Days=0 disables the sweep.
        assert!(store.auto_settle_threads(0, false)?.is_empty());
        Ok(())
    }

    #[test]
    fn schedules_dispatch_once_and_preserve_queue_order() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Thread".into(),
                provider: "codex".into(),
                model: None,
                writable: false,
            },
        )?;
        let id = thread.id;
        let manual = store.enqueue(id, "Manually queued")?.unwrap();
        let once = store.add_schedule(id, "Run once", 0, None)?;
        let repeat = store.add_schedule(id, "Run repeatedly", 0, Some(60))?;
        let (changed, ready) = store.dispatch_schedules()?;
        assert_eq!(changed, vec![id]);
        assert!(ready.is_empty());
        assert!(store.start_queued_run(id, true)?.is_none());
        assert!(store.dequeue(id, manual)?);
        let (changed, ready) = store.dispatch_schedules()?;
        assert!(changed.is_empty());
        assert_eq!(ready, vec![id]);
        let (_, run_id, prompt, _) = store.start_queued_run(id, true)?.unwrap();
        assert_eq!(prompt, "Run once");
        assert!(store.start_queued_run(id, true)?.is_none());
        store.finish_run(id, run_id, "completed", None)?;
        assert!(store.disable_schedule(id, repeat.id)?);
        assert!(store.snapshot(id)?.unwrap().queue.is_empty());
        assert!(
            store
                .schedules(id)?
                .iter()
                .any(|item| item.id == once.id && !item.enabled)
        );
        Ok(())
    }

    #[test]
    fn interrupted_run_recovers_once_and_allows_retry() -> Result<()> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Thread".into(),
                provider: "codex".into(),
                model: None,
                writable: false,
            },
        )?;
        assert!(store.start_run(thread.id, "First")?.is_some());
        assert!(store.start_run(thread.id, "Duplicate")?.is_none());
        assert!(!store.archive(thread.id, true)?);
        store.recover_interrupted_runs()?;
        store.recover_interrupted_runs()?;
        assert!(store.start_run(thread.id, "Second")?.is_some());
        let snapshot = store.snapshot(thread.id)?.unwrap();
        assert_eq!(snapshot.runs.len(), 2);
        assert_eq!(snapshot.runs[0].status, "interrupted");
        assert_eq!(snapshot.messages.len(), 3);
        assert_eq!(snapshot.messages[2].text, "Second");
        Ok(())
    }
}
