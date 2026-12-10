//! Workflow definition files and the `/workflows` web surface.
//!
//! Upstream stores the definitions a server runs as TypeScript files in one
//! folder (`<T3 home>/workflows`, or `T3CODE_WORKFLOWS` pointing at a folder
//! or a single file) and loads them with Node, registering every top-level
//! `T3.workflow(name, options, body)` call (or the file's default-exported
//! workflow/list). Those files stay the format here, verbatim: this module
//! persists the same files under `<data dir>/workflows`
//! (`WORKBENCH_WORKFLOWS_DIR`, else `T3CODE_WORKFLOWS`, else that folder),
//! answers the upstream `workflows.getDefinition` / `saveDefinition` /
//! `deleteDefinition` / `subscribe` / `counts` wire shapes from them, and
//! serves the web workspace over the same data.
//!
//! What is *not* here is the engine: there is no TS execution, so a file is
//! checked statically (balanced source, `workflow(...)` option shapes,
//! trigger spellings, duplicate `name@version`) instead of by running it,
//! `agents`/`ask`/`wait` inside a body never execute, and standing triggers
//! (schedules, hooks, opened issues/pull requests) never fire. Runs therefore
//! stay empty: `get`/`answer`/`resume`/`cancel` report the run as not found
//! rather than inventing one. A file that fails the static check keeps its
//! last good version listed as running, mirroring upstream's hold-back, and
//! imports of helper files are not followed (only the file itself is read).
//! The whole surface is gated by the upstream `workflowsEnabled` setting
//! (Settings → Labs → Workflows), which defaults to off.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    hash::{DefaultHasher, Hash, Hasher},
    io::Read as _,
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    Extension, Form, Json, Router,
    extract::{Query, State},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::Principal,
    server::{ApiError, App},
    web::{esc, symbol},
};

/// Shown when a workflow request arrives while workflows are off. Upstream's
/// `OFF` text with the settings path adapted to this server's settings store.
pub(crate) const OFF: &str = "Workflows are off on this server. Turn them on in its \
Settings → Labs → Workflows, or set \"workflowsEnabled\": true in its server settings.";

/// Upstream's refusal from the service with nothing registered behind it.
const NO_WORKFLOWS: &str = "This server defines no workflows yet. Add a file to the \
workflows folder of its data directory.";

const NAMING: &str = "Name the file with letters, digits, dashes, underscores and \
dots, ending in .ts: for example release.ts.";

const MAX_SOURCE_BYTES: usize = 2 * 1024 * 1024;

/// The template a new definition file starts from (upstream editor's `NEW_FILE`).
const NEW_FILE: &str = "const { workflow, step, agent, ask, stop } = T3;\n\
\n\
workflow(\n\
  \"my-workflow\",\n\
  { version: 1, payload: Schema.Struct({}) },\n\
  Effect.fn(function* () {\n\
    // yield* agent(\"first\", { project: \"/path/to/project\", brief: \"What to do.\" });\n\
  }),\n\
);\n";

const WORKFLOW_OPTION_KEYS: [&str; 8] = [
    "version",
    "payload",
    "returns",
    "resumeAfter",
    "triggers",
    "asks",
    "concurrency",
    "onEnd",
];

// ---------------------------------------------------------------------------
// Shared state: the last good version of each file, kept across rescans.
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WorkflowsInner {
    good: BTreeMap<String, Vec<Definition>>,
    revision: i64,
    signature: Option<u64>,
}

pub(crate) struct WorkflowsState {
    inner: Mutex<WorkflowsInner>,
    writes: Mutex<()>,
}

impl WorkflowsState {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(WorkflowsInner::default()),
            writes: Mutex::new(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Parsed definitions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct Trigger {
    text: String,
    id: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Definition {
    name: String,
    version: i64,
    triggers: Vec<Trigger>,
    asks: Vec<(String, String)>,
}

impl Definition {
    fn tag(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Problem {
    message: String,
    file: Option<String>,
    line: Option<usize>,
}

impl Problem {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file: None,
            line: None,
        }
    }

    fn at(message: impl Into<String>, line: usize) -> Self {
        Self {
            message: message.into(),
            file: None,
            line: Some(line),
        }
    }

    fn to_value(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("message".to_string(), json!(self.message));
        if let Some(file) = &self.file {
            object.insert("file".to_string(), json!(file));
        }
        if let Some(line) = self.line {
            object.insert("line".to_string(), json!(line));
        }
        Value::Object(object)
    }
}

fn problems_value(problems: &[Problem]) -> Value {
    Value::Array(problems.iter().map(Problem::to_value).collect())
}

// ---------------------------------------------------------------------------
// Location and the enabled gate
// ---------------------------------------------------------------------------

fn target(app: &App) -> PathBuf {
    if let Some(dir) = env_non_empty("WORKBENCH_WORKFLOWS_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(dir) = env_non_empty("T3CODE_WORKFLOWS") {
        return PathBuf::from(dir);
    }
    crate::ws::data_base(app).join("workflows")
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// `(directory, single, single_file_name)` for the configured target.
fn location(app: &App) -> (PathBuf, bool, Option<String>) {
    let target = target(app);
    let base = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    if base.as_deref().is_some_and(is_definition_file) {
        let name = base.expect("checked above");
        let directory = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        (directory, true, Some(name))
    } else {
        (target, false, None)
    }
}

fn is_definition_file(name: &str) -> bool {
    // Upstream: /^[A-Za-z0-9_][\w.-]*\.(ts|mts|js|mjs)$/
    let Some(first) = name.chars().next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    let stem_ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    stem_ok
        && [".ts", ".mts", ".js", ".mjs"]
            .iter()
            .any(|ext| name.len() > ext.len() && name.ends_with(ext))
}

fn is_code_file(name: &str) -> bool {
    [".ts", ".mts", ".js", ".mjs"]
        .iter()
        .any(|ext| name.len() > ext.len() && name.ends_with(ext))
}

pub(crate) fn enabled(app: &App) -> bool {
    let Ok(Some(text)) = app.store.server_settings_json() else {
        return false;
    };
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| value.get("workflowsEnabled").and_then(Value::as_bool))
        .unwrap_or(false)
}

pub(crate) fn set_enabled(app: &App, on: bool) -> Result<(), String> {
    let _write = app.workflows.writes.lock().unwrap_or_else(|error| error.into_inner());
    let mut object = match app.store.server_settings_json() {
        Ok(Some(text)) => serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default(),
        _ => serde_json::Map::new(),
    };
    object.insert("workflowsEnabled".to_string(), Value::Bool(on));
    let text = serde_json::to_string(&Value::Object(object)).map_err(|error| error.to_string())?;
    app.store
        .set_server_settings_json(&text)
        .map_err(|error| error.to_string())
}

fn directory_string(directory: &Path) -> String {
    if directory.as_os_str().is_empty() {
        ".".to_string()
    } else {
        directory.to_string_lossy().into_owned()
    }
}

// ---------------------------------------------------------------------------
// Rescan: read the folder, parse each file, decide what is running
// ---------------------------------------------------------------------------

struct FileView {
    name: String,
    source: String,
    workflows: Vec<String>,
    problems: Vec<Problem>,
}

struct View {
    directory: String,
    single: bool,
    files: Vec<FileView>,
    /// Between-files problems (upstream's `problems` minus per-file ones).
    between: Vec<Problem>,
    /// Misnamed code files, reported at the top level like upstream.
    misnamed: Vec<Problem>,
    revision: i64,
    problem: Option<String>,
    running: Vec<(String, Definition)>,
}

impl View {
    fn summaries(&self) -> Vec<Value> {
        let mut order: Vec<String> = Vec::new();
        for (_, definition) in &self.running {
            if !order.iter().any(|name| name == &definition.name) {
                order.push(definition.name.clone());
            }
        }
        order
            .iter()
            .filter_map(|name| {
                let latest = self
                    .running
                    .iter()
                    .map(|(_, definition)| definition)
                    .filter(|definition| &definition.name == name)
                    .max_by_key(|definition| definition.version)?;
                let mut summary = json!({
                    "name": latest.name,
                    "version": latest.version,
                    "triggers": latest
                        .triggers
                        .iter()
                        .map(|trigger| trigger.text.clone())
                        .collect::<Vec<_>>(),
                });
                if !latest.asks.is_empty() {
                    summary["asks"] = json!(
                        latest
                            .asks
                            .iter()
                            .map(|(kind, label)| json!({ "kind": kind, "label": label }))
                            .collect::<Vec<_>>()
                    );
                }
                Some(summary)
            })
            .collect()
    }

    fn state_value(&self) -> Value {
        json!({ "revision": self.revision, "problem": self.problem })
    }

    fn to_value(&self) -> Value {
        let mut problems: Vec<Problem> = self.misnamed.clone();
        problems.extend(self.between.iter().cloned());
        json!({
            "directory": self.directory,
            "single": self.single,
            "files": self.files.iter().map(|file| json!({
                "name": file.name,
                "source": file.source,
                "workflows": file.workflows,
                "problems": problems_value(&file.problems),
            })).collect::<Vec<_>>(),
            "problems": problems_value(&problems),
            "revision": self.revision,
            "problem": self.problem,
        })
    }
}

fn told(problem: &Problem) -> String {
    match &problem.file {
        Some(file) => format!("{file}: {}", problem.message),
        None => problem.message.clone(),
    }
}

fn rescan(app: &App) -> View {
    let (directory, single, single_name) = location(app);
    let mut guard = app
        .workflows
        .inner
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let mut entries: Vec<String> = Vec::new();
    if single {
        if let Some(name) = &single_name
            && directory.join(name).exists()
        {
            entries.push(name.clone());
        }
    } else if let Ok(read) = std::fs::read_dir(&directory) {
        for entry in read.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                entries.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        entries.sort();
    }

    let misnamed: Vec<Problem> = entries
        .iter()
        .filter(|name| !name.starts_with('.') && is_code_file(name) && !is_definition_file(name))
        .map(|name| Problem {
            message: format!("It is not loaded. {NAMING}"),
            file: Some(name.clone()),
            line: None,
        })
        .collect();

    let names: Vec<String> = entries
        .iter()
        .filter(|name| is_definition_file(name))
        .cloned()
        .collect();

    let mut running: Vec<(String, Definition)> = Vec::new();
    let mut running_tags: HashMap<String, String> = HashMap::new();
    let mut broken: BTreeMap<String, Vec<Problem>> = BTreeMap::new();
    let mut held: BTreeMap<String, Vec<Problem>> = BTreeMap::new();
    let mut files: Vec<FileView> = Vec::new();

    // Files no longer present lose their kept version.
    guard.good.retain(|name, _| names.contains(name));

    for name in &names {
        let loaded = read_definition(&directory.join(name));
        let parsed = match &loaded {
            Ok(source) => parse_definitions(source, name),
            Err(error) => Err(Problem {
                message: error.to_string(),
                file: Some(name.clone()),
                line: None,
            }),
        };
        let source = loaded.unwrap_or_default();
        let mut file_problems: Vec<Problem> = Vec::new();
        let mut file_running: Vec<Definition> = Vec::new();
        match &parsed {
            Err(problem) => {
                broken.insert(name.clone(), vec![problem.clone()]);
                file_problems.push(problem.clone());
                // The last good version keeps running where it does not clash.
                for definition in guard.good.get(name).cloned().unwrap_or_default() {
                    if let std::collections::hash_map::Entry::Vacant(slot) =
                        running_tags.entry(definition.tag())
                    {
                        slot.insert(name.clone());
                        file_running.push(definition);
                    }
                }
            }
            Ok(definitions) => {
                let clash = definitions
                    .iter()
                    .find(|definition| running_tags.contains_key(&definition.tag()));
                match clash {
                    Some(definition) => {
                        let other = running_tags
                            .get(&definition.tag())
                            .cloned()
                            .unwrap_or_default();
                        let mut both = vec![other, name.clone()];
                        both.sort();
                        both.dedup();
                        let problem = Problem {
                            message: format!(
                                "{} is defined twice, in {}. A workflow's name and \
                                 version name one body.",
                                definition.tag(),
                                both.join(" and ")
                            ),
                            file: Some(name.clone()),
                            line: None,
                        };
                        held.insert(name.clone(), vec![problem.clone()]);
                        file_problems.push(problem);
                        for kept in guard.good.get(name).cloned().unwrap_or_default() {
                            if let std::collections::hash_map::Entry::Vacant(slot) =
                                running_tags.entry(kept.tag())
                            {
                                slot.insert(name.clone());
                                file_running.push(kept);
                            }
                        }
                    }
                    None => {
                        for definition in definitions {
                            running_tags.insert(definition.tag(), name.clone());
                            file_running.push(definition.clone());
                        }
                        guard.good.insert(name.clone(), definitions.clone());
                    }
                }
            }
        }
        for definition in &file_running {
            running.push((name.clone(), definition.clone()));
        }
        files.push(FileView {
            name: name.clone(),
            source,
            workflows: file_running.iter().map(Definition::tag).collect(),
            problems: file_problems,
        });
    }

    let mut all_problems: Vec<String> = Vec::new();
    for problems in broken.values().chain(held.values()) {
        all_problems.extend(problems.iter().map(told));
    }
    all_problems.extend(misnamed.iter().map(told));
    let problem = if all_problems.is_empty() {
        None
    } else {
        Some(all_problems.join("\n"))
    };

    let signature = {
        let mut hash = DefaultHasher::new();
        for file in &files {
            file.name.hash(&mut hash);
            file.source.hash(&mut hash);
            file.workflows.hash(&mut hash);
        }
        problem.hash(&mut hash);
        Some(hash.finish())
    };
    if signature != guard.signature {
        let had_content = guard.signature.is_some();
        let has_content = !files.is_empty() || !misnamed.is_empty();
        if had_content || has_content {
            guard.revision += 1;
        }
        guard.signature = signature;
    }

    View {
        directory: directory_string(&directory),
        single,
        files,
        between: Vec::new(),
        misnamed,
        revision: guard.revision,
        problem,
        running,
    }
}

// ---------------------------------------------------------------------------
// Wire values
// ---------------------------------------------------------------------------

pub(crate) fn definition_value(app: &App) -> Value {
    let (directory, single, _) = location(app);
    if !enabled(app) {
        return json!({
            "directory": directory_string(&directory),
            "single": single,
            "files": [],
            "problems": [Problem::new(OFF).to_value()],
            "revision": 0,
            "problem": null,
        });
    }
    let view = rescan(app);
    let mut value = view.to_value();
    let engine_problems = app.workflow_engine.engine_problems();
    if !engine_problems.is_empty() {
        if let Some(problems) = value.get_mut("problems").and_then(Value::as_array_mut) {
            for (file, message) in &engine_problems {
                problems.push(json!({ "message": message, "file": file }));
            }
        }
        let extra: Vec<String> = engine_problems
            .iter()
            .map(|(file, message)| format!("{file}: {message}"))
            .collect();
        let joined = extra.join("\n");
        match value.get_mut("problem") {
            Some(Value::String(current)) => {
                *current = format!("{current}\n{joined}");
            }
            Some(slot) => {
                *slot = Value::String(joined);
            }
            None => {
                value["problem"] = Value::String(joined);
            }
        }
    }
    value
}

/// `(directory, [(file name, source)])` for the definition files on disk,
/// used by the engine to (re)load workflow modules.
pub(crate) fn loadable_files(app: &App) -> (PathBuf, Vec<(String, String)>) {
    let (directory, _, _) = location(app);
    let view = rescan(app);
    let files = view
        .files
        .iter()
        .map(|file| (file.name.clone(), file.source.clone()))
        .collect();
    (directory, files)
}

pub(crate) fn snapshot_value(app: &App) -> Value {
    if !enabled(app) {
        return json!({ "workflows": [], "runs": [], "questions": [] });
    }
    let view = rescan(app);
    crate::wf_engine::snapshot_data(
        app,
        Value::Array(view.summaries()),
        view.state_value(),
    )
}

pub(crate) fn counts_value(app: &App) -> Value {
    if !enabled(app) {
        return json!({ "needsYou": 0, "active": 0, "total": 0 });
    }
    crate::wf_engine::counts_json(app)
}

pub(crate) fn defined_count(app: &App) -> usize {
    if !enabled(app) {
        return 0;
    }
    rescan(app).running.len()
}

#[derive(Debug, Clone)]
pub(crate) struct ChangeResult {
    changed: bool,
    problems: Vec<Problem>,
}

impl ChangeResult {
    pub(crate) fn to_value(&self) -> Value {
        json!({ "changed": self.changed, "problems": problems_value(&self.problems) })
    }

    fn refused(problems: Vec<Problem>) -> Self {
        Self {
            changed: false,
            problems,
        }
    }
}

fn alone_problem(app: &App) -> Problem {
    let (target, _, _) = {
        let target = target(app);
        (target, false, None::<String>)
    };
    Problem::new(format!(
        "This server reads its workflows from {} alone.",
        target.display()
    ))
}

fn refused_save(app: &App, name: &str) -> Option<Problem> {
    let (_, single, single_name) = location(app);
    if single && single_name.as_deref() != Some(name) {
        return Some(alone_problem(app));
    }
    if !is_definition_file(name) {
        return Some(Problem::new(NAMING));
    }
    None
}

pub(crate) fn save_definition(app: &App, name: &str, source: &str) -> ChangeResult {
    if source.len() > MAX_SOURCE_BYTES {
        return ChangeResult::refused(vec![Problem::new("Definition exceeds the 2 MiB size limit.")]);
    }
    let _write = app.workflows.writes.lock().unwrap_or_else(|error| error.into_inner());
    if !enabled(app) {
        return ChangeResult::refused(vec![Problem::new(OFF)]);
    }
    if let Some(problem) = refused_save(app, name) {
        return ChangeResult::refused(vec![problem]);
    }
    let definitions = match parse_definitions(source, name) {
        Ok(definitions) => definitions,
        Err(problem) => return ChangeResult::refused(vec![problem]),
    };
    // Between files: a new or kept `name@version` may not already be running
    // from another file. The file being saved is replaced, so it is excluded.
    let view = rescan(app);
    let mut others: HashMap<String, String> = HashMap::new();
    for (file, definition) in &view.running {
        if file != name {
            others.insert(definition.tag(), file.clone());
        }
    }
    let mut clashes: Vec<Problem> = Vec::new();
    for definition in &definitions {
        if let Some(other) = others.get(&definition.tag()) {
            let mut both = vec![other.clone(), name.to_string()];
            both.sort();
            both.dedup();
            clashes.push(Problem {
                message: format!(
                    "{} is defined twice, in {}. A workflow's name and version \
                     name one body.",
                    definition.tag(),
                    both.join(" and ")
                ),
                file: None,
                line: None,
            });
        }
    }
    if !clashes.is_empty() {
        return ChangeResult::refused(clashes);
    }
    let (directory, _, _) = location(app);
    let file = directory.join(name);
    if let Err(error) = write_atomic(&file, source) {
        return ChangeResult::refused(vec![Problem::new(format!(
            "Could not write {}: {error}",
            file.display()
        ))]);
    }
    let view = rescan(app);
    let mut problems: Vec<Problem> = view
        .files
        .iter()
        .find(|candidate| candidate.name == name)
        .map(|candidate| candidate.problems.clone())
        .unwrap_or_default();
    problems.extend(view.between.iter().cloned());
    ChangeResult {
        changed: true,
        problems,
    }
}

pub(crate) fn delete_definition(app: &App, name: &str) -> ChangeResult {
    let _write = app.workflows.writes.lock().unwrap_or_else(|error| error.into_inner());
    if !enabled(app) {
        return ChangeResult::refused(vec![Problem::new(OFF)]);
    }
    let (directory, single, _) = location(app);
    if single {
        return ChangeResult::refused(vec![alone_problem(app)]);
    }
    if !is_definition_file(name) {
        return ChangeResult::refused(vec![Problem::new(NAMING)]);
    }
    let file = directory.join(name);
    if let Err(error) = std::fs::remove_file(&file) {
        return ChangeResult::refused(vec![Problem::new(format!(
            "Could not delete {name}: {error}"
        ))]);
    }
    let view = rescan(app);
    ChangeResult {
        changed: true,
        problems: view.between.clone(),
    }
}

fn write_atomic(file: &Path, source: &str) -> std::io::Result<()> {
    use std::io::Write as _;

    let directory = file.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(directory)?;
    let mut temp = tempfile::NamedTempFile::new_in(directory)?;
    temp.write_all(source.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(file)?;
    Ok(())
}

fn read_definition(path: &Path) -> std::io::Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("Expected a regular definition file."));
    }
    let mut source = Vec::new();
    file.take(MAX_SOURCE_BYTES as u64 + 1).read_to_end(&mut source)?;
    if source.len() > MAX_SOURCE_BYTES {
        return Err(std::io::Error::other("Definition exceeds the 2 MiB size limit."));
    }
    String::from_utf8(source).map_err(std::io::Error::other)
}

pub(crate) fn off_or_no_workflows(app: &App) -> Option<String> {
    if !enabled(app) {
        Some(OFF.to_string())
    } else {
        None
    }
}

pub(crate) fn no_workflows_message() -> &'static str {
    NO_WORKFLOWS
}

// ---------------------------------------------------------------------------
// Source scanning: balance, blanked comments, `workflow(` call sites,
// and top-level `const` string/number literals.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Code,
    LineComment,
    BlockComment,
    Single,
    Double,
    Template,
    Regex,
}

#[derive(Clone, Copy, PartialEq)]
enum Delim {
    Open(u8),
    TemplateExpr,
}

struct Scan {
    /// Source with comments blanked to spaces (length and newlines kept).
    blanked: String,
    calls: Vec<CallSite>,
    const_strings: HashMap<String, String>,
    const_numbers: HashMap<String, f64>,
    error: Option<Problem>,
}

#[derive(Clone, Copy)]
struct CallSite {
    paren: usize,
    line: usize,
}

#[derive(Clone, Copy, PartialEq)]
enum ConstState {
    Idle,
    ExpectName,
    ExpectEq,
    ExpectValue,
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$'
}

fn is_ident_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$'
}

fn line_at(source: &str, pos: usize) -> usize {
    source[..pos.min(source.len())]
        .bytes()
        .filter(|b| *b == b'\n')
        .count()
        + 1
}

fn scan(source: &str) -> Scan {
    let bytes = source.as_bytes();
    let mut blanked = bytes.to_vec();
    let mut mode = Mode::Code;
    let mut mode_start = 0usize;
    let mut delims: Vec<Delim> = Vec::new();
    let mut calls: Vec<CallSite> = Vec::new();
    let mut const_strings: HashMap<String, String> = HashMap::new();
    let mut const_numbers: HashMap<String, f64> = HashMap::new();
    let mut const_state = ConstState::Idle;
    let mut const_name = String::new();
    let mut line = 1usize;
    let mut prev_significant: Option<u8> = None;
    let mut prev_ident: Option<String> = None;
    let mut in_regex_class = false;
    let mut error: Option<Problem> = None;
    let mut i = 0usize;

    let regex_allowed = |prev_significant: Option<u8>, prev_ident: &Option<String>| -> bool {
        if let Some(ident) = prev_ident
            && matches!(
                ident.as_str(),
                "return"
                    | "typeof"
                    | "case"
                    | "in"
                    | "of"
                    | "new"
                    | "delete"
                    | "void"
                    | "instanceof"
                    | "do"
                    | "else"
                    | "yield"
                    | "await"
            )
        {
            return true;
        }
        matches!(
            prev_significant,
            None | Some(
                b'(' | b',' | b'=' | b':' | b'[' | b'!' | b'&' | b'|' | b'?' | b';' | b'{' | b'+'
                    | b'-' | b'*' | b'%' | b'<' | b'>' | b'^' | b'~'
            )
        )
    };

    while i < bytes.len() {
        let byte = bytes[i];
        if byte == b'\n' {
            line += 1;
        }
        match mode {
            Mode::LineComment => {
                if byte == b'\n' {
                    mode = Mode::Code;
                } else {
                    blanked[i] = b' ';
                }
                i += 1;
            }
            Mode::BlockComment => {
                if byte == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    blanked[i] = b' ';
                    blanked[i + 1] = b' ';
                    i += 2;
                    mode = Mode::Code;
                } else {
                    if byte != b'\n' {
                        blanked[i] = b' ';
                    }
                    i += 1;
                }
            }
            Mode::Single | Mode::Double => {
                let quote = if mode == Mode::Single { b'\'' } else { b'"' };
                if byte == b'\\' {
                    i += 2;
                } else if byte == quote {
                    let raw = &source[mode_start..=i];
                    if const_state == ConstState::ExpectValue
                        && let Some(value) = decode_js_string(raw)
                    {
                        const_strings.insert(const_name.clone(), value);
                        const_state = ConstState::Idle;
                    }
                    mode = Mode::Code;
                    prev_significant = Some(1);
                    prev_ident = None;
                    i += 1;
                } else if byte == b'\n' {
                    error = Some(Problem::at(
                        "The file does not load: unterminated string.",
                        line,
                    ));
                    break;
                } else {
                    i += 1;
                }
            }
            Mode::Template => {
                if byte == b'\\' {
                    i += 2;
                } else if byte == b'`' {
                    let raw = &source[mode_start..=i];
                    if const_state == ConstState::ExpectValue
                        && let Some(value) = decode_js_string(raw)
                    {
                        const_strings.insert(const_name.clone(), value);
                        const_state = ConstState::Idle;
                    }
                    mode = Mode::Code;
                    prev_significant = Some(1);
                    prev_ident = None;
                    i += 1;
                } else if byte == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    delims.push(Delim::TemplateExpr);
                    mode = Mode::Code;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            Mode::Regex => {
                if byte == b'\\' {
                    i += 2;
                } else if byte == b'[' {
                    in_regex_class = true;
                    i += 1;
                } else if byte == b']' {
                    in_regex_class = false;
                    i += 1;
                } else if byte == b'/' && !in_regex_class {
                    mode = Mode::Code;
                    prev_significant = Some(1);
                    prev_ident = None;
                    i += 1;
                } else if byte == b'\n' {
                    error = Some(Problem::at(
                        "The file does not load: unterminated regular expression.",
                        line,
                    ));
                    break;
                } else {
                    i += 1;
                }
            }
            Mode::Code => {
                if byte == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    blanked[i] = b' ';
                    blanked[i + 1] = b' ';
                    mode = Mode::LineComment;
                    i += 2;
                    continue;
                }
                if byte == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    blanked[i] = b' ';
                    blanked[i + 1] = b' ';
                    mode = Mode::BlockComment;
                    i += 2;
                    continue;
                }
                if byte == b'/' && regex_allowed(prev_significant, &prev_ident) {
                    mode = Mode::Regex;
                    in_regex_class = false;
                    mode_start = i;
                    i += 1;
                    continue;
                }
                if byte == b'\'' || byte == b'"' {
                    mode = if byte == b'\'' {
                        Mode::Single
                    } else {
                        Mode::Double
                    };
                    mode_start = i;
                    if const_state == ConstState::ExpectEq {
                        const_state = ConstState::Idle;
                    }
                    i += 1;
                    continue;
                }
                if byte == b'`' {
                    mode = Mode::Template;
                    mode_start = i;
                    i += 1;
                    continue;
                }
                if is_ident_start(byte) {
                    let start = i;
                    while i < bytes.len() && is_ident_char(bytes[i]) {
                        i += 1;
                    }
                    let ident = &source[start..i];
                    // const tracking
                    match const_state {
                        ConstState::Idle => {
                            if matches!(ident, "const" | "let" | "var") {
                                const_state = ConstState::ExpectName;
                            }
                        }
                        ConstState::ExpectName => {
                            const_name = ident.to_string();
                            const_state = ConstState::ExpectEq;
                        }
                        ConstState::ExpectValue => {
                            const_state = ConstState::Idle;
                        }
                        ConstState::ExpectEq => {}
                    }
                    if ident == "workflow" {
                        let registration = {
                            let mut j = start;
                            while j > 0 && bytes[j - 1].is_ascii_whitespace() {
                                j -= 1;
                            }
                            if j > 0 && bytes[j - 1] == b'.' {
                                // `T3.workflow(` only; other objects' methods are not calls.
                                let mut k = j - 1;
                                while k > 0 && bytes[k - 1].is_ascii_whitespace() {
                                    k -= 1;
                                }
                                let mut m = k;
                                while m > 0 && is_ident_char(bytes[m - 1]) {
                                    m -= 1;
                                }
                                &source[m..k] == "T3"
                            } else {
                                // Bare `workflow(`, but not `function workflow(`.
                                let mut k = j;
                                while k > 0 && is_ident_char(bytes[k - 1]) {
                                    k -= 1;
                                }
                                &source[k..j] != "function"
                            }
                        };
                        if registration {
                            let mut j = i;
                            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                                j += 1;
                            }
                            if bytes.get(j) == Some(&b'(') {
                                calls.push(CallSite {
                                    paren: j,
                                    line: line_at(source, start),
                                });
                            }
                        }
                    }
                    prev_significant = Some(1);
                    prev_ident = Some(ident.to_string());
                    continue;
                }
                if byte.is_ascii_digit() {
                    let start = i;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric()
                            || bytes[i] == b'.'
                            || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    if const_state == ConstState::ExpectValue
                        && let Some(value) = parse_js_number(&source[start..i])
                    {
                        const_numbers.insert(const_name.clone(), value);
                        const_state = ConstState::Idle;
                    } else if const_state == ConstState::ExpectValue {
                        const_state = ConstState::Idle;
                    }
                    prev_significant = Some(1);
                    prev_ident = None;
                    continue;
                }
                if byte.is_ascii_whitespace() {
                    i += 1;
                    continue;
                }
                // Structural characters.
                match byte {
                    b'(' | b'[' | b'{' => {
                        delims.push(Delim::Open(byte));
                        if const_state == ConstState::ExpectValue {
                            const_state = ConstState::Idle;
                        }
                    }
                    b')' | b']' | b'}' => {
                        let expected = match byte {
                            b')' => b'(',
                            b']' => b'[',
                            _ => b'{',
                        };
                        match delims.last() {
                            Some(Delim::Open(open)) if *open == expected => {
                                delims.pop();
                            }
                            Some(Delim::TemplateExpr) if byte == b'}' => {
                                delims.pop();
                                mode = Mode::Template;
                            }
                            _ => {
                                error = Some(Problem::at(
                                    "The file does not load: unexpected closing delimiter.",
                                    line,
                                ));
                                break;
                            }
                        }
                        if const_state == ConstState::ExpectValue {
                            const_state = ConstState::Idle;
                        }
                    }
                    b'=' => {
                        let next = bytes.get(i + 1);
                        if const_state == ConstState::ExpectEq
                            && next != Some(&b'=')
                            && next != Some(&b'>')
                        {
                            const_state = ConstState::ExpectValue;
                        } else if const_state == ConstState::ExpectValue {
                            const_state = ConstState::Idle;
                        }
                    }
                    b';' | b',' => {
                        if matches!(const_state, ConstState::ExpectEq | ConstState::ExpectValue) {
                            const_state = ConstState::Idle;
                        }
                    }
                    _ => {
                        if const_state == ConstState::ExpectValue {
                            const_state = ConstState::Idle;
                        }
                    }
                }
                prev_significant = Some(byte);
                if !is_ident_char(byte) {
                    prev_ident = None;
                }
                i += 1;
            }
        }
    }

    if error.is_none() {
        if mode == Mode::BlockComment {
            error = Some(Problem::at(
                "The file does not load: unterminated comment.",
                line,
            ));
        } else if mode != Mode::Code && mode != Mode::LineComment {
            let what = match mode {
                Mode::Template => "template literal",
                Mode::Regex => "regular expression",
                _ => "string",
            };
            error = Some(Problem::at(
                format!("The file does not load: unterminated {what}."),
                line,
            ));
        } else if !delims.is_empty() {
            error = Some(Problem::at(
                "The file does not load: unexpected end of input.",
                line,
            ));
        }
    }

    Scan {
        // SAFETY of shape: blanked only replaced ASCII comment bytes with spaces.
        blanked: String::from_utf8(blanked).unwrap_or_else(|_| source.to_string()),
        calls,
        const_strings,
        const_numbers,
        error,
    }
}

fn decode_js_string(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let quote = bytes[0];
    if quote != b'\'' && quote != b'"' && quote != b'`' {
        return None;
    }
    if bytes[bytes.len() - 1] != quote {
        return None;
    }
    let inner = &raw[1..raw.len() - 1];
    if quote == b'`' && inner.contains("${") {
        return None;
    }
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'v' => out.push('\u{b}'),
            '0' => out.push('\0'),
            'x' => {
                let hex: String = chars.by_ref().take(2).collect();
                let value = u32::from_str_radix(&hex, 16).ok()?;
                out.push(char::from_u32(value)?);
            }
            'u' => {
                if chars.as_str().starts_with('{') {
                    let mut hex = String::new();
                    for next in chars.by_ref() {
                        if next == '}' {
                            break;
                        }
                        hex.push(next);
                    }
                    let value = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(value)?);
                } else {
                    let hex: String = chars.by_ref().take(4).collect();
                    let value = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(value)?);
                }
            }
            other => out.push(other),
        }
    }
    Some(out)
}

fn parse_js_number(text: &str) -> Option<f64> {
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    let trimmed = cleaned.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).ok().map(|value| value as f64);
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

// ---------------------------------------------------------------------------
// Top-level splitting over blanked source (strings/templates aware)
// ---------------------------------------------------------------------------

/// Splits `text[start..end]` (the inside of a bracket pair) at commas that sit
/// outside every nested bracket, string and template. Returns trimmed spans.
fn split_top_level(text: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut depth: Vec<u8> = Vec::new();
    let mut mode = Mode::Code;
    let mut template_exprs: Vec<usize> = Vec::new();
    let mut span_start = start;
    let mut i = start;
    while i < end {
        let byte = bytes[i];
        match mode {
            Mode::Single | Mode::Double => {
                let quote = if mode == Mode::Single { b'\'' } else { b'"' };
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == quote {
                    mode = Mode::Code;
                }
                i += 1;
            }
            Mode::Template => {
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == b'`' {
                    mode = Mode::Code;
                } else if byte == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    template_exprs.push(depth.len());
                    depth.push(b'{');
                    mode = Mode::Code;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            _ => match byte {
                b'\'' => {
                    mode = Mode::Single;
                    i += 1;
                }
                b'"' => {
                    mode = Mode::Double;
                    i += 1;
                }
                b'`' => {
                    mode = Mode::Template;
                    i += 1;
                }
                b'(' | b'[' | b'{' => {
                    depth.push(byte);
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    if byte == b'}'
                        && template_exprs
                            .last()
                            .is_some_and(|at| depth.len() == at + 1)
                        && depth.last() == Some(&b'{')
                    {
                        depth.pop();
                        template_exprs.pop();
                        mode = Mode::Template;
                    } else {
                        depth.pop();
                    }
                    i += 1;
                }
                b',' if depth.is_empty() => {
                    spans.push((span_start, i));
                    span_start = i + 1;
                    i += 1;
                }
                _ => i += 1,
            },
        }
    }
    spans.push((span_start, end));
    spans
        .into_iter()
        .map(|(s, e)| (trim_start(text, s, e), trim_end(text, s, e)))
        .filter(|(s, e)| s < e)
        .collect()
}

fn trim_start(text: &str, mut start: usize, end: usize) -> usize {
    while start < end && text.as_bytes()[start].is_ascii_whitespace() {
        start += 1;
    }
    start
}

fn trim_end(text: &str, start: usize, mut end: usize) -> usize {
    while end > start && text.as_bytes()[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

/// The index of the `)` matching the `(` at `open`, over blanked source.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    // Walk delimiters with string/template awareness.
    let bytes = text.as_bytes();
    let mut depth: Vec<u8> = Vec::new();
    let mut mode = Mode::Code;
    let mut template_exprs: Vec<usize> = Vec::new();
    let mut i = open;
    while i < bytes.len() {
        let byte = bytes[i];
        match mode {
            Mode::Single | Mode::Double => {
                let quote = if mode == Mode::Single { b'\'' } else { b'"' };
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == quote {
                    mode = Mode::Code;
                }
                i += 1;
            }
            Mode::Template => {
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == b'`' {
                    mode = Mode::Code;
                } else if byte == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    template_exprs.push(depth.len());
                    depth.push(b'{');
                    mode = Mode::Code;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            _ => match byte {
                b'\'' => {
                    mode = Mode::Single;
                    i += 1;
                }
                b'"' => {
                    mode = Mode::Double;
                    i += 1;
                }
                b'`' => {
                    mode = Mode::Template;
                    i += 1;
                }
                b'(' | b'[' | b'{' => {
                    depth.push(byte);
                    i += 1;
                }
                b')' => {
                    depth.pop();
                    if depth.is_empty() {
                        return Some(i);
                    }
                    i += 1;
                }
                b']' => {
                    depth.pop();
                    i += 1;
                }
                b'}' => {
                    if byte == b'}'
                        && template_exprs
                            .last()
                            .is_some_and(|at| depth.len() == at + 1)
                        && depth.last() == Some(&b'{')
                    {
                        depth.pop();
                        template_exprs.pop();
                        mode = Mode::Template;
                    } else {
                        depth.pop();
                    }
                    i += 1;
                }
                _ => i += 1,
            },
        }
    }
    None
}

fn call_args(text: &str, open: usize) -> Option<Vec<(usize, usize)>> {
    let close = matching_paren(text, open)?;
    Some(split_top_level(text, open + 1, close))
}

fn slice_trimmed(text: &str, span: (usize, usize)) -> &str {
    &text[span.0..span.1]
}

// ---------------------------------------------------------------------------
// Value resolution helpers
// ---------------------------------------------------------------------------

fn resolve_string(text: &str, scan: &Scan) -> Option<String> {
    let text = text.trim();
    if text.starts_with('\'') || text.starts_with('"') || text.starts_with('`') {
        return decode_js_string(text);
    }
    if is_identifier(text) {
        return scan.const_strings.get(text).cloned();
    }
    None
}

fn is_identifier(text: &str) -> bool {
    let mut bytes = text.bytes();
    matches!(bytes.next(), Some(b) if is_ident_start(b)) && text.bytes().all(is_ident_char)
}

fn resolve_number(text: &str, scan: &Scan) -> Option<f64> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('-') {
        return resolve_number(rest, scan).map(|value| -value);
    }
    if let Some(value) = parse_js_number(text) {
        return Some(value);
    }
    if is_identifier(text) {
        return scan.const_numbers.get(text).copied();
    }
    None
}

fn resolve_int(text: &str, scan: &Scan) -> Option<i64> {
    let value = resolve_number(text, scan)?;
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        Some(value as i64)
    } else {
        None
    }
}

fn schema_like(text: &str) -> bool {
    let text = text.trim().trim_start_matches('(').trim_start();
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' || c == '$' => {
            !(text.starts_with("true")
                && !is_ident_char(text.as_bytes().get(4).copied().unwrap_or(b' ')))
                && text != "null"
                && text != "undefined"
                && text != "false"
        }
        _ => false,
    }
}

fn json_of_string(value: &str) -> String {
    serde_json::to_string(&Value::String(value.to_string())).unwrap_or_default()
}

fn fmt_num(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        format!("{}", value as i64)
    } else {
        let text = format!("{value}");
        text
    }
}

// Durations (Effect `Duration.Input` spellings used in workflow files).

fn parse_duration_ms(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut total = 0.0f64;
    let mut negative = false;
    if bytes.get(i) == Some(&b'-') {
        negative = true;
        i += 1;
    }
    let mut any = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let number_start = i;
        let mut seen_digit = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            seen_digit = seen_digit || bytes[i].is_ascii_digit();
            i += 1;
        }
        if !seen_digit {
            return None;
        }
        let amount: f64 = text[number_start..i].parse().ok()?;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if unit_start == i {
            return None;
        }
        let unit = text[unit_start..i].to_ascii_lowercase();
        let factor = match unit.as_str() {
            "ns" | "nano" | "nanos" | "nanosecond" | "nanoseconds" => 1e-6,
            "us" | "micro" | "micros" | "microsecond" | "microseconds" => 1e-3,
            "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            "w" | "week" | "weeks" => 604_800_000.0,
            _ => return None,
        };
        total += amount * factor;
        any = true;
    }
    if !any || !total.is_finite() {
        return None;
    }
    Some(if negative { -total } else { total })
}

fn format_duration(ms: f64) -> String {
    if ms == 0.0 {
        return "0 millis".to_string();
    }
    let sign = if ms < 0.0 { "-" } else { "" };
    let mut rest = ms.abs().round();
    let units: [(f64, &str); 7] = [
        (604_800_000.0, "week"),
        (86_400_000.0, "day"),
        (3_600_000.0, "hour"),
        (60_000.0, "minute"),
        (1_000.0, "second"),
        (1.0, "millis"),
        (1.0, "millis"),
    ];
    let mut parts: Vec<String> = Vec::new();
    for (factor, name) in units.iter().take(6) {
        if rest >= *factor {
            let count = (rest / factor).floor();
            rest -= count * factor;
            let label = if *name == "millis" {
                "millis".to_string()
            } else if count == 1.0 {
                name.to_string()
            } else {
                format!("{name}s")
            };
            parts.push(format!("{} {label}", fmt_num(count)));
        }
    }
    if parts.is_empty() {
        parts.push(format!("{} millis", fmt_num(rest)));
    }
    format!("{sign}{}", parts.join(" "))
}

fn parse_time_of_day(value: &str) -> Option<(u32, u32)> {
    let value = value.trim();
    let (hour, minute) = value.split_once(':')?;
    if minute.len() != 2 || hour.is_empty() || hour.len() > 2 {
        return None;
    }
    if !hour.bytes().all(|b| b.is_ascii_digit()) || !minute.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

// ---------------------------------------------------------------------------
// Object entries and trigger/asks parsing
// ---------------------------------------------------------------------------

struct Entry {
    key: Option<String>,
    value: Option<String>,
    /// Byte offset of the entry inside the source being parsed.
    offset: usize,
}

fn object_entries(text: &str, base: usize) -> Vec<Entry> {
    let text = text.trim();
    if !text.starts_with('{') || !text.ends_with('}') {
        return Vec::new();
    }
    let inner_start = text.find('{').unwrap_or(0) + 1;
    let inner_end = text.rfind('}').unwrap_or(text.len());
    let mut entries = Vec::new();
    for (start, end) in split_top_level(text, inner_start, inner_end) {
        let chunk = &text[start..end];
        if chunk.trim().is_empty() {
            continue;
        }
        if chunk.trim_start().starts_with("...") {
            entries.push(Entry {
                key: None,
                value: None,
                offset: base + start,
            });
            continue;
        }
        match find_top_level_colon(chunk) {
            Some(colon) => {
                let key_text = chunk[..colon].trim();
                let key = decode_key(key_text);
                entries.push(Entry {
                    key,
                    value: Some(chunk[colon + 1..].trim().to_string()),
                    offset: base + start,
                });
            }
            None => {
                let key_text = chunk.trim();
                entries.push(Entry {
                    key: decode_key(key_text),
                    value: None,
                    offset: base + start,
                });
            }
        }
    }
    entries
}

fn decode_key(text: &str) -> Option<String> {
    let text = text.trim();
    if text.starts_with('\'') || text.starts_with('"') || text.starts_with('`') {
        decode_js_string(text)
    } else if is_identifier(text) {
        Some(text.to_string())
    } else {
        None
    }
}

fn find_top_level_colon(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth: Vec<u8> = Vec::new();
    let mut mode = Mode::Code;
    let mut template_exprs: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let byte = bytes[i];
        match mode {
            Mode::Single | Mode::Double => {
                let quote = if mode == Mode::Single { b'\'' } else { b'"' };
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == quote {
                    mode = Mode::Code;
                }
                i += 1;
            }
            Mode::Template => {
                if byte == b'\\' {
                    i += 2;
                    continue;
                }
                if byte == b'`' {
                    mode = Mode::Code;
                } else if byte == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    template_exprs.push(depth.len());
                    depth.push(b'{');
                    mode = Mode::Code;
                    i += 2;
                    continue;
                }
                i += 1;
            }
            _ => match byte {
                b'\'' => {
                    mode = Mode::Single;
                    i += 1;
                }
                b'"' => {
                    mode = Mode::Double;
                    i += 1;
                }
                b'`' => {
                    mode = Mode::Template;
                    i += 1;
                }
                b'(' | b'[' | b'{' => {
                    depth.push(byte);
                    i += 1;
                }
                b')' | b']' | b'}' => {
                    if byte == b'}'
                        && template_exprs
                            .last()
                            .is_some_and(|at| depth.len() == at + 1)
                        && depth.last() == Some(&b'{')
                    {
                        depth.pop();
                        template_exprs.pop();
                        mode = Mode::Template;
                    } else {
                        depth.pop();
                    }
                    i += 1;
                }
                b':' if depth.is_empty() => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn check_options(
    what: &str,
    entries: &[Entry],
    allowed: &[&str],
    source: &str,
    base: usize,
) -> Result<(), Problem> {
    let unknown: Vec<(&String, usize)> = entries
        .iter()
        .filter_map(|entry| entry.key.as_ref().map(|key| (key, entry.offset)))
        .filter(|(key, _)| !allowed.contains(&key.as_str()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let listed = |keys: &[String]| {
        keys.iter()
            .map(|key| format!("`{key}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let message = format!(
        "{what} does not take {}. It takes {}.",
        listed(
            &unknown
                .iter()
                .map(|(key, _)| (*key).clone())
                .collect::<Vec<_>>()
        ),
        listed(
            &allowed
                .iter()
                .map(|key| key.to_string())
                .collect::<Vec<_>>()
        )
    );
    let line = line_at(source, base + unknown[0].1);
    Err(Problem::at(message, line))
}

fn entry_value<'a>(entries: &'a [Entry], key: &str) -> Option<&'a Entry> {
    entries
        .iter()
        .find(|entry| entry.key.as_deref() == Some(key))
}

fn not_a_workflow(line: usize) -> Problem {
    Problem::at(
        "Something it exports is not a workflow. Export only what `T3.workflow` returned.",
        line,
    )
}

fn parse_triggers(
    value: &str,
    workflow: &str,
    scan: &Scan,
    source: &str,
    value_base: usize,
) -> Result<Vec<Trigger>, Problem> {
    let trimmed = value.trim();
    let line = line_at(source, value_base);
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Err(Problem::at(
            format!(
                "workflow(\"{workflow}\")'s triggers must be a list of \
                 every(…), daily(…), webhook(…), issues.opened(…) or \
                 pullRequests.opened(…) calls."
            ),
            line,
        ));
    }
    let mut triggers: Vec<Trigger> = Vec::new();
    for (start, end) in split_top_level(trimmed, 1, trimmed.len() - 1) {
        let entry = trimmed[start..end].trim();
        if entry.is_empty() {
            continue;
        }
        let entry_line = line_at(source, value_base + start);
        let trigger = parse_trigger(entry, workflow, scan, entry_line)?;
        if triggers.iter().any(|seen| seen.id == trigger.id) {
            let message = if let Some(name) = trigger.id.strip_prefix("webhook:") {
                format!(
                    "workflow(\"{workflow}\") has two hooks named \"{name}\". \
                     Give each its own name."
                )
            } else if trigger.id.starts_with("every:") || trigger.id.starts_with("daily:") {
                format!(
                    "workflow(\"{workflow}\") lists the same schedule twice. \
                     List it once."
                )
            } else {
                format!("workflow(\"{workflow}\") lists the same trigger twice. List it once.")
            };
            return Err(Problem::at(message, entry_line));
        }
        triggers.push(trigger);
    }
    Ok(triggers)
}

fn trigger_args(entry: &str) -> Option<Vec<String>> {
    let open = entry.find('(')?;
    let mut args = call_args(entry, open)?;
    // call_args returns spans over `entry`; materialize them.
    let spans = std::mem::take(&mut args);
    Some(
        spans
            .into_iter()
            .map(|span| entry[span.0..span.1].to_string())
            .collect(),
    )
}

fn call_name(entry: &str) -> Option<String> {
    let open = entry.find('(')?;
    Some(entry[..open].trim().to_string())
}

fn parse_trigger(
    entry: &str,
    workflow: &str,
    scan: &Scan,
    line: usize,
) -> Result<Trigger, Problem> {
    let generic = || {
        Problem::at(
            format!(
                "workflow(\"{workflow}\") has a trigger that is not every(…), \
                 daily(…), webhook(…), issues.opened(…) or pullRequests.opened(…)."
            ),
            line,
        )
    };
    let name = call_name(entry).ok_or_else(generic)?;
    let name = name.strip_prefix("T3.").unwrap_or(&name).to_string();
    let args = trigger_args(entry).ok_or_else(generic)?;
    match name.as_str() {
        "every" => {
            if args.len() != 1 {
                return Err(generic());
            }
            let raw = args[0].trim().to_string();
            let (label_json, ms): (String, Option<f64>) =
                if let Some(text) = resolve_string(&raw, scan) {
                    (json_of_string(&text), parse_duration_ms(&text))
                } else if let Some(number) = resolve_number(&raw, scan) {
                    (fmt_num(number), Some(number))
                } else {
                    (raw.clone(), None)
                };
            let label = format!("every({label_json})");
            let Some(ms) = ms else {
                return Err(Problem::at(
                    format!(
                        "{label} cannot read {label_json} as a duration. \
                         Write one such as \"5 minutes\"."
                    ),
                    line,
                ));
            };
            if !ms.is_finite() {
                return Err(Problem::at(
                    format!("{label} needs a finite interval."),
                    line,
                ));
            }
            if ms < 60_000.0 {
                return Err(Problem::at(
                    format!("{label} is shorter than the shortest, one minute."),
                    line,
                ));
            }
            Ok(Trigger {
                id: format!("every:{}", fmt_num(ms)),
                text: format!("every {}", format_duration(ms)),
            })
        }
        "daily" => {
            if args.is_empty() || args.len() > 2 {
                return Err(generic());
            }
            let raw = args[0].trim().to_string();
            let Some(time_of_day) = resolve_string(&raw, scan) else {
                return Err(Problem::at(
                    format!("daily(\"{raw}\") needs a 24-hour time such as \"09:00\"."),
                    line,
                ));
            };
            let Some((hour, minute)) = parse_time_of_day(&time_of_day) else {
                return Err(Problem::at(
                    format!("daily(\"{time_of_day}\") needs a 24-hour time such as \"09:00\"."),
                    line,
                ));
            };
            let mut weekdays: Vec<i64> = Vec::new();
            if let Some(options) = args.get(1) {
                let entries = object_entries(options, 0);
                check_options(
                    &format!("daily(\"{time_of_day}\")"),
                    &entries,
                    &["weekdays"],
                    "",
                    0,
                )
                .map_err(|problem| Problem::at(problem.message, line))?;
                if let Some(entry) = entry_value(&entries, "weekdays")
                    && let Some(list) = entry.value.as_deref()
                {
                    let list = list.trim();
                    if !list.starts_with('[') || !list.ends_with(']') {
                        return Err(Problem::at(
                            "daily's weekdays are 0 (Sunday) to 6 (Saturday).",
                            line,
                        ));
                    }
                    let mut raw_parts: Vec<String> = Vec::new();
                    for (s, e) in split_top_level(list, 1, list.len() - 1) {
                        let part = list[s..e].trim();
                        raw_parts.push(part.to_string());
                        match resolve_int(part, scan) {
                            Some(day) if (0..=6).contains(&day) => weekdays.push(day),
                            _ => {
                                return Err(Problem::at(
                                    format!(
                                        "daily's weekdays are 0 (Sunday) to 6 \
                                         (Saturday), not {}.",
                                        raw_parts.join(", ")
                                    ),
                                    line,
                                ));
                            }
                        }
                    }
                }
            }
            let mut days: Vec<i64> = weekdays.clone();
            days.sort_unstable();
            days.dedup();
            let days_id = if days.is_empty() || days.len() == 7 {
                "all".to_string()
            } else {
                days.iter()
                    .map(|day| day.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            };
            let weekday_names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
            let suffix = if !days.is_empty() && days.len() < 7 {
                format!(
                    " on {}",
                    days.iter()
                        .map(|day| weekday_names[*day as usize].to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                String::new()
            };
            Ok(Trigger {
                id: format!("daily:{:02}:{:02}:{days_id}", hour, minute),
                text: format!("daily at {time_of_day}{suffix}"),
            })
        }
        "webhook" => {
            if args.is_empty() || args.len() > 2 {
                return Err(generic());
            }
            let raw = args[0].trim().to_string();
            let Some(hook) = resolve_string(&raw, scan) else {
                return Err(Problem::at(
                    "webhook takes the hook's name first, as in webhook(\"push\").",
                    line,
                ));
            };
            if let Some(options) = args.get(1) {
                let entries = object_entries(options, 0);
                check_options(&format!("webhook(\"{hook}\")"), &entries, &["key"], "", 0)
                    .map_err(|problem| Problem::at(problem.message, line))?;
            }
            Ok(Trigger {
                id: format!("webhook:{hook}"),
                text: format!("webhook {hook}"),
            })
        }
        "issues.opened" | "pullRequests.opened" => {
            let is_issues = name == "issues.opened";
            if args.len() != 1 {
                return Err(generic());
            }
            let entries = object_entries(&args[0], 0);
            let allowed: &[&str] = if is_issues {
                &["project", "labels", "query"]
            } else {
                &["project", "query"]
            };
            check_options(&name, &entries, allowed, "", 0)
                .map_err(|problem| Problem::at(problem.message, line))?;
            let project = entry_value(&entries, "project")
                .and_then(|entry| entry.value.as_deref())
                .and_then(|value| resolve_string(value, scan));
            let Some(project) = project else {
                return Err(Problem::at(
                    format!(
                        "{name} takes the project it watches, as in {name}({{ project: \"demo\" }})."
                    ),
                    line,
                ));
            };
            let mut labels: Vec<String> = Vec::new();
            if let Some(entry) = entry_value(&entries, "labels")
                && let Some(list) = entry.value.as_deref()
            {
                let list = list.trim();
                if list.starts_with('[') && list.ends_with(']') {
                    for (s, e) in split_top_level(list, 1, list.len() - 1) {
                        if let Some(label) = resolve_string(list[s..e].trim(), scan) {
                            labels.push(label);
                        }
                    }
                }
            }
            let query = entry_value(&entries, "query")
                .and_then(|entry| entry.value.as_deref())
                .and_then(|value| resolve_string(value, scan))
                .unwrap_or_default();
            labels.sort();
            labels.dedup();
            let kind = if is_issues { "issues" } else { "pullRequests" };
            let id =
                serde_json::to_string(&json!([kind, project, labels, query])).unwrap_or_default();
            Ok(Trigger {
                id,
                text: format!(
                    "new {} in {project}",
                    if is_issues { "issues" } else { "pull requests" }
                ),
            })
        }
        _ => Err(generic()),
    }
}

fn parse_asks(
    value: &str,
    workflow: &str,
    scan: &Scan,
    source: &str,
    value_base: usize,
) -> Result<Vec<(String, String)>, Problem> {
    let line = line_at(source, value_base);
    let trimmed = value.trim();
    let example = "as in asks: { feature: \"Feature wanted?\" }";
    if !trimmed.starts_with('{') {
        return Err(Problem::at(
            format!("workflow(\"{workflow}\")'s asks is each kind with a label, {example}."),
            line,
        ));
    }
    let mut asks: Vec<(String, String)> = Vec::new();
    for entry in object_entries(trimmed, 0) {
        let Some(kind) = entry.key else {
            continue;
        };
        let label = entry
            .value
            .as_deref()
            .and_then(|value| resolve_string(value, scan));
        match label {
            Some(label) if !kind.trim().is_empty() => asks.push((kind, label)),
            _ => {
                return Err(Problem::at(
                    format!(
                        "workflow(\"{workflow}\")'s asks gives the kind \"{kind}\" no \
                         label. Each kind takes one, {example}."
                    ),
                    line,
                ));
            }
        }
    }
    Ok(asks)
}

// ---------------------------------------------------------------------------
// Whole-file parsing
// ---------------------------------------------------------------------------

fn parse_definitions(source: &str, file: &str) -> Result<Vec<Definition>, Problem> {
    let scanned = scan(source);
    if let Some(mut problem) = scanned.error {
        problem.file = Some(file.to_string());
        return Err(problem);
    }
    let blanked = scanned.blanked.clone();
    let mut definitions: Vec<Definition> = Vec::new();
    for call in &scanned.calls {
        let definition =
            parse_workflow_call(&blanked, *call, &scanned).map_err(|mut problem| {
                if problem.file.is_none() {
                    problem.file = Some(file.to_string());
                }
                problem
            })?;
        definitions.push(definition);
    }
    let mut seen: HashSet<String> = HashSet::new();
    for definition in &definitions {
        if !seen.insert(definition.tag()) {
            return Err(Problem {
                message: format!(
                    "{} is defined twice, in {file}. A workflow's name and version \
                     name one body.",
                    definition.tag()
                ),
                file: Some(file.to_string()),
                line: None,
            });
        }
    }
    Ok(definitions)
}

fn parse_workflow_call(
    blanked: &str,
    call: CallSite,
    scanned: &Scan,
) -> Result<Definition, Problem> {
    let args = call_args(blanked, call.paren).ok_or_else(|| not_a_workflow(call.line))?;
    if args.len() < 2 {
        return Err(not_a_workflow(call.line));
    }
    let name_text = slice_trimmed(blanked, args[0]);
    let Some(name) = resolve_string(name_text, scanned) else {
        return Err(not_a_workflow(call.line));
    };
    let options_span = args[1];
    let options_text = slice_trimmed(blanked, options_span);
    if !options_text.trim_start().starts_with('{') {
        return Err(not_a_workflow(call.line));
    }
    let entries = object_entries(options_text, options_span.0);
    check_options(
        &format!("workflow(\"{name}\")"),
        &entries,
        &WORKFLOW_OPTION_KEYS,
        blanked,
        0,
    )?;
    let version_entry = entry_value(&entries, "version");
    let version = version_entry
        .and_then(|entry| entry.value.as_deref())
        .and_then(|value| resolve_int(value, scanned));
    let Some(version) = version else {
        return Err(match version_entry {
            Some(entry) => Problem::at(
                "Something it exports is not a workflow. Export only what \
                 `T3.workflow` returned.",
                line_at(blanked, entry.offset),
            ),
            None => not_a_workflow(call.line),
        });
    };
    let payload_entry = entry_value(&entries, "payload").ok_or_else(|| {
        Problem::at(
            format!(
                "workflow(\"{name}\") needs a `payload` schema, as in \
                     {{ payload: Schema.Struct({{}}) }}."
            ),
            call.line,
        )
    })?;
    let payload_ok = payload_entry.value.as_deref().is_some_and(schema_like)
        || (payload_entry.value.is_none() && payload_entry.key.is_some());
    if !payload_ok {
        return Err(Problem::at(
            format!(
                "workflow(\"{name}\") needs a `payload` schema, as in \
                 {{ payload: Schema.Struct({{}}) }}."
            ),
            line_at(blanked, payload_entry.offset),
        ));
    }
    if let Some(entry) = entry_value(&entries, "returns")
        && entry
            .value
            .as_deref()
            .is_some_and(|value| !schema_like(value))
    {
        return Err(Problem::at(
            format!("workflow(\"{name}\")'s `returns` must be a schema."),
            line_at(blanked, entry.offset),
        ));
    }
    if let Some(entry) = entry_value(&entries, "concurrency") {
        let ok = entry
            .value
            .as_deref()
            .and_then(|value| resolve_int(value, scanned))
            .is_some_and(|value| value >= 1);
        if !ok {
            return Err(Problem::at(
                format!(
                    "workflow(\"{name}\")'s concurrency takes a whole number of \
                     places of 1 or more, as in {{ limit: 4 }}."
                ),
                line_at(blanked, entry.offset),
            ));
        }
    }
    if let Some(entry) = entry_value(&entries, "resumeAfter")
        && let Some(value) = entry.value.as_deref()
    {
        let value = value.trim();
        if !value.starts_with('[') || !value.ends_with(']') {
            return Err(Problem::at(
                format!(
                    "workflow(\"{name}\")'s resumeAfter cannot read {value} as a \
                     duration. Write one such as \"5 minutes\"."
                ),
                line_at(blanked, entry.offset),
            ));
        }
        for (s, e) in split_top_level(value, 1, value.len() - 1) {
            let part = value[s..e].trim();
            let parsed = resolve_string(part, scanned)
                .and_then(|text| parse_duration_ms(&text))
                .or_else(|| resolve_number(part, scanned));
            if parsed.is_none() {
                let shown = resolve_string(part, scanned)
                    .map(|text| json_of_string(&text))
                    .unwrap_or_else(|| part.to_string());
                return Err(Problem::at(
                    format!(
                        "workflow(\"{name}\")'s resumeAfter cannot read {shown} as \
                         a duration. Write one such as \"5 minutes\"."
                    ),
                    line_at(blanked, entry.offset),
                ));
            }
        }
    }
    let triggers = match entry_value(&entries, "triggers") {
        Some(entry) => match entry.value.as_deref() {
            Some(value) => parse_triggers(value, &name, scanned, blanked, entry.offset)?,
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    let asks = match entry_value(&entries, "asks") {
        Some(entry) => match entry.value.as_deref() {
            Some(value) => parse_asks(value, &name, scanned, blanked, entry.offset)?,
            None => Vec::new(),
        },
        None => Vec::new(),
    };
    Ok(Definition {
        name,
        version,
        triggers,
        asks,
    })
}

// ---------------------------------------------------------------------------
// Web surface: GET /workflows and the definition editor forms
// ---------------------------------------------------------------------------

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/workflows", get(workflows_page))
        .route("/workflows/enable", post(workflows_enable))
        .route("/workflows/definitions/create", post(definition_create))
        .route("/workflows/definitions/save", post(definition_save_form))
        .route(
            "/workflows/definitions/delete",
            post(definition_delete_form),
        )
        .route("/workflows/runs/start", post(run_start_form))
        .route(
            "/workflows/runs/{run_id}/answer",
            post(run_answer_form),
        )
        .route(
            "/workflows/runs/{run_id}/resume",
            post(run_resume_form),
        )
        .route(
            "/workflows/runs/{run_id}/cancel",
            post(run_cancel_form),
        )
        .route(
            "/api/v1/workflows/definitions",
            get(definitions_json).post(definitions_save_json),
        )
        .route(
            "/api/v1/workflows/definitions/delete",
            post(definitions_delete_json),
        )
        .route(
            "/api/v1/workflows/runs",
            get(runs_list_json).post(run_start_json),
        )
        .route("/api/v1/workflows/runs/{run_id}", get(run_get_json))
        .route(
            "/api/v1/workflows/runs/{run_id}/answer",
            post(run_answer_json),
        )
        .route(
            "/api/v1/workflows/runs/{run_id}/resume",
            post(run_resume_json),
        )
        .route(
            "/api/v1/workflows/runs/{run_id}/cancel",
            post(run_cancel_json),
        )
        .route(
            "/api/v1/workflows/runs/{run_id}/withdraw",
            post(run_withdraw_json),
        )
        .route("/api/v1/workflows/questions", get(questions_json))
        .route("/api/v1/workflows/hooks", get(hooks_json))
        .route("/api/v1/workflows/signal", post(signal_json))
        .route("/api/v1/workflows/store", get(store_list_json))
        .route("/api/v1/workflows/store/set", post(store_set_json))
        .route(
            "/api/v1/workflows/store/delete",
            post(store_delete_json),
        )
}

#[derive(Debug, Default, Deserialize)]
struct WorkflowsQuery {
    #[serde(default)]
    view: Option<String>,
    #[serde(default)]
    definitions: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    run: Option<String>,
}

impl WorkflowsQuery {
    fn queue(&self) -> bool {
        self.view.as_deref() == Some("queue")
    }

    fn editing(&self) -> bool {
        self.definitions.as_deref() == Some("true") || self.file.is_some()
    }
}

#[derive(Debug, Default, Deserialize)]
struct EnableForm {
    #[serde(default)]
    enabled: Option<String>,
    #[serde(default)]
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DefinitionForm {
    name: String,
    #[serde(default)]
    source: String,
}

#[derive(Debug, Deserialize)]
struct NameForm {
    name: String,
}

async fn workflows_enable(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<EnableForm>,
) -> Result<Response, ApiError> {
    if !principal.administers() {
        return Err(ApiError::forbidden("Administrator access required"));
    }
    let on = form.enabled.as_deref() != Some("false");
    set_enabled(&app, on).map_err(|error| ApiError::operation(anyhow::anyhow!(error)))?;
    let next = form
        .next
        .filter(|next| next == "/settings/labs");
    Ok(Redirect::to(next.as_deref().unwrap_or("/workflows")).into_response())
}

async fn workflows_page(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<WorkflowsQuery>,
) -> Result<Html<String>, ApiError> {
    Ok(Html(render_workflows(
        &app,
        &principal,
        &query,
        &PageState::default(),
    )))
}

async fn definition_create(Form(form): Form<NameForm>) -> Result<Redirect, ApiError> {
    let wanted = form.name.trim();
    let name = if [".ts", ".mts", ".js", ".mjs"]
        .iter()
        .any(|ext| wanted.ends_with(ext))
    {
        wanted.to_string()
    } else {
        format!("{wanted}.ts")
    };
    if !is_definition_file(&name) {
        return Err(ApiError::bad(NAMING));
    }
    Ok(Redirect::to(&format!("/workflows?definitions=true&file={name}")))
}

async fn definition_save_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<DefinitionForm>,
) -> Result<Response, ApiError> {
    let result = save_definition(&app, &form.name, &form.source);
    if result.changed {
        return Ok(Redirect::to(&format!(
            "/workflows?definitions=true&file={}",
            esc(&form.name)
        ))
        .into_response());
    }
    let query = WorkflowsQuery {
        definitions: Some("true".to_string()),
        file: Some(form.name.clone()),
        ..WorkflowsQuery::default()
    };
    let state = PageState {
        editor_source: Some(form.source.clone()),
        alert_title: Some("Not saved. Nothing changed on the server.".to_string()),
        alert_problems: result.problems,
    };
    Ok(Html(render_workflows(&app, &principal, &query, &state)).into_response())
}

async fn definition_delete_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<NameForm>,
) -> Result<Response, ApiError> {
    let result = delete_definition(&app, &form.name);
    if result.changed {
        return Ok(Redirect::to("/workflows?definitions=true").into_response());
    }
    let query = WorkflowsQuery {
        definitions: Some("true".to_string()),
        file: Some(form.name.clone()),
        ..WorkflowsQuery::default()
    };
    let state = PageState {
        editor_source: None,
        alert_title: Some("Not deleted. Nothing changed on the server.".to_string()),
        alert_problems: result.problems,
    };
    Ok(Html(render_workflows(&app, &principal, &query, &state)).into_response())
}

async fn definitions_json(State(app): State<App>) -> Json<Value> {
    Json(definition_value(&app))
}

async fn definitions_save_json(
    State(app): State<App>,
    Json(form): Json<DefinitionForm>,
) -> Json<Value> {
    Json(save_definition(&app, &form.name, &form.source).to_value())
}

async fn definitions_delete_json(
    State(app): State<App>,
    Json(form): Json<NameForm>,
) -> Json<Value> {
    Json(delete_definition(&app, &form.name).to_value())
}

// Runs over HTTP and the web workspace ----------------------------------------

fn require_operator(principal: &Principal) -> Result<(), ApiError> {
    if principal.operates() {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "A read-only session cannot change workflow runs",
        ))
    }
}

fn answered_by_session_label(principal: &Principal) -> String {
    match principal.device_id() {
        Some(id) => format!("device-session-{id}"),
        None => "local-session".to_string(),
    }
}

fn answered_by_label(principal: &Principal) -> String {
    match principal.device_id() {
        Some(id) => format!("device {id}"),
        None if principal.administers() => "administrator".to_string(),
        None => "operator".to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct RunStartBody {
    workflow: String,
    #[serde(default)]
    version: Option<i64>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    key: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunAnswerBody {
    name: String,
    choice: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunCancelBody {
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RunWithdrawBody {
    name: String,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalBody {
    #[serde(default)]
    run_id: Option<String>,
    #[serde(default)]
    wait: Option<String>,
    #[serde(default)]
    workflow: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    ttl_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct StoreSetBody {
    key: String,
    value: Value,
}

#[derive(Debug, Deserialize)]
struct StoreDeleteBody {
    key: String,
}

#[derive(Debug, Default, Deserialize)]
struct RunsQuery {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    before: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    prefix: Option<String>,
}

fn default_key() -> String {
    match crate::server::random_hex::<12>() {
        Ok(hex) => format!("manual:{hex}"),
        Err(_) => format!("manual:{}", crate::wf_js::now_ms()),
    }
}

async fn run_start_inner(
    app: &App,
    workflow: &str,
    version: Option<i64>,
    input: Value,
    key: Option<String>,
) -> Result<String, ApiError> {
    crate::wf_engine::start_run(
        app,
        workflow,
        version,
        input,
        &key.unwrap_or_else(default_key),
        None,
        None,
    )
    .await
    .map_err(ApiError::bad)
}

async fn runs_list_json(
    State(app): State<App>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Value>, ApiError> {
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    let filter = crate::wf_engine::RunFilter {
        status: query.status,
        tag: query.tag,
        subject: query.subject,
        before: query.before,
        limit: query.limit,
    };
    let runs = crate::wf_engine::list_runs_values(&app, &filter).map_err(ApiError::bad)?;
    Ok(Json(json!({ "runs": runs })))
}

async fn questions_json(
    State(app): State<App>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Value>, ApiError> {
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    Ok(Json(json!({
        "questions": crate::wf_engine::questions_value(&app, query.kind.as_deref())
    })))
}

async fn hooks_json(State(app): State<App>) -> Result<Json<Value>, ApiError> {
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    Ok(Json(json!({ "hooks": crate::wf_engine::hooks_value(&app) })))
}

async fn run_start_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<RunStartBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    let run_id = run_start_inner(
        &app,
        &body.workflow,
        body.version,
        body.input.unwrap_or_else(|| json!({})),
        body.key,
    )
    .await?;
    Ok(Json(json!({ "runId": run_id })))
}

async fn run_get_json(
    State(app): State<App>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    crate::wf_engine::get_run_value(&app, &run_id)
        .map(Json)
        .map_err(|message| {
            if message.contains("was not found") {
                ApiError::missing(message)
            } else {
                ApiError::bad(message)
            }
        })
}

async fn run_answer_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Json(body): Json<RunAnswerBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    crate::wf_engine::answer_run(
        &app,
        &run_id,
        &body.name,
        &body.choice,
        body.reason.as_deref(),
        Some(&answered_by_label(&principal)),
        Some(&answered_by_session_label(&principal)),
    )
    .await
    .map_err(ApiError::bad)?;
    Ok(Json(json!({ "runId": run_id })))
}

async fn run_resume_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    crate::wf_engine::resume_run(&app, &run_id)
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(json!({ "runId": run_id })))
}

async fn run_cancel_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Json(body): Json<RunCancelBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    crate::wf_engine::cancel_run(&app, &run_id, body.reason.as_deref())
        .await
        .map_err(ApiError::bad)?;
    Ok(Json(json!({ "runId": run_id })))
}

async fn run_withdraw_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Json(body): Json<RunWithdrawBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    let outcome = crate::wf_engine::withdraw_run(
        &app,
        &run_id,
        &body.name,
        &answered_by_label(&principal),
        body.reason.as_deref(),
    )
    .await
    .map_err(ApiError::bad)?;
    Ok(Json(json!({ "runId": run_id, "outcome": outcome })))
}

async fn signal_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<SignalBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    let value = body.value.unwrap_or(Value::Null);
    let ttl_ms = body
        .ttl_seconds
        .map(|seconds| (seconds * 1000.0) as i64)
        .unwrap_or(7 * 86_400_000);
    let signal_id = body.id.clone().unwrap_or_else(|| {
        format!(
            "api:{}:{}",
            crate::server::random_hex::<8>().unwrap_or_default(),
            crate::wf_js::now_ms()
        )
    });
    let sender = json!({
        "answeredBy": answered_by_label(&principal),
        "answeredAt": crate::wf_engine::now_iso(),
    });
    let outcome = if let (Some(run_id), Some(wait)) = (&body.run_id, &body.wait) {
        crate::wf_engine::signal_insert(
            &app,
            "run",
            Some(run_id),
            Some(wait),
            None,
            None,
            &value,
            &signal_id,
            ttl_ms,
            Some(&sender),
        )
    } else if let Some(channel) = &body.channel {
        crate::wf_engine::signal_insert(
            &app,
            "channel",
            None,
            None,
            body.workflow.as_deref().or(Some("")),
            Some(channel),
            &value,
            &signal_id,
            ttl_ms,
            Some(&sender),
        )
    } else {
        return Err(ApiError::bad(
            "Signal needs { runId, wait } or { workflow, channel }",
        ));
    };
    let outcome = outcome.map_err(ApiError::bad)?;
    Ok(Json(json!({ "outcome": outcome })))
}

async fn store_list_json(
    State(app): State<App>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Value>, ApiError> {
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    let prefix = query.prefix.clone().unwrap_or_default();
    crate::wf_engine::kv_list(&app, &prefix)
        .map(|entries| json!({ "entries": entries }))
        .map_err(ApiError::bad)
        .map(Json)
}

async fn store_set_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<StoreSetBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    crate::wf_engine::kv_set(&app, &body.key, &body.value).map_err(ApiError::bad)?;
    Ok(Json(json!({ "key": body.key })))
}

async fn store_delete_json(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<StoreDeleteBody>,
) -> Result<Json<Value>, ApiError> {
    require_operator(&principal)?;
    if !enabled(&app) {
        return Err(ApiError::bad(OFF));
    }
    crate::wf_engine::kv_delete(&app, &body.key).map_err(ApiError::bad)?;
    Ok(Json(json!({ "key": body.key })))
}

#[derive(Debug, Deserialize)]
struct RunStartForm {
    workflow: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    key: String,
    #[serde(default)]
    input: String,
}

#[derive(Debug, Deserialize)]
struct RunAnswerForm {
    name: String,
    choice: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    next: String,
}

#[derive(Debug, Deserialize)]
struct RunCancelForm {
    #[serde(default)]
    reason: String,
}

async fn run_start_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<RunStartForm>,
) -> Result<Response, ApiError> {
    require_operator(&principal)?;
    let input: Value = if form.input.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(&form.input)
            .map_err(|error| ApiError::bad(format!("Input is not JSON: {error}")))?
    };
    let version = form
        .version
        .as_deref()
        .and_then(|v| v.trim().parse::<i64>().ok());
    let key = if form.key.trim().is_empty() {
        None
    } else {
        Some(form.key.trim().to_string())
    };
    let run_id = run_start_inner(&app, &form.workflow, version, input, key).await?;
    Ok(Redirect::to(&format!("/workflows?run={run_id}")).into_response())
}

async fn run_answer_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Form(form): Form<RunAnswerForm>,
) -> Result<Response, ApiError> {
    require_operator(&principal)?;
    let reason = if form.reason.is_empty() {
        None
    } else {
        Some(form.reason.as_str())
    };
    crate::wf_engine::answer_run(
        &app,
        &run_id,
        &form.name,
        &form.choice,
        reason,
        Some(&answered_by_label(&principal)),
        Some(&answered_by_session_label(&principal)),
    )
    .await
    .map_err(ApiError::bad)?;
    let target = if form.next == "queue" {
        "/workflows?view=queue".to_string()
    } else {
        format!("/workflows?run={run_id}")
    };
    Ok(Redirect::to(&target).into_response())
}

async fn run_resume_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
) -> Result<Response, ApiError> {
    require_operator(&principal)?;
    crate::wf_engine::resume_run(&app, &run_id)
        .await
        .map_err(ApiError::bad)?;
    Ok(Redirect::to(&format!("/workflows?run={run_id}")).into_response())
}

async fn run_cancel_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
    Form(form): Form<RunCancelForm>,
) -> Result<Response, ApiError> {
    require_operator(&principal)?;
    let reason = if form.reason.is_empty() {
        None
    } else {
        Some(form.reason.as_str())
    };
    crate::wf_engine::cancel_run(&app, &run_id, reason)
        .await
        .map_err(ApiError::bad)?;
    Ok(Redirect::to(&format!("/workflows?run={run_id}")).into_response())
}

#[derive(Default)]
struct PageState {
    editor_source: Option<String>,
    alert_title: Option<String>,
    alert_problems: Vec<Problem>,
}

fn workflow_document(body: &str) -> String {
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Workflows · T3 Code</title><link rel="stylesheet" href="/workbench.css"></head>
<body class="workflows-page"><main>{body}</main></body></html>"#
    )
}

fn problem_list(title: &str, problems: &[Problem]) -> String {
    let mut out = format!(
        r#"<div role="alert" class="workflow-problem"><p>{}</p>"#,
        esc(title)
    );
    if !problems.is_empty() {
        out.push_str("<ul>");
        for problem in problems {
            let _ = write!(out, "<li>");
            if let Some(line) = problem.line {
                let _ = write!(
                    out,
                    "<span class=\"workflow-problem-line\">Line {line}:</span> "
                );
            }
            out.push_str(&esc(&problem.message));
            out.push_str("</li>");
        }
        out.push_str("</ul>");
    }
    out.push_str("</div>");
    out
}

fn empty_state(title: &str, description: &str) -> String {
    format!(
        r#"<div class="workflows-empty"><div class="workflows-empty-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="8" height="8" x="3" y="3" rx="2"/><path d="M7 11v4a2 2 0 0 0 2 2h4"/><rect width="8" height="8" x="13" y="13" rx="2"/></svg></div><h2>{}</h2><p>{}</p></div>"#,
        esc(title),
        description
    )
}

fn render_workflows(
    app: &App,
    principal: &Principal,
    query: &WorkflowsQuery,
    state: &PageState,
) -> String {
    let enabled = enabled(app);
    let mut body = format!(
        r#"<header class="workflows-header"><details class="workflows-navigation">
<summary aria-label="Workspace navigation">{}</summary>
<nav aria-label="Workspace"><a href="/">Threads</a><a href="/pull-requests">Pull requests</a>
<a href="/issues">Issues</a><a href="/usage">Usage</a><a href="/settings/labs">Settings</a></nav>
</details>"#,
        symbol("sidebar"),
    );
    body.push_str("<nav aria-label=\"Workflows breadcrumb\" class=\"workflows-breadcrumb\">");
    if enabled && query.editing() {
        body.push_str(r#"<a href="/workflows">Workflows</a><span aria-hidden="true">/</span>"#);
        match &query.file {
            Some(file) => {
                body.push_str(
                    r#"<a href="/workflows?definitions=true">Definitions</a><span aria-hidden="true">/</span>"#,
                );
                let _ = write!(
                    body,
                    "<span aria-current=\"page\" class=\"workflow-file-current\">{}</span>",
                    esc(file)
                );
            }
            None => {
                body.push_str(r#"<h1 aria-current="page">Definitions</h1>"#);
            }
        }
    } else {
        body.push_str("<h1>Workflows</h1>");
    }
    body.push_str("</nav></header>");

    if !enabled {
        body.push_str(r#"<div class="workflows-off">"#);
        body.push_str(&empty_state(
            "Workflows are off",
            r#"Turn them on for this server in <a href="/settings/labs">Settings → Labs</a>."#,
        ));
        body.push_str("</div>");
        return workflow_document(&body);
    }

    body.push_str(r#"<div class="workflows-content">"#);
    let view = rescan(app);
    if query.editing() {
        body.push_str(&render_definitions(app, principal, query, state, &view));
        body.push_str("</div>");
        return workflow_document(&body);
    }

    // Runs workspace: real runs from the engine store.
    if view.problem.is_some() {
        body.push_str(&problem_list(
            "A workflow file has a problem. Its last valid definition is still listed.",
            &view_problems(&view),
        ));
        body.push_str(r#"<p><a href="/workflows?definitions=true">Open the file</a></p>"#);
    }
    let queue = query.queue();
    body.push_str(r#"<p class="workflows-toggle"><a href="/workflows?view=queue""#);
    if queue {
        body.push_str(r#" aria-current="page""#);
    }
    body.push_str(r#">Needs you</a> <a href="/workflows""#);
    if !queue {
        body.push_str(r#" aria-current="page""#);
    }
    body.push_str(r#">All runs</a> <a href="/workflows?definitions=true">Definitions</a></p>"#);

    if let Some(run_id) = &query.run {
        body.push_str(&render_run_detail(app, principal, &run_id.clone()));
        body.push_str("</div>");
        return workflow_document(&body);
    }

    let counts = crate::wf_engine::counts_json(app);
    let needs_you = counts["needsYou"].as_i64().unwrap_or(0);
    let total_runs = counts["total"].as_i64().unwrap_or(0);
    let questions = crate::wf_engine::questions_value(app, None);
    let question_items: Vec<Value> = questions.as_array().cloned().unwrap_or_default();

    if queue {
        body.push_str(r#"<section class="panel workspace-output"><h2>Needs you</h2>"#);
        if question_items.is_empty() {
            body.push_str("<p>Nothing waits on you.</p>");
        } else {
            body.push_str("<ul class=\"workflow-question-list\">");
            for question in &question_items {
                body.push_str("<li>");
                body.push_str(&render_question(app, principal, question, true));
                body.push_str("</li>");
            }
            body.push_str("</ul>");
        }
        let _ = write!(
            body,
            "<p class=\"form-hint\">{needs_you} waiting on you</p>"
        );
        body.push_str("</section></div>");
        return workflow_document(&body);
    }

    let summaries = view.summaries();
    if summaries.is_empty() && total_runs == 0 {
        body.push_str(&empty_state(
            "No workflow runs yet",
            "A workflow ties agents, code, schedules and questions to you into one \
             run that survives restarts. Write one under \
             <a href=\"/workflows?definitions=true\">Definitions</a>, or ask an \
             agent to. \
             <a href=\"https://github.com/pingdotgg/t3code/blob/main/docs/user/workflows.md\" \
             target=\"_blank\" rel=\"noreferrer\">Read the guide</a>",
        ));
        body.push_str("</div>");
        return workflow_document(&body);
    }

    if !question_items.is_empty() {
        body.push_str(r#"<section class="panel workspace-output"><h2>Needs you</h2><ul class="workflow-question-list">"#);
        for question in &question_items {
            body.push_str("<li>");
            body.push_str(&render_question(app, principal, question, false));
            body.push_str("</li>");
        }
        body.push_str("</ul></section>");
    }

    let run_filter = crate::wf_engine::RunFilter {
        limit: Some(50),
        ..crate::wf_engine::RunFilter::default()
    };
    let runs = crate::wf_engine::list_runs_values(app, &run_filter).unwrap_or(json!([]));
    let run_items: Vec<Value> = runs.as_array().cloned().unwrap_or_default();
    body.push_str(r#"<section class="panel workspace-output"><h2>Runs</h2>"#);
    if run_items.is_empty() {
        body.push_str("<p class=\"form-hint\">No runs yet.</p>");
    } else {
        body.push_str("<ul class=\"workflow-run-list\">");
        for run in &run_items {
            let run_id = run["runId"].as_str().unwrap_or_default();
            let title = run["title"].as_str().unwrap_or_default();
            let workflow = run["workflow"].as_str().unwrap_or_default();
            let status = run["status"].as_str().unwrap_or_default();
            let detail = run["detail"].as_str().unwrap_or_default();
            let _ = write!(
                body,
                "<li><a href=\"/workflows?run={}\"><strong>{}</strong></a> <code>{}@{}</code> <span class=\"badge\">{}</span>",
                esc(run_id),
                esc(if title.is_empty() { workflow } else { title }),
                esc(workflow),
                run["version"].as_i64().unwrap_or_default(),
                esc(status),
            );
            if !detail.is_empty() {
                let _ = write!(body, " — {}", esc(detail));
            }
            if let Some(progress) = run.get("progress") {
                let _ = write!(
                    body,
                    " <span class=\"form-hint\">{} done · {} failed</span>",
                    progress["done"].as_i64().unwrap_or_default(),
                    progress["failed"].as_i64().unwrap_or_default(),
                );
            }
            body.push_str("</li>");
        }
        body.push_str("</ul>");
    }
    let _ = write!(
        body,
        "<p class=\"form-hint\">{total_runs} runs · {needs_you} waiting on you</p>"
    );
    body.push_str("</section>");

    body.push_str(r#"<section class="panel workspace-output"><h2>Workflows</h2><ul class="workflow-summary-list">"#);
    for summary in &summaries {
        let name = summary["name"].as_str().unwrap_or_default();
        let version = summary["version"].as_i64().unwrap_or_default();
        let _ = write!(body, "<li><strong>{}@{}</strong>", esc(name), version);
        if let Some(triggers) = summary["triggers"].as_array()
            && !triggers.is_empty()
        {
            body.push_str(" — ");
            body.push_str(
                &triggers
                    .iter()
                    .filter_map(Value::as_str)
                    .map(esc)
                    .collect::<Vec<_>>()
                    .join("; "),
            );
        }
        if let Some(asks) = summary["asks"].as_array()
            && !asks.is_empty()
        {
            body.push_str("<br>");
            body.push_str(
                &asks
                    .iter()
                    .filter_map(|ask| {
                        ask["label"]
                            .as_str()
                            .map(|label| format!("Asks: {}", esc(label)))
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
            );
        }
        let has_runs = run_items
            .iter()
            .any(|run| run["workflow"].as_str() == Some(name));
        if !has_runs {
            body.push_str("<br><span class=\"form-hint\">Has not run yet.</span>");
        }
        if principal.operates() {
            let _ = write!(
                body,
                "<form method=\"post\" action=\"/workflows/runs/start\" class=\"workflow-start-form\">\
                 <input type=\"hidden\" name=\"workflow\" value=\"{}\">\
                 <input type=\"hidden\" name=\"version\" value=\"{}\">\
                 <label>Key (optional) <input type=\"text\" name=\"key\" placeholder=\"manual run\"></label>\
                 <label>Input (JSON) <textarea name=\"input\" rows=\"2\" spellcheck=\"false\">{{}}</textarea></label>\
                 <button type=\"submit\">Run</button></form>",
                esc(name),
                version,
            );
        }
        body.push_str("</li>");
    }
    body.push_str("</ul>");
    let hooks = crate::wf_engine::hooks_value(app);
    if let Some(hooks) = hooks.as_array().filter(|hooks| !hooks.is_empty()) {
        body.push_str("<h3>Webhook hooks</h3><ul class=\"workflow-hook-list\">");
        for hook in hooks {
            let _ = write!(
                body,
                "<li><code>{} · {}</code> <code>{}</code></li>",
                esc(hook["workflow"].as_str().unwrap_or_default()),
                esc(hook["name"].as_str().unwrap_or_default()),
                esc(hook["path"].as_str().unwrap_or_default()),
            );
        }
        body.push_str("</ul>");
    }
    body.push_str("</section></div>");
    workflow_document(&body)
}

fn render_question(_app: &App, principal: &Principal, question: &Value, from_queue: bool) -> String {
    let run_id = question["runId"].as_str().unwrap_or_default();
    let name = question["name"].as_str().unwrap_or_default();
    let request = &question["request"];
    let title = request["title"].as_str().unwrap_or_default();
    let mut out = format!(
        "<p><a href=\"/workflows?run={}\"><strong>{}</strong></a></p>",
        esc(run_id),
        esc(if title.is_empty() { name } else { title })
    );
    if let Some(data) = request.get("data") {
        if !data.is_null() {
            let _ = write!(out, "<pre class=\"workflow-question-data\">{}</pre>", esc(&truncate(&data.to_string(), 1200)));
        }
    }
    if let Some(links) = request["links"].as_array() {
        for link in links {
            let _ = write!(
                out,
                "<p><a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">{}</a></p>",
                esc(link["url"].as_str().unwrap_or_default()),
                esc(link["label"].as_str().unwrap_or_default()),
            );
        }
    }
    if principal.operates() {
        out.push_str(&format!(
            "<form method=\"post\" action=\"/workflows/runs/{}/answer\" class=\"workflow-answer-form\">\
             <input type=\"hidden\" name=\"name\" value=\"{}\">",
            esc(run_id),
            esc(name),
        ));
        if from_queue {
            out.push_str("<input type=\"hidden\" name=\"next\" value=\"queue\">");
        }
        if let Some(choices) = request["choices"].as_array() {
            out.push_str("<label>Answer <select name=\"choice\" required>");
            for choice in choices {
                let value = choice.as_str().unwrap_or_default();
                let _ = write!(out, "<option value=\"{}\">{}</option>", esc(value), esc(value));
            }
            out.push_str("</select></label>");
        }
        out.push_str(
            "<label>Reason (if required) <input type=\"text\" name=\"reason\"></label>\
             <button type=\"submit\">Answer</button></form>",
        );
    } else {
        out.push_str("<p class=\"form-hint\">Read-only — an operator session can answer.</p>");
    }
    out
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        text.to_string()
    } else {
        let mut end = max;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &text[..end])
    }
}

fn render_run_detail(app: &App, principal: &Principal, run_id: &str) -> String {
    let detail = match crate::wf_engine::get_run_value(app, run_id) {
        Ok(detail) => detail,
        Err(_) => {
            return empty_state(
                "This run is not here",
                "This environment has no run with that link. \
                 <a href=\"/workflows\">Back to the runs</a>",
            );
        }
    };
    let run = &detail["run"];
    let mut out = String::new();
    let can_operate = principal.operates();
    let title = run["title"].as_str().unwrap_or_default();
    let workflow = run["workflow"].as_str().unwrap_or_default();
    let status = run["status"].as_str().unwrap_or_default();
    let _ = write!(
        out,
        "<section class=\"panel workspace-output\"><h2>{}</h2>\
         <p><code>{}@{}</code> <span class=\"badge\">{}</span></p>",
        esc(if title.is_empty() { workflow } else { title }),
        esc(workflow),
        run["version"].as_i64().unwrap_or_default(),
        esc(status),
    );
    if let Some(detail_text) = run["detail"].as_str() {
        if !detail_text.is_empty() {
            let _ = write!(out, "<p>{}</p>", esc(detail_text));
        }
    }
    let _ = write!(
        out,
        "<p class=\"form-hint\">Started {} · updated {} · {} pauses</p>",
        esc(run["startedAt"].as_str().unwrap_or_default()),
        esc(run["updatedAt"].as_str().unwrap_or_default()),
        run["pauses"].as_i64().unwrap_or_default(),
    );
    if run["retired"].as_bool().unwrap_or(false) {
        out.push_str("<p class=\"form-hint\">This run's workflow version is no longer registered, so it cannot continue until that version is back.</p>");
    }
    if let Some(resumes) = run["resumesAt"].as_str() {
        let _ = write!(out, "<p class=\"form-hint\">Resumes by itself at {}</p>", esc(resumes));
    }
    if let Some(tags) = run["tags"].as_array() {
        if !tags.is_empty() {
            let _ = write!(
                out,
                "<p class=\"form-hint\">Tags: {}</p>",
                esc(&tags.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
            );
        }
    }
    if let Some(subject) = run.get("subject") {
        let _ = write!(
            out,
            "<p class=\"form-hint\">About: {}</p>",
            esc(&truncate(&subject.to_string(), 300))
        );
    }
    match run.get("result") {
        Some(result) if !result.is_null() => {
            let text = serde_json::to_string_pretty(result).unwrap_or_default();
            let _ = write!(out, "<h3>Result</h3><pre>{}</pre>", esc(&truncate(&text, 4000)));
        }
        _ => {}
    }
    if let Some(steps) = detail["steps"].as_array() {
        out.push_str("<h3>Steps</h3>");
        if steps.is_empty() {
            out.push_str("<p class=\"form-hint\">No steps yet.</p>");
        } else {
            out.push_str("<ol class=\"workflow-step-list\">");
            for step in steps {
                let _ = write!(
                    out,
                    "<li><strong>{}</strong> <code>{}</code> <span class=\"badge\">{}</span>",
                    esc(step["name"].as_str().unwrap_or_default()),
                    esc(step["kind"].as_str().unwrap_or_default()),
                    esc(step["status"].as_str().unwrap_or_default()),
                );
                if let Some(thread_id) = step["threadId"].as_str() {
                    if !thread_id.is_empty() {
                        let _ = write!(
                            out,
                            " <a href=\"/?thread={}\">open agent thread</a>",
                            esc(thread_id)
                        );
                    }
                }
                if let Some(detail_text) = step["detail"].as_str() {
                    if !detail_text.is_empty() {
                        let _ = write!(out, " — {}", esc(detail_text));
                    }
                }
                match step.get("result") {
                    Some(result) if !result.is_null() => {
                        let text = result.to_string();
                        let _ = write!(out, "<pre>{}</pre>", esc(&truncate(&text, 1200)));
                    }
                    _ => {}
                }
                if let Some(said) = step["said"].as_str() {
                    if !said.is_empty() {
                        let _ = write!(out, "<p class=\"form-hint\">{}</p>", esc(&truncate(said, 600)));
                    }
                }
                out.push_str("</li>");
            }
            out.push_str("</ol>");
        }
    }
    if let Some(references) = detail["references"].as_array() {
        if !references.is_empty() {
            out.push_str("<h3>Touched</h3><ul>");
            for reference in references {
                let label = reference["title"].as_str().filter(|t| !t.is_empty()).unwrap_or_else(|| reference["key"].as_str().unwrap_or_default());
                match reference["url"].as_str() {
                    Some(url) if !url.is_empty() => {
                        let _ = write!(out, "<li><a href=\"{}\" target=\"_blank\" rel=\"noreferrer\">{}</a> <code>{}</code></li>", esc(url), esc(label), esc(reference["kind"].as_str().unwrap_or_default()));
                    }
                    _ => {
                        let _ = write!(out, "<li>{} <code>{}</code></li>", esc(label), esc(reference["kind"].as_str().unwrap_or_default()));
                    }
                }
            }
            out.push_str("</ul>");
        }
    }
    if let Some(children) = detail["children"].as_array() {
        if !children.is_empty() {
            out.push_str("<h3>Child runs</h3><ul>");
            for child in children {
                let _ = write!(
                    out,
                    "<li><a href=\"/workflows?run={}\">{} · {}</a></li>",
                    esc(child["runId"].as_str().unwrap_or_default()),
                    esc(child["workflow"].as_str().unwrap_or_default()),
                    esc(child["status"].as_str().unwrap_or_default()),
                );
            }
            out.push_str("</ul>");
        }
    }
    if let Some(questions) = detail["questions"].as_array() {
        if !questions.is_empty() {
            out.push_str("<h3>Waiting on you</h3>");
            for question in questions {
                out.push_str(&render_question(app, principal, question, false));
            }
        }
    }
    let ended = run["endedAt"].is_string();
    if can_operate && !ended {
        if status == "paused" {
            out.push_str(
                "<form method=\"post\" action=\"/workflows/runs/") ;
            let _ = write!(out, "{}/resume\"><button type=\"submit\">Resume</button></form>", esc(run_id));
        }
        let _ = write!(
            out,
            "<form method=\"post\" action=\"/workflows/runs/{}/cancel\" class=\"workflow-cancel-form\">\
             <label>Cancel reason <input type=\"text\" name=\"reason\" placeholder=\"why\"></label>\
             <button type=\"submit\">Cancel run</button></form>",
            esc(run_id),
        );
    }
    out.push_str("</section>");
    out
}

fn view_problems(view: &View) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    for file in &view.files {
        problems.extend(file.problems.iter().cloned());
    }
    problems.extend(view.misnamed.iter().cloned());
    problems.extend(view.between.iter().cloned());
    problems
}

fn render_definitions(
    app: &App,
    principal: &Principal,
    query: &WorkflowsQuery,
    state: &PageState,
    view: &View,
) -> String {
    let can_operate = principal.operates();
    let mut body = String::new();
    if let Some(title) = &state.alert_title {
        body.push_str(&problem_list(title, &state.alert_problems));
    } else if !view.misnamed.is_empty() || !view.between.is_empty() {
        let mut problems = view.misnamed.clone();
        problems.extend(view.between.iter().cloned());
        body.push_str(&problem_list(
            "These files have conflicting definitions.",
            &problems,
        ));
    }

    if let Some(file_name) = &query.file {
        return body + &render_editor(app, principal, file_name, state, view);
    }

    let _ = write!(
        body,
        r#"<p class="form-hint">Every file in <code>{}</code> defines workflows. A change to one is picked up without a restart.</p>"#,
        esc(&view.directory)
    );
    if !view.single && can_operate {
        body.push_str(
            r#"<form method="post" action="/workflows/definitions/create" class="workflow-new-file"><label>File name <input type="text" name="name" placeholder="release.ts" required></label><button type="submit">New file</button></form>"#,
        );
    }
    if view.files.is_empty() {
        body.push_str(
            r#"<p class="workflow-definitions-empty">No workflows yet. Make the first file here, or ask an agent to write one in that folder.</p>"#,
        );
    } else {
        body.push_str("<ul class=\"workflow-file-list\">");
        for file in &view.files {
            let names: Vec<String> = file
                .workflows
                .iter()
                .map(|tag| {
                    tag.rsplit_once('@')
                        .map(|(name, _)| name.to_string())
                        .unwrap_or_else(|| tag.clone())
                })
                .collect();
            let _ = write!(
                body,
                "<li><a href=\"/workflows?definitions=true&file={}\"><code>{}</code> — {}</a>",
                esc(&file.name),
                esc(&file.name),
                if names.is_empty() {
                    "Defines no workflows".to_string()
                } else {
                    esc(&names.join(", "))
                }
            );
            if !file.problems.is_empty() {
                body.push_str(" <span class=\"badge\">Does not load</span>");
                body.push_str(&problem_list(
                    "The file on disk does not load. Its last valid definition is still listed.",
                    &file.problems,
                ));
            }
            body.push_str("</li>");
        }
        body.push_str("</ul>");
    }
    let _ = app;
    body
}

fn render_editor(
    _app: &App,
    principal: &Principal,
    file_name: &str,
    state: &PageState,
    view: &View,
) -> String {
    let can_operate = principal.operates();
    let existing = view.files.iter().find(|file| file.name == file_name);
    let (source, on_disk): (String, Vec<Problem>) = match state.editor_source.clone() {
        Some(source) => (
            source,
            existing
                .map(|file| file.problems.clone())
                .unwrap_or_default(),
        ),
        None => match existing {
            Some(file) => (file.source.clone(), file.problems.clone()),
            None => (NEW_FILE.to_string(), Vec::new()),
        },
    };
    let mut body = String::new();
    if state.alert_title.is_none() && !on_disk.is_empty() {
        body.push_str(&problem_list(
            "The file on disk does not load. Its last valid definition is still listed.",
            &on_disk,
        ));
    }
    if existing.is_none() && state.editor_source.is_none() {
        body.push_str(
            "<p class=\"form-hint\">This file does not exist yet. It is created when you save it.</p>",
        );
    }
    if !can_operate {
        body.push_str("<p class=\"form-hint\">Read-only</p>");
    }
    let _ = write!(
        body,
        r#"<form method="post" action="/workflows/definitions/save" class="workflow-editor-actions"><input type="hidden" name="name" value="{}"><label class="workflow-editor-label">File <code>{}</code><textarea name="source" rows="24" spellcheck="false"{}>{}</textarea></label>"#,
        esc(file_name),
        esc(file_name),
        if can_operate { "" } else { " readonly" },
        esc(&source)
    );
    if can_operate {
        body.push_str(r#"<button type="submit">Save</button></form>"#);
        if existing.is_some() && !view.single {
            let _ = write!(
                body,
                r#"<form method="post" action="/workflows/definitions/delete"><input type="hidden" name="name" value="{}"><button type="submit">Delete</button></form>"#,
                esc(file_name)
            );
        }
    } else {
        body.push_str("</form>");
    }
    body
}

// ---------------------------------------------------------------------------
// Unit tests for the static checker
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "const { workflow, step, agent, ask, stop } = T3;\n\
\n\
workflow(\n\
  \"release\",\n\
  {\n\
    version: 2,\n\
    payload: Schema.Struct({}),\n\
    triggers: [every(\"1 hour\"), daily(\"09:00\", { weekdays: [1, 3] }), webhook(\"push\")],\n\
    asks: { feature: \"Feature wanted?\" },\n\
  },\n\
  Effect.fn(function* () {\n\
    yield* step(\"one\", { returns: Schema.String }, Effect.succeed(\"x\"));\n\
  }),\n\
);\n";

    #[test]
    fn parses_a_valid_definition_with_triggers_and_asks() {
        let definitions = parse_definitions(VALID, "release.ts").expect("valid file");
        assert_eq!(definitions.len(), 1);
        let definition = &definitions[0];
        assert_eq!(definition.name, "release");
        assert_eq!(definition.version, 2);
        let texts: Vec<&str> = definition
            .triggers
            .iter()
            .map(|trigger| trigger.text.as_str())
            .collect();
        assert_eq!(
            texts,
            ["every 1 hour", "daily at 09:00 on Mon, Wed", "webhook push"]
        );
        assert_eq!(
            definition.asks,
            vec![("feature".to_string(), "Feature wanted?".to_string())]
        );
    }

    #[test]
    fn rejects_bad_durations_times_and_duplicates() {
        let short = VALID.replace("every(\"1 hour\")", "every(\"30 seconds\")");
        let message = parse_definitions(&short, "x.ts").unwrap_err().message;
        assert!(message.contains("shorter than the shortest"), "{message}");

        let banana = VALID.replace("every(\"1 hour\")", "every(\"banana\")");
        let message = parse_definitions(&banana, "x.ts").unwrap_err().message;
        assert!(message.contains("cannot read \"banana\""), "{message}");

        let bad_day = VALID.replace("daily(\"09:00\"", "daily(\"9am\"");
        let message = parse_definitions(&bad_day, "x.ts").unwrap_err().message;
        assert!(message.contains("needs a 24-hour time"), "{message}");

        let twice = VALID.replace("webhook(\"push\")", "webhook(\"push\"), webhook(\"push\")");
        let message = parse_definitions(&twice, "x.ts").unwrap_err().message;
        assert!(message.contains("two hooks named \"push\""), "{message}");
    }

    #[test]
    fn rejects_unknown_options_missing_payload_and_duplicates() {
        let unknown = VALID.replace("version: 2,", "version: 2, bogus: 1,");
        let message = parse_definitions(&unknown, "x.ts").unwrap_err().message;
        assert!(message.contains("does not take `bogus`"), "{message}");

        let no_payload = VALID.replace("payload: Schema.Struct({}),\n", "");
        let message = parse_definitions(&no_payload, "x.ts").unwrap_err().message;
        assert!(message.contains("needs a `payload` schema"), "{message}");

        let duplicated = format!("{VALID}\n{VALID}");
        let problem = parse_definitions(&duplicated, "dup.ts").unwrap_err();
        assert!(
            problem.message.contains("release@2 is defined twice"),
            "{}",
            problem.message
        );
        assert_eq!(problem.file.as_deref(), Some("dup.ts"));
    }

    #[test]
    fn rejects_unbalanced_source_and_accepts_empty_files() {
        let broken = "workflow(\"x\", { version: 1, payload: Schema.Struct({}) }, () => {\n";
        let problem = parse_definitions(broken, "x.ts").unwrap_err();
        assert!(problem.line.is_some(), "{problem:?}");

        assert!(parse_definitions("", "empty.ts").unwrap().is_empty());
        assert!(
            parse_definitions("// just a comment\n", "empty.ts")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn resolves_simple_const_literals() {
        let source = "const NAME = \"nightly\";\n\
                      const V = 3;\n\
                      T3.workflow(NAME, { version: V, payload: T3.Tick, \
                      triggers: [T3.every(\"2 hours\")] }, () => Effect.void);\n";
        let definitions = parse_definitions(source, "n.ts").expect("const literals resolve");
        assert_eq!(definitions[0].name, "nightly");
        assert_eq!(definitions[0].version, 3);
        assert_eq!(definitions[0].triggers[0].text, "every 2 hours");
    }

    #[test]
    fn duration_and_filename_helpers_match_upstream_rules() {
        assert_eq!(parse_duration_ms("5 minutes"), Some(300_000.0));
        assert_eq!(parse_duration_ms("300 millis"), Some(300.0));
        assert_eq!(parse_duration_ms("banana"), None);
        assert_eq!(format_duration(3_600_000.0), "1 hour");
        assert_eq!(format_duration(5_400_000.0), "1 hour 30 minutes");
        assert!(is_definition_file("release.ts"));
        assert!(is_definition_file("a-b_c.d.mts"));
        assert!(!is_definition_file(".hidden.ts"));
        assert!(!is_definition_file("sub/release.ts"));
        assert!(!is_definition_file("release.py"));
        assert!(is_code_file("no spaces.ts"));
        assert!(!is_definition_file("no spaces.ts"));
    }

    #[test]
    fn definition_file_names_match_upstream() {
        let scanned = scan("const X = \"a\"; // workflow(\"nope\", {})\n");
        assert!(
            scanned.calls.is_empty(),
            "commented calls are not registrations"
        );
        assert_eq!(
            scanned.const_strings.get("X").map(String::as_str),
            Some("a")
        );
    }
}
