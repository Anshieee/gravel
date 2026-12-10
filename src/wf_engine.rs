//! The workflow engine: persistent runs driven by the interpreter in
//! [`crate::wf_js`], journaled in SQLite so a restart replays each body to
//! where it left off.
//!
//! Upstream (T3 Code `apps/server/src/workflows/*`) runs bodies on Effect's
//! durable workflow engine. Here the same bodies run on a small Rust
//! interpreter; every named primitive (`step`, `agent`, `ask`, `wait`,
//! `sleep`, `invoke`, `within`) journals its result in `workflow_journal`
//! keyed by run and name, open questions live in `workflow_waits`, signals
//! buffer in `workflow_mail`, and the shared `store` lives in `workflow_kv`.
//! Cancelling a run cancels its token, stops its agent threads and child
//! runs, then runs `onEnd` before the run ends as `cancelled`.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::Result;
use rusqlite::{OptionalExtension, Row, params};
use serde_json::{Value as Json, json};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::{
    server::{App, random_hex},
    store::Store,
    wf_js::{
        Flow, IResult, RunCtx, Value as WfValue, ValueNum, WfDef, WfHost, BoxFut, def_of,
        execute_body, flow_text, format_duration_ms, format_iso_ms,
        load_definition_file, next_daily_ms, now_ms, parse_iso_ms, schema_of,
        schema_to_json_schema, text_of, validate_value,
    },
};

const ENDED: [&str; 4] = ["completed", "stopped", "skipped", "cancelled"];
const DEFAULT_SIGNAL_TTL_MS: i64 = 7 * 86_400_000;
const HOOK_RUNS_PER_MINUTE: usize = 60;
const DELIVERY_HEADERS: [&str; 6] = [
    "x-github-delivery",
    "x-gitea-delivery",
    "x-gitlab-event-uuid",
    "linear-delivery",
    "webhook-id",
    "idempotency-key",
];

pub(crate) fn now_iso() -> String {
    format_iso_ms(now_ms())
}

fn new_run_id() -> String {
    let hex = random_hex::<16>().unwrap_or_else(|_| format!("{:032x}", now_ms()));
    let variant = u8::from_str_radix(&hex[16..17], 16).unwrap_or(8);
    format!(
        "{}-{}-4{}-{:x}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        (variant & 3) | 8,
        &hex[17..20],
        &hex[20..32]
    )
}

#[derive(Default)]
struct Registry {
    defs: BTreeMap<(String, i64), Arc<WfDef>>,
    per_file: BTreeMap<String, Vec<(String, i64)>>,
    problems: BTreeMap<String, String>,
    signature: u64,
}

pub(crate) struct Engine {
    pub(crate) active: Mutex<HashSet<String>>,
    cancels: Mutex<HashMap<String, CancellationToken>>,
    cancel_reasons: Mutex<HashMap<String, String>>,
    pub(crate) notify: Notify,
    registry: Mutex<Registry>,
    hook_hits: Mutex<HashMap<String, VecDeque<Instant>>>,
    sweep_started: Mutex<bool>,
    last_opened_poll: Mutex<Option<Instant>>,
}

impl Engine {
    pub(crate) fn new() -> Self {
        Self {
            active: Mutex::new(HashSet::new()),
            cancels: Mutex::new(HashMap::new()),
            cancel_reasons: Mutex::new(HashMap::new()),
            notify: Notify::new(),
            registry: Mutex::new(Registry::default()),
            hook_hits: Mutex::new(HashMap::new()),
            sweep_started: Mutex::new(false),
            last_opened_poll: Mutex::new(None),
        }
    }

    fn registry_snapshot(&self) -> BTreeMap<(String, i64), Arc<WfDef>> {
        self.registry.lock().map(|r| r.defs.clone()).unwrap_or_default()
    }

    fn definition(&self, name: &str, version: i64) -> Option<Arc<WfDef>> {
        self.registry
            .lock()
            .ok()
            .and_then(|r| r.defs.get(&(name.to_string(), version)).cloned())
    }

    fn latest_definition(&self, name: &str) -> Option<Arc<WfDef>> {
        self.registry_snapshot()
            .into_iter()
            .filter(|((n, _), _)| n == name)
            .max_by_key(|((_, v), _)| *v)
            .map(|(_, def)| def)
    }

    pub(crate) fn engine_problems(&self) -> Vec<(String, String)> {
        self.registry
            .lock()
            .map(|r| {
                r.problems
                    .iter()
                    .map(|(file, msg)| (file.clone(), msg.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Rows and small store helpers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RunRow {
    run_id: String,
    workflow: String,
    version: i64,
    key: String,
    title: String,
    status: String,
    detail: Option<String>,
    result_json: Option<String>,
    pauses: i64,
    held: bool,
    parent_run_id: Option<String>,
    parent_step: Option<String>,
    tags_json: String,
    subject_json: Option<String>,
    started_at: String,
    updated_at: String,
    ended_at: Option<String>,
}

fn run_row_from(row: &Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: row.get("run_id")?,
        workflow: row.get("workflow")?,
        version: row.get("version")?,
        key: row.get("idempotency_key")?,
        title: row.get("title")?,
        status: row.get("status")?,
        detail: row.get("detail")?,
        result_json: row.get("result_json")?,
        pauses: row.get("pauses")?,
        held: row.get::<_, i64>("held")? != 0,
        parent_run_id: row.get("parent_run_id")?,
        parent_step: row.get("parent_step")?,
        tags_json: row.get("tags_json")?,
        subject_json: row.get("subject_json")?,
        started_at: row.get("started_at")?,
        updated_at: row.get("updated_at")?,
        ended_at: row.get("ended_at")?,
    })
}

const RUN_COLS: &str = "run_id, workflow, version, idempotency_key, title, status, detail, \
    result_json, pauses, held, parent_run_id, parent_step, tags_json, subject_json, \
    started_at, updated_at, ended_at";

fn get_run_row(store: &Store, run_id: &str) -> Result<Option<RunRow>, String> {
    store
        .query(|conn| {
            conn.query_row(
                &format!("SELECT {RUN_COLS} FROM workflow_runs WHERE run_id = ?1"),
                [run_id],
                run_row_from,
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())
}

fn journal_get_text(store: &Store, run_id: &str, action: &str) -> Result<Option<String>, String> {
    store
        .query(|conn| {
            conn.query_row(
                "SELECT value_json FROM workflow_journal WHERE run_id = ?1 AND action = ?2",
                params![run_id, action],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())
}

fn journal_put_raw(store: &Store, run_id: &str, action: &str, value_text: &str) -> Result<(), String> {
    store
        .query(|conn| {
            conn.execute(
                "INSERT INTO workflow_journal(run_id, action, value_json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(run_id, action) DO UPDATE SET value_json = excluded.value_json",
                params![run_id, action, value_text],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

fn step_started_raw(store: &Store, run_id: &str, name: &str, kind: &str) -> Result<(), String> {
    let now = now_iso();
    store
        .query(|conn| {
            conn.execute(
                "INSERT INTO workflow_steps(run_id, name, kind, status, attempts, started_at)
                 VALUES (?1, ?2, ?3, 'running', 1, ?4)
                 ON CONFLICT(run_id, name) DO UPDATE SET
                   kind = excluded.kind, status = 'running',
                   attempts = attempts + 1, ended_at = NULL",
                params![run_id, name, kind, now],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

fn touch_run(store: &Store, run_id: &str) -> Result<(), String> {
    store
        .query(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET updated_at = ?1 WHERE run_id = ?2",
                params![now_iso(), run_id],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

fn not_registered_message(workflow: &str, version: Option<i64>) -> String {
    match version {
        Some(v) => format!("Version {v} of workflow {workflow} is not registered."),
        None => format!("No workflow named {workflow} is registered."),
    }
}

// ---------------------------------------------------------------------------
// Registry refresh
// ---------------------------------------------------------------------------

pub(crate) async fn refresh(app: &App) -> Result<(), String> {
    let engine = &app.workflow_engine;
    let (dir, files) = crate::workflows::loadable_files(app);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    for (name, source) in &files {
        name.hash(&mut hasher);
        source.hash(&mut hasher);
    }
    let signature = hasher.finish();
    {
        let registry = engine.registry.lock().map_err(|_| "lock poisoned".to_string())?;
        if registry.signature == signature && !registry.per_file.is_empty() || files.is_empty() && registry.signature == signature {
            return Ok(());
        }
        if registry.signature == signature {
            return Ok(());
        }
    }
    // Load every file; keep last-good defs per file on failure or clash.
    let mut new_defs: BTreeMap<(String, i64), Arc<WfDef>> = BTreeMap::new();
    let mut new_per_file: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    let mut problems: BTreeMap<String, String> = BTreeMap::new();
    let previous = engine
        .registry
        .lock()
        .map(|r| (r.defs.clone(), r.per_file.clone()))
        .unwrap_or_default();
    let (prev_defs, prev_per_file) = previous;
    let mut running_tags: HashMap<(String, i64), String> = HashMap::new();
    for (name, _source) in &files {
        let path = dir.join(name);
        let loaded = load_definition_file(&path).await;
        let mut file_tags: Vec<(String, i64)> = Vec::new();
        let mut file_defs: Vec<Arc<WfDef>> = Vec::new();
        let mut file_problem: Option<String> = None;
        match loaded {
            Err(message) => {
                file_problem = Some(message);
            }
            Ok(handles) => {
                for handle in &handles {
                    match def_of(handle) {
                        Some(def) => {
                            file_tags.push((def.name.clone(), def.version));
                            file_defs.push(def);
                        }
                        None => {}
                    }
                }
                // Duplicate within file or clash with an earlier file holds
                // the whole file back, like upstream.
                let file_name = name.clone();
                let mut seen_in_file: HashSet<(String, i64)> = HashSet::new();
                for def in &file_defs {
                    let tag = (def.name.clone(), def.version);
                    if !seen_in_file.insert(tag.clone()) || running_tags.contains_key(&tag) {
                        let other = running_tags.get(&tag).cloned();
                        let mut both = vec![file_name.clone()];
                        if let Some(other) = other {
                            both.push(other);
                        }
                        both.sort();
                        both.dedup();
                        file_problem = Some(format!(
                            "{}@{} is defined twice, in {}. A workflow's name and version name one body.",
                            def.name,
                            def.version,
                            both.join(" and ")
                        ));
                        break;
                    }
                }
                if file_problem.is_some() {
                    file_defs.clear();
                    file_tags.clear();
                }
            }
        }
        if let Some(problem) = file_problem {
            problems.insert(name.clone(), problem);
            // Last good version keeps running.
            if let Some(old_tags) = prev_per_file.get(name) {
                for tag in old_tags {
                    if let Some(def) = prev_defs.get(tag) {
                        if !running_tags.contains_key(tag) {
                            running_tags.insert(tag.clone(), name.clone());
                            new_defs.insert(tag.clone(), def.clone());
                            new_per_file.entry(name.clone()).or_default().push(tag.clone());
                        }
                    }
                }
            }
            continue;
        }
        for def in file_defs {
            let tag = (def.name.clone(), def.version);
            running_tags.insert(tag.clone(), name.clone());
            new_defs.insert(tag.clone(), def);
            new_per_file.entry(name.clone()).or_default().push(tag);
        }
        if !new_per_file.contains_key(name) {
            new_per_file.insert(name.clone(), Vec::new());
        }
    }
    // Ensure hook tokens exist for webhook triggers of registered defs.
    for def in new_defs.values() {
        for trigger in &def.triggers {
            if trigger.opt_str("kind").as_deref() == Some("webhook") {
                let hook_name = trigger
                    .opt_str("hookName")
                    .unwrap_or_else(|| trigger.opt_str("name").unwrap_or_default());
                if !hook_name.is_empty() {
                    let token = random_hex::<24>().unwrap_or_else(|_| "0".repeat(48));
                    let _ = app.store.query(|conn| {
                        conn.execute(
                            "INSERT OR IGNORE INTO workflow_hooks(workflow, name, token) VALUES (?1, ?2, ?3)",
                            params![def.name, hook_name, token],
                        )?;
                        Ok(())
                    });
                }
            }
        }
    }
    let mut registry = engine.registry.lock().map_err(|_| "lock poisoned".to_string())?;
    registry.defs = new_defs;
    registry.per_file = new_per_file;
    registry.problems = problems;
    registry.signature = signature;
    Ok(())
}

// ---------------------------------------------------------------------------
// Starting runs
// ---------------------------------------------------------------------------

pub(crate) struct StartSubject {
    pub kind: String,
    pub key: String,
    pub address: Json,
    pub title: String,
    pub url: Option<String>,
    pub state: Option<String>,
}

pub(crate) fn subject_from_json(value: &Json) -> Option<StartSubject> {
    match value {
        Json::String(s) => Some(StartSubject {
            kind: "url".to_string(),
            key: s.clone(),
            address: json!({ "url": s }),
            title: String::new(),
            url: Some(s.clone()),
            state: None,
        }),
        Json::Object(map) => {
            let get_str = |k: &str| map.get(k).and_then(Json::as_str).map(str::to_string);
            if let Some(thread_id) = get_str("threadId") {
                return Some(StartSubject {
                    kind: "thread".to_string(),
                    key: thread_id.clone(),
                    address: json!({ "threadId": thread_id }),
                    title: get_str("title").unwrap_or_default(),
                    url: None,
                    state: None,
                });
            }
            let url = get_str("url");
            let title = get_str("title").unwrap_or_default();
            let has_number = map.get("number").is_some();
            let is_pr = has_number
                && (map.contains_key("isDraft")
                    || map.contains_key("headBranch")
                    || map.contains_key("repository")
                    || map.contains_key("provider"));
            if is_pr {
                let number = map.get("number").cloned().unwrap_or(Json::Null);
                let host = get_str("host").unwrap_or_default();
                let repository = get_str("repository").unwrap_or_default();
                let key = if !host.is_empty() || !repository.is_empty() {
                    format!("{host}/{repository}#{}", number)
                } else {
                    url.clone().unwrap_or_else(|| number.to_string())
                };
                return Some(StartSubject {
                    kind: "pullRequest".to_string(),
                    key,
                    address: json!({
                        "projectId": map.get("projectId").cloned().unwrap_or(Json::Null),
                        "host": host,
                        "repository": repository,
                        "number": number,
                    }),
                    title,
                    url: url.clone(),
                    state: get_str("state"),
                });
            }
            if map.contains_key("key")
                || map.contains_key("displayKey")
                || map.contains_key("tracker")
                || url.is_some()
            {
                let key = get_str("displayKey")
                    .or_else(|| get_str("key"))
                    .or_else(|| url.clone())
                    .unwrap_or_default();
                return Some(StartSubject {
                    kind: "issue".to_string(),
                    key,
                    address: json!({
                        "projectId": map.get("projectId").cloned().unwrap_or(Json::Null),
                        "tracker": map.get("tracker").cloned().unwrap_or(Json::Null),
                        "host": map.get("host").cloned().unwrap_or(Json::Null),
                        "scope": map.get("scope").cloned().unwrap_or(Json::Null),
                        "key": map.get("key").cloned().unwrap_or(Json::Null),
                        "url": url.clone().map(Json::String).unwrap_or(Json::Null),
                    }),
                    title,
                    url: url.clone(),
                    state: get_str("state"),
                });
            }
            Some(StartSubject {
                kind: "url".to_string(),
                key: url.clone().unwrap_or_else(|| value.to_string()),
                address: value.clone(),
                title,
                url,
                state: None,
            })
        }
        _ => None,
    }
}

fn subject_json_of(subject: &StartSubject) -> Json {
    let mut object = json!({
        "kind": subject.kind,
        "key": subject.key,
        "address": subject.address,
        "title": subject.title,
    });
    object["url"] = subject.url.clone().map(Json::String).unwrap_or(Json::Null);
    if let Some(state) = &subject.state {
        object["state"] = Json::String(state.clone());
    }
    object
}

fn record_reference(
    store: &Store,
    run_id: &str,
    kind: &str,
    key: &str,
    address: &Json,
    state: Option<&str>,
    title: &str,
    url: Option<&str>,
    step: Option<&str>,
    origin: &str,
) -> Result<(), String> {
    store
        .query(|conn| {
            let existing: Option<String> = conn
                .query_row(
                    "SELECT steps_json FROM workflow_references WHERE run_id = ?1 AND kind = ?2 AND ref_key = ?3",
                    params![run_id, kind, key],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let mut steps: Vec<String> = existing
                .and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
                .unwrap_or_default();
            if let Some(step) = step {
                if !steps.iter().any(|s| s == step) {
                    steps.push(step.to_string());
                }
            }
            conn.execute(
                "INSERT INTO workflow_references(run_id, kind, ref_key, address_json, state, title, url, steps_json, origin)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(run_id, kind, ref_key) DO UPDATE SET
                   address_json = excluded.address_json,
                   state = COALESCE(excluded.state, state),
                   title = CASE WHEN excluded.title != '' THEN excluded.title ELSE title END,
                   url = COALESCE(excluded.url, url),
                   steps_json = excluded.steps_json",
                params![
                    run_id,
                    kind,
                    key,
                    serde_json::to_string(address).unwrap_or_else(|_| "null".to_string()),
                    state,
                    if title.is_empty() { "" } else { title },
                    url,
                    serde_json::to_string(&steps).unwrap_or_else(|_| "[]".to_string()),
                    origin,
                ],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

fn set_subject(store: &Store, run_id: &str, subject: &StartSubject, origin: &str) -> Result<(), String> {
    store
        .query(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET subject_json = ?1, updated_at = ?2 WHERE run_id = ?3",
                params![
                    serde_json::to_string(&subject_json_of(subject)).unwrap_or_default(),
                    now_iso(),
                    run_id,
                ],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    record_reference(
        store,
        run_id,
        &subject.kind,
        &subject.key,
        &subject.address,
        subject.state.as_deref(),
        &subject.title,
        subject.url.as_deref(),
        None,
        origin,
    )
}

pub(crate) async fn start_run(
    app: &App,
    workflow: &str,
    version: Option<i64>,
    input: Json,
    key: &str,
    parent: Option<(String, String)>,
    subject: Option<Json>,
) -> Result<String, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    refresh(app).await.ok();
    let def = match version {
        Some(v) => app
            .workflow_engine
            .definition(workflow, v)
            .ok_or_else(|| not_registered_message(workflow, Some(v)))?,
        None => app
            .workflow_engine
            .latest_definition(workflow)
            .ok_or_else(|| not_registered_message(workflow, None))?,
    };
    let run_id = new_run_id();
    let now = now_iso();
    let store = &app.store;
    let inserted = store
        .query(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO workflow_runs(run_id, workflow, version, idempotency_key, title, status, input_json, parent_run_id, parent_step, started_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8, ?9, ?9)",
                params![
                    run_id,
                    def.name,
                    def.version,
                    key,
                    def.name,
                    serde_json::to_string(&input).unwrap_or_else(|_| "null".to_string()),
                    parent.as_ref().map(|p| p.0.clone()),
                    parent.as_ref().map(|p| p.1.clone()),
                    now,
                ],
            )?;
            Ok(conn.last_insert_rowid() != 0)
        })
        .map_err(|e| e.to_string())?;
    let existing: Option<String> = store
        .query(|conn| {
            conn.query_row(
                "SELECT run_id FROM workflow_runs WHERE workflow = ?1 AND idempotency_key = ?2",
                params![def.name, key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    let run_id = existing.unwrap_or(run_id);
    let _ = inserted;
    if let Some(subject_value) = subject {
        if let Some(subject) = subject_from_json(&subject_value) {
            let _ = set_subject(store, &run_id, &subject, "trigger");
        }
    }
    ensure_drive(app, &run_id);
    Ok(run_id)
}

pub(crate) fn ensure_drive(app: &App, run_id: &str) {
    let engine = app.workflow_engine.clone();
    {
        let active = engine.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.contains(run_id) {
            return;
        }
    }
    let row = get_run_row(&app.store, run_id).ok().flatten();
    let Some(row) = row else { return };
    if ENDED.contains(&row.status.as_str()) || row.status == "paused" {
        return;
    }
    let app_clone = app.clone();
    let run_id = run_id.to_string();
    app.spawn_worker(async move {
        drive_run(app_clone, run_id).await;
    });
}

// ---------------------------------------------------------------------------
// Drive
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Outcome {
    Completed(Json),
    Stopped(String),
    Skipped(String),
    Cancelled(String),
}

impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Outcome::Completed(_) => "completed",
            Outcome::Stopped(_) => "stopped",
            Outcome::Skipped(_) => "skipped",
            Outcome::Cancelled(_) => "cancelled",
        }
    }
    fn reason(&self) -> Option<&str> {
        match self {
            Outcome::Completed(_) => None,
            Outcome::Stopped(r) | Outcome::Skipped(r) | Outcome::Cancelled(r) => Some(r),
        }
    }
    fn value_json(&self) -> Json {
        match self {
            Outcome::Completed(v) => v.clone(),
            _ => Json::Null,
        }
    }
    fn to_journal(&self) -> Json {
        let mut object = json!({ "outcome": self.name() });
        if let Some(reason) = self.reason() {
            object["reason"] = Json::String(reason.to_string());
        }
        if let Outcome::Completed(v) = self {
            object["value"] = v.clone();
        }
        object
    }
    fn from_journal(value: &Json) -> Option<Outcome> {
        match value.get("outcome").and_then(Json::as_str)? {
            "completed" => Some(Outcome::Completed(
                value.get("value").cloned().unwrap_or(Json::Null),
            )),
            "stopped" => Some(Outcome::Stopped(
                value.get("reason").and_then(Json::as_str).unwrap_or_default().to_string(),
            )),
            "skipped" => Some(Outcome::Skipped(
                value.get("reason").and_then(Json::as_str).unwrap_or_default().to_string(),
            )),
            "cancelled" => Some(Outcome::Cancelled(
                value.get("reason").and_then(Json::as_str).unwrap_or_default().to_string(),
            )),
            _ => None,
        }
    }
}

pub(crate) async fn drive_run(app: App, run_id: String) {
    let engine = app.workflow_engine.clone();
    {
        let mut active = engine.active.lock().unwrap_or_else(|e| e.into_inner());
        if !active.insert(run_id.clone()) {
            return;
        }
    }
    let token = {
        let mut cancels = engine.cancels.lock().unwrap_or_else(|e| e.into_inner());
        cancels
            .entry(run_id.clone())
            .or_insert_with(|| app.shutdown.child_token())
            .clone()
    };
    let result = drive_inner(&app, &run_id, &token).await;
    if let Err(error) = result {
        tracing::error!(target: "workflow", run = %run_id, "{error}");
    }
    engine
        .active
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&run_id);
    engine
        .cancels
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&run_id);
    engine
        .cancel_reasons
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&run_id);
    engine.notify.notify_waiters();
}

async fn drive_inner(app: &App, run_id: &str, token: &CancellationToken) -> Result<(), String> {
    let store = &app.store;
    let Some(row) = get_run_row(store, run_id)? else {
        return Ok(());
    };
    if ENDED.contains(&row.status.as_str()) {
        return Ok(());
    }
    if !crate::workflows::enabled(app) {
        pause_run(app, run_id, crate::workflows::OFF, true);
        return Ok(());
    }
    refresh(app).await.ok();
    let def = match app.workflow_engine.definition(&row.workflow, row.version) {
        Some(def) => def,
        None => {
            pause_run(
                app,
                run_id,
                &not_registered_message(&row.workflow, Some(row.version)),
                true,
            );
            return Ok(());
        }
    };
    // Whole-run concurrency place (named after the workflow, held to the end).
    let concurrency_step = format!("@pool:{}", def.name);
    if let Some(limit) = def.concurrency {
        let _ = step_started_raw(store, run_id, &concurrency_step, "queue");
        match pool_acquire_blocking(app, run_id, &concurrency_step, &def.name, limit, false, token)
            .await
        {
            Ok(()) => {
                let _ = step_update_raw(store, run_id, &concurrency_step, "completed", None);
            }
            Err(Flow::Cancelled) => {
                if app.shutdown.is_cancelled() {
                    // Server is stopping: leave the run unfinished in the
                    // store for the next process to resume, like upstream.
                    return Ok(());
                }
                let outcome = Outcome::Cancelled(cancel_reason(app, run_id));
                return finish_outcome(app, run_id, &def, outcome, token).await;
            }
            Err(other) => {
                pause_run(app, run_id, &flow_text(&other), false);
                return Ok(());
            }
        }
    }
    // Payload decode.
    let input_json: Json = serde_json::from_str(&row_input_json(store, run_id)).unwrap_or(Json::Null);
    let payload_value = WfValue::from_json(&input_json);
    let payload_for_end = payload_value.clone();
    if let Err(error) = validate_value(&payload_value, &def.payload) {
        pause_run(
            app,
            run_id,
            &format!("The run's input does not fit its payload: {error}"),
            true,
        );
        release_run_pools(app, run_id);
        return Ok(());
    }
    // Replay: a journaled outcome skips the body entirely.
    let outcome = match journal_get_text(store, run_id, "__outcome")?
        .and_then(|text| serde_json::from_str::<Json>(&text).ok())
        .and_then(|value| Outcome::from_journal(&value))
    {
        Some(outcome) => outcome,
        None => {
            let host: Arc<dyn WfHost> = Arc::new(EngineHost { app: app.clone() });
            let ctx = RunCtx::new(run_id.to_string(), def.name.clone(), host, token.clone());
            let _ = store.query(|conn| {
                conn.execute(
                    "UPDATE workflow_runs SET status = 'running', detail = NULL, updated_at = ?1 WHERE run_id = ?2 AND status NOT IN ('completed', 'stopped', 'skipped', 'cancelled')",
                    params![now_iso(), run_id],
                )?;
                Ok(())
            });
            let run_arg = WfValue::obj(vec![(
                "id".to_string(),
                WfValue::Str(run_id.to_string()),
            )]);
            let body_result = execute_body(&ctx, &def.body, &[payload_value, run_arg]).await;
            match body_result {
                Ok(value) => {
                    if let Some(schema) = &def.returns {
                        if let Err(error) = validate_value(&value, schema) {
                            pause_run(
                                app,
                                run_id,
                                &format!("The run's result does not fit its returns: {error}"),
                                false,
                            );
                            release_run_pools(app, run_id);
                            return Ok(());
                        }
                    }
                    match value.to_json() {
                        Ok(json) => Outcome::Completed(json),
                        Err(error) => {
                            pause_run(
                                app,
                                run_id,
                                &format!("The run's result is not JSON: {error}"),
                                false,
                            );
                            release_run_pools(app, run_id);
                            return Ok(());
                        }
                    }
                }
                Err(Flow::Stop { reason, skipped }) => {
                    if skipped {
                        Outcome::Skipped(reason)
                    } else {
                        Outcome::Stopped(reason)
                    }
                }
                Err(Flow::Pause { step, reason, held }) => {
                    pause_run(app, run_id, &format!("{step}: {reason}"), held);
                    release_run_pools(app, run_id);
                    return Ok(());
                }
                Err(Flow::Throw(value)) => {
                    pause_run(app, run_id, &text_of(&value), false);
                    release_run_pools(app, run_id);
                    return Ok(());
                }
                Err(Flow::Die(message)) => {
                    pause_run(app, run_id, &message, false);
                    release_run_pools(app, run_id);
                    return Ok(());
                }
                Err(Flow::Cancelled) => {
                    if app.shutdown.is_cancelled() {
                        return Ok(());
                    }
                    Outcome::Cancelled(cancel_reason(app, run_id))
                }
                Err(Flow::Return(value)) => {
                    match value.to_json() {
                        Ok(json) => Outcome::Completed(json),
                        Err(error) => {
                            pause_run(app, run_id, &format!("The run's result is not JSON: {error}"), false);
                            release_run_pools(app, run_id);
                            return Ok(());
                        }
                    }
                }
                Err(other) => {
                    pause_run(app, run_id, &flow_text(&other), false);
                    release_run_pools(app, run_id);
                    return Ok(());
                }
            }
        }
    };
    finish_outcome(app, run_id, &def, outcome, token).await?;
    let _ = payload_for_end;
    Ok(())
}

fn row_input_json(store: &Store, run_id: &str) -> String {
    store
        .query(|conn| {
            conn.query_row(
                "SELECT input_json FROM workflow_runs WHERE run_id = ?1",
                [run_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map(|opt| opt.unwrap_or_else(|| "null".to_string()))
            .map_err(anyhow::Error::from)
        })
        .unwrap_or_else(|_| "null".to_string())
}

fn cancel_reason(app: &App, run_id: &str) -> String {
    app.workflow_engine
        .cancel_reasons
        .lock()
        .ok()
        .and_then(|reasons| reasons.get(run_id).cloned())
        .unwrap_or_else(|| "cancelled".to_string())
}

fn pause_run(app: &App, run_id: &str, detail: &str, held: bool) {
    let _ = app.store.query(|conn| {
        conn.execute(
            "UPDATE workflow_runs SET status = 'paused', detail = ?1, pauses = pauses + 1, held = ?2, updated_at = ?3 WHERE run_id = ?4 AND ended_at IS NULL",
            params![detail, i64::from(held), now_iso(), run_id],
        )?;
        Ok(())
    });
    release_run_pools(app, run_id);
    app.workflow_engine.notify.notify_waiters();
}

fn release_run_pools(app: &App, run_id: &str) {
    let _ = app.store.query(|conn| {
        conn.execute(
            "DELETE FROM workflow_pool_places WHERE run_id = ?1",
            [run_id],
        )?;
        Ok(())
    });
    app.workflow_engine.notify.notify_waiters();
}

fn step_update_raw(store: &Store, run_id: &str, name: &str, status: &str, detail: Option<&str>) {
    let _ = store.query(|conn| {
        conn.execute(
            "UPDATE workflow_steps SET status = ?1, detail = ?2, ended_at = ?3 WHERE run_id = ?4 AND name = ?5",
            params![status, detail, now_iso(), run_id, name],
        )?;
        Ok(())
    });
}

async fn finish_outcome(
    app: &App,
    run_id: &str,
    def: &Arc<WfDef>,
    outcome: Outcome,
    _token: &CancellationToken,
) -> Result<(), String> {
    let store = &app.store;
    // Journal the outcome before cleanup so a restart replays into onEnd.
    if journal_get_text(store, run_id, "__outcome")?.is_none() {
        journal_put_raw(
            store,
            run_id,
            "__outcome",
            &outcome.to_journal().to_string(),
        )?;
    }
    // onEnd cleanup step.
    if let Some(on_end) = &def.on_end {
        if journal_get_text(store, run_id, "step/onEnd")?.is_none() {
            match run_on_end(app, run_id, def, on_end, &outcome).await {
                Ok(()) => {
                    journal_put_raw(store, run_id, "step/onEnd", "null")?;
                }
                Err(reason) => {
                    pause_run(app, run_id, &format!("onEnd: {reason}"), false);
                    return Ok(());
                }
            }
        }
    }
    let now = now_iso();
    let result_text = match &outcome {
        Outcome::Completed(value) => Some(serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())),
        _ => None,
    };
    store
        .query(|conn| {
            let tx = conn.transaction()?;
            tx.execute(
                "UPDATE workflow_runs SET status = ?1, detail = ?2, result_json = ?3, ended_at = ?4, updated_at = ?4 WHERE run_id = ?5 AND ended_at IS NULL",
                params![outcome.name(), outcome.reason(), result_text, now, run_id],
            )?;
            tx.execute(
                "DELETE FROM workflow_waits WHERE run_id = ?1 AND status = 'open'",
                [run_id],
            )?;
            tx.execute(
                "UPDATE workflow_steps SET status = 'failed', detail = COALESCE(detail, 'run ended'), ended_at = ?1 WHERE run_id = ?2 AND status = 'running'",
                params![now, run_id],
            )?;
            tx.commit()?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    release_run_pools(app, run_id);
    app.workflow_engine.notify.notify_waiters();
    Ok(())
}

async fn run_on_end(
    app: &App,
    run_id: &str,
    def: &Arc<WfDef>,
    on_end: &WfValue,
    outcome: &Outcome,
) -> Result<(), String> {
    let store = &app.store;
    let input_json: Json = serde_json::from_str(&row_input_json(store, run_id)).unwrap_or(Json::Null);
    let payload_value = WfValue::from_json(&input_json);
    let cancelled = matches!(outcome, Outcome::Cancelled(_));
    let tries: i64 = if cancelled { 5 } else { 3 };
    let delays_ms: [i64; 4] = [5 * 60_000, 20 * 60_000, 80 * 60_000, 5 * 3_600_000];
    let mut last_error = String::new();
    for attempt in 0..tries {
        if attempt > 0 {
            let delay = if cancelled {
                delays_ms[(attempt - 1) as usize]
            } else {
                2000 * (1 << (attempt - 1))
            };
            tokio::select! {
                _ = app.shutdown.cancelled() => return Err("server shutting down".to_string()),
                _ = tokio::time::sleep(Duration::from_millis(delay.max(0) as u64)) => {}
            }
        }
        step_started_raw(store, run_id, "onEnd", "step")?;
        let host: Arc<dyn WfHost> = Arc::new(EngineHost { app: app.clone() });
        let ctx = RunCtx::new(
            run_id.to_string(),
            def.name.clone(),
            host,
            app.shutdown.child_token(),
        );
        {
            let mut guard = ctx.in_step.lock().map_err(|_| "lock poisoned".to_string())?;
            *guard = Some("onEnd".to_string());
        }
        let end_arg = WfValue::obj(vec![
            ("id".to_string(), WfValue::Str(run_id.to_string())),
            (
                "outcome".to_string(),
                WfValue::Str(outcome.name().to_string()),
            ),
            (
                "reason".to_string(),
                outcome
                    .reason()
                    .map(|r| WfValue::Str(r.to_string()))
                    .unwrap_or(WfValue::Null),
            ),
        ]);
        match execute_body(&ctx, on_end, &[payload_value.clone(), end_arg]).await {
            Ok(_) => {
                step_update_raw(store, run_id, "onEnd", "completed", None);
                return Ok(());
            }
            Err(flow) => {
                last_error = flow_text(&flow);
                step_update_raw(store, run_id, "onEnd", "failed", Some(&last_error));
            }
        }
    }
    Err(last_error)
}

// ---------------------------------------------------------------------------
// Cancel / resume / answer / withdraw / signal (service entry points)
// ---------------------------------------------------------------------------

pub(crate) async fn cancel_run(app: &App, run_id: &str, reason: Option<&str>) -> Result<(), String> {
    let row = get_run_row(&app.store, run_id)?
        .ok_or_else(|| format!("Workflow run {run_id} was not found."))?;
    if ENDED.contains(&row.status.as_str()) {
        return Ok(());
    }
    let reason_text = reason
        .map(str::to_string)
        .unwrap_or_else(|| "cancelled".to_string());
    {
        let mut reasons = app
            .workflow_engine
            .cancel_reasons
            .lock()
            .map_err(|_| "lock poisoned".to_string())?;
        reasons.insert(run_id.to_string(), reason_text.clone());
    }
    // Children first (recursively), then this run's agent threads.
    let children: Vec<String> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id FROM workflow_runs WHERE parent_run_id = ?1 AND ended_at IS NULL",
            )?;
            let rows = stmt.query_map([run_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    for child in children {
        Box::pin(cancel_run(app, &child, Some(&reason_text))).await.ok();
    }
    let thread_ids: Vec<i64> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT CAST(thread_id AS INTEGER) FROM workflow_steps WHERE run_id = ?1 AND thread_id IS NOT NULL",
            )?;
            let rows = stmt.query_map([run_id], |r| r.get::<_, i64>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    for thread_id in thread_ids {
        let _ = app.cancel(thread_id).await;
    }
    let active = app
        .workflow_engine
        .active
        .lock()
        .map(|a| a.contains(run_id))
        .unwrap_or(false);
    if active {
        let token = app
            .workflow_engine
            .cancels
            .lock()
            .ok()
            .and_then(|c| c.get(run_id).cloned());
        if let Some(token) = token {
            token.cancel();
        }
    } else {
        // No driver task (paused, or waiting across a restart): drive the
        // cancellation so onEnd still runs.
        let token = CancellationToken::new();
        token.cancel();
        app.workflow_engine
            .cancels
            .lock()
            .map_err(|_| "lock poisoned".to_string())?
            .insert(run_id.to_string(), token);
        let app_clone = app.clone();
        let run_id_owned = run_id.to_string();
        app.spawn_worker(async move {
            drive_run(app_clone, run_id_owned).await;
        });
    }
    Ok(())
}

pub(crate) async fn resume_run(app: &App, run_id: &str) -> Result<(), String> {
    let row = get_run_row(&app.store, run_id)?
        .ok_or_else(|| format!("Workflow run {run_id} was not found."))?;
    if ENDED.contains(&row.status.as_str()) {
        // Upstream resume of an ended run is a no-op.
        return Ok(());
    }
    if app.workflow_engine.definition(&row.workflow, row.version).is_none() {
        return Err(not_registered_message(&row.workflow, Some(row.version)));
    }
    if row.status == "paused" {
        app.store
            .query(|conn| {
                conn.execute(
                    "UPDATE workflow_runs SET status = 'running', held = 0, detail = NULL, updated_at = ?1 WHERE run_id = ?2",
                    params![now_iso(), run_id],
                )?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
    }
    ensure_drive(app, run_id);
    Ok(())
}

pub(crate) async fn answer_run(
    app: &App,
    run_id: &str,
    name: &str,
    choice: &str,
    reason: Option<&str>,
    answered_by: Option<&str>,
    answered_by_session: Option<&str>,
) -> Result<(), String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    let wait = app.store.query(|conn| {
        conn.query_row(
            "SELECT token, request_json, status, answer_json FROM workflow_waits WHERE run_id = ?1 AND name = ?2",
            params![run_id, name],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()
        .map_err(anyhow::Error::from)
    }).map_err(|e| e.to_string())?;
    let Some((token, request_json, status, answer_json)) = wait else {
        // Upstream: answering a question that is not open is a silent no-op.
        return Ok(());
    };
    let Some(request_text) = request_json else {
        // Not a question (a plain wait): also a no-op.
        return Ok(());
    };
    if status != "open" || answer_json.is_some() {
        return Ok(());
    }
    let request: Json = serde_json::from_str(&request_text).unwrap_or(Json::Null);
    let choices: Vec<String> = request
        .get("choices")
        .and_then(Json::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !choices.is_empty() && !choices.iter().any(|c| c == choice) {
        return Err(format!(
            "The answer does not fit the question: \"{choice}\" is not one of its choices."
        ));
    }
    let needs_reason = request
        .get("choiceDetails")
        .and_then(Json::as_array)
        .map(|details| {
            details.iter().any(|detail| {
                detail.get("value").and_then(Json::as_str) == Some(choice)
                    && detail
                        .get("requireReason")
                        .and_then(Json::as_bool)
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if needs_reason && reason.map(|r| r.trim().is_empty()).unwrap_or(true) {
        return Err(format!("\"{choice}\" needs a reason. Send one with the answer."));
    }
    let mut value = json!({ "choice": choice });
    if let Some(reason) = reason {
        if !reason.is_empty() {
            value["reason"] = Json::String(reason.to_string());
        }
    }
    let mut sender = json!({ "answeredAt": now_iso() });
    if let Some(by) = answered_by {
        sender["answeredBy"] = Json::String(by.to_string());
    }
    if let Some(session) = answered_by_session {
        sender["answeredBySession"] = Json::String(session.to_string());
    }
    let signal_id = format!("answer:{token}");
    let claimed = app
        .store
        .query(|conn| {
            let tx = conn.transaction()?;
            let updated = tx.execute(
                "UPDATE workflow_waits SET answer_json = ?1, answered_by = ?2 WHERE run_id = ?3 AND name = ?4 AND status = 'open' AND answer_json IS NULL",
                params![
                    serde_json::to_string(&value).unwrap_or_default(),
                    answered_by.unwrap_or(""),
                    run_id,
                    name,
                ],
            )?;
            if updated == 0 {
                tx.commit()?;
                return Ok(false);
            }
            tx.execute(
                "INSERT OR IGNORE INTO workflow_mail(signal_id, addr_kind, run_id, wait_name, value_json, sender_json, expires_at, created_at)
                 VALUES (?1, 'run', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    signal_id,
                    run_id,
                    name,
                    serde_json::to_string(&value).unwrap_or_default(),
                    serde_json::to_string(&sender).unwrap_or_default(),
                    format_iso_ms(now_ms() + DEFAULT_SIGNAL_TTL_MS),
                    now_iso(),
                ],
            )?;
            tx.commit()?;
            Ok(true)
        })
        .map_err(|e| e.to_string())?;
    if claimed {
        app.workflow_engine.notify.notify_waiters();
        ensure_drive(app, run_id);
    }
    Ok(())
}

pub(crate) async fn withdraw_run(
    app: &App,
    run_id: &str,
    name: &str,
    by: &str,
    reason: Option<&str>,
) -> Result<String, String> {
    let _ = get_run_row(&app.store, run_id)?
        .ok_or_else(|| format!("Workflow run {run_id} was not found."))?;
    let withdrawn = json!({
        "withdrawn": {
            "by": by,
            "reason": reason.map(|r| Json::String(r.to_string())).unwrap_or(Json::Null),
        }
    });
    let updated = app
        .store
        .query(|conn| {
            conn.execute(
                "UPDATE workflow_waits SET status = 'withdrawn', answer_json = ?1 WHERE run_id = ?2 AND name = ?3 AND status = 'open' AND request_json IS NOT NULL",
                params![withdrawn.to_string(), run_id, name],
            )
            .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    if updated == 0 {
        return Ok("not_open".to_string());
    }
    app.workflow_engine.notify.notify_waiters();
    ensure_drive(app, run_id);
    Ok("withdrawn".to_string())
}

pub(crate) fn signal_insert(
    app: &App,
    addr_kind: &str,
    run_id: Option<&str>,
    wait_name: Option<&str>,
    workflow: Option<&str>,
    channel: Option<&str>,
    value: &Json,
    signal_id: &str,
    ttl_ms: i64,
    sender: Option<&Json>,
) -> Result<&'static str, String> {
    let expires = format_iso_ms(now_ms() + ttl_ms.max(0));
    let outcome = app
        .store
        .query(|conn| {
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT delivered FROM workflow_mail WHERE signal_id = ?1",
                    [signal_id],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?;
            if let Some(delivered) = existing {
                return Ok(if delivered != 0 {
                    "already_delivered"
                } else {
                    "buffered"
                });
            }
            conn.execute(
                "INSERT INTO workflow_mail(signal_id, addr_kind, run_id, wait_name, workflow, channel, value_json, sender_json, expires_at, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    signal_id,
                    addr_kind,
                    run_id.unwrap_or(""),
                    wait_name.unwrap_or(""),
                    workflow.unwrap_or(""),
                    channel.unwrap_or(""),
                    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string()),
                    sender.map(|s| s.to_string()),
                    expires,
                    now_iso(),
                ],
            )?;
            Ok("buffered")
        })
        .map_err(|e| e.to_string())?;
    // Delivered when a matching wait is currently open (and not a pool queue).
    let matching_open = app
        .store
        .query(|conn| {
            let count: i64 = match addr_kind {
                "run" => conn.query_row(
                    "SELECT COUNT(*) FROM workflow_waits WHERE run_id = ?1 AND name = ?2 AND status = 'open' AND kind != 'queue'",
                    params![run_id.unwrap_or(""), wait_name.unwrap_or("")],
                    |row| row.get::<_, i64>(0),
                )?,
                _ => conn.query_row(
                    "SELECT COUNT(*) FROM workflow_waits WHERE channel = ?1 AND (?2 = '' OR workflow = ?2) AND status = 'open' AND kind != 'queue'",
                    params![channel.unwrap_or(""), workflow.unwrap_or("")],
                    |row| row.get::<_, i64>(0),
                )?,
            };
            Ok(count)
        })
        .unwrap_or(0);
    app.workflow_engine.notify.notify_waiters();
    if outcome == "already_delivered" {
        return Ok("already_delivered");
    }
    Ok(if matching_open > 0 { "delivered" } else { "buffered" })
}

// ---------------------------------------------------------------------------
// Wire-shaped queries: snapshot / counts / get / about / list / questions
// ---------------------------------------------------------------------------

fn parse_tags(row: &RunRow) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(&row.tags_json).unwrap_or_default()
}

fn resumes_at(app: &App, row: &RunRow) -> Option<String> {
    if row.status != "paused" || row.held {
        return None;
    }
    let def = app.workflow_engine.definition(&row.workflow, row.version)?;
    let rest = def.resume_after_ms.get((row.pauses.max(1) - 1) as usize)?;
    let updated = parse_iso_ms(&row.updated_at)?;
    Some(format_iso_ms(updated + *rest))
}

fn progress_data(store: &Store, run_id: &str) -> Json {
    let (done, failed): (i64, i64) = store
        .query(|conn| {
            conn.query_row(
                "SELECT SUM(status = 'completed'), SUM(status = 'failed') FROM workflow_steps WHERE run_id = ?1",
                [run_id],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        row.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    ))
                },
            )
            .map_err(anyhow::Error::from)
        })
        .unwrap_or((0, 0));
    let latest: Option<(String, String, String, String)> = store
        .query(|conn| {
            conn.query_row(
                "SELECT name, kind, status, started_at FROM workflow_steps WHERE run_id = ?1 ORDER BY rowid DESC LIMIT 1",
                [run_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten();
    let mut progress = json!({ "done": done, "failed": failed, "step": null });
    if let Some((name, kind, status, started_at)) = latest {
        progress["step"] = json!({
            "name": name,
            "kind": kind,
            "status": status,
            "startedAt": started_at,
        });
    }
    progress
}

fn run_to_json(app: &App, row: &RunRow, with_progress: bool) -> Json {
    let mut out = json!({
        "runId": row.run_id,
        "workflow": row.workflow,
        "version": row.version,
        "title": row.title,
        "status": row.status,
        "detail": row.detail,
        "result": row.result_json.as_deref().and_then(|t| serde_json::from_str::<Json>(t).ok()),
        "pauses": row.pauses,
        "retired": row.ended_at.is_none()
            && app.workflow_engine.definition(&row.workflow, row.version).is_none(),
        "resumesAt": resumes_at(app, row),
        "parentRunId": row.parent_run_id,
        "parentStep": row.parent_step,
        "startedAt": row.started_at,
        "updatedAt": row.updated_at,
        "endedAt": row.ended_at,
    });
    let tags = parse_tags(row);
    if !tags.is_empty() {
        out["tags"] = json!(tags);
    }
    if let Some(subject_text) = &row.subject_json {
        if let Ok(subject) = serde_json::from_str::<Json>(subject_text) {
            out["subject"] = subject;
        }
    }
    if with_progress {
        out["progress"] = progress_data(&app.store, &row.run_id);
    }
    out
}

fn steps_json(app: &App, run_id: &str) -> Json {
    let rows: Vec<(String, String, String, i64, Option<String>, Option<String>, Option<String>, Option<String>, String, Option<String>)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, kind, status, attempts, detail, thread_id, result_json, said, started_at, ended_at FROM workflow_steps WHERE run_id = ?1 ORDER BY rowid ASC",
            )?;
            let rows = stmt.query_map([run_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    Json::Array(
        rows.into_iter()
            .map(|(name, kind, status, attempts, detail, thread_id, result_json, said, started_at, ended_at)| {
                let mut step = json!({
                    "name": name,
                    "kind": kind,
                    "status": status,
                    "attempts": attempts,
                    "detail": detail,
                    "threadId": thread_id,
                    "environmentId": null,
                    "result": result_json.as_deref().and_then(|t| serde_json::from_str::<Json>(t).ok()),
                    "said": said,
                    "startedAt": started_at,
                    "endedAt": ended_at,
                });
                if kind == "queue" {
                    if let Some(ahead) = queue_ahead(app, run_id, &name) {
                        step["ahead"] = json!(ahead);
                    }
                }
                step
            })
            .collect(),
    )
}

fn queue_ahead(app: &App, run_id: &str, step_name: &str) -> Option<i64> {
    app.store
        .query(|conn| {
            let pool: Option<String> = conn
                .query_row(
                    "SELECT pool FROM workflow_pool_places WHERE run_id = ?1 AND step_name = ?2",
                    params![run_id, step_name],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            let Some(pool) = pool else {
                return Ok(None);
            };
            let mine: Option<(i64, String, i64)> = conn
                .query_row(
                    "SELECT rowid, requested_at, priority FROM workflow_pool_places WHERE run_id = ?1 AND step_name = ?2",
                    params![run_id, step_name],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    },
                )
                .optional()?;
            let Some((my_rowid, my_at, my_priority)) = mine else {
                return Ok(None);
            };
            let granted: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_pool_places WHERE pool = ?1 AND granted = 1",
                [&pool],
                |row| row.get::<_, i64>(0),
            )?;
            if granted > 0 {
                // Places are being handed out in queue order; count ungranted ahead.
            }
            let ahead: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_pool_places WHERE pool = ?1 AND granted = 0 AND (priority > ?2 OR (priority = ?2 AND (requested_at < ?3 OR (requested_at = ?3 AND rowid < ?4))))",
                params![pool, my_priority, my_at, my_rowid],
                |row| row.get::<_, i64>(0),
            )?;
            Ok::<Option<i64>, anyhow::Error>(Some(ahead))
        })
        .ok()
        .flatten()
}

fn references_json(app: &App, run_id: &str) -> Json {
    let rows: Vec<(String, String, String, Option<String>, String, Option<String>, String, String)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT kind, ref_key, address_json, state, title, url, steps_json, origin FROM workflow_references WHERE run_id = ?1 ORDER BY rowid ASC",
            )?;
            let rows = stmt.query_map([run_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    Json::Array(
        rows.into_iter()
            .map(|(kind, key, address, state, title, url, steps, origin)| {
                json!({
                    "kind": kind,
                    "key": key,
                    "address": serde_json::from_str::<Json>(&address).unwrap_or(Json::Null),
                    "title": title,
                    "url": url,
                    "state": state,
                    "steps": serde_json::from_str::<Json>(&steps).unwrap_or(json!([])),
                    "origin": origin,
                })
            })
            .collect(),
    )
}

fn latest_agent_thread(store: &Store, run_id: &str) -> Option<String> {
    store
        .query(|conn| {
            conn.query_row(
                "SELECT thread_id FROM workflow_steps WHERE run_id = ?1 AND thread_id IS NOT NULL ORDER BY rowid DESC LIMIT 1",
                [run_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten()
}

fn questions_for_runs(app: &App, run_ids: Option<&[String]>) -> Json {
    let rows: Vec<(String, String, String, String)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id, name, request_json, created_at FROM workflow_waits WHERE status = 'open' AND request_json IS NOT NULL ORDER BY created_at ASC, run_id ASC, name ASC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    Json::Array(
        rows.into_iter()
            .filter(|(run_id, _, _, _)| run_ids.is_none_or(|ids| ids.contains(run_id)))
            .map(|(run_id, name, request_text, created_at)| {
                let request: Json = serde_json::from_str(&request_text).unwrap_or(Json::Null);
                let kind = request.get("kind").and_then(Json::as_str).map(str::to_string);
                let thread = latest_agent_thread(&app.store, &run_id).map(|thread_id| {
                    json!({ "threadId": thread_id, "environmentId": null })
                });
                let mut question = json!({
                    "runId": run_id,
                    "name": name,
                    "request": request,
                    "askedAt": created_at,
                    "thread": thread,
                });
                if let Some(kind) = kind {
                    question["kind"] = Json::String(kind);
                }
                question
            })
            .collect(),
    )
}

#[derive(Default, Clone)]
pub(crate) struct RunFilter {
    pub status: Option<String>,
    pub tag: Option<String>,
    pub subject: Option<String>,
    pub before: Option<String>,
    pub limit: Option<i64>,
}

fn runs_where(app: &App, filter: &RunFilter, include_skipped_top: bool) -> Result<Vec<RunRow>, String> {
    let limit = filter.limit.unwrap_or(500).clamp(1, 500);
    let mut sql = format!("SELECT {RUN_COLS} FROM workflow_runs WHERE 1 = 1");
    if let Some(status) = &filter.status {
        sql.push_str(&format!(" AND status = {}", sql_literal(status)));
    }
    if !include_skipped_top {
        sql.push_str(" AND NOT (status = 'skipped' AND parent_run_id IS NULL)");
    }
    if let Some(before) = &filter.before {
        let cursor = get_run_row(&app.store, before)?
            .ok_or_else(|| format!("No run {before} to list after."))?;
        let rowid = cursor_rowid(app, before).unwrap_or(i64::MAX);
        sql.push_str(&format!(
            " AND (started_at < {} OR (started_at = {} AND rowid < {}))",
            sql_literal(&cursor.started_at),
            sql_literal(&cursor.started_at),
            rowid
        ));
    }
    sql.push_str(&format!(" ORDER BY started_at DESC, rowid DESC LIMIT {limit}"));
    let rows = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map([], run_row_from)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    // Tag and subject filters run over the fetched page in memory.
    let mut filtered: Vec<RunRow> = Vec::new();
    for row in rows {
        if let Some(tag) = &filter.tag {
            if !parse_tags(&row).iter().any(|t| t == tag) {
                continue;
            }
        }
        if let Some(subject) = &filter.subject {
            if !run_matches_subject(app, &row, subject) {
                continue;
            }
        }
        filtered.push(row);
    }
    Ok(filtered)
}

fn sql_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn cursor_rowid(app: &App, run_id: &str) -> Option<i64> {
    app.store
        .query(|conn| {
            conn.query_row(
                "SELECT rowid FROM workflow_runs WHERE run_id = ?1",
                [run_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten()
}

fn run_matches_subject(app: &App, row: &RunRow, subject: &str) -> bool {
    if let Some(subject_text) = &row.subject_json {
        if let Ok(subject_json) = serde_json::from_str::<Json>(subject_text) {
            if subject_json.get("key").and_then(Json::as_str) == Some(subject)
                || subject_json.get("url").and_then(Json::as_str) == Some(subject)
            {
                return true;
            }
            if subject_json.to_string().contains(subject) {
                return true;
            }
        }
    }
    let hit: bool = app
        .store
        .query(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM workflow_references WHERE run_id = ?1 AND (ref_key = ?2 OR url = ?2)",
                params![row.run_id, subject],
                |r| r.get::<_, i64>(0),
            )
            .map(|count| count > 0)
            .map_err(anyhow::Error::from)
        })
        .unwrap_or(false);
    hit
}

pub(crate) fn list_runs_values(app: &App, filter: &RunFilter) -> Result<Json, String> {
    let include_skipped = filter.status.as_deref() == Some("skipped");
    let rows = runs_where(app, filter, include_skipped)?;
    Ok(Json::Array(
        rows.iter()
            .map(|row| run_to_json(app, row, true))
            .collect(),
    ))
}

pub(crate) fn snapshot_data(app: &App, workflows: Json, definition: Json) -> Json {
    let filter = RunFilter {
        limit: Some(50),
        ..RunFilter::default()
    };
    let rows = runs_where(app, &filter, false).unwrap_or_default();
    let listed_ids: Vec<String> = rows.iter().map(|r| r.run_id.clone()).collect();
    let runs = Json::Array(
        rows.iter()
            .map(|row| run_to_json(app, row, true))
            .collect(),
    );
    let questions = questions_for_runs(app, None);
    let question_count = questions.as_array().map(|a| a.len()).unwrap_or(0);
    // Unlisted: paused or question-bearing runs outside the page.
    let (unlisted_runs, unlisted_questions) = unlisted_counts(app, &listed_ids, question_count);
    let mut snapshot = json!({
        "workflows": workflows,
        "runs": runs,
        "questions": questions,
        "definition": definition,
    });
    if unlisted_runs > 0 || unlisted_questions > 0 {
        snapshot["unlisted"] = json!({
            "runs": unlisted_runs,
            "questions": unlisted_questions,
        });
    }
    snapshot
}

fn unlisted_counts(app: &App, listed_ids: &[String], total_questions: usize) -> (i64, i64) {
    let paused: Vec<String> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id FROM workflow_runs WHERE status = 'paused' OR EXISTS (SELECT 1 FROM workflow_waits w WHERE w.run_id = workflow_runs.run_id AND w.status = 'open' AND w.request_json IS NOT NULL)",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    let unlisted_runs = paused
        .iter()
        .filter(|id| !listed_ids.contains(id))
        .count() as i64;
    let listed_questions = if listed_ids.is_empty() {
        0
    } else {
        let placeholders: Vec<String> = listed_ids.iter().map(|id| sql_literal(id)).collect();
        app.store
            .query(|conn| {
                conn.query_row(
                    &format!("SELECT COUNT(*) FROM workflow_waits WHERE status = 'open' AND request_json IS NOT NULL AND run_id IN ({})", placeholders.join(",")),
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(anyhow::Error::from)
            })
            .unwrap_or(0)
    };
    (
        unlisted_runs,
        (total_questions as i64 - listed_questions).max(0),
    )
}

pub(crate) fn counts_json(app: &App) -> Json {
    let (paused, active, total, questions): (i64, i64, i64, i64) = app
        .store
        .query(|conn| {
            let paused: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_runs WHERE status = 'paused'",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            let active: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_runs WHERE status IN ('running', 'waiting', 'paused')",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_runs",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            let questions: i64 = conn.query_row(
                "SELECT COUNT(*) FROM workflow_waits WHERE status = 'open' AND request_json IS NOT NULL",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            Ok((paused, active, total, questions))
        })
        .unwrap_or((0, 0, 0, 0));
    json!({
        "needsYou": paused + questions,
        "active": active,
        "total": total,
    })
}

pub(crate) fn get_run_value(app: &App, run_id: &str) -> Result<Json, String> {
    let row = get_run_row(&app.store, run_id)?
        .ok_or_else(|| format!("Workflow run {run_id} was not found."))?;
    let children: Vec<Json> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {RUN_COLS} FROM workflow_runs WHERE parent_run_id = ?1 ORDER BY started_at ASC, rowid ASC"
            ))?;
            let rows = stmt.query_map([run_id], run_row_from)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?
        .iter()
        .map(|child| run_to_json(app, child, false))
        .collect();
    Ok(json!({
        "run": run_to_json(app, &row, false),
        "steps": steps_json(app, run_id),
        "references": references_json(app, run_id),
        "questions": questions_for_runs(app, Some(&[run_id.to_string()])),
        "children": children,
    }))
}

pub(crate) fn about_value(app: &App, payload: &Json) -> Result<Json, String> {
    let mut subjects: Vec<String> = Vec::new();
    if let Some(subject) = payload.get("subject").and_then(Json::as_str) {
        subjects.push(subject.to_string());
    }
    if let Some(issue) = payload.get("issue") {
        if let Some(found) = subject_from_json(issue).map(|s| s.key).filter(|k| !k.is_empty()) {
            subjects.push(found);
        }
        if let Some(url) = issue.get("url").and_then(Json::as_str) {
            subjects.push(url.to_string());
        }
    }
    if let Some(pr) = payload.get("pullRequest") {
        if let Some(found) = subject_from_json(pr).map(|s| s.key).filter(|k| !k.is_empty()) {
            subjects.push(found);
        }
        if let Some(url) = pr.get("url").and_then(Json::as_str) {
            subjects.push(url.to_string());
        }
    }
    if subjects.is_empty() {
        return Err("subject required".to_string());
    }
    let all = runs_where(
        app,
        &RunFilter {
            limit: Some(500),
            ..RunFilter::default()
        },
        true,
    )?;
    let matched: Vec<&RunRow> = all
        .iter()
        .filter(|row| subjects.iter().any(|s| run_matches_subject(app, row, s)))
        .collect();
    let ids: Vec<String> = matched.iter().map(|r| r.run_id.clone()).collect();
    Ok(json!({
        "runs": matched.iter().map(|row| run_to_json(app, row, true)).collect::<Vec<_>>(),
        "questions": questions_for_runs(app, Some(&ids)),
    }))
}

pub(crate) fn questions_value(app: &App, kind: Option<&str>) -> Json {
    let all = questions_for_runs(app, None);
    let Some(kind) = kind else {
        return all;
    };
    match all {
        Json::Array(items) => Json::Array(
            items
                .into_iter()
                .filter(|q| {
                    q.get("kind").and_then(Json::as_str) == Some(kind)
                        || (kind == "other"
                            && q.get("kind").is_none())
                })
                .collect(),
        ),
        other => other,
    }
}

pub(crate) fn hooks_value(app: &App) -> Json {
    let defs = app.workflow_engine.registry_snapshot();
    let mut hooks: Vec<Json> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // Latest version per workflow that defines the hook wins the listing.
    let mut by_workflow: BTreeMap<String, Arc<WfDef>> = BTreeMap::new();
    for def in defs.values() {
        by_workflow
            .entry(def.name.clone())
            .and_modify(|current| {
                if def.version > current.version {
                    *current = def.clone();
                }
            })
            .or_insert_with(|| def.clone());
    }
    for def in by_workflow.values() {
        for trigger in &def.triggers {
            if trigger.opt_str("kind").as_deref() != Some("webhook") {
                continue;
            }
            let name = trigger
                .opt_str("hookName")
                .unwrap_or_else(|| trigger.opt_str("name").unwrap_or_default());
            if name.is_empty() || !seen.insert((def.name.clone(), name.clone())) {
                continue;
            }
            let token: Option<String> = app
                .store
                .query(|conn| {
                    conn.query_row(
                        "SELECT token FROM workflow_hooks WHERE workflow = ?1 AND name = ?2",
                        params![def.name, name],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(anyhow::Error::from)
                })
                .ok()
                .flatten();
            if let Some(token) = token {
                hooks.push(json!({
                    "workflow": def.name,
                    "name": name,
                    "path": format!("/api/hooks/{}/{}", hook_id(&def.name, &name), token),
                }));
            }
        }
    }
    Json::Array(hooks)
}

pub(crate) fn hook_id(workflow: &str, name: &str) -> String {
    format!("wf-{}.{}", encode_hook_part(workflow), encode_hook_part(name))
}

fn encode_hook_part(part: &str) -> String {
    let mut out = String::new();
    for byte in part.bytes() {
        let c = byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '~' | '!' | '$' | '&' | '\'' | '(' | ')' | '*' | '+' | ',' | ';' | '=' | ':') {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out.replace('.', "%2E")
}

pub(crate) fn decode_hook_part(part: &str) -> String {
    let bytes = part.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn hook_token(app: &App, workflow: &str, name: &str) -> Option<String> {
    app.store
        .query(|conn| {
            conn.query_row(
                "SELECT token FROM workflow_hooks WHERE workflow = ?1 AND name = ?2",
                params![workflow, name],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten()
}

pub(crate) struct HookRequest {
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub query: String,
    pub body: String,
}

pub(crate) async fn deliver_hook(
    app: &App,
    workflow: &str,
    name: &str,
    request: &HookRequest,
    delivery_id: Option<String>,
) -> Result<String, (u16, String)> {
    if !crate::workflows::enabled(app) {
        return Err((409, crate::workflows::OFF.to_string()));
    }
    refresh(app).await.ok();
    let def = app
        .workflow_engine
        .latest_definition(workflow)
        .filter(|def| {
            def.triggers.iter().any(|t| {
                t.opt_str("kind").as_deref() == Some("webhook")
                    && t.opt_str("hookName").as_deref() == Some(name)
            })
        })
        .ok_or_else(|| (404u16, "unknown hook".to_string()))?;
    // Rate limit: 60 new runs per minute per hook.
    {
        let key = format!("{workflow}:{name}");
        let mut hits = app
            .workflow_engine
            .hook_hits
            .lock()
            .map_err(|_| (500u16, "lock poisoned".to_string()))?;
        let queue = hits.entry(key).or_default();
        let cutoff = Instant::now() - Duration::from_secs(60);
        while queue.front().is_some_and(|at| *at < cutoff) {
            queue.pop_front();
        }
        if queue.len() >= HOOK_RUNS_PER_MINUTE {
            return Err((
                429,
                format!("Hook {name} has started as many runs as it may in a minute."),
            ));
        }
        queue.push_back(Instant::now());
    }
    let trigger = def
        .triggers
        .iter()
        .find(|t| {
            t.opt_str("kind").as_deref() == Some("webhook")
                && t.opt_str("hookName").as_deref() == Some(name)
        })
        .cloned();
    let key = if let Some(delivery) = delivery_id.filter(|d| !d.is_empty()) {
        format!("hook:{workflow}:{name}:{delivery}")
    } else if let Some(trigger) = &trigger {
        let key_fn = trigger.get("keyFn");
        let computed = match &key_fn {
            WfValue::Closure(_) | WfValue::EffectFn(_) => {
                let host: Arc<dyn WfHost> = Arc::new(EngineHost { app: app.clone() });
                let ctx = RunCtx::new(
                    String::new(),
                    workflow.to_string(),
                    host,
                    app.shutdown.child_token(),
                );
                let request_value = webhook_request_value(request);
                match crate::wf_js::call_stored(&ctx, &key_fn, &WfValue::Undefined, &[request_value])
                    .await
                {
                    Ok(WfValue::Str(s)) if !s.is_empty() => Some(s),
                    Ok(other) => {
                        let text = other.js_string();
                        if text.is_empty() || text == "undefined" || text == "null" {
                            None
                        } else {
                            Some(text)
                        }
                    }
                    Err(error) => {
                        tracing::warn!(target: "workflow", workflow, name, error = flow_text(&error), "webhook key function failed");
                        None
                    }
                }
            }
            _ => None,
        };
        match computed {
            Some(text) => format!("hook:{workflow}:{name}:{text}"),
            None => format!(
                "hook:{workflow}:{name}:{}",
                random_hex::<16>().unwrap_or_else(|_| format!("{}", now_ms()))
            ),
        }
    } else {
        format!(
            "hook:{workflow}:{name}:{}",
            random_hex::<16>().unwrap_or_else(|_| format!("{}", now_ms()))
        )
    };
    let request_value = webhook_request_value(request);
    let input = request_value.to_json().map_err(|e| (422u16, e))?;
    start_run(app, workflow, Some(def.version), input, &key, None, None)
        .await
        .map_err(|e| (422u16, e))
}

fn webhook_request_value(request: &HookRequest) -> WfValue {
    let headers: Vec<(String, WfValue)> = request
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), WfValue::Str(v.clone())))
        .collect();
    WfValue::obj(vec![
        ("method".to_string(), WfValue::Str(request.method.clone())),
        (
            "headers".to_string(),
            WfValue::obj(headers),
        ),
        ("query".to_string(), WfValue::Str(request.query.clone())),
        ("body".to_string(), WfValue::Str(request.body.clone())),
    ])
}

// ---------------------------------------------------------------------------
// Pools
// ---------------------------------------------------------------------------

async fn pool_acquire_blocking(
    app: &App,
    run_id: &str,
    step_name: &str,
    pool: &str,
    limit: i64,
    priority: bool,
    token: &CancellationToken,
) -> IResult<()> {
    loop {
        if token.is_cancelled() {
            return Err(Flow::Cancelled);
        }
        let granted = app
            .store
            .query(|conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "INSERT INTO workflow_pool_places(run_id, step_name, pool, place_limit, granted, priority, requested_at)
                     VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)
                     ON CONFLICT(run_id, step_name) DO UPDATE SET priority = MAX(priority, excluded.priority)",
                    params![run_id, step_name, pool, limit, i64::from(priority), now_iso()],
                )?;
                let holders: Vec<i64> = {
                    let mut stmt = tx.prepare(
                        "SELECT place_limit FROM workflow_pool_places WHERE pool = ?1 AND granted = 1",
                    )?;
                    let rows = stmt.query_map([pool], |row| row.get::<_, i64>(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                let queue: Vec<(String, String)> = {
                    let mut stmt = tx.prepare(
                        "SELECT run_id, step_name FROM workflow_pool_places WHERE pool = ?1 AND granted = 0 ORDER BY priority DESC, requested_at ASC, rowid ASC",
                    )?;
                    let rows = stmt.query_map([pool], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                let effective = holders
                    .iter()
                    .min()
                    .map(|min_holder| (*min_holder).min(limit))
                    .unwrap_or(limit);
                let slots = (effective - holders.len() as i64).max(0) as usize;
                let mut granted_self = false;
                for (index, (q_run, q_step)) in queue.iter().enumerate() {
                    if index >= slots {
                        break;
                    }
                    tx.execute(
                        "UPDATE workflow_pool_places SET granted = 1 WHERE run_id = ?1 AND step_name = ?2",
                        params![q_run, q_step],
                    )?;
                    if q_run == run_id && q_step == step_name {
                        granted_self = true;
                    }
                }
                // Already granted earlier?
                let mine: i64 = tx.query_row(
                    "SELECT granted FROM workflow_pool_places WHERE run_id = ?1 AND step_name = ?2",
                    params![run_id, step_name],
                    |row| row.get::<_, i64>(0),
                )?;
                tx.commit()?;
                Ok(granted_self || mine != 0)
            })
            .map_err(|e| Flow::Die(e.to_string()))?;
        if granted {
            app.workflow_engine.notify.notify_waiters();
            return Ok(());
        }
        // Mark the run waiting on this pool (visible as Queued).
        let _ = app.store.query(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET status = 'waiting', detail = ?1, updated_at = ?2 WHERE run_id = ?3 AND status = 'running'",
                params![format!("queue {pool}"), now_iso(), run_id],
            )?;
            Ok(())
        });
        tokio::select! {
            _ = token.cancelled() => return Err(Flow::Cancelled),
            _ = tokio::time::timeout(Duration::from_millis(120), app.workflow_engine.notify.notified()) => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Sweep: triggers, auto-resume, pruning, re-enable
// ---------------------------------------------------------------------------

pub(crate) fn start_sweep(app: &App) {
    {
        let mut started = app
            .workflow_engine
            .sweep_started
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *started {
            return;
        }
        *started = true;
    }
    let app_clone = app.clone();
    app.spawn_worker(async move {
        let app = &app_clone;
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                _ = tick.tick() => {
                    if let Err(error) = sweep_tick(app).await {
                        tracing::error!(target: "workflow", "{error}");
                    }
                }
            }
        }
    });
}

pub(crate) fn resume_unfinished(app: &App) {
    let runs: Vec<String> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id FROM workflow_runs WHERE ended_at IS NULL AND status IN ('running', 'waiting') ORDER BY started_at ASC",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    for run_id in runs {
        ensure_drive(app, &run_id);
    }
}

async fn sweep_tick(app: &App) -> Result<(), String> {
    let enabled_now = crate::workflows::enabled(app);
    if !enabled_now {
        return Ok(());
    }
    refresh(app).await.ok();
    // Re-enabled after the gate closed: runs paused by the gate resume.
    let gated: Vec<String> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id FROM workflow_runs WHERE status = 'paused' AND held = 1 AND detail LIKE 'Workflows are off%'",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    for run_id in gated {
        let _ = app.store.query(|conn| {
            conn.execute(
                "UPDATE workflow_runs SET status = 'running', held = 0, detail = NULL, updated_at = ?1 WHERE run_id = ?2",
                params![now_iso(), run_id],
            )?;
            Ok(())
        });
        ensure_drive(app, &run_id);
    }
    triggers_tick(app).await;
    auto_resume_tick(app);
    prune_tick(app);
    Ok(())
}

fn auto_resume_tick(app: &App) {
    let rows: Vec<(String, String, i64, String, i64)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id, workflow, version, updated_at, pauses FROM workflow_runs WHERE status = 'paused' AND held = 0 AND ended_at IS NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    for (run_id, workflow, version, updated_at, pauses) in rows {
        let Some(def) = app.workflow_engine.definition(&workflow, version) else {
            continue;
        };
        let Some(rest) = def.resume_after_ms.get((pauses.max(1) - 1) as usize) else {
            continue;
        };
        let Some(updated_ms) = parse_iso_ms(&updated_at) else {
            continue;
        };
        if now_ms() >= updated_ms + *rest {
            let _ = app.store.query(|conn| {
                conn.execute(
                    "UPDATE workflow_runs SET status = 'running', detail = NULL, updated_at = ?1 WHERE run_id = ?2 AND status = 'paused'",
                    params![now_iso(), run_id],
                )?;
                Ok(())
            });
            ensure_drive(app, &run_id);
        }
    }
}

fn prune_tick(app: &App) {
    // Expired buffered mail.
    let _ = app.store.query(|conn| {
        conn.execute(
            "DELETE FROM workflow_mail WHERE delivered = 0 AND expires_at IS NOT NULL AND expires_at < ?1",
            [now_iso()],
        )?;
        Ok(())
    });
    // Skipped top-level runs kept per workflow (default 500).
    let kept: i64 = app
        .store
        .server_settings_json()
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Json>(&text).ok())
        .and_then(|value| value.get("workflowSkippedRunsKept").and_then(Json::as_i64))
        .unwrap_or(500)
        .max(0);
    let workflows: Vec<String> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT workflow FROM workflow_runs WHERE status = 'skipped' AND parent_run_id IS NULL",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    for workflow in workflows {
        let excess: Vec<String> = app
            .store
            .query(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT run_id FROM workflow_runs WHERE workflow = ?1 AND status = 'skipped' AND parent_run_id IS NULL ORDER BY started_at ASC, rowid ASC LIMIT -1 OFFSET ?2",
                )?;
                let rows = stmt.query_map(params![workflow, kept], |row| row.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(anyhow::Error::from)
            })
            .unwrap_or_default();
        for run_id in excess {
            delete_run_rows(app, &run_id);
        }
    }
}

fn delete_run_rows(app: &App, run_id: &str) {
    let _ = app.store.query(|conn| {
        let tx = conn.transaction()?;
        for sql in [
            "DELETE FROM workflow_steps WHERE run_id = ?1",
            "DELETE FROM workflow_journal WHERE run_id = ?1",
            "DELETE FROM workflow_waits WHERE run_id = ?1",
            "DELETE FROM workflow_mail WHERE run_id = ?1",
            "DELETE FROM workflow_references WHERE run_id = ?1",
            "DELETE FROM workflow_pool_places WHERE run_id = ?1",
            "DELETE FROM workflow_agent_starts WHERE run_id = ?1",
            "DELETE FROM workflow_runs WHERE run_id = ?1",
        ] {
            tx.execute(sql, [run_id])?;
        }
        tx.commit()?;
        Ok(())
    });
}

#[derive(Clone)]
enum TriggerDef {
    Interval { id: String, every_ms: i64 },
    Daily {
        id: String,
        hour: u32,
        minute: u32,
        weekdays: Vec<i64>,
    },
    Webhook {
        id: String,
        name: String,
    },
    OpenedIssues {
        id: String,
        project: String,
        labels: Vec<String>,
        query: String,
    },
    OpenedPrs {
        id: String,
        project: String,
        query: String,
    },
}

fn trigger_defs(def: &WfDef) -> Vec<TriggerDef> {
    let mut out = Vec::new();
    for trigger in &def.triggers {
        let kind = trigger.opt_str("kind").unwrap_or_default();
        let id = trigger.opt_str("id").unwrap_or_default();
        match kind.as_str() {
            "schedule" => {
                if trigger.opt_str("scheduleType").as_deref() == Some("interval") {
                    out.push(TriggerDef::Interval {
                        id,
                        every_ms: trigger.get("everyMs").as_num().unwrap_or(60_000.0) as i64,
                    });
                } else {
                    let time_of_day = trigger.opt_str("timeOfDay").unwrap_or_else(|| "09:00".to_string());
                    let (hour, minute) = parse_hm(&time_of_day).unwrap_or((9, 0));
                    let weekdays: Vec<i64> = match trigger.get("weekdays") {
                        WfValue::Array(items) => items
                            .lock()
                            .map(|i| {
                                i.iter()
                                    .filter_map(|v| v.as_num().map(|n| n as i64))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        _ => Vec::new(),
                    };
                    out.push(TriggerDef::Daily {
                        id,
                        hour,
                        minute,
                        weekdays,
                    });
                }
            }
            "webhook" => out.push(TriggerDef::Webhook {
                id,
                name: trigger
                    .opt_str("hookName")
                    .unwrap_or_else(|| trigger.opt_str("name").unwrap_or_default()),
            }),
            "issues" => out.push(TriggerDef::OpenedIssues {
                id,
                project: trigger.opt_str("project").unwrap_or_default(),
                labels: match trigger.get("labels") {
                    WfValue::Array(items) => items
                        .lock()
                        .map(|i| {
                            i.iter()
                                .filter_map(|v| match v {
                                    WfValue::Str(s) => Some(s.clone()),
                                    _ => None,
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                    _ => Vec::new(),
                },
                query: trigger.opt_str("query").unwrap_or_default(),
            }),
            "pullRequests" => out.push(TriggerDef::OpenedPrs {
                id,
                project: trigger.opt_str("project").unwrap_or_default(),
                query: trigger.opt_str("query").unwrap_or_default(),
            }),
            _ => {}
        }
    }
    out
}

fn parse_hm(text: &str) -> Option<(u32, u32)> {
    let (hour, minute) = text.split_once(':')?;
    Some((hour.parse().ok()?, minute.parse().ok()?))
}

fn trigger_state(app: &App, trigger_id: &str) -> Option<(Option<String>, Json)> {
    app.store
        .query(|conn| {
            conn.query_row(
                "SELECT next_at, state_json FROM workflow_trigger_state WHERE trigger_id = ?1",
                [trigger_id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        serde_json::from_str::<Json>(&row.get::<_, String>(1)?)
                            .unwrap_or(Json::Null),
                    ))
                },
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten()
}

fn put_trigger_state(app: &App, trigger_id: &str, workflow: &str, next_at: Option<&str>, state: &Json) {
    let _ = app.store.query(|conn| {
        conn.execute(
            "INSERT INTO workflow_trigger_state(trigger_id, workflow, next_at, state_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(trigger_id) DO UPDATE SET next_at = excluded.next_at, state_json = excluded.state_json, updated_at = excluded.updated_at",
            params![trigger_id, workflow, next_at, state.to_string(), now_iso()],
        )?;
        Ok(())
    });
}

async fn triggers_tick(app: &App) {
    let defs: Vec<Arc<WfDef>> = app.workflow_engine.registry_snapshot().into_values().collect();
    let now = now_ms();
    let mut opened_due = false;
    {
        let mut last = app
            .workflow_engine
            .last_opened_poll
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|at| at.elapsed() >= Duration::from_secs(55)) {
            *last = Some(Instant::now());
            opened_due = true;
        }
    }
    for def in &defs {
        for trigger in trigger_defs(def) {
            match &trigger {
                TriggerDef::Interval { id, every_ms } => {
                    let state_id = format!("{}:{}", def.name, id);
                    let (next_at, state) = trigger_state(app, &state_id).unwrap_or((None, Json::Null));
                    let next_ms = match next_at.as_deref().and_then(parse_iso_ms) {
                        Some(ms) => ms,
                        None => {
                            let next = now + *every_ms;
                            put_trigger_state(app, &state_id, &def.name, Some(&format_iso_ms(next)), &state);
                            continue;
                        }
                    };
                    if now >= next_ms {
                        let scheduled_at = format_iso_ms(next_ms);
                        let key = format!("trigger/{state_id}/{scheduled_at}");
                        let input = json!({ "scheduledAt": scheduled_at });
                        if let Err(error) =
                            start_run(app, &def.name, Some(def.version), input, &key, None, None).await
                        {
                            tracing::warn!(target: "workflow", workflow = %def.name, trigger = %id, "{error}");
                        }
                        let next = if next_ms + *every_ms <= now {
                            now + *every_ms
                        } else {
                            next_ms + *every_ms
                        };
                        put_trigger_state(app, &state_id, &def.name, Some(&format_iso_ms(next)), &state);
                    }
                }
                TriggerDef::Daily {
                    id,
                    hour,
                    minute,
                    weekdays,
                } => {
                    let state_id = format!("{}:{}", def.name, id);
                    let (next_at, state) = trigger_state(app, &state_id).unwrap_or((None, Json::Null));
                    let next_ms = match next_at.as_deref().and_then(parse_iso_ms) {
                        Some(ms) => ms,
                        None => {
                            let next = next_daily_ms(now, *hour, *minute, weekdays);
                            put_trigger_state(app, &state_id, &def.name, Some(&format_iso_ms(next)), &state);
                            continue;
                        }
                    };
                    if now >= next_ms {
                        if now - next_ms <= 10 * 60_000 {
                            let scheduled_at = format_iso_ms(next_ms);
                            let key = format!("trigger/{state_id}/{scheduled_at}");
                            let input = json!({ "scheduledAt": scheduled_at });
                            if let Err(error) =
                                start_run(app, &def.name, Some(def.version), input, &key, None, None).await
                            {
                                tracing::warn!(target: "workflow", workflow = %def.name, trigger = %id, "{error}");
                            }
                        }
                        let next = next_daily_ms(next_ms + 1000, *hour, *minute, weekdays);
                        put_trigger_state(app, &state_id, &def.name, Some(&format_iso_ms(next)), &state);
                    }
                }
                TriggerDef::Webhook { .. } => {}
                TriggerDef::OpenedIssues {
                    id,
                    project,
                    labels,
                    query,
                } => {
                    if !opened_due {
                        continue;
                    }
                    opened_trigger_tick(app, def, id, project, labels, query, false).await;
                }
                TriggerDef::OpenedPrs { id, project, query } => {
                    if !opened_due {
                        continue;
                    }
                    opened_trigger_tick(app, def, id, project, &[], query, true).await;
                }
            }
        }
    }
}

async fn opened_trigger_tick(
    app: &App,
    def: &Arc<WfDef>,
    trigger_id: &str,
    project: &str,
    labels: &[String],
    query: &str,
    pull_requests: bool,
) {
    let state_id = format!("{}:{}", def.name, trigger_id);
    let (_, state) = trigger_state(app, &state_id).unwrap_or((None, Json::Null));
    let initialized = state.get("initialized").and_then(Json::as_bool).unwrap_or(false);
    let cursor = state
        .get("cursor")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    let items = match list_opened_items(app, project, labels, query, pull_requests).await {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(target: "workflow", workflow = %def.name, trigger = %trigger_id, "{error}");
            return;
        }
    };
    if !initialized {
        let max_cursor = items
            .iter()
            .map(|item| item_cursor_key(item))
            .max()
            .unwrap_or_default();
        put_trigger_state(
            app,
            &state_id,
            &def.name,
            None,
            &json!({ "initialized": true, "cursor": max_cursor }),
        );
        return;
    }
    let mut fresh: Vec<&WfValue> = items
        .iter()
        .filter(|item| item_cursor_key(item) > cursor)
        .collect();
    fresh.sort_by_key(|item| item_cursor_key(item));
    let mut last_cursor = cursor.clone();
    for item in fresh {
        let item_key = item
            .opt_str("key")
            .or_else(|| item.opt_str("url"))
            .unwrap_or_else(|| item_cursor_key(item));
        let key = format!("trigger/{state_id}/{item_key}");
        let input = item.to_json().unwrap_or(Json::Null);
        let subject = item.to_json().ok();
        if let Err(error) =
            start_run(app, &def.name, Some(def.version), input, &key, None, subject).await
        {
            tracing::warn!(target: "workflow", workflow = %def.name, trigger = %trigger_id, "{error}");
            continue;
        }
        last_cursor = item_cursor_key(item);
    }
    if last_cursor != cursor {
        put_trigger_state(
            app,
            &state_id,
            &def.name,
            None,
            &json!({ "initialized": true, "cursor": last_cursor }),
        );
    }
}

fn item_cursor_key(item: &WfValue) -> String {
    let created = item.opt_str("createdAt").unwrap_or_default();
    let number = item.get("number").as_num().unwrap_or(0.0) as i64;
    format!("{created}#{number:020}")
}

async fn list_opened_items(
    app: &App,
    project: &str,
    labels: &[String],
    query: &str,
    pull_requests: bool,
) -> Result<Vec<WfValue>, String> {
    let project_row = resolve_project_value(app, &WfValue::Str(project.to_string())).await?;
    if pull_requests {
        let prs = crate::forge::pull_requests(Path::new(&project_row.path))
            .await
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for pr in prs {
            let value = pr_to_value(&project_row, &pr);
            if matches_filter(&value, labels, query) {
                out.push(value);
            }
        }
        Ok(out)
    } else {
        let issues = crate::forge::issues(Path::new(&project_row.path))
            .await
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for issue in issues {
            let value = issue_to_value(&project_row, &issue);
            if matches_filter(&value, labels, query) {
                out.push(value);
            }
        }
        Ok(out)
    }
}

fn matches_filter(item: &WfValue, labels: &[String], query: &str) -> bool {
    if !labels.is_empty() {
        let item_labels: Vec<String> = match item.get("labels") {
            WfValue::Array(items) => items
                .lock()
                .map(|i| {
                    i.iter()
                        .filter_map(|v| match v {
                            WfValue::Str(s) => Some(s.clone()),
                            WfValue::Object(_) => v.opt_str("name"),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        if !labels.iter().all(|label| item_labels.contains(label)) {
            return false;
        }
    }
    if !query.trim().is_empty() {
        let haystack = format!(
            "{} {} {}",
            item.opt_str("title").unwrap_or_default(),
            item.opt_str("body").unwrap_or_default(),
            item.opt_str("key").unwrap_or_default()
        )
        .to_lowercase();
        if !haystack.contains(&query.trim().to_lowercase()) {
            return false;
        }
    }
    true
}

fn host_from_url(url: &str) -> String {
    url.split('/').nth(2).unwrap_or("").to_string()
}

fn repository_from_url(url: &str) -> String {
    let parts: Vec<&str> = url.split('/').filter(|s| !s.is_empty()).collect();
    // https://host/owner/repo/issues/1 -> owner/repo
    if parts.len() >= 3 {
        format!("{}/{}", parts[1], parts[2])
    } else {
        String::new()
    }
}

fn issue_to_value(project: &crate::store::Project, issue: &crate::forge::Issue) -> WfValue {
    let display_key = format!("#{}", issue.number);
    WfValue::obj(vec![
        ("key".to_string(), WfValue::Str(display_key.clone())),
        ("displayKey".to_string(), WfValue::Str(display_key)),
        ("title".to_string(), WfValue::Str(issue.title.clone())),
        ("url".to_string(), WfValue::Str(issue.url.clone())),
        (
            "state".to_string(),
            WfValue::Str(issue.state.to_lowercase()),
        ),
        (
            "projectId".to_string(),
            WfValue::Str(project.id.to_string()),
        ),
        (
            "projectTitle".to_string(),
            WfValue::Str(project.name.clone()),
        ),
        ("tracker".to_string(), WfValue::Str("github".to_string())),
        (
            "host".to_string(),
            WfValue::Str(host_from_url(&issue.url)),
        ),
        (
            "scope".to_string(),
            WfValue::Str(repository_from_url(&issue.url)),
        ),
        (
            "labels".to_string(),
            WfValue::Array(Arc::new(Mutex::new(
                issue.labels.iter().cloned().map(WfValue::Str).collect(),
            ))),
        ),
        (
            "assignees".to_string(),
            WfValue::Array(Arc::new(Mutex::new(
                issue
                    .assignees
                    .iter()
                    .cloned()
                    .map(WfValue::Str)
                    .collect(),
            ))),
        ),
        (
            "createdAt".to_string(),
            WfValue::Str(issue.created_at.clone().unwrap_or_default()),
        ),
        (
            "updatedAt".to_string(),
            WfValue::Str(issue.updated_at.clone().unwrap_or_default()),
        ),
        (
            "body".to_string(),
            WfValue::Str(issue.body.clone().unwrap_or_default()),
        ),
        ("number".to_string(), WfValue::Num(issue.number as f64)),
    ])
}

fn pr_to_value(project: &crate::store::Project, pr: &crate::forge::PullRequest) -> WfValue {
    let checks = pr
        .check_summary
        .as_ref()
        .map(|summary| {
            if summary.pending > 0 {
                "pending"
            } else if summary.failed > 0 {
                "failing"
            } else if summary.passed > 0 || summary.skipped > 0 {
                "passing"
            } else {
                "none"
            }
        })
        .unwrap_or("none");
    let mergeability = pr
        .mergeable
        .as_deref()
        .map(|m| m.to_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    WfValue::obj(vec![
        ("number".to_string(), WfValue::Num(pr.number as f64)),
        ("title".to_string(), WfValue::Str(pr.title.clone())),
        ("url".to_string(), WfValue::Str(pr.url.clone())),
        (
            "state".to_string(),
            WfValue::Str(pr.state.to_lowercase()),
        ),
        ("isDraft".to_string(), WfValue::Bool(pr.is_draft)),
        (
            "projectId".to_string(),
            WfValue::Str(project.id.to_string()),
        ),
        (
            "projectTitle".to_string(),
            WfValue::Str(project.name.clone()),
        ),
        ("provider".to_string(), WfValue::Str("github".to_string())),
        (
            "host".to_string(),
            WfValue::Str(host_from_url(&pr.url)),
        ),
        (
            "repository".to_string(),
            WfValue::Str(repository_from_url(&pr.url)),
        ),
        (
            "headBranch".to_string(),
            WfValue::Str(pr.head_ref_name.clone().unwrap_or_default()),
        ),
        (
            "baseBranch".to_string(),
            WfValue::Str(pr.base_ref_name.clone().unwrap_or_default()),
        ),
        (
            "labels".to_string(),
            WfValue::Array(Arc::new(Mutex::new(
                pr.labels
                    .iter()
                    .cloned()
                    .map(|name| {
                        WfValue::obj(vec![("name".to_string(), WfValue::Str(name))])
                    })
                    .collect(),
            ))),
        ),
        (
            "author".to_string(),
            pr.author
                .as_ref()
                .map(|author| {
                    WfValue::obj(vec![(
                        "login".to_string(),
                        WfValue::Str(author.login.clone()),
                    )])
                })
                .unwrap_or(WfValue::Null),
        ),
        (
            "createdAt".to_string(),
            WfValue::Str(pr.created_at.clone().unwrap_or_default()),
        ),
        (
            "updatedAt".to_string(),
            WfValue::Str(pr.updated_at.clone().unwrap_or_default()),
        ),
        ("checksState".to_string(), WfValue::Str(checks.to_string())),
        (
            "reviewDecision".to_string(),
            WfValue::Str(
                pr.review_decision
                    .clone()
                    .unwrap_or_default()
                    .to_lowercase(),
            ),
        ),
        ("mergeability".to_string(), WfValue::Str(mergeability)),
        ("additions".to_string(), WfValue::Num(0.0)),
        ("deletions".to_string(), WfValue::Num(0.0)),
    ])
}

// ---------------------------------------------------------------------------
// Host implementation
// ---------------------------------------------------------------------------

struct EngineHost {
    app: App,
}

fn arg_str(args: &[WfValue], index: usize) -> String {
    args.get(index).map(|v| v.js_string()).unwrap_or_default()
}

fn arg_json(args: &[WfValue], index: usize) -> Json {
    args.get(index)
        .and_then(|v| v.to_json().ok())
        .unwrap_or(Json::Null)
}

fn found_value(value: Option<WfValue>) -> WfValue {
    match value {
        Some(value) => WfValue::obj(vec![
            ("found".to_string(), WfValue::Bool(true)),
            ("value".to_string(), value),
        ]),
        None => WfValue::obj(vec![("found".to_string(), WfValue::Bool(false))]),
    }
}

fn throw(message: impl Into<String>) -> Flow {
    Flow::Throw(WfValue::Error {
        message: message.into(),
        name: "Error".to_string(),
    })
}

impl WfHost for EngineHost {
    fn call<'a>(
        &'a self,
        ctx: &'a RunCtx,
        op: &'a str,
        args: &'a [WfValue],
    ) -> BoxFut<'a, IResult<WfValue>> {
        Box::pin(async move { self.dispatch(ctx, op, args).await })
    }
}

impl EngineHost {
    async fn dispatch(&self, ctx: &RunCtx, op: &str, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let store = &app.store;
        let run_id = ctx.run_id.clone();
        match op {
            "journal_get" => {
                let action = arg_str(args, 0);
                let text = journal_get_text(store, &run_id, &action)
                    .map_err(|e| throw(e))?;
                Ok(found_value(text.and_then(|t| {
                    serde_json::from_str::<Json>(&t)
                        .ok()
                        .map(|j| WfValue::from_json(&j))
                })))
            }
            "journal_put" => {
                let action = arg_str(args, 0);
                let value = args.get(1).cloned().unwrap_or(WfValue::Null);
                let text = value
                    .to_json()
                    .map_err(|e| Flow::Die(format!("The result is not JSON: {e}")))?
                    .to_string();
                journal_put_raw(store, &run_id, &action, &text).map_err(throw)?;
                Ok(WfValue::Undefined)
            }
            "step_started" => {
                step_started_raw(store, &run_id, &arg_str(args, 0), &arg_str(args, 1))
                    .map_err(throw)?;
                Ok(WfValue::Undefined)
            }
            "step_ended" => {
                let name = arg_str(args, 0);
                let status = arg_str(args, 1);
                let detail = args.get(2).and_then(|v| match v {
                    WfValue::Str(s) => Some(s.clone()),
                    _ => None,
                });
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_steps SET status = ?1, detail = ?2, ended_at = ?3 WHERE run_id = ?4 AND name = ?5",
                        params![status, detail, now_iso(), run_id, name],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "step_result" => {
                let name = arg_str(args, 0);
                let value = args.get(1).cloned().unwrap_or(WfValue::Null);
                let said = args.get(2).and_then(|v| match v {
                    WfValue::Str(s) => Some(s.clone()),
                    _ => None,
                });
                let text = value.to_json().map(|j| j.to_string()).ok();
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_steps SET result_json = ?1, said = ?2 WHERE run_id = ?3 AND name = ?4",
                        params![text, said, run_id, name],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "step_detail" => {
                let name = arg_str(args, 0);
                let detail = arg_str(args, 1);
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_steps SET detail = ?1 WHERE run_id = ?2 AND name = ?3",
                        params![detail, run_id, name],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "step_detail_get" => {
                let name = arg_str(args, 0);
                let detail: Option<String> = store
                    .query(|conn| {
                        conn.query_row(
                            "SELECT detail FROM workflow_steps WHERE run_id = ?1 AND name = ?2",
                            params![run_id, name],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .optional()
                        .map_err(anyhow::Error::from)
                    })
                    .ok()
                    .flatten()
                    .flatten();
                Ok(WfValue::obj(vec![(
                    "detail".to_string(),
                    detail.map(WfValue::Str).unwrap_or(WfValue::Null),
                )]))
            }
            "step_thread" => {
                let name = arg_str(args, 0);
                let thread_id = arg_str(args, 1);
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_steps SET thread_id = ?1 WHERE run_id = ?2 AND name = ?3",
                        params![thread_id, run_id, name],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "run_title" => {
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_runs SET title = ?1, updated_at = ?2 WHERE run_id = ?3",
                        params![arg_str(args, 0), now_iso(), run_id],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "run_tags" => {
                let tags = arg_json(args, 0);
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_runs SET tags_json = ?1, updated_at = ?2 WHERE run_id = ?3",
                        params![tags.to_string(), now_iso(), run_id],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "run_subject" => {
                let subject_json = arg_json(args, 0);
                if let Some(subject) = subject_from_json(&subject_json) {
                    set_subject(store, &run_id, &subject, "step").map_err(throw)?;
                }
                Ok(WfValue::Undefined)
            }
            "run_status" => {
                let status = arg_str(args, 0);
                let detail = args.get(1).and_then(|v| match v {
                    WfValue::Str(s) => Some(s.clone()),
                    _ => None,
                });
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_runs SET status = ?1, detail = ?2, updated_at = ?3 WHERE run_id = ?4 AND ended_at IS NULL",
                        params![status, detail, now_iso(), run_id],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "sleep_until" => {
                let deadline = args.first().and_then(|v| v.as_num()).unwrap_or(0.0) as i64;
                loop {
                    if ctx.cancelled() {
                        return Err(Flow::Cancelled);
                    }
                    let remaining = deadline - now_ms();
                    if remaining <= 0 {
                        break;
                    }
                    tokio::select! {
                        _ = ctx.cancel.cancelled() => return Err(Flow::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(remaining.min(250) as u64)) => {}
                    }
                }
                Ok(WfValue::Undefined)
            }
            "wait_open" => self.wait_open(ctx, args).await,
            "wait_next" => self.wait_next(ctx, args).await,
            "wait_close" => {
                let _ = store.query(|conn| {
                    conn.execute(
                        "DELETE FROM workflow_waits WHERE run_id = ?1 AND name = ?2",
                        params![run_id, arg_str(args, 0)],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "mail_delete" => {
                let id: i64 = arg_str(args, 0).parse().unwrap_or(-1);
                let _ = store.query(|conn| {
                    conn.execute("DELETE FROM workflow_mail WHERE id = ?1", [id])?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "mail_deliver" => {
                let id: i64 = arg_str(args, 0).parse().unwrap_or(-1);
                let _ = store.query(|conn| {
                    conn.execute(
                        "UPDATE workflow_mail SET delivered = 1 WHERE id = ?1",
                        [id],
                    )?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "agent_start" => self.agent_start(ctx, args).await,
            "agent_await" => self.agent_await(ctx, args).await,
            "agent_send" => self.agent_send(args).await,
            "agent_interrupt" => self.agent_interrupt(args).await,
            "pool_acquire" => {
                let step_name = arg_str(args, 0);
                let pool = arg_str(args, 1);
                let limit = args.get(2).and_then(|v| v.as_num()).unwrap_or(1.0) as i64;
                let priority = args.get(3).map(|v| v.truthy()).unwrap_or(false);
                pool_acquire_blocking(app, &run_id, &step_name, &pool, limit, priority, &ctx.cancel)
                    .await?;
                Ok(WfValue::obj(vec![(
                    "ahead".to_string(),
                    WfValue::Num(0.0),
                )]))
            }
            "pool_release" => {
                let _ = store.query(|conn| {
                    conn.execute(
                        "DELETE FROM workflow_pool_places WHERE run_id = ?1 AND step_name = ?2",
                        params![run_id, arg_str(args, 0)],
                    )?;
                    Ok(())
                });
                app.workflow_engine.notify.notify_waiters();
                Ok(WfValue::Undefined)
            }
            "child_wait" => self.child_wait(ctx, args).await,
            "run_start" => {
                let workflow = arg_str(args, 0);
                let version = args.get(1).and_then(|v| v.as_num()).map(|n| n as i64);
                let input = arg_json(args, 2);
                let key = arg_str(args, 3);
                let parent = args.get(4).and_then(|v| match v {
                    WfValue::Object(_) => Some((
                        v.opt_str("runId").unwrap_or_default(),
                        v.opt_str("wait").unwrap_or_default(),
                    )),
                    _ => None,
                });
                let subject = match args.get(5) {
                    Some(WfValue::Null) | None => None,
                    Some(other) => other.to_json().ok(),
                };
                let run_id = start_run(app, &workflow, version, input, &key, parent, subject)
                    .await
                    .map_err(throw)?;
                Ok(WfValue::obj(vec![(
                    "runId".to_string(),
                    WfValue::Str(run_id),
                )]))
            }
            "store_get" => {
                let key = arg_str(args, 0);
                let row: Option<String> = store
                    .query(|conn| {
                        conn.query_row(
                            "SELECT value_json FROM workflow_kv WHERE key = ?1",
                            [&key],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()
                        .map_err(anyhow::Error::from)
                    })
                    .map_err(|e| throw(e.to_string()))?;
                Ok(found_value(row.and_then(|t| {
                    serde_json::from_str::<Json>(&t)
                        .ok()
                        .map(|j| WfValue::from_json(&j))
                })))
            }
            "store_set" => {
                let key = arg_str(args, 0);
                // Argument order is [key, schema, value] from entry handles
                // and [key, value, schema] from entry.update; accept both.
                let (value, schema_value) = match (args.get(1), args.get(2)) {
                    (Some(second), Some(third)) => {
                        if schema_of(second).is_some() {
                            (third.clone(), Some(second.clone()))
                        } else {
                            (second.clone(), Some(third.clone()))
                        }
                    }
                    (Some(second), None) => (second.clone(), None),
                    _ => (WfValue::Null, None),
                };
                if let Some(schema_value) = &schema_value {
                    if let Some(schema) = schema_of(schema_value) {
                        validate_value(&value, &schema).map_err(|e| {
                            throw(format!(
                                "The stored value at {key} does not fit its schema: {e}"
                            ))
                        })?;
                    }
                }
                let text = value
                    .to_json()
                    .map_err(|e| throw(e))?
                    .to_string();
                store
                    .query(|conn| {
                        conn.execute(
                            "INSERT INTO workflow_kv(key, value_json, updated_at) VALUES (?1, ?2, ?3)
                             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                            params![key, text, now_iso()],
                        )?;
                        Ok(())
                    })
                    .map_err(|e| throw(e.to_string()))?;
                Ok(WfValue::Undefined)
            }
            "store_delete" => {
                let _ = store.query(|conn| {
                    conn.execute("DELETE FROM workflow_kv WHERE key = ?1", [arg_str(args, 0)])?;
                    Ok(())
                });
                Ok(WfValue::Undefined)
            }
            "store_list" => {
                let prefix = arg_str(args, 0);
                let upper = prefix_upper_bound(&prefix);
                let rows: Vec<(String, String)> = store
                    .query(|conn| {
                        let mut stmt = conn.prepare(
                            "SELECT key, value_json FROM workflow_kv WHERE key >= ?1 AND (?2 IS NULL OR key < ?2) ORDER BY key ASC",
                        )?;
                        let rows = stmt.query_map(params![prefix, upper], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?;
                        rows.collect::<rusqlite::Result<Vec<_>>>()
                            .map_err(anyhow::Error::from)
                    })
                    .map_err(|e| throw(e.to_string()))?;
                Ok(WfValue::Array(Arc::new(Mutex::new(
                    rows.into_iter()
                        .map(|(key, value_text)| {
                            let value = serde_json::from_str::<Json>(&value_text)
                                .map(|j| WfValue::from_json(&j))
                                .unwrap_or(WfValue::Null);
                            WfValue::obj(vec![
                                ("key".to_string(), WfValue::Str(key)),
                                ("value".to_string(), value),
                            ])
                        })
                        .collect(),
                ))))
            }
            "signal_send" => {
                let address = args.get(0).cloned().unwrap_or(WfValue::Null);
                let value = args.get(1).cloned().unwrap_or(WfValue::Null);
                let options = args.get(2).cloned().unwrap_or(WfValue::Null);
                let self_addr = signal_send(
                    app,
                    ctx,
                    &address,
                    &value,
                    &options,
                )
                .await?;
                Ok(WfValue::Str(self_addr))
            }
            "signal_all" => {
                let address = args.get(0).cloned().unwrap_or(WfValue::Null);
                let value = args.get(1).cloned().unwrap_or(WfValue::Null);
                let count = signal_all(app, &address, &value);
                Ok(WfValue::Num(count as f64))
            }
            "step_start" => {
                let def_value = args.get(0).cloned().unwrap_or(WfValue::Null);
                let payload = args.get(1).cloned().unwrap_or(WfValue::Null);
                let options = args.get(2).cloned().unwrap_or(WfValue::Null);
                let def = def_of(&def_value).ok_or_else(|| {
                    Flow::Die("start takes a workflow definition (what workflow(…) returned)".to_string())
                })?;
                let key = options.opt_str("key").ok_or_else(|| {
                    Flow::Die("start needs a `key` naming the run.".to_string())
                })?;
                let subject = options.get("subject");
                let subject_json = if matches!(subject, WfValue::Undefined) {
                    None
                } else {
                    subject.to_json().ok()
                };
                let input = payload.to_json().map_err(throw)?;
                let run_id = start_run(app, &def.name, Some(def.version), input, &key, None, subject_json)
                    .await
                    .map_err(throw)?;
                Ok(WfValue::obj(vec![(
                    "runId".to_string(),
                    WfValue::Str(run_id),
                )]))
            }
            "runs_list" => {
                let filter_value = args.get(0).cloned().unwrap_or(WfValue::Null);
                let filter = run_filter_from_value(&filter_value);
                let rows = runs_where(app, &filter, true).map_err(throw)?;
                Ok(WfValue::Array(Arc::new(Mutex::new(
                    rows.iter()
                        .map(|row| run_summary_value(app, row))
                        .collect(),
                ))))
            }
            "runs_cancel" => {
                let target = arg_str(args, 0);
                if target == run_id {
                    return Err(Flow::Die(
                        "A run cannot cancel itself. End it from its body with `stop`.".to_string(),
                    ));
                }
                let reason = args.get(1).and_then(|v| match v {
                    WfValue::Str(s) => Some(s.clone()),
                    _ => None,
                });
                cancel_run(app, &target, reason.as_deref())
                    .await
                    .map_err(throw)?;
                Ok(WfValue::Undefined)
            }
            "withdraw" => {
                let options = args.get(0).cloned().unwrap_or(WfValue::Null);
                let target = options.opt_str("run").unwrap_or_default();
                let name = options.opt_str("name").unwrap_or_default();
                let reason = options.opt_str("reason");
                let outcome = withdraw_run(app, &target, &name, &format!("run {run_id}"), reason.as_deref())
                    .await
                    .map_err(throw)?;
                Ok(WfValue::Str(outcome))
            }
            "forge_issues_list" => forge_issues_list(app, ctx, args).await,
            "forge_issues_read" => forge_issue_read(app, ctx, args).await,
            "forge_issues_comment" => forge_issue_comment(app, ctx, args).await,
            "forge_issues_set_state" => forge_issue_set_state(app, ctx, args).await,
            "forge_issues_create" => forge_issue_create(app, ctx, args).await,
            "forge_pr_list" => forge_pr_list(app, ctx, args).await,
            "forge_pr_read" => forge_pr_read(app, ctx, args).await,
            "forge_pr_comment" => forge_pr_comment(app, ctx, args).await,
            "forge_pr_act" => forge_pr_act(app, ctx, args).await,
            "pr_wait_poll" => pr_wait_poll(app, ctx, args).await,
            other => Err(Flow::Die(format!(
                "The workflow runtime does not provide the service \"{other}\" yet."
            ))),
        }
    }

    async fn wait_open(&self, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let name = arg_str(args, 0);
        let kind = arg_str(args, 1);
        let channel = args.get(2).and_then(|v| match v {
            WfValue::Str(s) => Some(s.clone()),
            _ => None,
        });
        let request = args.get(3).cloned().unwrap_or(WfValue::Null);
        let schema_value = args.get(4).cloned().unwrap_or(WfValue::Null);
        let deadline_ms = args.get(5).and_then(|v| v.as_num()).map(|n| n as i64);
        let existing: Option<(String, Option<String>, String)> = app
            .store
            .query(|conn| {
                conn.query_row(
                    "SELECT token, deadline, status FROM workflow_waits WHERE run_id = ?1 AND name = ?2",
                    params![ctx.run_id, name],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(anyhow::Error::from)
            })
            .map_err(|e| throw(e.to_string()))?;
        if let Some((_, deadline_text, _)) = &existing {
            let deadline = deadline_text.as_deref().and_then(parse_iso_ms);
            return Ok(WfValue::obj(vec![(
                "deadline".to_string(),
                deadline.map(|v| WfValue::Num(v as f64)).unwrap_or(WfValue::Null),
            )]));
        }
        let token = random_hex::<16>().unwrap_or_else(|_| format!("{}", now_ms()));
        let request_text = if matches!(request, WfValue::Null) {
            None
        } else {
            request.to_json().ok().map(|j| j.to_string())
        };
        let schema_text = schema_of(&schema_value)
            .map(|schema| schema_to_json_schema(&schema).to_string());
        let deadline_text = deadline_ms.map(format_iso_ms);
        app.store
            .query(|conn| {
                conn.execute(
                    "INSERT INTO workflow_waits(run_id, name, kind, workflow, channel, token, request_json, schema_json, deadline, status, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'open', ?10)",
                    params![
                        ctx.run_id,
                        name,
                        kind,
                        ctx.workflow,
                        channel,
                        token,
                        request_text,
                        schema_text,
                        deadline_text,
                        now_iso(),
                    ],
                )?;
                Ok(())
            })
            .map_err(|e| throw(e.to_string()))?;
        Ok(WfValue::obj(vec![(
            "deadline".to_string(),
            deadline_ms
                .map(|v| WfValue::Num(v as f64))
                .unwrap_or(WfValue::Null),
        )]))
    }

    async fn wait_next(&self, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let name = arg_str(args, 0);
        let excluded: Vec<String> = match args.get(2) {
            Some(WfValue::Array(items)) => items
                .lock()
                .map(|i| {
                    i.iter()
                        .filter_map(|v| match v {
                            WfValue::Str(s) => Some(s.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let deadline_ms = args.get(3).and_then(|v| v.as_num()).map(|n| n as i64);
        loop {
            if ctx.cancelled() {
                return Err(Flow::Cancelled);
            }
            // Withdrawn?
            let wait_row: Option<(String, Option<String>)> = app
                .store
                .query(|conn| {
                    conn.query_row(
                        "SELECT status, answer_json FROM workflow_waits WHERE run_id = ?1 AND name = ?2",
                        params![ctx.run_id, name],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(anyhow::Error::from)
                })
                .ok()
                .flatten();
            if let Some((status, answer_text)) = &wait_row {
                if status == "withdrawn" {
                    let withdrawn = answer_text
                        .as_deref()
                        .and_then(|t| serde_json::from_str::<Json>(t).ok())
                        .and_then(|j| j.get("withdrawn").cloned())
                        .unwrap_or(json!({ "by": "", "reason": null }));
                    return Ok(WfValue::obj(vec![
                        (
                            "outcome".to_string(),
                            WfValue::Str("withdrawn".to_string()),
                        ),
                        (
                            "withdrawn".to_string(),
                            WfValue::from_json(&withdrawn),
                        ),
                    ]));
                }
            }
            // Next mail for this wait's addresses (skipping ids this wait
            // already rejected as misfitting channel mail).
            let mail: Option<(i64, String, String, String)> = app
                .store
                .query(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT id, value_json, COALESCE(sender_json, '{}'), addr_kind FROM workflow_mail
                         WHERE delivered = 0
                           AND ((addr_kind = 'run' AND run_id = ?1 AND wait_name = ?2)
                                OR (addr_kind = 'channel' AND workflow = ?3 AND channel = ?4))
                         ORDER BY id ASC LIMIT ?5",
                    )?;
                    let window = excluded.len() + 1;
                    let rows = stmt.query_map(
                        params![
                            ctx.run_id,
                            name,
                            ctx.workflow,
                            wait_channel(ctx, args),
                            window as i64,
                        ],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, String>(2)?,
                                row.get::<_, String>(3)?,
                            ))
                        },
                    )?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(anyhow::Error::from)
                })
                .ok()
                .and_then(|rows| {
                    rows.into_iter()
                        .find(|(id, _, _, _)| !excluded.contains(&id.to_string()))
                });
            if let Some((id, value_text, sender_text, addr_kind)) = mail {
                let value: Json = serde_json::from_str(&value_text).unwrap_or(Json::Null);
                let sender: Json = serde_json::from_str(&sender_text).unwrap_or(json!({}));
                return Ok(WfValue::obj(vec![
                    (
                        "outcome".to_string(),
                        WfValue::Str("mail".to_string()),
                    ),
                    ("id".to_string(), WfValue::Str(id.to_string())),
                    ("value".to_string(), WfValue::from_json(&value)),
                    ("sender".to_string(), WfValue::from_json(&sender)),
                    (
                        "addressKind".to_string(),
                        WfValue::Str(addr_kind),
                    ),
                ]));
            }
            if let Some(deadline) = deadline_ms {
                if now_ms() >= deadline {
                    return Ok(WfValue::obj(vec![(
                        "outcome".to_string(),
                        WfValue::Str("expired".to_string()),
                    )]));
                }
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(Flow::Cancelled),
                _ = tokio::time::timeout(Duration::from_millis(100), app.workflow_engine.notify.notified()) => {}
            }
        }
    }

    async fn child_wait(&self, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
        let child_id = arg_str(args, 0);
        loop {
            if ctx.cancelled() {
                return Err(Flow::Cancelled);
            }
            let row = get_run_row(&self.app.store, &child_id).map_err(throw)?;
            match row {
                Some(row) if ENDED.contains(&row.status.as_str()) => {
                    let value: Json = row
                        .result_json
                        .as_deref()
                        .and_then(|t| serde_json::from_str::<Json>(t).ok())
                        .unwrap_or(Json::Null);
                    let mut fields = vec![
                        (
                            "outcome".to_string(),
                            WfValue::Str(row.status.clone()),
                        ),
                        ("value".to_string(), WfValue::from_json(&value)),
                    ];
                    if let Some(detail) = &row.detail {
                        fields.push((
                            "reason".to_string(),
                            WfValue::Str(detail.clone()),
                        ));
                    }
                    return Ok(WfValue::obj(fields));
                }
                Some(_) => {}
                None => {
                    return Err(throw(format!(
                        "Workflow run {child_id} was not found."
                    )));
                }
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Err(Flow::Cancelled),
                _ = tokio::time::timeout(Duration::from_millis(100), self.app.workflow_engine.notify.notified()) => {}
            }
        }
    }

    async fn agent_start(&self, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let spec = args.first().cloned().unwrap_or(WfValue::Null);
        let key = spec.opt_str("key").unwrap_or_default();
        // Idempotent: a previous start under this key reattaches.
        let existing: Option<(i64, i64)> = app
            .store
            .query(|conn| {
                conn.query_row(
                    "SELECT thread_id, created_ms FROM workflow_agent_starts WHERE key = ?1",
                    [&key],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
                .map_err(anyhow::Error::from)
            })
            .map_err(|e| throw(e.to_string()))?;
        if let Some((thread_id, created_ms)) = existing {
            return Ok(WfValue::obj(vec![
                (
                    "threadId".to_string(),
                    WfValue::Str(thread_id.to_string()),
                ),
                ("turnId".to_string(), WfValue::Str(key.clone())),
                (
                    "startedAt".to_string(),
                    WfValue::Num(created_ms as f64),
                ),
            ]));
        }
        let fail = |message: String| {
            Ok(WfValue::obj(vec![
                ("threadId".to_string(), WfValue::Str(String::new())),
                ("turnId".to_string(), WfValue::Str(String::new())),
                ("failed".to_string(), WfValue::Str(message)),
            ]))
        };
        if let Some(environment) = spec.opt_str("environment").filter(|s| !s.is_empty()) {
            let _ = environment;
            return fail(
                "Linked environments are not available on this server.".to_string(),
            );
        }
        let brief = spec.opt_str("brief").unwrap_or_default();
        let thread_spec = spec.get("thread");
        let continue_thread_id: Option<i64> = match &thread_spec {
            WfValue::Object(_) => thread_spec
                .opt_str("threadId")
                .and_then(|s| s.parse::<i64>().ok()),
            WfValue::Str(s) => s.parse::<i64>().ok(),
            _ => None,
        };
        let title = spec
            .opt_str("title")
            .unwrap_or_else(|| format!("{}: agent", ctx.workflow));
        let (thread_id, project) = match continue_thread_id {
            Some(id) => {
                match app.store.thread(id).map_err(|e| throw(e.to_string()))? {
                    Some(thread) => {
                        let project = app
                            .store
                            .project(thread.project_id)
                            .map_err(|e| throw(e.to_string()))?
                            .ok_or_else(|| throw("the continued thread's project is gone"))?;
                        (id, project)
                    }
                    None => {
                        return fail(format!("thread {id} was not found"));
                    }
                }
            }
            None => {
                let project_value = spec.get("project");
                let project = match resolve_project_value(app, &project_value).await {
                    Ok(project) => project,
                    Err(message) => return fail(message),
                };
                // Provider / model.
                let model_value = spec.get("model");
                let (provider, model) = agent_provider_model(&model_value);
                let Some(provider) = provider else {
                    return fail(
                        "No provider CLI is available on this server to run this agent step."
                            .to_string(),
                    );
                };
                let runtime_mode = spec.opt_str("runtimeMode").unwrap_or_default();
                let full_access = runtime_mode == "full-access";
                if full_access && !crate::provider::supports_full_access(&provider) {
                    return fail(format!(
                        "Full access is unavailable for provider {provider}."
                    ));
                }
                let writable = full_access
                    || runtime_mode == "auto-accept-edits"
                    || runtime_mode == "auto";
                // Workspace.
                let is_worktree =
                    spec.get("workspace").opt_str("type").as_deref() == Some("worktree");
                let cwd = match spec.get("workspace") {
                    _ if is_worktree => {
                        let branch = format!(
                            "workbench/wf-{}-{}",
                            &ctx.run_id[..ctx.run_id.len().min(8)],
                            now_ms() % 100_000
                        );
                        match app.worktree(&project, &branch).await {
                            Ok(path) => path,
                            Err(error) => {
                                return fail(format!(
                                    "Could not create a worktree: {}",
                                    error.message()
                                ));
                            }
                        }
                    }
                    _ => project.path.clone(),
                };
                let settings = crate::store::ThreadSettings {
                    title: title.clone(),
                    provider,
                    model,
                    writable,
                };
                let thread = if full_access {
                    app.store
                        .add_full_access_thread(project.id, &cwd, &settings)
                } else {
                    app.store.add_thread(project.id, &cwd, &settings)
                };
                match thread {
                    Ok(thread) => (thread.id, project),
                    Err(error) => return fail(format!("{error:#}")),
                }
            }
        };
        let _ = project;
        // Mark the start before sending so a crash reattaches to this thread.
        let since: i64 = app
            .store
            .query(|conn| {
                conn.query_row(
                    "SELECT COALESCE(MAX(id), 0) FROM messages WHERE thread_id = ?1",
                    [thread_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(anyhow::Error::from)
            })
            .unwrap_or(0);
        let created_ms = now_ms();
        let _ = app.store.query(|conn| {
            conn.execute(
                "INSERT INTO workflow_agent_starts(key, run_id, thread_id, since_message_id, created_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![key, ctx.run_id, thread_id, since, created_ms],
            )?;
            Ok(())
        });
        // Link an issue reference for this step, best effort.
        let issue_value = spec.get("issue");
        if !matches!(issue_value, WfValue::Undefined | WfValue::Null) {
            if let Ok(issue_json) = issue_value.to_json() {
                if let Some(subject) = subject_from_json(&issue_json) {
                    let step_name = key
                        .strip_prefix(&format!("{}/", ctx.run_id))
                        .and_then(|rest| rest.split('/').next())
                        .unwrap_or("")
                        .to_string();
                    let _ = record_reference(
                        &app.store,
                        &ctx.run_id,
                        &subject.kind,
                        &subject.key,
                        &subject.address,
                        subject.state.as_deref(),
                        &subject.title,
                        subject.url.as_deref(),
                        Some(&step_name),
                        "step",
                    );
                }
            }
        }
        let prompt = agent_prompt(&spec, &brief);
        match app.send(thread_id, prompt).await {
            Ok(_) => Ok(WfValue::obj(vec![
                (
                    "threadId".to_string(),
                    WfValue::Str(thread_id.to_string()),
                ),
                ("turnId".to_string(), WfValue::Str(key)),
                (
                    "startedAt".to_string(),
                    WfValue::Num(created_ms as f64),
                ),
            ])),
            Err(error) => fail(error.message().to_string()),
        }
    }

    async fn agent_await(&self, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let thread_id: i64 = arg_str(args, 0).parse().unwrap_or(-1);
        let timeout_ms = args.get(1).and_then(|v| v.as_num());
        let quiet_ms = args.get(2).and_then(|v| v.as_num());
        let started = Instant::now();
        let mut idle_since: Option<Instant> = None;
        loop {
            if ctx.cancelled() {
                let _ = app.cancel(thread_id).await;
                return Err(Flow::Cancelled);
            }
            let snapshot = app.store.snapshot(thread_id).ok().flatten();
            let Some(snapshot) = snapshot else {
                return Ok(agent_end(
                    "failed",
                    &format!("thread {thread_id} was not found"),
                    "",
                ));
            };
            let status = snapshot.thread.status.clone();
            if status == "running" {
                idle_since = None;
                if let Some(limit) = timeout_ms {
                    if started.elapsed().as_millis() as f64 >= limit {
                        let _ = app.cancel(thread_id).await;
                        return Ok(agent_end(
                            "stopped",
                            &format!(
                                "it was not done after {}",
                                format_duration_ms(limit)
                            ),
                            "",
                        ));
                    }
                }
            } else {
                match idle_since {
                    None => idle_since = Some(Instant::now()),
                    Some(at) => {
                        if let Some(quiet) = quiet_ms {
                            if at.elapsed().as_millis() as f64 >= quiet {
                                // fall through to result below
                            } else {
                                tokio::select! {
                                    _ = ctx.cancel.cancelled() => {
                                        let _ = app.cancel(thread_id).await;
                                        return Err(Flow::Cancelled);
                                    }
                                    _ = tokio::time::sleep(Duration::from_millis(120)) => {}
                                }
                                continue;
                            }
                        }
                    }
                }
                let since = agent_since(app, thread_id);
                let reply = snapshot
                    .messages
                    .iter()
                    .filter(|m| m.id > since && m.role == "assistant")
                    .map(|m| m.text.clone())
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(match status.as_str() {
                    "completed" => agent_end("completed", "", &reply),
                    "cancelled" => agent_end("stopped", "its turn was stopped", &reply),
                    "failed" | "interrupted" => {
                        agent_end("failed", "its turn failed", &reply)
                    }
                    _ => agent_end("failed", "its turn did not run", &reply),
                });
            }
            tokio::select! {
                _ = ctx.cancel.cancelled() => {
                    let _ = app.cancel(thread_id).await;
                    return Err(Flow::Cancelled);
                }
                _ = tokio::time::sleep(Duration::from_millis(120)) => {}
            }
        }
    }

    async fn agent_send(&self, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let thread_id: i64 = arg_str(args, 0).parse().unwrap_or(-1);
        let prompt = arg_str(args, 1);
        let since: i64 = app
            .store
            .query(|conn| {
                conn.query_row(
                    "SELECT COALESCE(MAX(id), 0) FROM messages WHERE thread_id = ?1",
                    [thread_id],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(anyhow::Error::from)
            })
            .unwrap_or(0);
        let _ = app.store.query(|conn| {
            conn.execute(
                "UPDATE workflow_agent_starts SET since_message_id = ?1 WHERE thread_id = ?2",
                params![since, thread_id],
            )?;
            Ok(())
        });
        app.send(thread_id, prompt)
            .await
            .map_err(|error| throw(error.message().to_string()))?;
        Ok(WfValue::Undefined)
    }

    async fn agent_interrupt(&self, args: &[WfValue]) -> IResult<WfValue> {
        let app = &self.app;
        let thread_id: i64 = arg_str(args, 0).parse().unwrap_or(-1);
        let running = app
            .store
            .thread(thread_id)
            .ok()
            .flatten()
            .map(|t| t.status == "running")
            .unwrap_or(false);
        if running {
            let _ = app.cancel(thread_id).await;
            return Ok(WfValue::Str("stopped".to_string()));
        }
        Ok(WfValue::Str("ended".to_string()))
    }
}

fn agent_end(ending: &str, detail: &str, reply: &str) -> WfValue {
    WfValue::obj(vec![
        (
            "ending".to_string(),
            WfValue::Str(ending.to_string()),
        ),
        (
            "detail".to_string(),
            WfValue::Str(detail.to_string()),
        ),
        (
            "reply".to_string(),
            WfValue::Str(reply.to_string()),
        ),
    ])
}

fn agent_since(app: &App, thread_id: i64) -> i64 {
    // The most recent start row for this thread carries the marker; a thread
    // continued across steps updates it on each send.
    app.store
        .query(|conn| {
            conn.query_row(
                "SELECT since_message_id FROM workflow_agent_starts WHERE thread_id = ?1 ORDER BY created_ms DESC LIMIT 1",
                [thread_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(anyhow::Error::from)
        })
        .ok()
        .flatten()
        .unwrap_or(0)
}

fn agent_provider_model(model_value: &WfValue) -> (Option<String>, Option<String>) {
    let providers = crate::provider::providers();
    let first_available = || {
        providers
            .iter()
            .find(|p| p.available && p.id != "acp")
            .map(|p| p.id.to_string())
            .or_else(|| {
                providers
                    .iter()
                    .find(|p| p.available)
                    .map(|p| p.id.to_string())
            })
    };
    match model_value {
        WfValue::Object(_) => {
            let instance = model_value.opt_str("instanceId").unwrap_or_default();
            let model = model_value.opt_str("model");
            let provider = providers
                .iter()
                .find(|p| p.available && p.id == instance)
                .map(|p| p.id.to_string())
                .or_else(|| {
                    if instance.is_empty() {
                        first_available()
                    } else if providers.iter().any(|p| p.id == instance) {
                        Some(instance.clone())
                    } else {
                        first_available()
                    }
                });
            (provider, model)
        }
        WfValue::Str(s) if !s.is_empty() => (first_available(), Some(s.clone())),
        _ => (first_available(), None),
    }
}

fn agent_prompt(spec: &WfValue, brief: &str) -> String {
    let schema_text = spec
        .opt_str("outputSchemaJson")
        .unwrap_or_default();
    if schema_text.is_empty() {
        return brief.to_string();
    }
    format!(
        "{brief}\n\nWhen you finish, reply with only a JSON value matching this schema, with no other text:\n{schema_text}"
    )
}

fn resolve_project_value<'a>(
    app: &'a App,
    value: &'a WfValue,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<crate::store::Project, String>> + Send + 'a>> {
    Box::pin(async move { resolve_project_value_inner(app, value).await })
}

async fn resolve_project_value_inner(app: &App, value: &WfValue) -> Result<crate::store::Project, String> {
    match value {
        WfValue::Str(text) if !text.trim().is_empty() => {
            let text = text.trim();
            if let Ok(id) = text.parse::<i64>() {
                if let Some(project) = app
                    .store
                    .project(id)
                    .map_err(|e| e.to_string())?
                {
                    return Ok(project);
                }
                return Err(format!("No project with id {id}."));
            }
            if let Some(project) = app
                .store
                .projects()
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|p| p.path == text)
            {
                return Ok(project);
            }
            let path = Path::new(text);
            if path.is_dir() {
                let canonical = tokio::fs::canonicalize(path)
                    .await
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| text.to_string());
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Project".to_string());
                return app.store.add_project(&canonical, &name).map_err(|e| e.to_string());
            }
            Err(format!("No project at {text} is registered on this server."))
        }
        WfValue::Object(_) => {
            let id_text = value
                .opt_str("projectId")
                .or_else(|| value.opt_str("id"))
                .unwrap_or_default();
            if let Ok(id) = id_text.parse::<i64>() {
                if let Some(project) = app.store.project(id).map_err(|e| e.to_string())? {
                    return Ok(project);
                }
            }
            if let Some(project) = value.opt_str("project") {
                return resolve_project_value(app, &WfValue::Str(project)).await;
            }
            Err("A project is required to run this agent step.".to_string())
        }
        _ => Err(
            "An agent step needs a `project` (id or folder) or a continued `thread`."
                .to_string(),
        ),
    }
}

fn wait_channel(_ctx: &RunCtx, args: &[WfValue]) -> String {
    // wait_next args: [name, addresses(array), excluded, deadline]. The
    // channel address (if any) is the second address entry.
    match args.get(1) {
        Some(WfValue::Array(items)) => items
            .lock()
            .map(|items| {
                items
                    .iter()
                    .find_map(|addr| {
                        if addr.opt_str("kind").as_deref() == Some("channel") {
                            addr.opt_str("channel")
                        } else {
                            None
                        }
                    })
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

async fn signal_send(
    app: &App,
    ctx: &RunCtx,
    address: &WfValue,
    value: &WfValue,
    options: &WfValue,
) -> IResult<String> {
    let run_id = ctx.run_id.clone();
    let workflow = ctx.workflow.clone();
    let step_name = ctx.in_step_name().clone();
    {
        let value_json = value
            .to_json()
            .map_err(|e| throw(format!("Signal value is not JSON: {e}")))?;
        let ttl_ms = options
            .get("ttl")
            .as_num()
            .or_else(|| crate::wf_js::duration_ms_of(&options.get("ttl")))
            .unwrap_or(DEFAULT_SIGNAL_TTL_MS as f64) as i64;
        let explicit_id = options.opt_str("id");
        let address_key = address.to_json().map(|j| j.to_string()).unwrap_or_default();
        let signal_id = explicit_id.unwrap_or_else(|| {
            if let Some(step) = &step_name {
                format!(
                    "sig:{run_id}/{step}/{}",
                    fnv_hash(&format!("{address_key}:{value_json}"))
                )
            } else {
                format!(
                    "sig:{}:{}",
                    random_hex::<8>().unwrap_or_default(),
                    now_ms()
                )
            }
        });
        let (addr_kind, a_run, a_wait, a_workflow, a_channel) =
            if let Some(rid) = address.opt_str("runId") {
                (
                    "run",
                    Some(rid),
                    address.opt_str("wait"),
                    None,
                    None,
                )
            } else if let Some(channel) = address.opt_str("channel") {
                let wf = address
                    .opt_str("workflow")
                    .unwrap_or_else(|| workflow.clone());
                ("channel", None, None, Some(wf), Some(channel))
            } else {
                return Err(Flow::Die(
                    "signal takes `{ runId, wait }` or `{ workflow, channel }` as its address."
                        .to_string(),
                ));
            };
        let sender = json!({ "answeredAt": now_iso() });
        let outcome = signal_insert(
            &app,
            addr_kind,
            a_run.as_deref(),
            a_wait.as_deref(),
            a_workflow.as_deref(),
            a_channel.as_deref(),
            &value_json,
            &signal_id,
            ttl_ms,
            Some(&sender),
        )
        .map_err(throw)?;
        Ok(outcome.to_string())
    }
}

fn fnv_hash(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn signal_all(app: &App, address: &WfValue, value: &WfValue) -> i64 {
    let channel = address.opt_str("channel").unwrap_or_default();
    let workflow = address.opt_str("workflow");
    let value_json = value.to_json().unwrap_or(Json::Null);
    let waits: Vec<(String, String)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT run_id, name FROM workflow_waits WHERE status = 'open' AND kind != 'queue' AND channel = ?1 AND (?2 IS NULL OR workflow = ?2)",
            )?;
            let rows = stmt.query_map(params![channel, workflow], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .unwrap_or_default();
    let mut count = 0i64;
    for (run_id, wait_name) in waits {
        let signal_id = format!(
            "sigall:{}:{}:{}",
            random_hex::<8>().unwrap_or_default(),
            run_id,
            wait_name
        );
        if signal_insert(
            app,
            "run",
            Some(&run_id),
            Some(&wait_name),
            None,
            None,
            &value_json,
            &signal_id,
            DEFAULT_SIGNAL_TTL_MS,
            None,
        )
        .is_ok()
        {
            count += 1;
        }
    }
    count
}

fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.last_mut() {
        if *last == 0xFF {
            bytes.pop();
        } else {
            *last += 1;
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
    }
    None
}

fn run_filter_from_value(value: &WfValue) -> RunFilter {
    let subject_value = value.get("subject");
    let subject = match &subject_value {
        WfValue::Str(s) => Some(s.clone()),
        WfValue::Object(_) => subject_from_json(&subject_value.to_json().unwrap_or(Json::Null))
            .map(|s| s.key),
        _ => None,
    };
    RunFilter {
        status: value.opt_str("status"),
        tag: value.opt_str("tag"),
        subject,
        before: value.opt_str("before"),
        limit: value.get("limit").as_num().map(|n| n as i64),
    }
}

fn run_summary_value(app: &App, row: &RunRow) -> WfValue {
    let subject = row
        .subject_json
        .as_deref()
        .and_then(|t| serde_json::from_str::<Json>(t).ok())
        .map(|j| WfValue::from_json(&j))
        .unwrap_or(WfValue::Null);
    WfValue::obj(vec![
        ("id".to_string(), WfValue::Str(row.run_id.clone())),
        ("workflow".to_string(), WfValue::Str(row.workflow.clone())),
        (
            "key".to_string(),
            WfValue::Str(row.key.clone()),
        ),
        ("title".to_string(), WfValue::Str(row.title.clone())),
        (
            "status".to_string(),
            WfValue::Str(row.status.clone()),
        ),
        (
            "detail".to_string(),
            row.detail
                .clone()
                .map(WfValue::Str)
                .unwrap_or(WfValue::Null),
        ),
        (
            "tags".to_string(),
            WfValue::Array(Arc::new(Mutex::new(
                parse_tags(row).into_iter().map(WfValue::Str).collect(),
            ))),
        ),
        ("subject".to_string(), subject),
        (
            "startedAt".to_string(),
            WfValue::Str(row.started_at.clone()),
        ),
        (
            "endedAt".to_string(),
            row.ended_at
                .clone()
                .map(WfValue::Str)
                .unwrap_or(WfValue::Null),
        ),
    ])
}

// Forge operations -----------------------------------------------------------

fn current_step(ctx: &RunCtx) -> Option<String> {
    ctx.in_step_name()
}

fn record_forge_reference(
    app: &App,
    ctx: &RunCtx,
    kind: &str,
    key: &str,
    address: &Json,
    state: Option<&str>,
    title: &str,
    url: Option<&str>,
) {
    let step = current_step(ctx);
    let _ = record_reference(
        &app.store,
        &ctx.run_id,
        kind,
        key,
        address,
        state,
        title,
        url,
        step.as_deref(),
        "step",
    );
}

fn gh_program() -> String {
    std::env::var("WORKBENCH_GH_BIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "gh".to_string())
}

async fn run_gh(cwd: &Path, args: &[&str], stdin_body: Option<&str>) -> Result<String, String> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(gh_program());
    command
        .args(args)
        .current_dir(cwd)
        .stdin(if stdin_body.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("Could not run gh: {e}"))?;
    if let Some(body) = stdin_body {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(body.as_bytes()).await;
        }
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| format!("gh failed: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: String = stderr.chars().rev().take(400).collect::<String>().chars().rev().collect();
        Err(format!(
            "gh {} failed ({}): {}",
            args.join(" "),
            output.status,
            tail.trim()
        ))
    }
}

fn pr_number_from_address(address: &WfValue) -> Option<i64> {
    if let Some(number) = address.get("number").as_num() {
        return Some(number as i64);
    }
    let url = address.opt_str("url")?;
    let tail = url.rsplit('/').next()?;
    tail.parse::<i64>().ok()
}

fn issue_number_from_address(address: &WfValue) -> Option<i64> {
    if let Some(number) = address.get("number").as_num() {
        return Some(number as i64);
    }
    let url = address.opt_str("url")?;
    url.rsplit('/').next().and_then(|t| t.parse::<i64>().ok())
}

async fn forge_project_for(
    app: &App,
    ctx: &RunCtx,
    address: &WfValue,
) -> Result<crate::store::Project, Flow> {
    let _ = ctx;
    let project_value = match address.get("project") {
        WfValue::Undefined => address.clone(),
        other => other,
    };
    // Address may be a full Issue/PR object (projectId present) or
    // { project, url }.
    if let Some(project_id) = address.opt_str("projectId") {
        if let Ok(id) = project_id.parse::<i64>() {
            if let Some(project) = app.store.project(id).map_err(|e| throw(e.to_string()))? {
                return Ok(project);
            }
        }
    }
    resolve_project_value(app, &project_value)
        .await
        .map_err(throw)
}

async fn forge_issues_list(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let opts = args.first().cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &opts).await?;
    let state = opts.opt_str("state").unwrap_or_else(|| "open".to_string());
    let issues = if state == "open" {
        crate::forge::issues(Path::new(&project.path))
            .await
            .map_err(|e| throw(e.to_string()))?
    } else if state == "closed" || state == "all" {
        let text = run_gh(
            Path::new(&project.path),
            &[
                "issue", "list", "--state", &state, "--limit", "200", "--json",
                "number,title,url,state,author,createdAt,updatedAt,labels,assignees,body",
            ],
            None,
        )
        .await
        .map_err(throw)?;
        parse_gh_issues(&text)?
    } else {
        return Err(throw(format!("Unknown issue state \"{state}\".")));
    };
    let labels = string_list(&opts.get("labels"));
    let query = opts.opt_str("query").unwrap_or_default();
    let assignee = opts.opt_str("assignee");
    let limit = opts.get("limit").as_num().map(|n| n as usize);
    let mut out: Vec<WfValue> = Vec::new();
    for issue in &issues {
        let value = issue_to_value(&project, issue);
        if !matches_filter(&value, &labels, &query) {
            continue;
        }
        if let Some(assignee) = &assignee {
            let assignees = string_list(&value.get("assignees"));
            if !assignees.iter().any(|a| a == assignee) {
                continue;
            }
        }
        record_forge_reference(
            app,
            ctx,
            "issue",
            &value.opt_str("key").unwrap_or_default(),
            &value.to_json().unwrap_or(Json::Null),
            Some(&value.opt_str("state").unwrap_or_default()),
            &value.opt_str("title").unwrap_or_default(),
            value.opt_str("url").as_deref(),
        );
        out.push(value);
        if let Some(limit) = limit {
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(WfValue::Array(Arc::new(Mutex::new(out))))
}

fn parse_gh_issues(text: &str) -> Result<Vec<crate::forge::Issue>, Flow> {
    let value: Json = serde_json::from_str(text).map_err(|e| throw(e.to_string()))?;
    let items = value.as_array().cloned().unwrap_or_default();
    Ok(items
        .iter()
        .map(|item| crate::forge::Issue {
            number: item.get("number").and_then(Json::as_i64).unwrap_or(0),
            title: item
                .get("title")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            url: item
                .get("url")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            state: item
                .get("state")
                .and_then(Json::as_str)
                .unwrap_or("OPEN")
                .to_string(),
            author: None,
            created_at: item.get("createdAt").and_then(Json::as_str).map(str::to_string),
            updated_at: item.get("updatedAt").and_then(Json::as_str).map(str::to_string),
            labels: item
                .get("labels")
                .and_then(Json::as_array)
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|l| {
                            l.as_str()
                                .map(str::to_string)
                                .or_else(|| l.get("name").and_then(Json::as_str).map(str::to_string))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            assignees: item
                .get("assignees")
                .and_then(Json::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|a| {
                            a.as_str()
                                .map(str::to_string)
                                .or_else(|| a.get("login").and_then(Json::as_str).map(str::to_string))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            body: item.get("body").and_then(Json::as_str).map(str::to_string),
        })
        .collect())
}

fn string_list(value: &WfValue) -> Vec<String> {
    match value {
        WfValue::Array(items) => items
            .lock()
            .map(|i| {
                i.iter()
                    .filter_map(|v| match v {
                        WfValue::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

async fn forge_issue_read(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = issue_number_from_address(&address)
        .ok_or_else(|| throw("issues.read needs an issue with a number or url."))?;
    let text = run_gh(
        Path::new(&project.path),
        &[
            "issue",
            "view",
            &number.to_string(),
            "--json",
            "number,title,url,state,body,createdAt,updatedAt,labels,assignees,comments",
        ],
        None,
    )
    .await
    .map_err(throw)?;
    let view: Json = serde_json::from_str(&text).map_err(|e| throw(e.to_string()))?;
    let issue = crate::forge::Issue {
        number: view.get("number").and_then(Json::as_i64).unwrap_or(number),
        title: view
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        url: view
            .get("url")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        state: view
            .get("state")
            .and_then(Json::as_str)
            .unwrap_or("OPEN")
            .to_string(),
        author: None,
        created_at: view.get("createdAt").and_then(Json::as_str).map(str::to_string),
        updated_at: view.get("updatedAt").and_then(Json::as_str).map(str::to_string),
        labels: Vec::new(),
        assignees: Vec::new(),
        body: view.get("body").and_then(Json::as_str).map(str::to_string),
    };
    let mut value = issue_to_value(&project, &issue);
    let comments: Vec<WfValue> = view
        .get("comments")
        .and_then(Json::as_array)
        .map(|comments| {
            comments
                .iter()
                .map(|comment| {
                    WfValue::obj(vec![
                        (
                            "body".to_string(),
                            WfValue::Str(
                                comment
                                    .get("body")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                        ),
                        (
                            "author".to_string(),
                            WfValue::Str(
                                comment
                                    .get("author")
                                    .and_then(|a| a.get("login"))
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                        ),
                        (
                            "createdAt".to_string(),
                            WfValue::Str(
                                comment
                                    .get("createdAt")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                        ),
                        (
                            "url".to_string(),
                            WfValue::Str(
                                comment
                                    .get("url")
                                    .and_then(Json::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            ),
                        ),
                    ])
                })
                .collect()
        })
        .unwrap_or_default();
    value.set_prop(
        "comments",
        WfValue::Array(Arc::new(Mutex::new(comments))),
    );
    value.set_prop(
        "states",
        WfValue::Array(Arc::new(Mutex::new(vec![
            WfValue::Str("open".to_string()),
            WfValue::Str("closed".to_string()),
        ]))),
    );
    record_forge_reference(
        app,
        ctx,
        "issue",
        &value.opt_str("key").unwrap_or_default(),
        &value.to_json().unwrap_or(Json::Null),
        Some(&value.opt_str("state").unwrap_or_default()),
        &value.opt_str("title").unwrap_or_default(),
        value.opt_str("url").as_deref(),
    );
    Ok(value)
}

async fn forge_issue_comment(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let body = arg_str(args, 1);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = issue_number_from_address(&address)
        .ok_or_else(|| throw("issues.comment needs an issue with a number or url."))?;
    run_gh(
        Path::new(&project.path),
        &["issue", "comment", &number.to_string(), "--body-file", "-"],
        Some(&body),
    )
    .await
    .map_err(throw)?;
    record_forge_reference(
        app,
        ctx,
        "issue",
        &address.opt_str("key").unwrap_or_else(|| format!("#{number}")),
        &address.to_json().unwrap_or(Json::Null),
        address.opt_str("state").as_deref(),
        &address.opt_str("title").unwrap_or_default(),
        address.opt_str("url").as_deref(),
    );
    Ok(WfValue::Undefined)
}

async fn forge_issue_set_state(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let state = arg_str(args, 1).to_lowercase();
    let project = forge_project_for(app, ctx, &address).await?;
    let number = issue_number_from_address(&address)
        .ok_or_else(|| throw("issues.setState needs an issue with a number or url."))?;
    let verb = match state.as_str() {
        "closed" | "close" => "close",
        "open" | "reopen" => "reopen",
        _ => {
            return Err(throw(format!(
                "Unknown issue state \"{state}\". Valid states come from issues.read(...).states."
            )));
        }
    };
    run_gh(
        Path::new(&project.path),
        &["issue", verb, &number.to_string()],
        None,
    )
    .await
    .map_err(throw)?;
    record_forge_reference(
        app,
        ctx,
        "issue",
        &address.opt_str("key").unwrap_or_else(|| format!("#{number}")),
        &address.to_json().unwrap_or(Json::Null),
        Some(&state),
        &address.opt_str("title").unwrap_or_default(),
        address.opt_str("url").as_deref(),
    );
    Ok(WfValue::Undefined)
}

async fn forge_issue_create(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let opts = args.first().cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &opts).await?;
    let title = opts.opt_str("title").unwrap_or_default();
    let body = opts.opt_str("body").unwrap_or_default();
    let url = crate::forge::create_issue(Path::new(&project.path), &title, &body)
        .await
        .map_err(|e| throw(e.to_string()))?;
    let number_part = url.rsplit('/').next().unwrap_or("").to_string();
    record_forge_reference(
        app,
        ctx,
        "issue",
        &format!("#{number_part}"),
        &json!({ "projectId": project.id.to_string(), "url": url }),
        Some("open"),
        &title,
        Some(&url),
    );
    Ok(WfValue::obj(vec![
        (
            "key".to_string(),
            WfValue::Str(format!("#{number_part}")),
        ),
        (
            "displayKey".to_string(),
            WfValue::Str(format!("#{number_part}")),
        ),
        ("url".to_string(), WfValue::Str(url)),
    ]))
}

async fn forge_pr_list(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let opts = args.first().cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &opts).await?;
    let state = opts.opt_str("state").unwrap_or_else(|| "open".to_string());
    let prs = if state == "open" {
        crate::forge::pull_requests(Path::new(&project.path))
            .await
            .map_err(|e| throw(e.to_string()))?
    } else if state == "closed" || state == "all" || state == "merged" {
        // gh has --state open|closed|merged|all.
        let gh_state = if state == "merged" { "merged" } else { state.as_str() };
        let text = run_gh(
            Path::new(&project.path),
            &[
                "pr",
                "list",
                "--state",
                gh_state,
                "--limit",
                "200",
                "--json",
                "number,title,url,state,isDraft,author,createdAt,updatedAt,headRefName,baseRefName,labels,mergeable,reviewDecision,statusCheckRollup,body",
            ],
            None,
        )
        .await
        .map_err(throw)?;
        parse_gh_prs(&text)?
    } else {
        return Err(throw(format!("Unknown pull request state \"{state}\".")));
    };
    let query = opts.opt_str("query").unwrap_or_default();
    let limit = opts.get("limit").as_num().map(|n| n as usize);
    let mut out: Vec<WfValue> = Vec::new();
    for pr in &prs {
        let value = pr_to_value(&project, pr);
        if !matches_filter(&value, &[], &query) {
            continue;
        }
        record_forge_reference(
            app,
            ctx,
            "pullRequest",
            &pr_reference_key(&value),
            &value.to_json().unwrap_or(Json::Null),
            Some(&value.opt_str("state").unwrap_or_default()),
            &value.opt_str("title").unwrap_or_default(),
            value.opt_str("url").as_deref(),
        );
        out.push(value);
        if let Some(limit) = limit {
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(WfValue::Array(Arc::new(Mutex::new(out))))
}

fn parse_gh_prs(text: &str) -> Result<Vec<crate::forge::PullRequest>, Flow> {
    let value: Json = serde_json::from_str(text).map_err(|e| throw(e.to_string()))?;
    let items = value.as_array().cloned().unwrap_or_default();
    Ok(items
        .iter()
        .map(|item| crate::forge::PullRequest {
            number: item.get("number").and_then(Json::as_i64).unwrap_or(0),
            title: item
                .get("title")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            url: item
                .get("url")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_string(),
            state: item
                .get("state")
                .and_then(Json::as_str)
                .unwrap_or("OPEN")
                .to_string(),
            is_draft: item.get("isDraft").and_then(Json::as_bool).unwrap_or(false),
            author: None,
            created_at: item.get("createdAt").and_then(Json::as_str).map(str::to_string),
            updated_at: item.get("updatedAt").and_then(Json::as_str).map(str::to_string),
            head_ref_name: item.get("headRefName").and_then(Json::as_str).map(str::to_string),
            base_ref_name: item.get("baseRefName").and_then(Json::as_str).map(str::to_string),
            labels: item
                .get("labels")
                .and_then(Json::as_array)
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|l| {
                            l.as_str()
                                .map(str::to_string)
                                .or_else(|| l.get("name").and_then(Json::as_str).map(str::to_string))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            mergeable: item.get("mergeable").and_then(Json::as_str).map(str::to_string),
            review_decision: item
                .get("reviewDecision")
                .and_then(Json::as_str)
                .map(str::to_string),
            check_summary: None,
            body: item.get("body").and_then(Json::as_str).map(str::to_string),
            review_request_logins: Vec::new(),
            latest_review_logins: Vec::new(),
        })
        .collect())
}

fn pr_reference_key(value: &WfValue) -> String {
    let host = value.opt_str("host").unwrap_or_default();
    let repository = value.opt_str("repository").unwrap_or_default();
    let number = value.get("number").as_num().unwrap_or(0.0) as i64;
    if !host.is_empty() || !repository.is_empty() {
        format!("{host}/{repository}#{number}")
    } else {
        value.opt_str("url").unwrap_or_else(|| number.to_string())
    }
}

async fn pr_summary_value(
    app: &App,
    project: &crate::store::Project,
    number: i64,
) -> Result<WfValue, Flow> {
    let summary = crate::forge::pr_summary(Path::new(&project.path), number)
        .await
        .map_err(|e| throw(e.to_string()))?;
    let checks = summary.checks_state.clone().unwrap_or_else(|| "none".to_string());
    let mergeability = summary
        .mergeable
        .clone()
        .map(|m| m.to_lowercase())
        .unwrap_or_else(|| "unknown".to_string());
    Ok(WfValue::obj(vec![
        ("number".to_string(), WfValue::Num(summary.number as f64)),
        ("title".to_string(), WfValue::Str(summary.title.clone())),
        ("url".to_string(), WfValue::Str(summary.url.clone())),
        (
            "state".to_string(),
            WfValue::Str(summary.state.clone()),
        ),
        ("isDraft".to_string(), WfValue::Bool(summary.is_draft)),
        (
            "projectId".to_string(),
            WfValue::Str(project.id.to_string()),
        ),
        (
            "projectTitle".to_string(),
            WfValue::Str(project.name.clone()),
        ),
        ("provider".to_string(), WfValue::Str("github".to_string())),
        (
            "host".to_string(),
            WfValue::Str(host_from_url(&summary.url)),
        ),
        (
            "repository".to_string(),
            WfValue::Str(repository_from_url(&summary.url)),
        ),
        (
            "headBranch".to_string(),
            WfValue::Str(summary.head_ref_name.clone()),
        ),
        (
            "baseBranch".to_string(),
            WfValue::Str(summary.base_ref_name.clone()),
        ),
        ("checks".to_string(), WfValue::Str(checks.clone())),
        (
            "checksState".to_string(),
            WfValue::Str(checks),
        ),
        ("mergeability".to_string(), WfValue::Str(mergeability)),
        (
            "reviewDecision".to_string(),
            WfValue::Str(
                summary
                    .review_decision
                    .clone()
                    .unwrap_or_default()
                    .to_lowercase(),
            ),
        ),
        ("additions".to_string(), WfValue::Num(summary.additions as f64)),
        ("deletions".to_string(), WfValue::Num(summary.deletions as f64)),
        (
            "changedFiles".to_string(),
            WfValue::Num(summary.changed_files as f64),
        ),
        (
            "createdAt".to_string(),
            WfValue::Str(summary.created_at.clone().unwrap_or_default()),
        ),
        (
            "updatedAt".to_string(),
            WfValue::Str(summary.updated_at.clone()),
        ),
        (
            "labels".to_string(),
            WfValue::Array(Arc::new(Mutex::new(Vec::new()))),
        ),
    ]))
}

async fn forge_pr_read(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = pr_number_from_address(&address)
        .ok_or_else(|| throw("pullRequests.read needs a pull request with a number or url."))?;
    let value = pr_summary_value(app, &project, number).await?;
    record_forge_reference(
        app,
        ctx,
        "pullRequest",
        &pr_reference_key(&value),
        &value.to_json().unwrap_or(Json::Null),
        Some(&value.opt_str("state").unwrap_or_default()),
        &value.opt_str("title").unwrap_or_default(),
        value.opt_str("url").as_deref(),
    );
    Ok(value)
}

async fn forge_pr_comment(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let body = arg_str(args, 1);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = pr_number_from_address(&address)
        .ok_or_else(|| throw("pullRequests.comment needs a pull request with a number or url."))?;
    crate::forge::pr_comment(Path::new(&project.path), number, &body)
        .await
        .map_err(|e| throw(e.to_string()))?;
    record_forge_reference(
        app,
        ctx,
        "pullRequest",
        &pr_reference_key(&address_or_minimal(&address, number)),
        &address.to_json().unwrap_or(Json::Null),
        address.opt_str("state").as_deref(),
        &address.opt_str("title").unwrap_or_default(),
        address.opt_str("url").as_deref(),
    );
    Ok(WfValue::Undefined)
}

fn address_or_minimal(address: &WfValue, number: i64) -> WfValue {
    if address.opt_str("url").is_some() || address.get("number").as_num().is_some() {
        address.clone()
    } else {
        WfValue::obj(vec![("number".to_string(), WfValue::Num(number as f64))])
    }
}

async fn forge_pr_act(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let action = arg_str(args, 1).to_lowercase();
    let options = args.get(2).cloned().unwrap_or(WfValue::Null);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = pr_number_from_address(&address)
        .ok_or_else(|| throw("pullRequests.act needs a pull request with a number or url."))?;
    let number_text = number.to_string();
    let cwd = Path::new(&project.path);
    match action.as_str() {
        "merge" => {
            let method = options
                .opt_str("mergeMethod")
                .unwrap_or_else(|| "merge".to_string());
            let flag = match method.as_str() {
                "squash" => "--squash",
                "rebase" => "--rebase",
                _ => "--merge",
            };
            run_gh(cwd, &["pr", "merge", &number_text, flag], None)
                .await
                .map_err(throw)?;
        }
        "close" => {
            run_gh(cwd, &["pr", "close", &number_text], None)
                .await
                .map_err(throw)?;
        }
        "ready" => {
            run_gh(cwd, &["pr", "ready", &number_text], None)
                .await
                .map_err(throw)?;
        }
        "update-branch" => {
            run_gh(cwd, &["pr", "update-branch", &number_text], None)
                .await
                .map_err(throw)?;
        }
        other => {
            return Err(throw(format!(
                "Unknown pull request action \"{other}\". Use merge, close, ready or update-branch."
            )));
        }
    }
    record_forge_reference(
        app,
        ctx,
        "pullRequest",
        &pr_reference_key(&address_or_minimal(&address, number)),
        &address.to_json().unwrap_or(Json::Null),
        address.opt_str("state").as_deref(),
        &address.opt_str("title").unwrap_or_default(),
        address.opt_str("url").as_deref(),
    );
    Ok(WfValue::Undefined)
}

async fn pr_wait_poll(app: &App, ctx: &RunCtx, args: &[WfValue]) -> IResult<WfValue> {
    let address = args.first().cloned().unwrap_or(WfValue::Null);
    let until = args.get(1).map(|v| v.js_string()).unwrap_or_else(|| "checks".to_string());
    let deadline_ms = args.get(2).and_then(|v| v.as_num()).map(|n| n as i64);
    let project = forge_project_for(app, ctx, &address).await?;
    let number = pr_number_from_address(&address)
        .ok_or_else(|| throw("pullRequests.wait needs a pull request with a number or url."))?;
    let mut none_since: Option<Instant> = None;
    loop {
        if ctx.cancelled() {
            return Err(Flow::Cancelled);
        }
        let summary = pr_summary_value(app, &project, number).await?;
        let state = summary.opt_str("state").unwrap_or_default();
        let checks = summary.opt_str("checks").unwrap_or_else(|| "none".to_string());
        if checks == "none" {
            if none_since.is_none() {
                none_since = Some(Instant::now());
            }
        } else {
            none_since = None;
        }
        let settled = if state != "open" {
            true
        } else if until == "checks" {
            if checks == "none" {
                none_since.is_some_and(|at| at.elapsed() >= Duration::from_secs(120))
            } else {
                checks != "pending"
            }
        } else if until == "merged" {
            state == "merged"
        } else if until == "closed" {
            state == "closed"
        } else {
            checks != "pending"
        };
        if settled {
            let standing = WfValue::obj(vec![
                (
                    "state".to_string(),
                    WfValue::Str(state.clone()),
                ),
                (
                    "checks".to_string(),
                    WfValue::Str(checks.clone()),
                ),
                (
                    "mergeability".to_string(),
                    WfValue::Str(
                        summary
                            .opt_str("mergeability")
                            .unwrap_or_else(|| "unknown".to_string()),
                    ),
                ),
                (
                    "url".to_string(),
                    WfValue::Str(summary.opt_str("url").unwrap_or_default()),
                ),
            ]);
            return Ok(WfValue::obj(vec![
                ("expired".to_string(), WfValue::Bool(false)),
                ("standing".to_string(), standing),
            ]));
        }
        if let Some(deadline) = deadline_ms {
            if now_ms() >= deadline {
                return Ok(WfValue::obj(vec![(
                    "expired".to_string(),
                    WfValue::Bool(true),
                )]));
            }
        }
        tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(Flow::Cancelled),
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
}

// KV helpers for the HTTP surface -------------------------------------------

pub(crate) fn kv_list(app: &App, prefix: &str) -> Result<Json, String> {
    let upper = prefix_upper_bound(prefix);
    let rows: Vec<(String, String)> = app
        .store
        .query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT key, value_json FROM workflow_kv WHERE key >= ?1 AND (?2 IS NULL OR key < ?2) ORDER BY key ASC",
            )?;
            let rows = stmt.query_map(params![prefix, upper], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(anyhow::Error::from)
        })
        .map_err(|e| e.to_string())?;
    Ok(Json::Array(
        rows.into_iter()
            .map(|(key, value_text)| {
                json!({
                    "key": key,
                    "value": serde_json::from_str::<Json>(&value_text).unwrap_or(Json::Null),
                })
            })
            .collect(),
    ))
}

pub(crate) fn kv_set(app: &App, key: &str, value: &Json) -> Result<(), String> {
    app.store
        .query(|conn| {
            conn.execute(
                "INSERT INTO workflow_kv(key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![key, value.to_string(), now_iso()],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}

pub(crate) fn kv_delete(app: &App, key: &str) -> Result<(), String> {
    app.store
        .query(|conn| {
            conn.execute("DELETE FROM workflow_kv WHERE key = ?1", [key])?;
            Ok(())
        })
        .map_err(|e| e.to_string())
}
