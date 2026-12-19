use std::{convert::Infallible, fmt::Write, path::Path};

use axum::{
    Extension, Form, Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        Html, IntoResponse, Redirect, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::{
    auth::Principal,
    browser::{self, CaptureOptions, Recording},
    extra_forges::{self, ForgeKind, Repo},
    forge,
    more_forges,
    pty::TerminalSnapshot,
    server::{ApiError, App, validate_prompt},
    store::{RunDiff, Schedule, SearchHit, Thread},
    workspace::{self, Entry},
};

/// Localized catalog message for a server-rendered page.
fn tr(locale: &str, id: &str) -> String {
    crate::i18n::t(locale, id)
}

fn locale(app: &App, headers: &HeaderMap) -> &'static str {
    crate::settings_ui::locale_for_request(app, headers)
}

type PanelResult<T> = Result<T, ApiError>;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/pull-requests", get(pull_requests_panel))
        .route("/usage", get(usage_panel))
        .route("/search", get(search_panel))
        .route("/api/v1/search", get(search_json))
        .route("/api/v1/search/files", get(search_files_json))
        .route("/api/v1/schedules", get(all_schedules_json))
        .route(
            "/api/v1/schedules/{schedule_id}/runs",
            get(schedule_runs_json),
        )
        .route(
            "/thread/{id}/files",
            get(files_panel)
                .post(save_file_form)
                .layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/thread/{id}/file", get(file_bytes))
        .route(
            "/thread/{id}/schedules",
            get(schedules_panel).post(schedule_form),
        )
        .route(
            "/thread/{id}/schedules/{schedule_id}/stop",
            post(stop_schedule_form),
        )
        .route("/thread/{id}/git", get(git_panel).post(git_form))
        .route("/thread/{id}/runs/{run_id}/diff", get(run_diff_panel))
        .route(
            "/thread/{id}/runs/{run_id}/restore",
            post(restore_run_form),
        )
        .route("/thread/{id}/preview", get(preview_panel))
        .route("/thread/{id}/preview-content", get(preview_content))
        .route("/thread/{id}/preview/capture", post(preview_capture_form))
        .route("/thread/{id}/preview/record", post(preview_record_form))
        .route(
            "/thread/{id}/github",
            get(github_panel).post(create_pr_form),
        )
        .route(
            "/thread/{id}/source-control",
            get(source_control_panel).post(create_review_form),
        )
        .route(
            "/thread/{id}/source-control/issues",
            post(create_issue_form),
        )
        .route(
            "/thread/{id}/source-control/action",
            post(pr_action_form),
        )
        .route(
            "/thread/{id}/terminal",
            get(terminal_panel).post(terminal_form),
        )
        .route("/thread/{id}/terminal/session", post(terminal_session_form))
        .route("/thread/{id}/terminal/output", get(terminal_output))
        .route(
            "/api/v1/threads/{id}/files",
            get(files_json)
                .post(save_file_json)
                .layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route("/api/v1/threads/{id}/file", get(file_bytes))
        .route(
            "/api/v1/threads/{id}/preview/capture",
            post(preview_capture_json),
        )
        .route(
            "/api/v1/threads/{id}/preview/record",
            post(preview_record_json),
        )
        .route(
            "/api/v1/threads/{id}/schedules",
            get(schedules_json).post(schedule_json),
        )
        .route(
            "/api/v1/threads/{id}/schedules/{schedule_id}/stop",
            post(stop_schedule_json),
        )
        .route("/api/v1/threads/{id}/git", get(git_json).post(git_action))
        .route(
            "/api/v1/threads/{id}/runs/{run_id}/diff",
            get(run_diff_json),
        )
        .route(
            "/api/v1/threads/{id}/runs/{run_id}/restore",
            post(restore_run_json),
        )
        .route(
            "/api/v1/threads/{id}/github/pull-requests",
            get(pull_requests_json).post(create_pr_json),
        )
        .route("/api/v1/threads/{id}/github/issues", get(issues_json))
        .route("/api/v1/threads/{id}/forge", get(forge_info_json))
        .route(
            "/api/v1/threads/{id}/forge/pull-requests",
            get(forge_reviews_json).post(create_review_json),
        )
        .route(
            "/api/v1/threads/{id}/forge/issues",
            get(forge_issues_json).post(create_issue_json),
        )
        .route("/api/v1/threads/{id}/terminal", post(terminal_json))
        .route(
            "/api/v1/threads/{id}/terminal/session",
            get(terminal_session_get).post(terminal_session_json),
        )
        .route("/api/v1/threads/{id}/terminal/events", get(terminal_events))
}

#[derive(Deserialize)]
struct ScheduleInput {
    prompt: String,
    delay_seconds: i64,
    #[serde(default)]
    interval_seconds: i64,
}

fn add_schedule(app: &App, id: i64, form: ScheduleInput) -> PanelResult<Schedule> {
    if app.thread(id)?.archived {
        return Err(ApiError::conflict(
            "Restore the thread before scheduling a prompt",
        ));
    }
    let prompt = validate_prompt(&form.prompt)?;
    if !(0..=31_536_000).contains(&form.delay_seconds) {
        return Err(ApiError::bad(
            "Delay must be between zero seconds and one year",
        ));
    }
    let interval = match form.interval_seconds {
        0 => None,
        seconds @ 60..=31_536_000 => Some(seconds),
        _ => {
            return Err(ApiError::bad(
                "Repeating schedules require an interval from 60 seconds to one year",
            ));
        }
    };
    Ok(app
        .store
        .add_schedule(id, prompt, form.delay_seconds, interval)?)
}

fn stop_schedule(app: &App, id: i64, schedule_id: i64) -> PanelResult<()> {
    app.thread(id)?;
    if !app.store.disable_schedule(id, schedule_id)? {
        return Err(ApiError::bad("Schedule not found"));
    }
    let _ = app.updates.send(id);
    Ok(())
}

async fn schedules_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Vec<Schedule>>> {
    app.thread(id)?;
    Ok(Json(app.store.schedules(id)?))
}

async fn schedule_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<ScheduleInput>,
) -> PanelResult<Json<Schedule>> {
    Ok(Json(add_schedule(&app, id, form)?))
}

#[derive(Serialize)]
struct GlobalSchedule {
    #[serde(flatten)]
    schedule: Schedule,
    thread_title: String,
    project_id: i64,
    project_name: String,
}

async fn all_schedules_json(State(app): State<App>) -> PanelResult<Json<Vec<GlobalSchedule>>> {
    let threads = app.store.threads(false)?;
    let archived = app.store.threads(true)?;
    let projects = app.store.projects()?;
    let mut rows = Vec::new();
    for schedule in app.store.all_schedules()? {
        let Some(thread) = threads
            .iter()
            .chain(archived.iter())
            .find(|thread| thread.id == schedule.thread_id)
        else {
            continue;
        };
        let project = projects.iter().find(|project| project.id == thread.project_id);
        rows.push(GlobalSchedule {
            schedule,
            thread_title: if thread.title.trim().is_empty() {
                format!("Thread #{}", thread.id)
            } else {
                thread.title.clone()
            },
            project_id: thread.project_id,
            project_name: project.map_or_else(
                || format!("Project #{}", thread.project_id),
                |project| {
                    if project.name.trim().is_empty() {
                        project.path.clone()
                    } else {
                        project.name.clone()
                    }
                },
            ),
        });
    }
    Ok(Json(rows))
}

#[derive(Serialize)]
struct ScheduleRunRow {
    prompt_id: i64,
    /// Zero when the row predates the timestamp column: unknown, not guessed.
    dispatched_at: i64,
}

async fn schedule_runs_json(
    State(app): State<App>,
    RoutePath(schedule_id): RoutePath<i64>,
) -> PanelResult<Json<Vec<ScheduleRunRow>>> {
    let rows = app
        .store
        .schedule_runs(schedule_id)?
        .into_iter()
        .map(|(prompt_id, dispatched_at)| ScheduleRunRow {
            prompt_id,
            dispatched_at,
        })
        .collect();
    Ok(Json(rows))
}

async fn stop_schedule_json(
    State(app): State<App>,
    RoutePath((id, schedule_id)): RoutePath<(i64, i64)>,
) -> PanelResult<axum::http::StatusCode> {
    stop_schedule(&app, id, schedule_id)?;
    Ok(axum::http::StatusCode::NO_CONTENT)
}

async fn schedule_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<ScheduleInput>,
) -> PanelResult<Redirect> {
    add_schedule(&app, id, form)?;
    Ok(Redirect::to(&format!("/thread/{id}/schedules")))
}

async fn stop_schedule_form(
    State(app): State<App>,
    RoutePath((id, schedule_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Redirect> {
    stop_schedule(&app, id, schedule_id)?;
    Ok(Redirect::to(&format!("/thread/{id}/schedules")))
}

async fn schedules_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let schedules = app.store.schedules(id)?;
    let locale = locale(&app, &headers);
    let mut body = String::new();
    if !thread.archived {
        write!(
            body,
            r#"<form class="workspace-forms panel" method="post" action="/thread/{id}/schedules">
<label>{} <textarea name="prompt" rows="4" required></textarea></label>
<label>{} <input type="number" name="delay_seconds" min="0" max="31536000" value="300" required></label>
<label>{} <select name="interval_seconds"><option value="0">{}</option>
<option value="900">{}</option><option value="3600">{}</option>
<option value="86400">{}</option><option value="604800">{}</option></select></label>
<button type="submit">{}</button></form>"#,
            tr(locale, "prompt"),
            tr(locale, "local.delay_seconds"),
            tr(locale, "repeat"),
            tr(locale, "once"),
            tr(locale, "local.every_15_minutes"),
            tr(locale, "every_hour"),
            tr(locale, "every_day"),
            tr(locale, "every_week"),
            tr(locale, "local.schedule_prompt"),
        )
        .unwrap();
    }
    for schedule in schedules {
        let schedule_id = schedule.id;
        let state = if schedule.enabled {
            tr(locale, "local.scheduled")
        } else {
            tr(locale, "local.inactive")
        };
        let prompt = escape(&schedule.prompt);
        write!(
            body,
            r#"<section class="workspace-output panel"><h2>{state}</h2><pre>{prompt}</pre>"#
        )
        .unwrap();
        if schedule.enabled {
            let due = crate::i18n::format_datetime(locale, schedule.next_at);
            let next = crate::i18n::t_with(locale, "local.next_run", &[("date", &due)]);
            write!(body, "<p>{next}</p>").unwrap();
        }
        write!(
            body,
            r#"<form method="post" action="/thread/{id}/schedules/{schedule_id}/stop">
<button type="submit">{}</button></form></section>"#,
            tr(locale, "local.stop_future_runs"),
        )
        .unwrap();
    }
    Ok(Html(panel(
        locale,
        &tr(locale, "settings_scheduled_tasks"),
        &thread,
        &body,
    )))
}

#[derive(Deserialize)]
struct Search {
    #[serde(default)]
    q: String,
}

fn search(app: &App, query: &str) -> PanelResult<Vec<SearchHit>> {
    if query.len() > 256 || query.chars().any(char::is_control) {
        return Err(ApiError::bad(
            "Search text must fit on one line and contain at most 256 bytes",
        ));
    }
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    Ok(app.store.search(query.trim())?)
}

async fn search_json(
    State(app): State<App>,
    Query(query): Query<Search>,
) -> PanelResult<Json<Vec<SearchHit>>> {
    Ok(Json(search(&app, &query.q)?))
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileSearchHit {
    project_id: i64,
    project: String,
    path: String,
    line: usize,
    text: String,
    thread_id: Option<i64>,
}

async fn search_files(app: &App, query: &str) -> PanelResult<Vec<FileSearchHit>> {
    if query.len() > 256 || query.chars().any(char::is_control) {
        return Err(ApiError::bad(
            "Search text must fit on one line and contain at most 256 bytes",
        ));
    }
    if query.trim().is_empty() {
        return Ok(Vec::new());
    }
    let projects = app.store.projects()?;
    let threads = app.store.threads(false)?;
    let mut hits = Vec::new();
    for project in projects {
        if hits.len() >= 50 {
            break;
        }
        let root = Path::new(&project.path);
        if !root.is_dir() {
            continue;
        }
        let command = tokio::process::Command::new("git")
            .args([
                "grep",
                "-n",
                "-I",
                "-F",
                "--no-color",
                "--max-count=20",
                "-e",
                query.trim(),
                "--",
                ".",
            ])
            .current_dir(root)
            .kill_on_drop(true)
            .output();
        let Ok(Ok(output)) = tokio::time::timeout(std::time::Duration::from_secs(5), command).await
        else {
            continue;
        };
        if !output.status.success() && output.stdout.is_empty() {
            continue;
        }
        let thread_id = threads
            .iter()
            .find(|thread| thread.project_id == project.id)
            .map(|thread| thread.id);
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if hits.len() >= 50 {
                break;
            }
            // `path:line:text`; paths may contain colons on exotic hosts, so
            // split from the right after the first numeric field.
            let mut parts = line.splitn(3, ':');
            let (Some(path), Some(number), Some(text)) =
                (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(number) = number.parse::<usize>() else {
                continue;
            };
            hits.push(FileSearchHit {
                project_id: project.id,
                project: if project.name.trim().is_empty() {
                    project.path.clone()
                } else {
                    project.name.clone()
                },
                path: path.trim_start_matches("./").to_string(),
                line: number,
                text: text.chars().take(240).collect(),
                thread_id,
            });
        }
    }
    Ok(hits)
}

async fn search_files_json(
    State(app): State<App>,
    Query(query): Query<Search>,
) -> PanelResult<Json<Vec<FileSearchHit>>> {
    Ok(Json(search_files(&app, &query.q).await?))
}

async fn search_panel(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<Search>,
) -> PanelResult<Html<String>> {
    let matches = search(&app, &query.q)?;
    let file_matches = search_files(&app, &query.q).await?;
    let locale = locale(&app, &headers);
    let value = escape(&query.q);
    let mut body = format!(
        r#"<nav aria-label="Navigation"><a href="/">{}</a></nav><h1>{}</h1>
<form class="panel workspace-forms" method="get" action="/search">
<label for="q">{}</label>
<input type="search" id="q" name="q" maxlength="256" value="{value}" required>
<button type="submit">{}</button></form>"#,
        tr(locale, "threads"),
        tr(locale, "search"),
        tr(locale, "local.search_thread_titles"),
        tr(locale, "search"),
    );
    if !query.q.trim().is_empty() && matches.is_empty() && file_matches.is_empty() {
        write!(body, "<p>{}</p>", tr(locale, "local.no_matching_titles")).unwrap();
    }
    for result in matches {
        let href = match result.message_id {
            Some(message) => format!("/transcript/{}#message-{message}", result.thread_id),
            None => format!("/?thread={}", result.thread_id),
        };
        let title = escape(&result.title);
        let project = escape(&result.project);
        let archived = if result.archived {
            format!(" · {}", tr(locale, "archived"))
        } else {
            String::new()
        };
        let excerpt = escape(&result.excerpt);
        write!(
            body,
            r#"<article class="panel workspace-output"><h2><a href="{href}">{title}</a></h2>
<p>{project}{archived}</p><p>{excerpt}</p></article>"#
        )
        .unwrap();
    }
    if !file_matches.is_empty() {
        body.push_str("<h2>File contents</h2>");
        for hit in file_matches {
            let project = escape(&hit.project);
            let path = escape(&hit.path);
            let text = escape(&hit.text);
            let open = hit.thread_id.map_or_else(
                || format!("/?project={}", hit.project_id),
                |thread_id| {
                    escape(&path_url(
                        &format!("/thread/{thread_id}/files"),
                        &hit.path,
                        Some(true),
                    ))
                },
            );
            write!(
                body,
                r#"<article class="panel workspace-output"><h2><a href="{open}">{path}:{line}</a></h2>
<p>{project}</p><p><code>{text}</code></p></article>"#,
                line = hit.line
            )
            .unwrap();
        }
    }
    Ok(Html(document_localized(locale, &tr(locale, "search"), &body)))
}

#[derive(Deserialize)]
struct FileSelection {
    #[serde(default)]
    path: String,
    #[serde(default)]
    file: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
enum FileContent {
    Directory { entries: Vec<Entry> },
    File { text: String, revision: String },
}

async fn file_content(thread: &Thread, selection: &FileSelection) -> PanelResult<FileContent> {
    let cwd = Path::new(&thread.cwd);
    if selection.file {
        let text = workspace::read(cwd, &selection.path)
            .await
            .map_err(ApiError::operation)?;
        Ok(FileContent::File {
            revision: workspace::revision(&text),
            text,
        })
    } else {
        let entries = workspace::list(cwd, &selection.path)
            .await
            .map_err(ApiError::operation)?;
        Ok(FileContent::Directory { entries })
    }
}

async fn files_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(selection): Query<FileSelection>,
) -> PanelResult<Json<FileContent>> {
    Ok(Json(file_content(&app.thread(id)?, &selection).await?))
}

#[derive(Deserialize)]
struct FileSave {
    path: String,
    text: String,
    revision: String,
}

async fn save_file(app: &App, id: i64, form: FileSave, from_form: bool) -> PanelResult<String> {
    let _write = app.file_writes.lock().await;
    let thread = app.thread(id)?;
    if thread.archived {
        return Err(ApiError::conflict(
            "Restore the thread before editing files",
        ));
    }
    if !workspace::save(
        Path::new(&thread.cwd),
        &form.path,
        form.text,
        form.revision,
        from_form,
    )
    .await
    .map_err(ApiError::operation)?
    {
        return Err(ApiError::conflict(
            "The file changed after it was opened. Reload it before editing again.",
        ));
    }
    Ok(form.path)
}

async fn save_file_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<FileSave>,
) -> Response {
    let path = form.path.clone();
    let href = file_url(id, &path, true);
    let draft = form.text.clone();
    match save_file(&app, id, form, true).await {
        Ok(_) => Redirect::to(&href).into_response(),
        Err(error) => {
            let locale = locale(&app, &headers);
            let reason = escape(error.message());
            let back = escape(&href);
            let draft = escape(&draft);
            let content = document_localized(
                locale,
                &tr(locale, "local.file_save_failed"),
                &format!(
                    r#"<h1>{}</h1>
<p role="alert">{reason}</p><p><a href="{back}">{}</a></p>
<label for="unsaved-draft">{}</label>
<textarea id="unsaved-draft" rows="16" readonly>
{draft}</textarea>"#,
                    tr(locale, "local.file_save_failed"),
                    tr(locale, "local.reload_file"),
                    tr(locale, "local.unsaved_draft"),
                ),
            );
            (error.status(), Html(content)).into_response()
        }
    }
}

async fn save_file_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<FileSave>,
) -> PanelResult<Json<FileContent>> {
    let path = save_file(&app, id, form, false).await?;
    Ok(Json(
        file_content(&app.thread(id)?, &FileSelection { path, file: true }).await?,
    ))
}

async fn files_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Query(selection): Query<FileSelection>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    let mut body = String::new();
    let path = if selection.path.is_empty() {
        "."
    } else {
        &selection.path
    };
    let parent = path
        .trim_end_matches('/')
        .rsplit_once('/')
        .map_or("", |(parent, _)| parent);
    let up = file_link(id, parent, false);
    write!(body, "<p><code>{}</code></p>", escape(path)).unwrap();
    if path != "." {
        write!(
            body,
            r#"<p><a href="{up}">{}</a></p>"#,
            tr(locale, "parent_folder")
        )
        .unwrap();
    }
    if selection.file
        && let Some(preview) = media_preview_html(id, &selection.path)
    {
        body.push_str(&preview);
        return Ok(Html(panel(
            locale,
            &tr(locale, "files"),
            &thread,
            &body,
        )));
    }
    match file_content(&thread, &selection).await {
        Ok(FileContent::Directory { entries }) if entries.is_empty() => {
            write!(body, "<p>{}</p>", tr(locale, "folder_empty")).unwrap();
        }
        Ok(FileContent::Directory { entries }) => {
            body.push_str(r#"<ul class="workspace-files">"#);
            for entry in entries {
                let link = file_link(id, &entry.path, !entry.directory);
                let suffix = if entry.directory { "/" } else { "" };
                write!(
                    body,
                    r#"<li><a href="{link}">{}{suffix}</a></li>"#,
                    escape(&entry.name)
                )
                .unwrap();
            }
            body.push_str("</ul>");
        }
        Ok(FileContent::File { text, revision }) => {
            pre(&mut body, locale, &tr(locale, "file_contents"), &text);
            if html_file(path) {
                let href = escape(&path_url(&format!("/thread/{id}/preview"), path, None));
                write!(
                    body,
                    r#"<p><a href="{href}">{}</a></p>"#,
                    tr(locale, "local.preview_html")
                )
                .unwrap();
            }
            if !thread.archived {
                let path = escape(path);
                let text = escape(&text);
                write!(body, r#"<details class="workspace-forms panel"><summary>{}</summary>
<form method="post" action="/thread/{id}/files" class="workspace-forms">
<input type="hidden" name="path" value="{path}"><input type="hidden" name="revision" value="{revision}">
<label for="file-text">{}</label><textarea id="file-text" name="text" rows="16" spellcheck="false">
{text}</textarea><button type="submit">{}</button></form></details>"#
                    , tr(locale, "local.edit_file")
                    , tr(locale, "file_contents")
                    , tr(locale, "save_file")).unwrap();
            }
        }
        Err(error) => write!(body, "<p role=\"alert\">{}</p>", escape(error.message())).unwrap(),
    }
    Ok(Html(panel(locale, &tr(locale, "files"), &thread, &body)))
}

/// Raw bytes for a previewable workspace file (PDF, image, audio, video).
/// The path is resolved inside the thread's checkout, the size is capped,
/// and the browser is told not to sniff a different type.
async fn file_bytes(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(selection): Query<FileSelection>,
) -> PanelResult<Response> {
    const MAX_MEDIA_BYTES: u64 = 64 * 1024 * 1024;
    let thread = app.thread(id)?;
    let mime = media_mime(&selection.path)
        .or_else(|| archive_mime(&selection.path))
        .ok_or_else(|| ApiError::bad("That file type is not previewable"))?;
    let path = workspace::resolve_existing_within(Path::new(&thread.cwd), &selection.path)
        .await
        .map_err(ApiError::operation)?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| ApiError::operation(anyhow::Error::from(error)))?;
    if !metadata.is_file() {
        return Err(ApiError::bad("Only files can be previewed"));
    }
    if metadata.len() > MAX_MEDIA_BYTES {
        return Err(ApiError::bad("File is too large to preview (limit 64 MiB)"));
    }
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| ApiError::operation(anyhow::Error::from(error)))?;
    Ok((
        [
            (header::CONTENT_TYPE, mime),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        bytes,
    )
        .into_response())
}

/// Archive/book bytes the JSON API serves for client-side preview (the
/// mobile browser lists ZIPs and reads EPUBs locally). Deliberately not
/// part of `media_mime`: the web workspace preview has no archive surface,
/// so those kinds keep their text-editor path there.
fn archive_mime(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    Some(match extension.as_str() {
        "zip" => "application/zip",
        "epub" => "application/epub+zip",
        _ => return None,
    })
}

fn media_mime(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())?
        .to_ascii_lowercase();
    Some(match extension.as_str() {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => return None,
    })
}

fn media_preview_html(id: i64, path: &str) -> Option<String> {
    let mime = media_mime(path)?;
    let src = escape(&path_url(&format!("/thread/{id}/file"), path, None));
    let alt = escape(path);
    Some(if mime.starts_with("image/") {
        format!(r#"<figure class="workspace-preview"><img class="workspace-media" src="{src}" alt="{alt}"><figcaption><code>{alt}</code></figcaption></figure>"#)
    } else if mime.starts_with("audio/") {
        format!(r#"<figure class="workspace-preview"><audio controls src="{src}"></audio><figcaption><code>{alt}</code></figcaption></figure>"#)
    } else if mime.starts_with("video/") {
        format!(r#"<figure class="workspace-preview"><video controls src="{src}"></video><figcaption><code>{alt}</code></figcaption></figure>"#)
    } else {
        format!(r#"<iframe class="workspace-media workspace-pdf" src="{src}" title="{alt}"></iframe>"#)
    })
}

fn file_link(id: i64, path: &str, file: bool) -> String {
    escape(&file_url(id, path, file))
}

fn file_url(id: i64, path: &str, file: bool) -> String {
    path_url(&format!("/thread/{id}/files"), path, Some(file))
}

fn path_url(route: &str, path: &str, file: Option<bool>) -> String {
    let mut url = reqwest::Url::parse("http://localhost").expect("Static URL is valid");
    url.set_path(route);
    url.query_pairs_mut().append_pair("path", path);
    if let Some(file) = file {
        url.query_pairs_mut()
            .append_pair("file", if file { "true" } else { "false" });
    }
    format!("{}?{}", url.path(), url.query().unwrap_or_default())
}

fn html_file(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
        })
}

#[derive(Deserialize)]
struct PreviewSelection {
    #[serde(default)]
    path: String,
    tab: Option<String>,
    #[serde(default)]
    embed: bool,
}

async fn preview_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Query(selection): Query<PreviewSelection>,
) -> PanelResult<Response> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    if selection.path.is_empty() {
        let list = app.previews.list(id);
        let sessions = list["sessions"].as_array().expect("preview session array");
        let selected = match selection.tab.as_deref() {
            Some(tab) => sessions.iter().find(|snapshot| snapshot["tabId"] == tab),
            None => sessions
                .iter()
                .find(|snapshot| snapshot["runtime"] == "server"),
        };
        let tab = selected
            .and_then(|snapshot| snapshot["tabId"].as_str())
            .unwrap_or("");
        let url = selected
            .and_then(|snapshot| snapshot["navStatus"]["url"].as_str())
            .unwrap_or("");
        let embed = if selection.embed {
            "&amp;embed=true"
        } else {
            ""
        };
        let search_engine = crate::settings_ui::choice_cookie(
            &headers,
            crate::settings_ui::BROWSER_SEARCH_ENGINE_COOKIE,
            &[
                "duckduckgo",
                "google",
                "bing",
                "brave",
                "kagi",
                "ecosia",
                "custom",
            ],
            "duckduckgo",
        );
        let custom_search_url = crate::settings_ui::text_cookie(
            &headers,
            crate::settings_ui::BROWSER_CUSTOM_SEARCH_URL_COOKIE,
            2048,
        );
        let mut body = format!(
            r#"<section class="live-browser" data-browser="{id}" data-tab="{}" data-search-engine="{search_engine}" data-custom-search-url="{}">
<div class="browser-tab-bar"><a class="btn" href="?tab=new{embed}" aria-label="{}" title="{}">{}</a>"#,
            escape(tab),
            escape(&custom_search_url),
            tr(locale, "new_tab"),
            tr(locale, "new_tab"),
            crate::web::symbol("plus")
        );
        for snapshot in sessions
            .iter()
            .filter(|snapshot| snapshot["runtime"] == "server")
        {
            let session = snapshot["tabId"].as_str().unwrap_or("");
            let title = ["title", "url"]
                .into_iter()
                .filter_map(|field| snapshot["navStatus"][field].as_str())
                .find(|title| !title.is_empty())
                .unwrap_or("New tab");
            let current = if session == tab {
                r#" aria-current="page""#
            } else {
                ""
            };
            write!(
                body,
                r#"<a class="btn browser-tab" href="?tab={}{embed}"{current}>{}</a>"#,
                escape(session),
                escape(title)
            )
            .unwrap();
        }
        body.push_str(r#"</div><div class="browser-toolbar">"#);
        for (command, label_id, icon) in [
            ("back", "go_back", "left"),
            ("forward", "go_forward", "right"),
            ("reload", "reload", "refresh"),
        ] {
            let label = tr(locale, label_id);
            write!(body, r#"<button class="icon-control" type="button" data-browser-command="{command}" aria-label="{label}" title="{label}" disabled>{}</button>"#,
                crate::web::symbol(icon)).unwrap();
        }
        write!(body, r#"<form data-browser-address><input name="url" type="text" aria-label="{}" placeholder="{}" value="{}" required maxlength="2048">
<button class="visually-hidden" type="submit">Go</button></form>"#, tr(locale, "local.browser_address"), tr(locale, "search_or_enter_url"), escape(url)).unwrap();
        if selected.is_some() {
            write!(body, r#"<select data-browser-size aria-label="{}"><option value="">Fill</option><option>390x844</option><option>768x1024</option><option>1440x900</option></select>
<button class="btn" type="button" data-browser-command="copySelection" title="Copy the browser's current selection to this device">Copy selection</button>
<button class="btn" type="button" data-browser-command="takeControl" hidden>{}</button>
<button class="icon-control" type="button" data-browser-command="close" aria-label="{}" title="{}">{}</button>"#,
                tr(locale, "local.viewport_size"), tr(locale, "take_control"), tr(locale, "close_tab"), tr(locale, "close_tab"), crate::web::symbol("close")).unwrap();
        }
        body.push_str(r#"</div><p class="browser-status" data-browser-status role="status"></p>"#);
        if selected.is_some() {
            body.push_str(r#"<div class="browser-canvas"><img data-browser-frame hidden alt="Interactive browser" tabindex="0" draggable="false"></div>"#);
        } else {
            let servers = crate::local_servers::scan(&app, Some(id)).await;
            let refresh_label = format!(
                "{} {}",
                tr(locale, "refresh"),
                tr(locale, "local_servers")
            );
            write!(body, r#"<section class="preview-local-servers"><header><h2>{}{}</h2>
<a class="icon-control" href="?tab=new{embed}" aria-label="{refresh_label}" title="{refresh_label}">{}</a>
</header>"#,
                crate::web::symbol("globe"), tr(locale, "local_servers"), crate::web::symbol("refresh")).unwrap();
            if servers.is_empty() {
                let message = if cfg!(target_os = "linux") {
                    "Run a development server in this task’s terminal to see its address here."
                } else {
                    "Local server discovery is unavailable on this environment."
                };
                write!(body, "<p>{message}</p>").unwrap();
            } else {
                body.push_str(r#"<ul aria-label="Local server addresses">"#);
                for server in servers {
                    write!(
                    body,
                        r#"<li><button type="button" class="local-server-choice" data-browser-url="{}">{}<span><strong>{}</strong><small>{}</small></span></button></li>"#,
                    escape(&server.url),
                        crate::web::symbol("panel"),
                        escape(server.process_name.as_deref().unwrap_or("Server")),
                    escape(&server.url),
                )
                .unwrap();
                }
                body.push_str("</ul><p>Select a live local server to open it in this browser tab.</p>");
            }
            write!(
                body,
                r#"<a class="btn" href="/thread/{id}/terminal">{}</a></section>"#,
                tr(locale, "open_terminal")
            )
            .unwrap();
        }
        body.push_str(r#"</section><script src="/workbench-browser.js" defer></script>"#);
        let html = if selection.embed {
            document_localized(locale, &tr(locale, "browser"), &body).replacen(
                "class=\"workspace-panel\"",
                "class=\"browser-embedded\"",
                1,
            )
        } else {
            panel(locale, &tr(locale, "browser"), &thread, &body)
        };
        let appearance = crate::settings_ui::theme_from_headers(&headers).as_str();
        let html = html.replacen(
            &format!("<html lang=\"{locale}\">"),
            &format!("<html lang=\"{locale}\" data-appearance-mode=\"{appearance}\">"),
            1,
        );
        return Ok(([(header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; connect-src 'self'; img-src blob:; frame-ancestors 'self'; form-action 'self'; base-uri 'none'",
        )], Html(html)).into_response());
    }
    if !html_file(&selection.path) {
        return Err(ApiError::bad("Select an HTML file inside this workspace"));
    }
    let url = escape(&path_url(
        &format!("/thread/{id}/preview-content"),
        &selection.path,
        None,
    ));
    let name = escape(&selection.path);
    let body = format!(
        r#"<p>{name}</p>
<iframe class="preview-frame" src="{url}" title="{name}" sandbox="allow-scripts"></iframe>
<details class="settings-details"><summary>Capture preview</summary>
<form class="workspace-forms" method="post" action="/thread/{id}/preview/capture">
<input type="hidden" name="path" value="{name}">
<label>Width <input name="width" type="number" min="1" max="4096" value="1280" required></label>
<label>Height <input name="height" type="number" min="1" max="4096" value="720" required></label>
<button class="btn" type="submit">Download PNG</button>
<label>Recording length in milliseconds <input name="duration_ms" type="number" min="1" max="10000" value="2000" required></label>
<button class="btn" type="submit" formaction="/thread/{id}/preview/record">Download recording</button>
</form></details>"#
    );
    Ok(Html(panel(locale, &tr(locale, "local.html_preview"), &thread, &body)).into_response())
}

#[derive(Deserialize)]
struct PreviewCapture {
    path: String,
    width: Option<u32>,
    height: Option<u32>,
    delay_ms: Option<u32>,
    duration_ms: Option<u32>,
}

async fn capture_preview(
    app: App,
    id: i64,
    form: PreviewCapture,
    record: bool,
) -> PanelResult<Response> {
    let thread = app.thread(id)?;
    if !html_file(&form.path) {
        return Err(ApiError::bad("Select an HTML file inside this workspace"));
    }
    let _slot = app
        .capture_slots
        .try_acquire()
        .map_err(|_| ApiError::conflict("Preview capture is busy"))?;
    let defaults = CaptureOptions::default();
    let options = CaptureOptions {
        width: form.width.unwrap_or(defaults.width),
        height: form.height.unwrap_or(defaults.height),
        delay_ms: form.delay_ms.unwrap_or(defaults.delay_ms),
    };
    let html = workspace::read(Path::new(&thread.cwd), &form.path)
        .await
        .map_err(ApiError::operation)?;
    if record {
        let deadline = tokio::time::Duration::from_secs(60);
        let recording = tokio::time::timeout(
            deadline,
            browser::record(&html, options, form.duration_ms.unwrap_or(2000)),
        )
        .await
        .map_err(|_| ApiError::conflict("Preview recording timed out"))?
        .map_err(ApiError::operation)?;
        Ok((
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CONTENT_DISPOSITION, "attachment; filename=\"workbench-recording.html\""),
                (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'"),
            ],
            render_recording(&recording),
        ).into_response())
    } else {
        let image = browser::screenshot(&html, options)
            .await
            .map_err(ApiError::operation)?;
        Ok((
            [
                (header::CONTENT_TYPE, "image/png"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"workbench-preview.png\"",
                ),
            ],
            image,
        )
            .into_response())
    }
}

async fn preview_capture_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<PreviewCapture>,
) -> PanelResult<Response> {
    capture_preview(app, id, form, false).await
}

async fn preview_record_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<PreviewCapture>,
) -> PanelResult<Response> {
    capture_preview(app, id, form, true).await
}

async fn preview_capture_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<PreviewCapture>,
) -> PanelResult<Response> {
    capture_preview(app, id, form, false).await
}

async fn preview_record_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<PreviewCapture>,
) -> PanelResult<Response> {
    capture_preview(app, id, form, true).await
}

fn render_recording(recording: &Recording) -> String {
    let mut html = String::with_capacity(recording.total_png_bytes() * 4 / 3 + 4096);
    let width = recording.width;
    let height = recording.height;
    let duration = recording.duration_ms;
    let format = recording.format.as_str();
    let total_frames = recording.frame_count();
    write!(
        html,
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Gravel preview recording</title><style>
body{{margin:1rem;background:#161616;color:#fff;font:1rem system-ui}}
.stage{{width:min(100%,{width}px);aspect-ratio:{width}/{height};overflow:hidden}}
.track{{animation:playback {duration}ms step-end infinite}}
img{{display:block;width:100%;height:auto}}
@media(prefers-reduced-motion:reduce){{.track{{animation:none}}}}
@keyframes playback {{ "#
    )
    .unwrap();
    for (index, frame) in recording.frames.iter().enumerate() {
        let position = 100.0 * f64::from(frame.timestamp_ms) / f64::from(duration);
        let offset = 100.0 * index as f64 / total_frames as f64;
        write!(
            html,
            "{position:.8}%{{transform:translateY(-{offset:.8}%);}}"
        )
        .unwrap();
    }
    let last = 100.0 * total_frames.saturating_sub(1) as f64 / total_frames as f64;
    write!(html, r#"100%{{transform:translateY(-{last:.8}%);}}
}}</style></head><body><main><h1>Preview recording</h1>
<div class="stage" role="img" aria-label="A recording of the workspace preview" data-format="{format}"><div class="track">"#).unwrap();
    for frame in &recording.frames {
        html.push_str(r#"<img alt="" src="data:image/png;base64,"#);
        STANDARD.encode_string(&frame.png, &mut html);
        html.push_str("\">");
    }
    html.push_str("</div></div></main></body></html>");
    html
}

async fn preview_content(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(selection): Query<FileSelection>,
) -> PanelResult<impl IntoResponse> {
    let thread = app.thread(id)?;
    if !html_file(&selection.path) {
        return Err(ApiError::bad("Select an HTML file inside this workspace"));
    }
    let content = workspace::read(Path::new(&thread.cwd), &selection.path)
        .await
        .map_err(ApiError::operation)?;
    Ok((
        [(
            header::CONTENT_SECURITY_POLICY,
            "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; frame-ancestors 'self'; form-action 'none'; base-uri 'none'",
        )],
        Html(content),
    ))
}

#[derive(Serialize)]
struct GitView {
    status: String,
    diff: String,
    log: String,
}

fn diff_ignore_whitespace(headers: &HeaderMap) -> bool {
    // Upstream default is to ignore whitespace; the settings cookie
    // value "0" is the only opt-out.
    crate::settings_ui::cookie_value(headers, crate::settings_ui::DIFF_IGNORE_WS_COOKIE)
        .is_none_or(|value| value != "0")
}

async fn git_view(thread: &Thread, ignore_whitespace: bool) -> PanelResult<GitView> {
    let cwd = Path::new(&thread.cwd);
    let (status, diff, log) = tokio::join!(
        workspace::status(cwd),
        workspace::diff_opts(cwd, ignore_whitespace),
        workspace::log(cwd, 20)
    );
    Ok(GitView {
        status: status.map_err(ApiError::operation)?,
        diff: diff.map_err(ApiError::operation)?,
        log: log.unwrap_or_default(),
    })
}

async fn git_json(
    State(app): State<App>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<GitView>> {
    Ok(Json(git_view(&app.thread(id)?, diff_ignore_whitespace(&headers)).await?))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GitOperation {
    Stage,
    Unstage,
    Commit,
    Push,
    Switch,
    Branches,
}

#[derive(Deserialize)]
struct GitAction {
    operation: GitOperation,
    #[serde(default)]
    value: String,
}

#[derive(Serialize)]
struct Output {
    output: String,
}

async fn run_git(thread: &Thread, action: GitAction) -> PanelResult<Output> {
    if thread.archived || thread.status == "running" {
        return Err(ApiError::conflict(
            "Git actions require an active thread with no run in progress",
        ));
    }
    let cwd = Path::new(&thread.cwd);
    let output = match action.operation {
        GitOperation::Stage => workspace::stage(cwd, &action.value).await,
        GitOperation::Unstage => workspace::unstage(cwd, &action.value).await,
        GitOperation::Commit => workspace::commit(cwd, &action.value).await,
        GitOperation::Push => workspace::push(cwd).await,
        GitOperation::Switch => workspace::switch_branch(cwd, &action.value).await,
        GitOperation::Branches => workspace::branches(cwd).await,
    }
    .map_err(ApiError::operation)?;
    Ok(Output { output })
}

async fn git_action(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(action): Json<GitAction>,
) -> PanelResult<Json<Output>> {
    Ok(Json(run_git(&app.thread(id)?, action).await?))
}

async fn git_panel(
    State(app): State<App>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Html<String>> {
    let locale = locale(&app, &headers);
    Ok(Html(
        render_git(
            &app,
            &app.thread(id)?,
            None,
            diff_ignore_whitespace(&headers),
            &crate::settings_ui::diff_prefs_from_headers(&headers),
            locale,
        )
        .await,
    ))
}

async fn git_form(
    State(app): State<App>,
    headers: HeaderMap,
    RoutePath(id): RoutePath<i64>,
    Form(action): Form<GitAction>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let result = run_git(&thread, action).await;
    let locale = locale(&app, &headers);
    Ok(Html(
        render_git(
            &app,
            &thread,
            Some(result),
            diff_ignore_whitespace(&headers),
            &crate::settings_ui::diff_prefs_from_headers(&headers),
            locale,
        )
        .await,
    ))
}

async fn render_git(
    app: &App,
    thread: &Thread,
    result: Option<PanelResult<Output>>,
    ignore_whitespace: bool,
    prefs: &crate::settings_ui::DiffPrefs,
    locale: &str,
) -> String {
    let id = thread.id;
    let mut body = String::new();
    output(&mut body, result, locale);
    match git_view(thread, ignore_whitespace).await {
        Ok(view) => {
            pre(&mut body, locale, &tr(locale, "local.working_tree"), &view.status);
            if !thread.archived && thread.status != "running" {
                write!(
                    body,
                    r#"
<section class="panel workspace-forms">
    <h2>{}</h2>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="stage">
        <label>Path <input name="value" placeholder="src/lib.rs" required></label>
        <button type="submit">{}</button>
    </form>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="commit">
        <label>{} <input name="value" required></label>
        <button type="submit">{}</button>
    </form>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="push">
        <button type="submit">{}</button>
    </form>
</section>"#,
                    tr(locale, "changes"),
                    tr(locale, "local.stage_path"),
                    tr(locale, "commit_message"),
                    tr(locale, "local.commit_staged_changes"),
                    tr(locale, "local.push_branch"),
                )
                .unwrap();
            }
            body.push_str(&format!(
                "<section class=\"panel workspace-output\"><h2>{}</h2>{}</section>",
                tr(locale, "diff"),
                render_diff_html(&view.diff, prefs)
            ));
            pre(&mut body, locale, &tr(locale, "local.recent_commits"), &view.log);
        }
        Err(error) => {
            write!(body, "<p role=\"alert\">{}</p>", escape(error.message())).unwrap();
        }
    }
    if let Ok(snapshot) = app.snapshot(id)
        && !snapshot.runs.is_empty()
    {
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{}</h2><ul>"#,
            tr(locale, "local.run_changes")
        )
        .unwrap();
        for run in snapshot.runs.iter().rev().take(20) {
            let run_id = run.id;
            let status = escape(&run.status);
            write!(
                body,
                r#"<li><a href="/thread/{id}/runs/{run_id}/diff">Run {run_id}</a> ({status})</li>"#
            )
            .unwrap();
        }
        body.push_str("</ul></section>");
    }
    panel(locale, &tr(locale, "git"), thread, &body)
}

fn run_diff(app: &App, id: i64, run_id: i64) -> PanelResult<RunDiff> {
    app.store
        .run_diff(id, run_id)?
        .ok_or_else(|| ApiError::missing("Run not found"))
}

async fn run_diff_panel(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    let diff = run_diff(&app, id, run_id)?;
    let mut body = format!("<p>Run {run_id}</p>");
    if diff.before.is_some() || diff.after.is_some() {
        body.push_str(&format!(
            "<section class=\"panel workspace-output\"><h2>{}</h2>{}</section>",
            tr(locale, "local.working_tree_before_run"),
            render_diff_html(
                diff.before
                    .as_deref()
                    .unwrap_or(&tr(locale, "unavailable")),
                &crate::settings_ui::diff_prefs_from_headers(&headers),
            )
        ));
        body.push_str(&format!(
            "<section class=\"panel workspace-output\"><h2>{}</h2>{}</section>",
            tr(locale, "local.working_tree_after_run"),
            render_diff_html(
                diff.after.as_deref().unwrap_or(&tr(locale, "unavailable")),
                &crate::settings_ui::diff_prefs_from_headers(&headers),
            )
        ));
    } else {
        body.push_str("<p>Working tree snapshots are unavailable for this run.</p>");
    }
    if diff.after.is_some() && thread.status != "running" && !thread.archived {
        write!(
            body,
            r#"<form method="post" action="/thread/{id}/runs/{run_id}/restore" class="workspace-forms"><button class="btn" type="submit">Restore workspace to before this run</button></form>
<p class="form-hint">This reverses the run's working-tree diff. It is refused if the tree changed after the run.</p>"#
        )
        .unwrap();
    }
    Ok(Html(panel(
        locale,
        &tr(locale, "local.run_changes"),
        &thread,
        &body,
    )))
}

async fn run_diff_json(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Json<RunDiff>> {
    Ok(Json(run_diff(&app, id, run_id)?))
}

async fn restore_run(app: &App, id: i64, run_id: i64) -> PanelResult<()> {
    let thread = app.thread(id)?;
    if thread.status == "running" {
        return Err(ApiError::conflict(
            "Wait for the run to finish before restoring a checkpoint",
        ));
    }
    if thread.archived {
        return Err(ApiError::conflict(
            "Restore this thread before restoring a checkpoint",
        ));
    }
    let recorded = run_diff(app, id, run_id)?;
    let after = recorded
        .after
        .as_deref()
        .ok_or_else(|| ApiError::conflict("This run has no recorded working-tree diff"))?;
    let current = workspace::diff(Path::new(&thread.cwd))
        .await
        .map_err(ApiError::operation)?;
    if current.trim_end() != after.trim_end() {
        return Err(ApiError::conflict(
            "The working tree changed after this run; restoring would overwrite newer work",
        ));
    }
    workspace::restore_diff(Path::new(&thread.cwd), after)
        .await
        .map_err(ApiError::operation)?;
    let _ = app.updates.send(id);
    Ok(())
}

async fn restore_run_form(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Response> {
    restore_run(&app, id, run_id).await?;
    Ok(Redirect::to(&format!("/thread/{id}/runs/{run_id}/diff")).into_response())
}

async fn restore_run_json(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Json<serde_json::Value>> {
    restore_run(&app, id, run_id).await?;
    Ok(Json(serde_json::json!({ "restored": true, "runId": run_id })))
}

#[derive(Deserialize)]
struct Command {
    command: String,
}

async fn run_terminal(thread: &Thread, form: Command) -> PanelResult<Output> {
    if thread.archived {
        return Err(ApiError::conflict(
            "Restore this thread before using the terminal",
        ));
    }
    if form.command.is_empty() || form.command.len() > 16_384 || form.command.contains('\0') {
        return Err(ApiError::bad(
            "Command must contain 1 to 16,384 bytes of text",
        ));
    }
    let output = workspace::terminal(Path::new(&thread.cwd), &form.command)
        .await
        .map_err(ApiError::operation)?;
    Ok(Output { output })
}

async fn terminal_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<Command>,
) -> PanelResult<Json<Output>> {
    Ok(Json(run_terminal(&app.thread(id)?, form).await?))
}

async fn terminal_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    let locale = locale(&app, &headers);
    Ok(Html(render_terminal(
        &app.thread(id)?,
        app.terminals.snapshot(id).await,
        None,
        locale,
    )))
}

async fn terminal_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<Command>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let result = run_terminal(&thread, form).await;
    let locale = locale(&app, &headers);
    Ok(Html(render_terminal(
        &thread,
        app.terminals.snapshot(id).await,
        Some(result),
        locale,
    )))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TerminalOperation {
    Open,
    Input,
    Interrupt,
    Resize,
    Close,
}

#[derive(Deserialize)]
struct TerminalAction {
    operation: TerminalOperation,
    input: Option<String>,
    /// Keystrokes from the terminal surface go byte for byte; only the
    /// command box wants the trailing newline.
    raw: Option<bool>,
    rows: Option<u16>,
    columns: Option<u16>,
    /// Which of the thread's terminals (the PTY manager keys sessions by
    /// `(thread_id, terminal_id)`); absent/blank means the default one,
    /// which is what the web panel has always used.
    terminal_id: Option<String>,
}

/// Resolve the optional client-supplied terminal id against the PTY
/// manager's own rules (trimmed, non-empty once defaulted, ≤128 chars).
fn terminal_target(raw: Option<&str>) -> PanelResult<String> {
    match raw {
        Some(value) if !value.trim().is_empty() => {
            crate::pty::normalize_terminal_id(value).map_err(|error| ApiError::bad(error.to_string()))
        }
        _ => Ok(crate::pty::DEFAULT_TERMINAL_ID.to_string()),
    }
}

#[derive(Deserialize)]
struct TerminalSessionQuery {
    terminal_id: Option<String>,
    /// `?list=1` answers with every terminal snapshot for the thread.
    list: Option<String>,
}

async fn interactive_terminal(app: &App, thread: &Thread, form: TerminalAction) -> PanelResult<()> {
    let id = thread.id;
    if thread.archived && !matches!(form.operation, TerminalOperation::Close) {
        return Err(ApiError::conflict(
            "Restore this thread before using the terminal",
        ));
    }
    let terminal = &app.terminals;
    let target = terminal_target(form.terminal_id.as_deref())?;
    match form.operation {
        TerminalOperation::Open => {
            terminal
                .open_terminal(id, &target, thread.cwd.clone().into(), &[])
                .await
        }
        TerminalOperation::Input => {
            let mut input = form.input.unwrap_or_default();
            if input.len() > 16_384 || input.contains('\0') {
                return Err(ApiError::bad(
                    "Terminal input must contain at most 16,384 bytes of text",
                ));
            }
            if !input.ends_with('\n') && !form.raw.unwrap_or(false) {
                input.push('\n');
            }
            terminal
                .write_terminal(id, &target, input.into_bytes())
                .await
        }
        TerminalOperation::Interrupt => terminal.write_terminal(id, &target, vec![3]).await,
        TerminalOperation::Resize => {
            let rows = form
                .rows
                .filter(|rows| (1..=500).contains(rows))
                .ok_or_else(|| ApiError::bad("Rows must be between 1 and 500"))?;
            let columns = form
                .columns
                .filter(|columns| (1..=500).contains(columns))
                .ok_or_else(|| ApiError::bad("Columns must be between 1 and 500"))?;
            terminal.resize_terminal(id, &target, rows, columns).await
        }
        TerminalOperation::Close => terminal.close_terminal(id, Some(&target), false).await,
    }
    .map_err(ApiError::operation)
}

async fn terminal_session_get(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(query): Query<TerminalSessionQuery>,
) -> PanelResult<Json<serde_json::Value>> {
    app.thread(id)?;
    if query.list.is_some() {
        let snapshots: Vec<TerminalSnapshot> = app
            .terminals
            .session_snapshots()
            .await
            .into_iter()
            .filter(|snapshot| snapshot.thread_id == id)
            .collect();
        return Ok(Json(serde_json::to_value(snapshots).map_err(|error| {
            ApiError::bad(format!("Could not serialize terminal sessions: {error}"))
        })?));
    }
    let target = terminal_target(query.terminal_id.as_deref())?;
    let snapshot = app.terminals.snapshot_terminal(id, &target).await;
    Ok(Json(serde_json::to_value(snapshot).map_err(|error| {
        ApiError::bad(format!("Could not serialize terminal session: {error}"))
    })?))
}

async fn terminal_session_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<TerminalAction>,
) -> PanelResult<Json<Option<TerminalSnapshot>>> {
    let target = terminal_target(form.terminal_id.as_deref())?;
    interactive_terminal(&app, &app.thread(id)?, form).await?;
    Ok(Json(app.terminals.snapshot_terminal(id, &target).await))
}

async fn terminal_session_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<TerminalAction>,
) -> PanelResult<Response> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    let result = interactive_terminal(&app, &thread, form).await;
    if let Err(error) = result {
        return Ok(Html(render_terminal(
            &thread,
            app.terminals.snapshot(id).await,
            Some(Err(error)),
            locale,
        ))
        .into_response());
    }
    Ok(Redirect::to(&format!("/thread/{id}/terminal")).into_response())
}

async fn terminal_output(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    app.thread(id)?;
    let locale = locale(&app, &headers);
    let mut content = String::new();
    let refresh = if let Some(snapshot) = app.terminals.snapshot(id).await {
        let plain = strip_ansi_escapes::strip_str(&snapshot.text);
        pre(&mut content, locale, &tr(locale, "terminal_output"), &plain);
        // Terminal typography preferences (Settings → Appearance): the
        // shared appearance script sets the terminal vars on this
        // document's root (other panel documents stay script-free).
        let style = format!(
            "<style>pre{{font-size:var(--font-size-terminal,12px);font-family:var(--font-family-terminal,var(--font-mono))}}</style>{}",
            crate::web::APPEARANCE_SCRIPT
        );
        if snapshot.running {
            format!(r#"<meta http-equiv="refresh" content="2">{style}"#)
        } else {
            style
        }
    } else {
        write!(content, "<p>{}</p>", tr(locale, "terminal_closed")).unwrap();
        String::new()
    };
    Ok(Html(document_with_head_localized(
        locale,
        &tr(locale, "terminal_output"),
        &refresh,
        &content,
    )))
}

async fn terminal_events(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
    Query(query): Query<TerminalSessionQuery>,
) -> PanelResult<impl IntoResponse> {
    app.thread(id)?;
    let target = terminal_target(query.terminal_id.as_deref())?;
    let (snapshot, mut updates, mut cleared, _activity) = app
        .terminals
        .subscribe_terminal(id, &target)
        .await
        .map_err(ApiError::operation)?;
    let stream = async_stream::stream! {
        let ended = app.auth.session_ended(principal);
        tokio::pin!(ended);
        tokio::select! {
            biased;
            _ = app.shutdown.cancelled() => return,
            _ = &mut ended => return,
            _ = std::future::ready(()) => {}
        }
        if let Ok(event) = Event::default().event("snapshot").json_data(snapshot) {
            yield Ok::<_, Infallible>(event);
        }
        loop {
            let update = tokio::select! {
                biased;
                _ = app.shutdown.cancelled() => break,
                _ = &mut ended => break,
                _ = cleared.recv() => {
                    yield Ok(Event::default().event("cleared").data("scrollback cleared"));
                    continue;
                }
                result = updates.recv() => result,
            };
            match update {
                Ok((_sequence, bytes)) => {
                    if let Ok(event) = Event::default().event("output").json_data(bytes) {
                        yield Ok(event);
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    yield Ok(Event::default().event("reset").data("Reconnect for current scrollback"));
                    break;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

fn render_terminal(
    thread: &Thread,
    session: Option<TerminalSnapshot>,
    result: Option<PanelResult<Output>>,
    locale: &str,
) -> String {
    let mut body = String::new();
    let id = thread.id;
    write!(
        body,
        "<p>{} <code>{}</code></p>",
        tr(locale, "local.working_directory"),
        escape(&thread.cwd)
    )
    .unwrap();
    let running = session.as_ref().is_some_and(|session| session.running);
    if session.is_some() {
        write!(body, r#"<iframe class="transcript-frame" src="/thread/{id}/terminal/output" title="{}"></iframe>
<form class="workspace-forms" method="post" action="/thread/{id}/terminal/session">
<button type="submit" name="operation" value="close">{}</button></form>"#,
            tr(locale, "terminal_output"), tr(locale, "close_terminal")).unwrap();
    }
    if !thread.archived && running {
        write!(body, r#"<form class="panel workspace-forms" method="post" action="/thread/{id}/terminal/session">
<label for="terminal-input">{}</label>
<input id="terminal-input" name="input" maxlength="16384" spellcheck="false">
<button type="submit" name="operation" value="input">{}</button>
<button type="submit" name="operation" value="interrupt">{}</button></form>"#,
            tr(locale, "terminal_input"), tr(locale, "local.send_input"), tr(locale, "local.send_ctrl_c")).unwrap();
    } else if !thread.archived {
        write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/thread/{id}/terminal/session">
<button type="submit" name="operation" value="open">{}</button></form>"#,
            tr(locale, "local.open_interactive_terminal")
        )
        .unwrap();
    }
    if !thread.archived {
        write!(body, r#"<form class="panel workspace-forms" method="post" action="/thread/{id}/terminal">
<label for="command">{}</label>
<textarea id="command" name="command" rows="4" required maxlength="16384" spellcheck="false"></textarea>
<button type="submit">{}</button>
</form>"#, tr(locale, "local.one_off_command"), tr(locale, "local.run_command")).unwrap();
    }
    output(&mut body, result, locale);
    panel(locale, &tr(locale, "terminal"), thread, &body)
}

/// One parsed diff line: content without its leading marker, with
/// old/new line numbers where the hunk counters assign them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffLineKind {
    Context,
    Add,
    Del,
    Meta,
    Hunk,
}

struct DiffLine {
    kind: DiffLineKind,
    text: String,
    old_no: Option<i64>,
    new_no: Option<i64>,
}

struct DiffFileSection {
    title: String,
    hunks: Vec<Vec<DiffLine>>,
}

fn parse_diff_hunk_numbers(line: &str) -> (Option<i64>, Option<i64>) {
    let parse_side = |side: &str| -> Option<i64> {
        side.trim_start_matches(['-', '+'])
            .split(',')
            .next()
            .and_then(|start| start.parse::<i64>().ok())
    };
    let mut parts = line.split_whitespace();
    let _ = parts.next(); // "@@"
    let old = parts.next().and_then(parse_side);
    let new = parts.next().and_then(parse_side);
    (old, new)
}

/// Parse a unified diff into files → hunks → lines (upstream diff
/// component input shape), tracking old/new line numbers per hunk.
fn parse_unified_diff(diff: &str) -> Vec<DiffFileSection> {
    let mut files: Vec<DiffFileSection> = Vec::new();
    let mut old_no: Option<i64> = None;
    let mut new_no: Option<i64> = None;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            let title = line
                .split_whitespace()
                .last()
                .unwrap_or("file")
                .trim_start_matches("b/")
                .to_string();
            files.push(DiffFileSection {
                title,
                hunks: Vec::new(),
            });
            old_no = None;
            new_no = None;
            continue;
        }
        if line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
            || line.starts_with("similarity index ")
            || line.starts_with("rename from ")
            || line.starts_with("rename to ")
        {
            continue;
        }
        let Some(file) = files.last_mut() else {
            continue;
        };
        if line.starts_with("@@") {
            let (old_start, new_start) = parse_diff_hunk_numbers(line);
            old_no = old_start;
            new_no = new_start;
            file.hunks.push(vec![DiffLine {
                kind: DiffLineKind::Hunk,
                text: line.to_string(),
                old_no: None,
                new_no: None,
            }]);
            continue;
        }
        let Some(hunk) = file.hunks.last_mut() else {
            continue;
        };
        let (kind, text) = if let Some(rest) = line.strip_prefix('+') {
            (DiffLineKind::Add, rest)
        } else if let Some(rest) = line.strip_prefix('-') {
            (DiffLineKind::Del, rest)
        } else if line.starts_with('\\') {
            (DiffLineKind::Meta, &line[1..])
        } else {
            (
                DiffLineKind::Context,
                line.strip_prefix(' ').unwrap_or(line),
            )
        };
        let line_old = match kind {
            DiffLineKind::Add | DiffLineKind::Meta => None,
            _ => old_no,
        };
        let line_new = match kind {
            DiffLineKind::Del | DiffLineKind::Meta => None,
            _ => new_no,
        };
        if matches!(kind, DiffLineKind::Context | DiffLineKind::Del) {
            old_no = old_no.map(|value| value + 1);
        }
        if matches!(kind, DiffLineKind::Context | DiffLineKind::Add) {
            new_no = new_no.map(|value| value + 1);
        }
        hunk.push(DiffLine {
            kind,
            text: text.to_string(),
            old_no: line_old,
            new_no: line_new,
        });
    }
    files
}

fn diff_file_open(prefs: &crate::settings_ui::DiffPrefs) -> &'static str {
    if prefs.collapsed { "" } else { " open" }
}

fn render_diff_stacked(file: &DiffFileSection, prefs: &crate::settings_ui::DiffPrefs) -> String {
    let mut out = format!(
        "<details class=\"diff-file\"{}><summary><h3>{}</h3></summary>",
        diff_file_open(prefs),
        escape(&file.title),
    );
    for hunk in &file.hunks {
        for line in hunk {
            let class = match line.kind {
                DiffLineKind::Hunk => "diff-hunk",
                DiffLineKind::Add => "diff-line diff-add",
                DiffLineKind::Del => "diff-line diff-del",
                DiffLineKind::Meta => "diff-meta",
                DiffLineKind::Context => "diff-line",
            };
            let display = match line.kind {
                DiffLineKind::Add => format!("+{}", line.text),
                DiffLineKind::Del => format!("-{}", line.text),
                DiffLineKind::Context => format!(" {}", line.text),
                DiffLineKind::Meta | DiffLineKind::Hunk => line.text.clone(),
            };
            out.push_str(&format!(
                "<div class=\"{class}\">{}</div>",
                escape(if display.is_empty() { " " } else { &display })
            ));
        }
    }
    out.push_str("</details>");
    out
}

fn render_diff_split(file: &DiffFileSection, prefs: &crate::settings_ui::DiffPrefs) -> String {
    let mut out = format!(
        "<details class=\"diff-file\"{}><summary><h3>{}</h3></summary><table class=\"diff-split\">",
        diff_file_open(prefs),
        escape(&file.title),
    );
    let cell = |line: Option<&DiffLine>, side: &str| -> String {
        let (class, no, text) = match line {
            Some(line) => {
                let no = if side == "old" { line.old_no } else { line.new_no };
                let class = match (side, line.kind) {
                    (_, DiffLineKind::Context) => "diff-cell",
                    ("old", DiffLineKind::Del) => "diff-cell diff-del",
                    ("new", DiffLineKind::Add) => "diff-cell diff-add",
                    _ => "diff-cell",
                };
                (class, no, line.text.as_str())
            }
            None => ("diff-cell diff-empty", None, ""),
        };
        format!(
            "<td class=\"diff-lineno\">{}</td><td class=\"{class}\">{}</td>",
            no.map_or_else(String::new, |value| value.to_string()),
            escape(if text.is_empty() { " " } else { text }),
        )
    };
    for hunk in &file.hunks {
        let mut index = 0;
        while index < hunk.len() {
            let line = &hunk[index];
            match line.kind {
                DiffLineKind::Hunk => {
                    let _ = write!(out, "<tr class=\"diff-hunk-row\"><td colspan=\"4\">{}</td></tr>", escape(&line.text));
                    index += 1;
                }
                DiffLineKind::Meta => {
                    let _ = write!(out, "<tr class=\"diff-meta-row\"><td colspan=\"4\">{}</td></tr>", escape(&line.text));
                    index += 1;
                }
                DiffLineKind::Context => {
                    out.push_str(&format!("<tr>{}{}</tr>", cell(Some(line), "old"), cell(Some(line), "new")));
                    index += 1;
                }
                DiffLineKind::Del | DiffLineKind::Add => {
                    let mut dels: Vec<&DiffLine> = Vec::new();
                    while index < hunk.len() && hunk[index].kind == DiffLineKind::Del {
                        dels.push(&hunk[index]);
                        index += 1;
                    }
                    let mut adds: Vec<&DiffLine> = Vec::new();
                    while index < hunk.len() && hunk[index].kind == DiffLineKind::Add {
                        adds.push(&hunk[index]);
                        index += 1;
                    }
                    for pair in 0..dels.len().max(adds.len()) {
                        out.push_str(&format!(
                            "<tr>{}{}</tr>",
                            cell(dels.get(pair).copied(), "old"),
                            cell(adds.get(pair).copied(), "new"),
                        ));
                    }
                }
            }
        }
    }
    out.push_str("</table></details>");
    out
}

/// Render a unified diff grouped by file, honouring the standalone
/// Diffs preferences (layout, default file state, color scheme) —
/// upstream's diff component input. Files are native `<details>`
/// sections (collapsed by default upstream), so expand/collapse is
/// per-file without scripting.
fn render_diff_html(diff: &str, prefs: &crate::settings_ui::DiffPrefs) -> String {
    if diff.trim().is_empty() {
        return "<p class=\"form-hint\">No working-tree changes.</p>".to_string();
    }
    let files = parse_unified_diff(diff);
    let colors_class = if prefs.blue_orange {
        " diff-colors-blue-orange"
    } else {
        ""
    };
    if files.is_empty() {
        // Non-unified text (e.g. an unavailable marker): keep the
        // legacy escaped-line rendering.
        let mut out = format!("<div class=\"diff-view{colors_class}\">");
        for line in diff.lines() {
            out.push_str(&format!(
                "<div class=\"diff-line\">{}</div>",
                escape(if line.is_empty() { " " } else { line })
            ));
        }
        out.push_str("</div>");
        return out;
    }
    let (layout_class, render) = if prefs.split {
        (" diff-layout-split", render_diff_split as fn(&DiffFileSection, &crate::settings_ui::DiffPrefs) -> String)
    } else {
        ("", render_diff_stacked as fn(&DiffFileSection, &crate::settings_ui::DiffPrefs) -> String)
    };
    let mut out = format!("<div class=\"diff-view{layout_class}{colors_class}\">");
    for file in &files {
        out.push_str(&render(file, prefs));
    }
    out.push_str("</div>");
    out
}

fn pre(body: &mut String, locale: &str, title: &str, text: &str) {
    if text.trim().is_empty() {
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{title}</h2><p>{}</p></section>"#,
            tr(locale, "no_output")
        )
        .unwrap();
    } else {
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{title}</h2><pre>{}</pre></section>"#,
            escape(text)
        )
        .unwrap();
    }
}

#[derive(Deserialize)]
struct NewPullRequest {
    title: String,
    #[serde(default)]
    body: String,
    base: Option<String>,
    #[serde(default)]
    draft: bool,
}

#[derive(Serialize)]
struct CreatedPullRequest {
    url: String,
}

#[derive(Deserialize)]
struct PrActionForm {
    number: i64,
    action: String,
    #[serde(default)]
    merge_method: Option<String>,
    #[serde(default)]
    update_method: Option<String>,
}

#[derive(Deserialize)]
struct NewIssue {
    title: String,
    #[serde(default)]
    body: String,
}

enum RemoteForge {
    GitHub,
    Alternate(Repo),
    Cloud(more_forges::Repo),
    Gitcafe(crate::gitcafe::Repo),
    CursorOrigin(crate::cursor_origin::Repo),
    TanStackSource(String),
}

impl RemoteForge {
    async fn detect(cwd: &Path) -> PanelResult<Self> {
        if let Some(repo) = extra_forges::detect(cwd).await.map_err(ApiError::operation)? {
            return Ok(Self::Alternate(repo));
        }
        if let Some(repo) = crate::gitcafe::detect(cwd).await.map_err(ApiError::operation)? {
            return Ok(Self::Gitcafe(repo));
        }
        if let Some(repo) = crate::cursor_origin::detect(cwd)
            .await
            .map_err(ApiError::operation)?
        {
            return Ok(Self::CursorOrigin(repo));
        }
        if let Some(repository) = crate::tanstack_source::detect(cwd).await {
            return Ok(Self::TanStackSource(repository));
        }
        Ok(more_forges::detect(cwd)
            .await.map_err(ApiError::operation)?
            .map_or(Self::GitHub, Self::Cloud))
    }

    fn label(&self) -> &'static str {
        match self {
            Self::GitHub => "GitHub",
            Self::Alternate(Repo {
                kind: ForgeKind::Gitlab,
                ..
            }) => "GitLab",
            Self::Alternate(Repo {
                kind: ForgeKind::Forgejo,
                ..
            }) => "Forgejo",
            Self::Cloud(repo) => match repo.kind {
                more_forges::ForgeKind::BitbucketCloud => "Bitbucket Cloud",
                more_forges::ForgeKind::AzureDevOpsServices => "Azure DevOps",
            },
            Self::Gitcafe(_) => "GitCafe",
            Self::CursorOrigin(_) => "Cursor Origin",
            Self::TanStackSource(_) => "TanStack Source",
        }
    }

    fn capabilities(&self) -> Option<more_forges::Capabilities> {
        match self {
            Self::Cloud(repo) => Some(repo.capabilities()),
            _ => None,
        }
    }

    fn review_label(&self) -> &'static str {
        match self {
            Self::Alternate(Repo {
                kind: ForgeKind::Gitlab,
                ..
            }) => "merge request",
            _ => "pull request",
        }
    }

    async fn reviews(&self, cwd: &Path) -> anyhow::Result<Vec<forge::PullRequest>> {
        match self {
            Self::GitHub => forge::pull_requests(cwd).await,
            Self::Alternate(repo) => extra_forges::reviews(repo).await,
            Self::Cloud(repo) => more_forges::reviews(repo).await,
            Self::Gitcafe(repo) => crate::gitcafe::reviews(repo).await,
            Self::CursorOrigin(repo) => crate::cursor_origin::reviews(cwd, repo).await,
            Self::TanStackSource(repository) => Box::pin(crate::tanstack_source::reviews(repository)).await,
        }
    }

    async fn issues(&self, cwd: &Path) -> anyhow::Result<Vec<forge::Issue>> {
        match self {
            Self::GitHub => forge::issues(cwd).await,
            Self::Alternate(repo) => extra_forges::issues(repo).await,
            Self::Cloud(repo) => more_forges::issues(repo).await,
            Self::Gitcafe(repo) => crate::gitcafe::issues(repo).await,
            // Upstream registers no issue tracker for Cursor Origin.
            Self::CursorOrigin(_) => crate::cursor_origin::issues().await,
            Self::TanStackSource(repository) => crate::tanstack_source::issues(repository).await,
        }
    }

    async fn create_review(
        &self,
        thread: &Thread,
        form: NewPullRequest,
    ) -> PanelResult<CreatedPullRequest> {
        let cwd = Path::new(&thread.cwd);
        let base = form
            .base
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty());
        let url = match self {
            Self::GitHub => {
                forge::create_pull_request(cwd, &form.title, &form.body, base, form.draft).await
            }
            Self::Alternate(repo) => {
                extra_forges::create_review(cwd, repo, &form.title, &form.body, base, form.draft)
                    .await
            }
            Self::Cloud(repo) => {
                more_forges::create_review(cwd, repo, &form.title, &form.body, base, form.draft).await
            }
            Self::Gitcafe(repo) => {
                crate::gitcafe::create_review(cwd, repo, &form.title, &form.body, base, form.draft)
                    .await
            }
            Self::TanStackSource(repository) => {
                crate::tanstack_source::create_review(
                    cwd,
                    repository,
                    &form.title,
                    Some(&form.body),
                    base,
                    form.draft,
                )
                .await
            }
            Self::CursorOrigin(repo) => {
                crate::cursor_origin::create_review(
                    cwd,
                    repo,
                    &form.title,
                    &form.body,
                    base,
                    form.draft,
                )
                .await
            }
        }
        .map_err(ApiError::operation)?;
        Ok(CreatedPullRequest { url })
    }

    async fn create_issue(&self, cwd: &Path, form: NewIssue) -> PanelResult<CreatedPullRequest> {
        let url = match self {
            Self::GitHub => forge::create_issue(cwd, &form.title, &form.body).await,
            Self::Alternate(repo) => {
                extra_forges::create_issue(repo, &form.title, &form.body).await
            }
            Self::Cloud(repo) => more_forges::create_issue(repo, &form.title, &form.body).await,
            Self::Gitcafe(repo) => crate::gitcafe::create_issue(repo, &form.title, &form.body).await,
            Self::CursorOrigin(_) => crate::cursor_origin::create_issue().await,
            Self::TanStackSource(repository) => {
                crate::tanstack_source::create_issue(repository, &form.title, Some(&form.body)).await
            }
        }
        .map_err(ApiError::operation)?;
        Ok(CreatedPullRequest { url })
    }
}

impl RemoteForge {
    /// Lifecycle actions this panel offers for one backend: the upstream
    /// capability action set, minus actions with no backend here (GitLab
    /// revert, every GitCafe action). The WS `runAction` dispatch carries
    /// the same sets plus stack scope for GitHub.
    fn actions(&self) -> &'static [&'static str] {
        match self {
            Self::GitHub => &[
                "merge", "ready", "draft", "close", "reopen", "delete-branch",
                "update-branch", "enable-auto-merge", "disable-auto-merge", "revert",
                "approve-workflows",
            ],
            Self::Alternate(Repo {
                kind: ForgeKind::Gitlab,
                ..
            }) => &[
                "merge", "ready", "draft", "close", "reopen", "update-branch",
                "enable-auto-merge", "disable-auto-merge", "delete-branch",
            ],
            Self::Alternate(Repo {
                kind: ForgeKind::Forgejo,
                ..
            }) => &[
                "merge", "close", "reopen", "update-branch", "enable-auto-merge",
                "disable-auto-merge",
            ],
            Self::Cloud(repo) => match repo.kind {
                more_forges::ForgeKind::BitbucketCloud => &["merge", "close"],
                more_forges::ForgeKind::AzureDevOpsServices => &[
                    "merge", "ready", "draft", "close", "reopen", "enable-auto-merge",
                    "disable-auto-merge",
                ],
            },
            Self::Gitcafe(_) => &[],
            Self::CursorOrigin(_) => &["merge", "ready", "draft", "close", "reopen"],
            Self::TanStackSource(_) => &[
                "merge", "ready", "draft", "close", "reopen", "update-branch",
                "enable-auto-merge", "disable-auto-merge", "revert",
            ],
        }
    }

    fn merge_methods(&self) -> &'static [&'static str] {
        match self {
            Self::GitHub | Self::Alternate(Repo { kind: ForgeKind::Forgejo, .. }) => {
                &["merge", "squash", "rebase", "fast-forward"]
            }
            Self::Cloud(repo) if repo.kind == more_forges::ForgeKind::AzureDevOpsServices => {
                &["merge", "squash"]
            }
            _ => &["merge", "squash", "rebase"],
        }
    }

    fn update_methods(&self) -> &'static [&'static str] {
        match self {
            Self::Alternate(Repo {
                kind: ForgeKind::Gitlab,
                ..
            }) => &["rebase"],
            Self::GitHub
            | Self::Alternate(Repo {
                kind: ForgeKind::Forgejo,
                ..
            })
            | Self::TanStackSource(_) => &["merge", "rebase"],
            _ => &[],
        }
    }

    /// Run one lifecycle action through the same backend dispatch the WS
    /// `pullRequests.runAction` uses (minus stack scope, which the web
    /// panel does not offer).
    async fn run_action(
        &self,
        thread: &Thread,
        number: i64,
        action: &str,
        merge_method: Option<&str>,
        update_method: Option<&str>,
    ) -> PanelResult<()> {
        if number <= 0 {
            return Err(ApiError::bad("pull request number must be positive"));
        }
        if !self.actions().contains(&action) {
            return Err(ApiError::bad(format!(
                "action {action} is not supported for this provider"
            )));
        }
        let cwd = Path::new(&thread.cwd);
        let merge_method = merge_method.map(str::trim).filter(|text| !text.is_empty());
        let update_method = update_method.map(str::trim).filter(|text| !text.is_empty());
        match self {
            Self::GitHub => {
                let repository = forge::repository_name_with_owner(cwd)
                    .await
                    .map_err(ApiError::operation)?;
                let options = forge::PrRunActionOptions {
                    merge_method: merge_method.map(str::to_string),
                    expected_head_sha: None,
                    stack_number: None,
                    expected_stack_heads: Vec::new(),
                    update_method: update_method.map(str::to_string),
                    host: None,
                };
                forge::pr_run_action(cwd, &repository, number, action, &options)
                    .await
                    .map_err(ApiError::operation)
            }
            Self::Alternate(repo) => {
                let (title, head_branch) = if repo.kind == ForgeKind::Gitlab {
                    let detail = extra_forges::mr_detail(repo, number)
                        .await
                        .map_err(ApiError::operation)?;
                    (Some(detail.review.title.clone()), detail.review.head_ref_name.clone())
                } else {
                    let detail = extra_forges::forgejo_detail(repo, number)
                        .await
                        .map_err(ApiError::operation)?;
                    (Some(detail.review.title.clone()), detail.review.head_ref_name.clone())
                };
                extra_forges::run_action(
                    repo,
                    number,
                    action,
                    merge_method,
                    update_method,
                    None,
                    title.as_deref(),
                    head_branch.as_deref(),
                )
                .await
                .map_err(ApiError::operation)
            }
            Self::Cloud(repo) => more_forges::run_action(repo, number, action, merge_method)
                .await
                .map_err(ApiError::operation),
            Self::Gitcafe(_) => Err(ApiError::bad(
                "pull request actions are not supported for this provider from the web panel",
            )),
            Self::CursorOrigin(repo) => {
                crate::cursor_origin::run_action(cwd, repo, number, action, merge_method)
                    .await
                    .map_err(ApiError::operation)
            }
            Self::TanStackSource(repository) => {
                let mut payload = serde_json::json!({ "action": action });
                if let Some(method) = merge_method {
                    payload["mergeMethod"] = serde_json::json!(method);
                }
                if let Some(method) = update_method {
                    payload["updateMethod"] = serde_json::json!(method);
                }
                Box::pin(crate::tanstack_source::run_action(
                    repository,
                    number,
                    action,
                    &payload,
                ))
                .await
                .map_err(ApiError::operation)
            }
        }
    }
}

fn ensure_forge_edit(thread: &Thread) -> PanelResult<()> {
    if thread.archived || thread.status == "running" {
        return Err(ApiError::conflict(
            "Open an idle thread to create an issue or review",
        ));
    }
    Ok(())
}

async fn forge_info_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<serde_json::Value>> {
    let thread = app.thread(id)?;
    Ok(Json(
        match RemoteForge::detect(Path::new(&thread.cwd)).await? {
            RemoteForge::GitHub => serde_json::json!({"kind": "github"}),
            RemoteForge::Alternate(repo) => serde_json::json!({
                "kind": repo.kind, "host": repo.host, "repository": repo.repository
            }),
            RemoteForge::Cloud(repo) => serde_json::json!({
                "kind": repo.kind, "host": repo.host, "repository": repo.repository,
                "capabilities": repo.capabilities()
            }),
            RemoteForge::Gitcafe(repo) => serde_json::json!({
                "kind": "gitcafe", "host": repo.host, "repository": repo.repository
            }),
            RemoteForge::TanStackSource(repository) => serde_json::json!({
                "kind": crate::tanstack_source::KIND, "host": crate::tanstack_source::HOST,
                "repository": repository
            }),
            RemoteForge::CursorOrigin(repo) => serde_json::json!({
                "kind": "cursor-origin", "host": repo.host, "repository": repo.repository,
                "capabilities": crate::cursor_origin::capabilities()
            }),
        },
    ))
}

async fn forge_reviews_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Vec<forge::PullRequest>>> {
    let thread = app.thread(id)?;
    let cwd = Path::new(&thread.cwd);
    Ok(Json(
        RemoteForge::detect(cwd)
            .await?
            .reviews(cwd)
            .await
            .map_err(ApiError::operation)?,
    ))
}

async fn forge_issues_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Vec<forge::Issue>>> {
    let thread = app.thread(id)?;
    let cwd = Path::new(&thread.cwd);
    Ok(Json(
        RemoteForge::detect(cwd)
            .await?
            .issues(cwd)
            .await
            .map_err(ApiError::operation)?,
    ))
}

/// After a successful review creation, link the thread to the new pull
/// request (feeding `pullRequests.linkedThreads`) when the created URL
/// ends in its number, and bump the linked-thread refresh counter.
async fn link_created_pull_request(app: &App, thread: &Thread, url: &str) {
    let Some(number) = url
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|tail| tail.parse::<i64>().ok())
        .filter(|n| *n > 0)
    else {
        return;
    };
    let Ok(identity) = crate::ws::forge_identity(Path::new(&thread.cwd)).await else {
        return;
    };
    if identity.repository.is_empty() {
        return;
    }
    if app
        .store
        .link_pull_request_with_url(thread.id, &identity.host, &identity.repository, number, url)
        .unwrap_or(false)
    {
        app.pr_linked.send_modify(|value| *value += 1);
    }
}

async fn create_review_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<NewPullRequest>,
) -> PanelResult<Json<CreatedPullRequest>> {
    let thread = app.thread(id)?;
    ensure_forge_edit(&thread)?;
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    let created = backend.create_review(&thread, form).await?;
    link_created_pull_request(&app, &thread, &created.url).await;
    Ok(Json(created))
}

async fn create_issue_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<NewIssue>,
) -> PanelResult<Json<CreatedPullRequest>> {
    let thread = app.thread(id)?;
    ensure_forge_edit(&thread)?;
    let cwd = Path::new(&thread.cwd);
    Ok(Json(
        RemoteForge::detect(cwd)
            .await?
            .create_issue(cwd, form)
            .await?,
    ))
}

async fn create_review_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<NewPullRequest>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    ensure_forge_edit(&thread)?;
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    let result = backend.create_review(&thread, form).await;
    if let Ok(created) = &result {
        link_created_pull_request(&app, &thread, &created.url).await;
    }
    let item_label = if backend.review_label() == "merge request" {
        tr(locale, "local.merge_requests")
    } else {
        tr(locale, "pull_requests")
    };
    Ok(Html(render_forge_result(
        locale,
        &thread,
        backend.label(),
        &item_label,
        (
            "local.pull_request_created",
            "local.open_pull_request",
            "local.could_not_create_pull_request",
        ),
        result,
    )))
}

async fn create_issue_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<NewIssue>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    ensure_forge_edit(&thread)?;
    let cwd = Path::new(&thread.cwd);
    let backend = RemoteForge::detect(cwd).await?;
    let result = backend.create_issue(cwd, form).await;
    let item_label = tr(locale, "issues");
    Ok(Html(render_forge_result(
        locale,
        &thread,
        backend.label(),
        &item_label,
        (
            "local.issue_created",
            "local.open_issue",
            "local.could_not_create_issue",
        ),
        result,
    )))
}

async fn pr_action_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<PrActionForm>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    ensure_forge_edit(&thread)?;
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    let result = backend
        .run_action(
            &thread,
            form.number,
            form.action.trim(),
            form.merge_method.as_deref(),
            form.update_method.as_deref(),
        )
        .await;
    let mut body = String::new();
    match result {
        Ok(()) => {
            write!(body, "<p>{}</p>", tr(locale, "local.pull_request_action_done")).unwrap();
        }
        Err(error) => pre(
            &mut body,
            locale,
            &tr(locale, "local.could_not_run_pull_request_action"),
            error.message(),
        ),
    }
    write!(
        body,
        r#"<p><a href="/thread/{}/source-control">{}</a></p>"#,
        thread.id,
        tr(locale, "local.open_source_control_for_thread")
    )
    .unwrap();
    Ok(Html(panel(locale, backend.label(), &thread, &body)))
}

fn render_forge_result(
    locale: &str,
    thread: &Thread,
    label: &str,
    item: &str,
    ids: (&str, &str, &str),
    result: PanelResult<CreatedPullRequest>,
) -> String {
    let mut body = String::new();
    let _ = item;
    match result {
        Ok(created) => {
            write!(body, "<p>{}</p>", tr(locale, ids.0)).unwrap();
            remote_link(&mut body, &created.url, &tr(locale, ids.1));
        }
        Err(error) => pre(&mut body, locale, &tr(locale, ids.2), error.message()),
    }
    panel(locale, label, thread, &body)
}

async fn pull_requests_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Vec<forge::PullRequest>>> {
    let thread = app.thread(id)?;
    Ok(Json(
        forge::pull_requests(Path::new(&thread.cwd))
            .await
            .map_err(ApiError::operation)?,
    ))
}

async fn issues_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Vec<forge::Issue>>> {
    let thread = app.thread(id)?;
    Ok(Json(
        forge::issues(Path::new(&thread.cwd))
            .await
            .map_err(ApiError::operation)?,
    ))
}

async fn create_pr(thread: &Thread, form: NewPullRequest) -> PanelResult<CreatedPullRequest> {
    if thread.archived || thread.status == "running" {
        return Err(ApiError::conflict(
            "The thread must be open and idle to create a pull request",
        ));
    }
    let url = forge::create_pull_request(
        Path::new(&thread.cwd),
        &form.title,
        &form.body,
        form.base
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty()),
        form.draft,
    )
    .await
    .map_err(ApiError::operation)?;
    Ok(CreatedPullRequest { url })
}

async fn create_pr_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<NewPullRequest>,
) -> PanelResult<Json<CreatedPullRequest>> {
    Ok(Json(create_pr(&app.thread(id)?, form).await?))
}

async fn create_pr_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
    Form(form): Form<NewPullRequest>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    let mut body = String::new();
    match create_pr(&thread, form).await {
        Ok(pr) => {
            write!(body, "<p>{}</p>", tr(locale, "local.pull_request_created")).unwrap();
            remote_link(&mut body, &pr.url, &tr(locale, "local.open_pull_request"));
        }
        Err(error) => pre(
            &mut body,
            locale,
            &tr(locale, "local.could_not_create_pull_request"),
            error.message(),
        ),
    }
    Ok(Html(panel(locale, "GitHub", &thread, &body)))
}

async fn github_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    Ok(Html(
        render_forge_panel(locale, &thread, RemoteForge::GitHub, "github").await,
    ))
}

async fn source_control_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    headers: HeaderMap,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let locale = locale(&app, &headers);
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    Ok(Html(
        render_forge_panel(locale, &thread, backend, "source-control").await,
    ))
}

async fn render_forge_panel(
    locale: &str,
    thread: &Thread,
    backend: RemoteForge,
    route: &str,
) -> String {
    let id = thread.id;
    let cwd = Path::new(&thread.cwd);
    let label = backend.label();
    let is_merge = backend.review_label() == "merge request";
    let items = if is_merge {
        tr(locale, "local.merge_requests")
    } else {
        tr(locale, "pull_requests")
    };
    let item_singular = if is_merge {
        tr(locale, "local.merge_requests")
    } else {
        tr(locale, "pull_requests")
    };
    let capabilities = backend.capabilities();
    let list_issues = capabilities.as_ref().is_none_or(|caps| caps.list_issues);
    let issue_fetch = async {
        if list_issues { backend.issues(cwd).await } else { Ok(Vec::new()) }
    };
    let (prs, issues) = tokio::join!(backend.reviews(cwd), issue_fetch);
    let mut body = String::new();
    match prs {
        Ok(prs) => {
            write!(
                body,
                r#"<section class="panel workspace-output"><h2>{items}</h2>"#
            )
            .unwrap();
            if prs.is_empty() {
                write!(
                    body,
                    "<p>{}</p>",
                    tr(
                        locale,
                        if is_merge {
                            "local.no_open_merge_requests"
                        } else {
                            "local.no_open_pull_requests"
                        }
                    )
                )
                .unwrap();
            }
            for pr in prs {
                body.push_str("<div>");
                remote_link(&mut body, &pr.url, &format!("#{} {}", pr.number, pr.title));
                if !thread.archived
                    && thread.status != "running"
                    && !backend.actions().is_empty()
                {
                    let action_options = backend
                        .actions()
                        .iter()
                        .map(|action| {
                            format!(
                                "<option value=\"{}\">{}</option>",
                                escape(action),
                                escape(&pr_action_label(locale, action))
                            )
                        })
                        .collect::<String>();
                    let merge_options = backend
                        .merge_methods()
                        .iter()
                        .map(|method| format!("<option value=\"{}\">{method}</option>", escape(method)))
                        .collect::<String>();
                    let update_field = if backend.update_methods().is_empty() {
                        String::new()
                    } else {
                        let update_options = backend
                            .update_methods()
                            .iter()
                            .map(|method| {
                                format!("<option value=\"{}\">{method}</option>", escape(method))
                            })
                            .collect::<String>();
                        format!(
                            "<label>{} <select name=\"update_method\">{update_options}</select></label>",
                            escape(&tr(locale, "local.update_branch"))
                        )
                    };
                    write!(
                        body,
                        r#"<form class="workspace-forms" method="post" action="/thread/{id}/source-control/action">
<input type="hidden" name="number" value="{}">
<label>{} <select name="action">{action_options}</select></label>
<label>{} <select name="merge_method">{merge_options}</select></label>
{update_field}
<button class="btn" type="submit">{}</button></form>"#,
                        pr.number,
                        escape(&tr(locale, "local.pr_actions")),
                        escape(&tr(locale, "local.merge_method")),
                        escape(&tr(locale, "local.run_action")),
                    )
                    .unwrap();
                }
                body.push_str("</div>");
            }
            body.push_str("</section>");
        }
        Err(error) => pre(
            &mut body,
            locale,
            &format!("Could not list {item_singular}"),
            &format!("{error:#}"),
        ),
    }
    match issues {
        Ok(_) if !list_issues => {
            let message = crate::i18n::t_with(
                locale,
                "local.issue_tracking_unavailable",
                &[("label", label)],
            );
            write!(body, "<p>{message}</p>").unwrap();
        }
        Ok(issues) => {
            write!(
                body,
                r#"<section class="panel workspace-output"><h2>{}</h2>"#,
                tr(locale, "issues")
            )
            .unwrap();
            if issues.is_empty() {
                write!(body, "<p>{}</p>", tr(locale, "local.no_open_issues")).unwrap();
            }
            for issue in issues {
                body.push_str("<div>");
                remote_link(
                    &mut body,
                    &issue.url,
                    &format!("#{} {}", issue.number, issue.title),
                );
                body.push_str("</div>");
            }
            body.push_str("</section>");
        }
        Err(error) => pre(
            &mut body,
            locale,
            &tr(locale, "local.could_not_list_issues"),
            &format!("{error:#}"),
        ),
    }
    if !thread.archived && thread.status != "running" {
        let draft = if capabilities.as_ref().is_none_or(|caps| caps.create_draft_review) {
            format!(
                r#"<label><input name="draft" type="checkbox" value="true"> {}</label>"#,
                tr(locale, "draft")
            )
        } else {
            String::new()
        };
        let create_heading = tr(
            locale,
            if is_merge {
                "local.create_a_merge_request"
            } else {
                "local.create_a_pull_request"
            },
        );
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{create_heading}</h2>
<p>{}</p>
<form class="workspace-forms" method="post" action="/thread/{id}/{route}">
<label>{} <input type="text" name="title" required></label>
<label>{} <textarea name="body" rows="5"></textarea></label>
<label>{} <input type="text" name="base" placeholder="{}"></label>
{draft}
<button class="btn btn-primary" type="submit">{create_heading}</button></form></section>"#,
            tr(locale, "local.push_topic_branch"),
            tr(locale, "title"),
            tr(locale, "description"),
            tr(locale, "branch"),
            tr(locale, "default_branch"),
        )
        .unwrap();
        if route == "source-control" && capabilities.as_ref().is_none_or(|caps| caps.create_issue) {
            write!(
                body,
                r#"<section class="panel workspace-output"><h2>{}</h2>
<form class="workspace-forms" method="post" action="/thread/{id}/source-control/issues">
<label>{} <input type="text" name="title" required></label>
<label>{} <textarea name="body" rows="5"></textarea></label>
<button class="btn btn-primary" type="submit">{}</button></form></section>"#,
                tr(locale, "local.create_an_issue"),
                tr(locale, "title"),
                tr(locale, "description"),
                tr(locale, "local.create_issue"),
            )
            .unwrap();
        }
    }
    panel(locale, label, thread, &body)
}

/// Global pull-request inbox (`_chat.pull-requests.tsx`): the
/// server-rendered analogue of upstream's `PullRequestsPage`. Query
/// params mirror upstream's search schema (`validateSearch`): invalid
/// values fall back to the defaults instead of erroring. Reads run
/// through the same `pullRequests.*` handlers as the WS transport
/// (`ws::pull_requests_list` et al.), with upstream's local query
/// matching, grouping and sort rankings (`pullRequestList.logic`)
/// applied over the merged entries.
#[derive(Deserialize, Default)]
struct PullRequestInboxQuery {
    involvement: Option<String>,
    state: Option<String>,
    sort: Option<String>,
    q: Option<String>,
    repository: Option<String>,
    number: Option<i64>,
    #[serde(rename = "projectId")]
    project_id: Option<String>,
    host: Option<String>,
    #[serde(rename = "selectedProjectId")]
    selected_project_id: Option<String>,
    #[serde(rename = "selectedNumber")]
    selected_number: Option<i64>,
    #[serde(rename = "selectedRepository")]
    selected_repository: Option<String>,
    #[serde(rename = "selectedHost")]
    selected_host: Option<String>,
    draft: Option<String>,
    review: Option<String>,
    checks: Option<String>,
    author: Option<String>,
    labels: Option<Vec<String>>,
    cursor: Option<usize>,
}

#[derive(Clone, Debug)]
struct PrInboxRef {
    project_id: i64,
    repository: String,
    number: i64,
    host: Option<String>,
}

#[derive(Clone, Debug)]
struct PrInboxParams {
    involvement: String,
    state: String,
    sort: String,
    q: String,
    repository: Option<String>,
    number: Option<i64>,
    project_id: Option<i64>,
    host: Option<String>,
    draft: Option<String>,
    review: Option<String>,
    checks: Option<String>,
    author: Option<String>,
    labels: Vec<String>,
    selected: Option<PrInboxRef>,
    cursor: usize,
}

fn pr_bound_text(value: Option<&str>, max_chars: usize) -> Option<String> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    Some(text.chars().take(max_chars).collect())
}

fn pr_positive_id(value: Option<&str>) -> Option<i64> {
    value
        .and_then(|text| text.trim().parse::<i64>().ok())
        .filter(|id| *id > 0)
}

fn normalize_pr_inbox(query: &PullRequestInboxQuery) -> PrInboxParams {
    let involvement = match query.involvement.as_deref() {
        Some("reviewing") => "reviewing".to_string(),
        Some("authored") => "authored".to_string(),
        _ => "all".to_string(),
    };
    let state = match query.state.as_deref() {
        Some("closed") => "closed".to_string(),
        Some("merged") => "merged".to_string(),
        Some("all") => "all".to_string(),
        _ => "open".to_string(),
    };
    let sort = match query.sort.as_deref() {
        Some(s @ ("ready" | "blocked" | "updated" | "newest" | "oldest" | "largest" | "smallest")) => {
            s.to_string()
        }
        _ => "ready".to_string(),
    };
    let q = pr_bound_text(query.q.as_deref(), 200).unwrap_or_default();
    let mut labels: Vec<String> = Vec::new();
    if let Some(raw_labels) = &query.labels {
        for raw in raw_labels {
            for part in raw.split(',') {
                if let Some(label) = pr_bound_text(Some(part), 200)
                    && !labels.iter().any(|seen| seen.eq_ignore_ascii_case(&label))
                {
                    labels.push(label);
                }
            }
            if labels.len() >= 10 {
                break;
            }
        }
    }
    labels.truncate(10);
    let selected = match (
        pr_positive_id(query.selected_project_id.as_deref()),
        query.selected_number.filter(|number| *number > 0),
        pr_bound_text(query.selected_repository.as_deref(), 200),
    ) {
        (Some(project_id), Some(number), Some(repository)) => Some(PrInboxRef {
            project_id,
            repository,
            number,
            host: pr_bound_text(query.selected_host.as_deref(), 200),
        }),
        _ => None,
    };
    PrInboxParams {
        involvement,
        state,
        sort,
        q,
        repository: pr_bound_text(query.repository.as_deref(), 200),
        number: query.number.filter(|number| *number > 0),
        project_id: pr_positive_id(query.project_id.as_deref()),
        host: pr_bound_text(query.host.as_deref(), 200),
        draft: matches!(query.draft.as_deref(), Some("only" | "hide"))
            .then(|| query.draft.clone().unwrap()),
        review: matches!(
            query.review.as_deref(),
            Some("approved" | "changes-requested" | "review-required" | "none")
        )
        .then(|| query.review.clone().unwrap()),
        checks: matches!(query.checks.as_deref(), Some("passing" | "failing"))
            .then(|| query.checks.clone().unwrap()),
        author: pr_bound_text(query.author.as_deref(), 200),
        labels,
        selected,
        cursor: query.cursor.unwrap_or(0),
    }
}

fn pr_url_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn pr_inbox_href(params: &PrInboxParams) -> String {
    let mut pairs: Vec<(&str, String)> = Vec::new();
    if params.involvement != "all" {
        pairs.push(("involvement", params.involvement.clone()));
    }
    if params.state != "open" {
        pairs.push(("state", params.state.clone()));
    }
    if params.sort != "ready" {
        pairs.push(("sort", params.sort.clone()));
    }
    if !params.q.is_empty() {
        pairs.push(("q", params.q.clone()));
    }
    if let Some(repository) = &params.repository {
        pairs.push(("repository", repository.clone()));
    }
    if let Some(number) = params.number {
        pairs.push(("number", number.to_string()));
    }
    if let Some(project_id) = params.project_id {
        pairs.push(("projectId", project_id.to_string()));
    }
    if let Some(host) = &params.host {
        pairs.push(("host", host.clone()));
    }
    if let Some(draft) = &params.draft {
        pairs.push(("draft", draft.clone()));
    }
    if let Some(review) = &params.review {
        pairs.push(("review", review.clone()));
    }
    if let Some(checks) = &params.checks {
        pairs.push(("checks", checks.clone()));
    }
    if let Some(author) = &params.author {
        pairs.push(("author", author.clone()));
    }
    if !params.labels.is_empty() {
        pairs.push(("labels", params.labels.join(",")));
    }
    if let Some(selected) = &params.selected {
        pairs.push(("selectedProjectId", selected.project_id.to_string()));
        pairs.push(("selectedNumber", selected.number.to_string()));
        pairs.push(("selectedRepository", selected.repository.clone()));
        if let Some(host) = &selected.host {
            pairs.push(("selectedHost", host.clone()));
        }
    }
    if params.cursor > 0 {
        pairs.push(("cursor", params.cursor.to_string()));
    }
    if pairs.is_empty() {
        return "/pull-requests".to_string();
    }
    let query = pairs
        .iter()
        .map(|(key, value)| format!("{key}={}", pr_url_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    format!("/pull-requests?{query}")
}

type PrEntry = serde_json::Value;

fn pr_entry_str<'a>(entry: &'a PrEntry, key: &str) -> &'a str {
    entry.get(key).and_then(serde_json::Value::as_str).unwrap_or("")
}

fn pr_entry_i64(entry: &PrEntry, key: &str) -> i64 {
    entry.get(key).and_then(serde_json::Value::as_i64).unwrap_or(0)
}

fn pr_entry_bool(entry: &PrEntry, key: &str) -> bool {
    entry.get(key).and_then(serde_json::Value::as_bool).unwrap_or(false)
}

fn pr_entry_project_id(entry: &PrEntry) -> i64 {
    match entry.get("projectId") {
        Some(serde_json::Value::Number(number)) => number.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn pr_entry_size(entry: &PrEntry) -> i64 {
    pr_entry_i64(entry, "additions") + pr_entry_i64(entry, "deletions")
}

fn pr_entry_timestamp<'a>(entry: &'a PrEntry, key: &str) -> Option<&'a str> {
    let text = pr_entry_str(entry, key).trim();
    (!text.is_empty() && text != "1970-01-01T00:00:00Z").then_some(text)
}

/// Upstream `comparePullRequestsByRecency`: measured timestamps first,
/// newest first.
fn pr_recency_cmp(left: &PrEntry, right: &PrEntry) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let left_updated = pr_entry_timestamp(left, "updatedAt");
    let right_updated = pr_entry_timestamp(right, "updatedAt");
    match (left_updated, right_updated) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(left), Some(right)) => right.cmp(left),
    }
}

/// Upstream `matchesPullRequestQuery` over the row haystack, plus the
/// `label:<name>` term the search placeholder advertises.
fn pr_entry_matches_query(entry: &PrEntry, query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return true;
    }
    let author = entry
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let haystack = format!(
        "#{} {} {} {} {}",
        pr_entry_i64(entry, "number"),
        pr_entry_str(entry, "title"),
        pr_entry_str(entry, "repository"),
        pr_entry_str(entry, "headBranch"),
        author,
    )
    .to_lowercase();
    needle.split_whitespace().all(|term| {
        if let Some(label) = term.strip_prefix("label:") {
            !label.is_empty()
                && entry
                    .get("labels")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(|labels| {
                        labels.iter().any(|label_value| {
                            label_value
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .is_some_and(|name| name.eq_ignore_ascii_case(label))
                        })
                    })
        } else {
            haystack.contains(term)
        }
    })
}

/// Upstream `scorePullRequestMatch`.
fn pr_entry_score(entry: &PrEntry, query: &str) -> i64 {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return 0;
    }
    let number = needle.strip_prefix('#').unwrap_or(&needle);
    if pr_entry_i64(entry, "number").to_string() == number {
        return 100;
    }
    let title = pr_entry_str(entry, "title").to_lowercase();
    let terms: Vec<&str> = needle.split_whitespace().filter(|term| !term.is_empty()).collect();
    if title == needle {
        return 90;
    }
    if title.contains(&needle) {
        return 80;
    }
    if terms.len() > 1 && terms.iter().all(|term| title.contains(term)) {
        return 70;
    }
    if pr_entry_str(entry, "headBranch").to_lowercase().contains(&needle) {
        return 60;
    }
    let author = entry
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if author.contains(&needle) {
        return 50;
    }
    if pr_entry_str(entry, "repository").to_lowercase().contains(&needle) {
        return 40;
    }
    if terms.iter().any(|term| title.contains(term)) {
        return 30;
    }
    10
}

fn pr_ready_tier(entry: &PrEntry) -> i64 {
    if pr_entry_str(entry, "mergeability") == "conflicting" {
        return 4;
    }
    if pr_entry_str(entry, "state") != "open" {
        return 3;
    }
    if pr_entry_bool(entry, "isDraft") {
        return 2;
    }
    let checks = pr_entry_str(entry, "checksState");
    let review = pr_entry_str(entry, "reviewDecision");
    if checks == "passing" && review == "approved" {
        0
    } else if checks == "passing" {
        1
    } else {
        2
    }
}

fn pr_blocked_author_tier(entry: &PrEntry) -> i64 {
    if pr_entry_str(entry, "state") != "open" {
        return 6;
    }
    if pr_entry_str(entry, "mergeability") == "conflicting" {
        return 0;
    }
    let review = pr_entry_str(entry, "reviewDecision");
    let checks = pr_entry_str(entry, "checksState");
    if review == "changes-requested" {
        return 1;
    }
    if checks == "failing" {
        return 2;
    }
    if pr_entry_bool(entry, "isDraft") {
        return 3;
    }
    if checks == "passing" && review == "approved" {
        return 5;
    }
    4
}

fn pr_sort_entries(
    entries: &mut [PrEntry],
    sort: &str,
    query: &str,
    blocked_role: Option<&str>,
) {
    use std::cmp::Ordering;
    if !query.is_empty() {
        // Upstream ranks text matches by score; ready/blocked sorts
        // stand down while searching.
        entries.sort_by(|left, right| {
            pr_entry_score(right, query)
                .cmp(&pr_entry_score(left, query))
                .then_with(|| pr_recency_cmp(left, right))
        });
        return;
    }
    match sort {
        "ready" => {
            entries.sort_by(|left, right| {
                pr_ready_tier(left)
                    .cmp(&pr_ready_tier(right))
                    .then_with(|| {
                        (pr_entry_size(right) > 0).cmp(&(pr_entry_size(left) > 0))
                    })
                    .then_with(|| pr_entry_size(left).cmp(&pr_entry_size(right)))
                    .then_with(|| pr_recency_cmp(left, right))
            });
        }
        "blocked" => match blocked_role {
            Some("authored") => {
                entries.sort_by(|left, right| {
                    pr_blocked_author_tier(left)
                        .cmp(&pr_blocked_author_tier(right))
                        .then_with(|| pr_recency_cmp(left, right))
                });
            }
            Some("reviewing") => {
                entries.sort_by(|left, right| {
                    (pr_entry_str(left, "state") != "open")
                        .cmp(&(pr_entry_str(right, "state") != "open"))
                        .then_with(|| pr_recency_cmp(left, right))
                });
            }
            _ => {}
        },
        "newest" | "oldest" => {
            entries.sort_by(|left, right| {
                let left_created = pr_entry_timestamp(left, "createdAt");
                let right_created = pr_entry_timestamp(right, "createdAt");
                let measured = (right_created.is_some()).cmp(&(left_created.is_some()));
                let dated = match (left_created, right_created) {
                    (Some(left), Some(right)) => left.cmp(right),
                    _ => Ordering::Equal,
                };
                measured
                    .then_with(|| if sort == "newest" { dated.reverse() } else { dated })
                    .then_with(|| pr_recency_cmp(left, right))
            });
        }
        "largest" | "smallest" => {
            entries.sort_by(|left, right| {
                let measured = (pr_entry_size(right) > 0).cmp(&(pr_entry_size(left) > 0));
                let sized = pr_entry_size(left).cmp(&pr_entry_size(right));
                measured
                    .then_with(|| if sort == "largest" { sized.reverse() } else { sized })
                    .then_with(|| pr_recency_cmp(left, right))
            });
        }
        _ => {
            entries.sort_by(pr_recency_cmp);
        }
    }
}

fn pr_select_html(name: &str, current: &str, options: &[(&str, &str)]) -> String {
    let mut aria = name.to_string();
    if let Some(first) = aria.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    let mut out = format!("<select name=\"{name}\" aria-label=\"{aria}\">");
    for (value, label) in options {
        let selected = if *value == current { " selected" } else { "" };
        let _ = write!(out, "<option value=\"{value}\"{selected}>{label}</option>");
    }
    out.push_str("</select>");
    out
}

fn pr_badge(class: &str, text: &str) -> String {
    format!("<span class=\"badge {class}\">{}</span>", escape(text))
}

fn pr_state_label(state: &str) -> &str {
    match state {
        "closed" => "Closed",
        "merged" => "Merged",
        _ => "Open",
    }
}

fn pr_row_html(
    entry: &PrEntry,
    params: &PrInboxParams,
    selected: bool,
    links_in_app: bool,
) -> String {
    let number = pr_entry_i64(entry, "number");
    let title = pr_entry_str(entry, "title");
    let url = pr_entry_str(entry, "url");
    let state = pr_entry_str(entry, "state");
    let mut row = format!("<li class=\"pr-inbox-row\" data-pr-state=\"{}\">", escape(state));
    if selected {
        row.push_str(" <span class=\"badge\">Selected</span>");
    }
    row.push_str(&pr_badge(
        &format!("pr-state-{}", if state.is_empty() { "open" } else { state }),
        pr_state_label(state),
    ));
    if pr_entry_bool(entry, "isDraft") {
        row.push_str(&pr_badge("pr-draft", "Draft"));
    }
    let link_text = format!("#{number} {title}");
    row.push_str(" ");
    if links_in_app {
        // Upstream default: PR links open in T3 Code; the host URL
        // stays one click away beside the meta line below.
        let _ = write!(
            row,
            "<a href=\"{}\" aria-current=\"{}\" >{}</a>",
            escape(&pr_inbox_href(&PrInboxParams {
                selected: Some(PrInboxRef {
                    project_id: pr_entry_project_id(entry),
                    repository: pr_entry_str(entry, "repository").to_string(),
                    number,
                    host: {
                        let host = pr_entry_str(entry, "host");
                        (!host.is_empty()).then(|| host.to_string())
                    },
                }),
                ..params.clone()
            })),
            if selected { "true" } else { "false" },
            escape(&link_text),
        );
    } else {
        remote_link(&mut row, url, &link_text);
    }
    let author = entry
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let head = pr_entry_str(entry, "headBranch");
    let base = pr_entry_str(entry, "baseBranch");
    let _ = write!(
        row,
        " <span class=\"pr-inbox-meta\">{} · {} · @{} · {} → {}</span>",
        escape(pr_entry_str(entry, "repository")),
        escape(pr_entry_str(entry, "projectTitle")),
        escape(author),
        escape(head),
        escape(base),
    );
    if links_in_app && !url.is_empty() {
        row.push_str(" ");
        remote_link(&mut row, url, "Open on host");
    }
    if let Some(labels) = entry.get("labels").and_then(serde_json::Value::as_array) {
        for label in labels {
            if let Some(name) = label.get("name").and_then(serde_json::Value::as_str) {
                row.push(' ');
                row.push_str(&pr_badge("pr-label", name));
            }
        }
    }
    let checks_state = pr_entry_str(entry, "checksState");
    if !checks_state.is_empty() {
        row.push(' ');
        row.push_str(&pr_badge(&format!("pr-checks-{checks_state}"), checks_state));
    }
    let review = pr_entry_str(entry, "reviewDecision");
    if !review.is_empty() {
        row.push(' ');
        row.push_str(&pr_badge("pr-review", review));
    }
    let size = pr_entry_size(entry);
    if size > 0 {
        let _ = write!(
            row,
            " <span class=\"pr-inbox-size\">+{} −{}</span>",
            pr_entry_i64(entry, "additions"),
            pr_entry_i64(entry, "deletions"),
        );
    }
    let updated = pr_entry_str(entry, "updatedAt");
    if !updated.is_empty() {
        let _ = write!(row, " <time datetime=\"{}\">{}</time>", escape(updated), escape(updated));
    }
    let mut detail_params = params.clone();
    detail_params.cursor = params.cursor;
    detail_params.selected = Some(PrInboxRef {
        project_id: pr_entry_project_id(entry),
        repository: pr_entry_str(entry, "repository").to_string(),
        number,
        host: {
            let host = pr_entry_str(entry, "host");
            (!host.is_empty()).then(|| host.to_string())
        },
    });
    let _ = write!(
        row,
        " <a href=\"{}\">Details</a></li>",
        escape(&pr_inbox_href(&detail_params)),
    );
    row
}

fn pr_linked_thread_refs(
    app: &App,
    host: &str,
    repository: &str,
    number: i64,
) -> Vec<(i64, String)> {
    let mut linked = Vec::new();
    let threads = match app.store.threads(false) {
        Ok(threads) => threads,
        Err(_) => return linked,
    };
    for thread in &threads {
        let matches = app.snapshot(thread.id).is_ok_and(|snapshot| {
            snapshot.pull_requests.iter().any(|link| {
                link.number == number
                    && link.repository.eq_ignore_ascii_case(repository)
                    && (host.is_empty()
                        || link.host.is_empty()
                        || link.host.eq_ignore_ascii_case(host))
            })
        });
        if matches {
            linked.push((thread.id, thread.title.clone()));
        }
    }
    linked
}

async fn pr_detail_section(app: &App, reference: &PrInboxRef) -> String {
    let mut payload = serde_json::json!({
        "projectId": reference.project_id.to_string(),
        "repository": reference.repository,
        "number": reference.number,
    });
    if let Some(host) = &reference.host {
        payload["host"] = serde_json::json!(host);
    }
    let summary = match crate::ws::pull_requests_summary(app, &payload).await {
        Ok(summary) => summary,
        Err(error) => {
            return format!(
                "<section class=\"panel pr-inbox-detail\"><p role=\"alert\">{}</p></section>",
                escape(&error),
            );
        }
    };
    let detail = crate::ws::pull_requests_detail(app, &payload).await.ok();
    let checks = crate::ws::pull_requests_checks(app, &payload).await.ok();
    let stack = crate::ws::pull_requests_stack(app, &payload).await.ok();
    let view = detail.as_ref().unwrap_or(&summary);
    let number = view
        .get("number")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(reference.number);
    let title = view.get("title").and_then(serde_json::Value::as_str).unwrap_or("");
    let url = view.get("url").and_then(serde_json::Value::as_str).unwrap_or("");
    let state = view.get("state").and_then(serde_json::Value::as_str).unwrap_or("open");
    let mut out = String::from("<section class=\"panel pr-inbox-detail\">");
    out.push_str(&pr_badge(
        &format!("pr-state-{state}"),
        pr_state_label(state),
    ));
    if view
        .get("isDraft")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        out.push_str(" ");
        out.push_str(&pr_badge("pr-draft", "Draft"));
    }
    out.push(' ');
    remote_link(&mut out, url, &escape(&format!("#{number} {title}")));
    let author = view
        .get("author")
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let head = view.get("headBranch").and_then(serde_json::Value::as_str).unwrap_or("");
    let base = view.get("baseBranch").and_then(serde_json::Value::as_str).unwrap_or("");
    let additions = view.get("additions").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let deletions = view.get("deletions").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let changed_files = view
        .get("changedFiles")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let _ = write!(
        out,
        "<p class=\"pr-inbox-meta\">{} · @{} · {} → {} · +{} −{} · {} files</p>",
        escape(
            view.get("repository")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(&reference.repository),
        ),
        escape(author),
        escape(head),
        escape(base),
        additions,
        deletions,
        changed_files,
    );
    if let Some(mergeability) =
        view.get("mergeability").and_then(serde_json::Value::as_str).filter(|text| !text.is_empty())
    {
        let _ = write!(out, "<p>Mergeability: {}</p>", escape(mergeability));
    }
    if let Some(decision) =
        view.get("reviewDecision").and_then(serde_json::Value::as_str).filter(|text| !text.is_empty())
    {
        let _ = write!(out, "<p>Review: {}</p>", escape(decision));
    }
    if let Some(reviewers) = view.get("reviewers").and_then(serde_json::Value::as_array)
        && !reviewers.is_empty()
    {
        out.push_str("<p>Reviewers:");
        for reviewer in reviewers {
            if let Some(login) =
                reviewer.get("login").and_then(serde_json::Value::as_str)
            {
                let _ = write!(out, " @{}", escape(login));
            }
        }
        out.push_str("</p>");
    }
    if let Some(body) = detail
        .as_ref()
        .and_then(|value| value.get("body"))
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        out.push_str(&format!("<p class=\"pr-inbox-body\">{}</p>", escape(body)));
    }
    let check_rows = checks
        .as_ref()
        .and_then(|value| value.get("checks"))
        .and_then(serde_json::Value::as_array)
        .cloned()
        .or_else(|| {
            detail
                .as_ref()
                .and_then(|value| value.get("checks"))
                .and_then(serde_json::Value::as_array)
                .cloned()
        });
    if let Some(check_rows) = &check_rows {
        if check_rows.is_empty() {
            out.push_str("<p>No checks reported.</p>");
        } else {
            out.push_str("<h3>Checks</h3><ul>");
            for check in check_rows {
                let name = check.get("name").and_then(serde_json::Value::as_str).unwrap_or("");
                let status =
                    check.get("status").and_then(serde_json::Value::as_str).unwrap_or("");
                let description = check
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                out.push_str("<li>");
                let label = if description.is_empty() {
                    format!("{name} ({status})")
                } else {
                    format!("{name} ({status}: {description})")
                };
                match check.get("url").and_then(serde_json::Value::as_str) {
                    Some(url) if !url.is_empty() => remote_link(&mut out, url, &escape(&label)),
                    _ => out.push_str(&escape(&label)),
                }
                out.push_str("</li>");
            }
            out.push_str("</ul>");
        }
    }
    if let Some(stack) = &stack
        && !stack.is_null()
    {
        if let Some(layers) = stack.get("layers").and_then(serde_json::Value::as_array) {
            out.push_str("<h3>Stack</h3><ol>");
            for layer in layers {
                let layer_number =
                    layer.get("number").and_then(serde_json::Value::as_i64).unwrap_or(0);
                let layer_title =
                    layer.get("title").and_then(serde_json::Value::as_str).unwrap_or("");
                let layer_state =
                    layer.get("state").and_then(serde_json::Value::as_str).unwrap_or("");
                let layer_url =
                    layer.get("url").and_then(serde_json::Value::as_str).unwrap_or("");
                out.push_str("<li>");
                let label = format!("#{layer_number} {layer_title} ({layer_state})");
                if layer_url.is_empty() {
                    out.push_str(&escape(&label));
                } else {
                    remote_link(&mut out, layer_url, &escape(&label));
                }
                out.push_str("</li>");
            }
            out.push_str("</ol>");
        }
    }
    let host = reference.host.clone().unwrap_or_default();
    let linked = pr_linked_thread_refs(app, &host, &reference.repository, number);
    if !linked.is_empty() {
        out.push_str("<p>Threads:");
        for (thread_id, thread_title) in &linked {
            let _ = write!(
                out,
                " <a href=\"/?thread={thread_id}\">{}</a> (<a href=\"/thread/{thread_id}/source-control\">Source control</a>)",
                escape(thread_title),
            );
        }
        out.push_str("</p>");
    }
    out.push_str("</section>");
    out
}

/// Merge `pullRequests.listStats` additions/deletions into entries by
/// (projectId, repository, number). Failed reads leave counts at zero.
async fn pr_merge_stats(app: &App, entries: &mut [PrEntry]) {
    if entries.is_empty() {
        return;
    }
    let refs: Vec<serde_json::Value> = entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "projectId": entry.get("projectId").cloned().unwrap_or(serde_json::Value::Null),
                "host": pr_entry_str(entry, "host"),
                "repository": pr_entry_str(entry, "repository"),
                "number": pr_entry_i64(entry, "number"),
            })
        })
        .collect();
    let Ok(stats) = crate::ws::pull_requests_list_stats(app, &serde_json::json!({ "refs": refs })).await
    else {
        return;
    };
    let Some(rows) = stats.get("stats").and_then(serde_json::Value::as_array) else {
        return;
    };
    for entry in entries.iter_mut() {
        let matched = rows.iter().find(|row| {
            row.get("projectId").and_then(serde_json::Value::as_str)
                == entry.get("projectId").and_then(serde_json::Value::as_str)
                && row.get("repository").and_then(serde_json::Value::as_str).is_some_and(|repository| {
                    repository.eq_ignore_ascii_case(pr_entry_str(entry, "repository"))
                })
                && row.get("number").and_then(serde_json::Value::as_i64)
                    == Some(pr_entry_i64(entry, "number"))
        });
        if let Some(row) = matched {
            entry["additions"] = row.get("additions").cloned().unwrap_or(serde_json::json!(0));
            entry["deletions"] = row.get("deletions").cloned().unwrap_or(serde_json::json!(0));
        }
    }
}

async fn pull_requests_panel(
    State(app): State<App>,
    headers: HeaderMap,
    Query(query): Query<PullRequestInboxQuery>,
) -> PanelResult<Html<String>> {
    let locale = locale(&app, &headers);
    let params = normalize_pr_inbox(&query);
    let links_in_app = crate::settings_ui::pr_links_open_in_app_from_headers(&headers);
    let searching = !params.q.is_empty();

    let mut payload = serde_json::json!({
        "state": params.state,
        "involvement": params.involvement,
        "limit": 500,
    });
    let mut filters = serde_json::Map::new();
    if let Some(draft) = &params.draft {
        filters.insert("draft".to_string(), serde_json::json!(draft));
    }
    if let Some(review) = &params.review {
        filters.insert("review".to_string(), serde_json::json!(review));
    }
    if let Some(checks) = &params.checks {
        filters.insert("checks".to_string(), serde_json::json!(checks));
    }
    if let Some(author) = &params.author {
        filters.insert("author".to_string(), serde_json::json!(author));
    }
    if !params.labels.is_empty() {
        filters.insert(
            "labels".to_string(),
            serde_json::Value::Array(
                params.labels.iter().map(|label| serde_json::json!([label])).collect(),
            ),
        );
    }
    if !filters.is_empty() {
        payload["filters"] = serde_json::Value::Object(filters);
    }
    if let Some(host) = &params.host {
        payload["host"] = serde_json::json!(host);
    }
    if let Some(project_id) = params.project_id {
        payload["projectId"] = serde_json::json!(project_id.to_string());
    }

    let mut body = format!(
        r#"<nav aria-label="Workspace"><a href="/">{}</a> <a href="/issues">{}</a> <a href="/usage">{}</a> <a href="/workflows">{}</a></nav>
<h1>{}</h1>"#,
        tr(locale, "threads"),
        tr(locale, "issues"),
        tr(locale, "usage"),
        tr(locale, "workflows"),
        tr(locale, "pull_requests"),
    );

    let projects = app.store.projects().unwrap_or_default();
    let project_options: Vec<(String, String)> = std::iter::once((
        String::new(),
        "All projects".to_string(),
    ))
    .chain(projects.iter().map(|project| {
        (
            project.id.to_string(),
            if project.name.trim().is_empty() {
                project.path.clone()
            } else {
                project.name.clone()
            },
        )
    }))
    .collect();
    let project_select = {
        let mut out = String::from("<select name=\"projectId\" aria-label=\"Project\">");
        for (value, label) in &project_options {
            let selected = params
                .project_id
                .is_some_and(|id| id.to_string() == *value);
            let _ = write!(
                out,
                "<option value=\"{}\"{selected}>{}</option>",
                escape(value),
                escape(label),
                selected = if selected { " selected" } else { "" },
            );
        }
        out.push_str("</select>");
        out
    };
    let _ = write!(
        body,
        r#"<form class="panel pr-inbox-filters" method="get" action="/pull-requests">
<label>Search <input type="search" name="q" placeholder="Search pull requests, or label:bug" value="{q}"></label>
<label>State {state_select}</label>
<label>Involvement {involvement_select}</label>
<label>Sort {sort_select}</label>
<label>Draft {draft_select}</label>
<label>Review {review_select}</label>
<label>Checks {checks_select}</label>
<label>Repository <input type="text" name="repository" maxlength="200" value="{repository}"></label>
<label>Number <input type="number" name="number" min="1" value="{number}"></label>
<label>Author <input type="text" name="author" maxlength="200" value="{author}"></label>
<label>Labels <input type="text" name="labels" placeholder="bug, priority" value="{labels}"></label>
<label>Host <input type="text" name="host" maxlength="200" value="{host}"></label>
<label>Project {project_select}</label>
<button type="submit">Filters</button>
</form>"#,
        q = escape(&params.q),
        state_select = pr_select_html(
            "state",
            &params.state,
            &[("open", "Open"), ("all", "All"), ("closed", "Closed"), ("merged", "Merged")],
        ),
        involvement_select = pr_select_html(
            "involvement",
            &params.involvement,
            &[("all", "All"), ("reviewing", "Reviewing"), ("authored", "Authored")],
        ),
        sort_select = pr_select_html(
            "sort",
            &params.sort,
            &[
                ("ready", "Merge readiness"),
                ("blocked", "Blocked on me"),
                ("updated", "Recently updated"),
                ("newest", "Newest shown"),
                ("oldest", "Oldest shown"),
                ("largest", "Largest shown"),
                ("smallest", "Smallest shown"),
            ],
        ),
        draft_select = pr_select_html(
            "draft",
            params.draft.as_deref().unwrap_or(""),
            &[("", "All"), ("only", "Draft only"), ("hide", "Hide drafts")],
        ),
        review_select = pr_select_html(
            "review",
            params.review.as_deref().unwrap_or(""),
            &[
                ("", "All"),
                ("approved", "Approved"),
                ("changes-requested", "Changes requested"),
                ("review-required", "Review required"),
                ("none", "None"),
            ],
        ),
        checks_select = pr_select_html(
            "checks",
            params.checks.as_deref().unwrap_or(""),
            &[("", "All"), ("passing", "Passing"), ("failing", "Failing")],
        ),
        repository = escape(params.repository.as_deref().unwrap_or("")),
        number = params.number.map_or_else(String::new, |number| number.to_string()),
        author = escape(params.author.as_deref().unwrap_or("")),
        labels = escape(&params.labels.join(",")),
        host = escape(params.host.as_deref().unwrap_or("")),
        project_select = project_select,
    );

    let result = match crate::ws::pull_requests_list(&app, &payload).await {
        Ok(result) => result,
        Err(error) => {
            let _ = write!(body, "<p role=\"alert\">{}</p>", escape(&error));
            return Ok(Html(document_localized(locale, &tr(locale, "pull_requests"), &body)));
        }
    };
    let viewers = result.get("viewers").cloned().unwrap_or(serde_json::json!({}));
    let mut entries: Vec<PrEntry> = result
        .get("entries")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    if searching {
        entries.retain(|entry| pr_entry_matches_query(entry, &params.q));
    }
    if let Some(repository) = &params.repository {
        entries.retain(|entry| {
            pr_entry_str(entry, "repository").eq_ignore_ascii_case(repository)
        });
    }
    if let Some(number) = params.number {
        entries.retain(|entry| pr_entry_i64(entry, "number") == number);
    }

    // Size-aware sorts (merge readiness tie-breaks, largest/smallest)
    // need diff stats merged before ranking, like upstream's
    // hasMeasuredSize; other sorts only stats the visible page below.
    let stats_upfront = params.q.is_empty()
        && matches!(params.sort.as_str(), "ready" | "largest" | "smallest");
    if stats_upfront {
        pr_merge_stats(&app, &mut entries).await;
    }

    // Group by involvement (upstream `groupPullRequestsByInvolvement`),
    // then sort within groups. Blocked-on-me ranks authored rows by
    // what blocks the author and review rows by openness.
    let viewer_for = |entry: &PrEntry| -> Option<String> {
        viewers
            .get(pr_entry_str(entry, "host"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let group_of = |entry: &PrEntry| -> usize {
        let authored = viewer_for(entry).is_some_and(|viewer| {
            entry
                .get("author")
                .and_then(|author| author.get("login"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|login| login.eq_ignore_ascii_case(&viewer))
        });
        if authored {
            0
        } else if pr_entry_bool(entry, "viewerReviewRequested") {
            1
        } else {
            2
        }
    };
    let mut groups: Vec<(Option<&str>, Vec<PrEntry>)> = Vec::new();
    if params.involvement == "all" {
        let mut buckets: [Vec<PrEntry>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for entry in entries {
            buckets[group_of(&entry)].push(entry);
        }
        let labels = ["Authored", "Review requested", "Others"];
        let roles = [Some("authored"), Some("reviewing"), None];
        for index in 0..3 {
            if buckets[index].is_empty() {
                continue;
            }
            let mut bucket = std::mem::take(&mut buckets[index]);
            pr_sort_entries(&mut bucket, &params.sort, &params.q, roles[index]);
            groups.push((Some(labels[index]), bucket));
        }
    } else {
        let mut bucket = entries;
        pr_sort_entries(
            &mut bucket,
            &params.sort,
            &params.q,
            Some(params.involvement.as_str()),
        );
        if !bucket.is_empty() {
            groups.push((None, bucket));
        }
    }

    let total: usize = groups.iter().map(|(_, bucket)| bucket.len()).sum();
    // Page slice over the grouped order (cursor = flat offset across
    // the groups in display order).
    let page_size = 100usize;
    let start = params.cursor.min(total);
    let flat: Vec<PrEntry> = groups.into_iter().flat_map(|(_, bucket)| bucket).collect();
    let page_slice: Vec<PrEntry> = flat.into_iter().skip(start).take(page_size).collect();

    // Diff stats for the visible page (upstream `listStats` refresh),
    // unless the size-aware upfront merge already ran.
    let mut page_entries = page_slice;
    if !stats_upfront {
        pr_merge_stats(&app, &mut page_entries).await;
    }

    if let Some(errors) = result.get("errors").and_then(serde_json::Value::as_array) {
        for error in errors {
            let project_title =
                error.get("projectTitle").and_then(serde_json::Value::as_str).unwrap_or("");
            let message = error.get("message").and_then(serde_json::Value::as_str).unwrap_or("");
            let _ = write!(
                body,
                "<p role=\"alert\">{}: {}</p>",
                escape(project_title),
                escape(message),
            );
        }
    }

    if page_entries.is_empty() && total == 0 {
        body.push_str(
            "<section class=\"pr-inbox-empty\"><h2>No pull requests</h2>\
             <p>Pull requests from every project in this workspace appear here.</p>\
             <p><a href=\"/pull-requests\">Check again</a></p></section>",
        );
    } else {
        // Render the page slice grouped (labels preserved from the
        // pre-slice grouping by re-deriving membership).
        let ungrouped = params.involvement != "all";
        let mut rendered_groups: Vec<(Option<&str>, Vec<PrEntry>)> = Vec::new();
        if ungrouped {
            rendered_groups.push((None, page_entries));
        } else {
            let mut buckets: [Vec<PrEntry>; 3] = [Vec::new(), Vec::new(), Vec::new()];
            for entry in page_entries {
                buckets[group_of(&entry)].push(entry);
            }
            let labels = ["Authored", "Review requested", "Others"];
            for (index, bucket) in buckets.into_iter().enumerate() {
                if !bucket.is_empty() {
                    rendered_groups.push((Some(labels[index]), bucket));
                }
            }
        }
        for (label, bucket) in &rendered_groups {
            if let Some(label) = label {
                let _ = write!(
                    body,
                    "<section class=\"pr-inbox-group\"><h2>{} <span class=\"badge\">{}</span></h2><ul class=\"pr-inbox-list\">",
                    escape(label),
                    bucket.len(),
                );
            } else {
                body.push_str("<section class=\"pr-inbox-group\"><ul class=\"pr-inbox-list\">");
            }
            for entry in bucket {
                let selected = params.selected.as_ref().is_some_and(|reference| {
                    reference.number == pr_entry_i64(entry, "number")
                        && reference.project_id.to_string()
                            == pr_entry_str(entry, "projectId")
                        && reference
                            .repository
                            .eq_ignore_ascii_case(pr_entry_str(entry, "repository"))
                });
                body.push_str(&pr_row_html(entry, &params, selected, links_in_app));
            }
            body.push_str("</ul></section>");
        }
        if start + page_size < total {
            let mut next_params = params.clone();
            next_params.cursor = start + page_size;
            let _ = write!(
                body,
                "<p><a href=\"{}\">Next page</a></p>",
                escape(&pr_inbox_href(&next_params)),
            );
        }
    }

    if let Some(selected) = &params.selected {
        body.push_str(&pr_detail_section(&app, selected).await);
    }

    Ok(Html(document_localized(locale, &tr(locale, "pull_requests"), &body)))
}

async fn usage_panel(State(app): State<App>, headers: HeaderMap) -> PanelResult<Html<String>> {
    let locale = locale(&app, &headers);
    let projects = app.store.projects()?;
    let active = app.store.threads(false)?;
    let archived = app.store.threads(true)?;
    let mut messages = 0usize;
    let mut by_provider: std::collections::BTreeMap<String, usize> = Default::default();
    for thread in active.iter().chain(archived.iter()) {
        *by_provider.entry(thread.provider.clone()).or_default() += 1;
        if let Ok(snapshot) = app.snapshot(thread.id) {
            messages += snapshot.messages.len();
        }
    }
    let running = active.iter().filter(|thread| thread.status == "running").count();
    // Provider-reported token counts from recorded usage (all providers
    // that report usage); threads predating recording (e.g. imported
    // transcripts) fall back to Codex's `turn.completed` status line.
    // Threads whose provider reports none are simply absent rather than
    // estimated.
    let mut recorded: std::collections::HashMap<i64, (u64, u64)> = Default::default();
    if let Ok(records) = app.store.usage_records_between(0, i64::MAX) {
        for record in &records {
            let entry = recorded.entry(record.thread_id).or_default();
            entry.0 = entry.0.saturating_add(
                (record.uncached_input_tokens.max(0)
                    + record.cached_input_tokens.max(0)
                    + record.cache_creation_tokens.max(0)) as u64,
            );
            entry.1 = entry.1.saturating_add(record.output_tokens.max(0) as u64);
        }
    }
    let mut token_rows: Vec<(i64, String, String, u64, u64)> = Vec::new();
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    for thread in active.iter().chain(archived.iter()) {
        let (mut input, mut output) = recorded.get(&thread.id).copied().unwrap_or((0, 0));
        if input == 0 && output == 0 {
            let Ok(snapshot) = app.snapshot(thread.id) else {
                continue;
            };
            for message in &snapshot.messages {
                if message.role != "status" {
                    continue;
                }
                if let Some((i, o)) = parse_token_usage(&message.text) {
                    input = input.saturating_add(i);
                    output = output.saturating_add(o);
                }
            }
        }
        if input > 0 || output > 0 {
            total_input = total_input.saturating_add(input);
            total_output = total_output.saturating_add(output);
            token_rows.push((
                thread.id,
                if thread.title.trim().is_empty() {
                    format!("Thread #{}", thread.id)
                } else {
                    thread.title.clone()
                },
                thread.provider.clone(),
                input,
                output,
            ));
        }
    }
    token_rows.sort_by(|a, b| (b.3 + b.4).cmp(&(a.3 + a.4)));
    let project_word = if projects.len() == 1 {
        tr(locale, "project")
    } else {
        tr(locale, "projects")
    };
    let thread_word = |count: usize| {
        if count == 1 {
            tr(locale, "thread")
        } else {
            tr(locale, "threads")
        }
    };
    let message_word = if messages == 1 {
        tr(locale, "local.message")
    } else {
        tr(locale, "local.messages")
    };
    let active_line = crate::i18n::t_with(
        locale,
        "local.active_threads",
        &[
            ("count", &crate::i18n::format_number(locale, active.len() as i64)),
            ("threads", &thread_word(active.len())),
            ("running", &crate::i18n::format_number(locale, running as i64)),
        ],
    );
    let archived_line = crate::i18n::t_with(
        locale,
        "local.archived_threads",
        &[
            ("count", &crate::i18n::format_number(locale, archived.len() as i64)),
            ("threads", &thread_word(archived.len())),
        ],
    );
    let messages_line = crate::i18n::t_with(
        locale,
        "local.recorded_messages",
        &[
            ("count", &crate::i18n::format_number(locale, messages as i64)),
            ("messages", &message_word),
        ],
    );
    let mut body = format!(
        r#"<nav aria-label="Workspace"><a href="/">{}</a> <a href="/pull-requests">{}</a> <a href="/issues">{}</a> <a href="/workflows">{}</a></nav>
<h1>{}</h1><section class="panel workspace-output"><h2>{}</h2><ul>
<li>{} {}</li><li>{active_line}</li><li>{archived_line}</li><li>{messages_line}</li></ul>
<p class="form-hint">{}</p></section>"#,
        tr(locale, "threads"),
        tr(locale, "pull_requests"),
        tr(locale, "issues"),
        tr(locale, "workflows"),
        tr(locale, "usage"),
        tr(locale, "workspace"),
        crate::i18n::format_number(locale, projects.len() as i64),
        project_word,
        tr(locale, "local.usage_hint"),
    );
    write!(
        body,
        r#"<section class="panel workspace-output"><h2>{}</h2>"#,
        tr(locale, "local.threads_by_provider")
    )
    .unwrap();
    if by_provider.is_empty() {
        write!(body, "<p>{}</p>", tr(locale, "no_threads_yet")).unwrap();
    } else {
        body.push_str("<ul>");
        for (provider, count) in &by_provider {
            write!(
                body,
                "<li>{} — {}</li>",
                escape(provider),
                crate::i18n::format_number(locale, *count as i64)
            )
            .unwrap();
        }
        body.push_str("</ul>");
    }
    body.push_str("</section>");
    write!(
        body,
        r#"<section class="panel workspace-output"><h2>Provider-reported tokens</h2>
<p><strong>{}</strong> input · <strong>{}</strong> output</p>"#,
        crate::i18n::format_number(locale, total_input as i64),
        crate::i18n::format_number(locale, total_output as i64),
    )
    .unwrap();
    if token_rows.is_empty() {
        body.push_str(
            "<p class=\"form-hint\">No provider has reported token usage for a finished run yet. \
             Workbench records counts a provider sends; it never estimates billing.</p>",
        );
    } else {
        body.push_str("<ul>");
        for (id, title, provider, input, output) in &token_rows {
            write!(
                body,
                r#"<li><a href="/?thread={id}">{}</a> — {} · {} input / {} output</li>"#,
                escape(title),
                escape(provider),
                crate::i18n::format_number(locale, *input as i64),
                crate::i18n::format_number(locale, *output as i64),
            )
            .unwrap();
        }
        body.push_str("</ul>");
    }
    body.push_str("</section>");
    Ok(Html(document_localized(locale, &tr(locale, "usage"), &body)))
}

/// Parse the status line Codex emits for a finished turn:
/// `turn completed (10 input / 4 output tokens)`.
fn parse_token_usage(text: &str) -> Option<(u64, u64)> {
    let (_, rest) = text.split_once("turn completed (")?;
    let rest = rest.strip_suffix(" tokens)")?;
    let (input, output) = rest.split_once(" input / ")?;
    let output = output.strip_suffix(" output")?;
    Some((input.parse().ok()?, output.parse().ok()?))
}

/// Display label for one pull-request lifecycle action (upstream web
/// action names; the literal action id stays the option value).
fn pr_action_label(locale: &str, action: &str) -> String {
    let id = match action {
        "merge" => "local.merge_pull_request",
        "ready" => "local.mark_ready_for_review",
        "draft" => "local.convert_to_draft",
        "close" => "close",
        "reopen" => "local.reopen_pull_request",
        "delete-branch" => "local.delete_branch",
        "update-branch" => "local.update_branch",
        "enable-auto-merge" => "local.enable_auto_merge",
        "disable-auto-merge" => "local.disable_auto_merge",
        "revert" => "local.revert_pull_request",
        "approve-workflows" => "local.approve_workflows",
        _ => return action.to_string(),
    };
    tr(locale, id)
}

pub(crate) fn remote_link(body: &mut String, url: &str, label: &str) {
    let label = escape(label);
    if reqwest::Url::parse(url).is_ok_and(|parsed| {
        parsed.scheme() == "https"
            && parsed.has_host()
            && parsed.username().is_empty()
            && parsed.password().is_none()
    }) {
        write!(body, r#"<a href="{}">{label}</a>"#, escape(url)).unwrap();
    } else {
        body.push_str(&label);
    }
}

fn output(body: &mut String, result: Option<PanelResult<Output>>, locale: &str) {
    match result {
        Some(Ok(result)) => pre(body, locale, &tr(locale, "output"), &result.output),
        Some(Err(error)) => pre(body, locale, &tr(locale, "local.command_failed"), error.message()),
        None => {}
    }
}

fn panel(locale: &str, title: &str, thread: &Thread, body: &str) -> String {
    let id = thread.id;
    let thread_label = tr(locale, "thread");
    let git_label = tr(locale, "git");
    let files_label = tr(locale, "files");
    let terminal_label = tr(locale, "terminal");
    let schedules_label = tr(locale, "settings_scheduled_tasks");
    let source_control_label = tr(locale, "source_control");
    document_localized(
        locale,
        title,
        &format!(
            r#"<nav aria-label="Workspace">
<a href="/?thread={id}">{thread_label}</a> <a href="/thread/{id}/git">{git_label}</a>
<a href="/thread/{id}/files">{files_label}</a> <a href="/thread/{id}/terminal">{terminal_label}</a>
<a href="/thread/{id}/schedules">{schedules_label}</a> <a href="/thread/{id}/source-control">{source_control_label}</a>
</nav><header><h1>{title}</h1><p>{}</p></header>{body}"#,
            escape(&thread.title),
        ),
    )
}

pub(crate) fn error_panel(reason: &str, back: &str) -> String {
    document(
        "Request failed",
        &format!(
            r#"<h1>Request failed</h1><p role="alert">{}</p><p><a href="{}">Back to Gravel</a></p>"#,
            escape(reason),
            escape(back)
        ),
    )
}

pub(crate) fn document(title: &str, body: &str) -> String {
    document_with_head(title, "", body)
}

pub(crate) fn document_localized(locale: &str, title: &str, body: &str) -> String {
    document_with_head_localized(locale, title, "", body)
}

fn document_with_head(title: &str, head: &str, body: &str) -> String {
    document_with_head_localized(crate::i18n::DEFAULT_LOCALE, title, head, body)
}

fn document_with_head_localized(locale: &str, title: &str, head: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="{locale}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · Gravel</title><link rel="stylesheet" href="/workbench.css">{head}</head>
<body><main class="workspace-panel">{body}</main></body></html>"#
    )
}

fn escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            character => output.push(character),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_inbox_params_fall_back_like_upstream_search_schema() {
        let query = PullRequestInboxQuery {
            involvement: Some("bogus".to_string()),
            state: Some("bogus".to_string()),
            sort: Some("bogus".to_string()),
            q: Some("  spaced  ".to_string()),
            labels: Some(vec![
                "bug, Priority".to_string(),
                "bug".to_string(),
                " enhancement ".to_string(),
            ]),
            draft: Some("only".to_string()),
            review: Some("bogus".to_string()),
            number: Some(-3),
            selected_project_id: Some("7".to_string()),
            selected_number: Some(42),
            selected_repository: Some("example/repo".to_string()),
            ..Default::default()
        };
        let params = normalize_pr_inbox(&query);
        assert_eq!(params.involvement, "all");
        assert_eq!(params.state, "open");
        assert_eq!(params.sort, "ready");
        assert_eq!(params.q, "spaced");
        assert_eq!(params.labels, vec!["bug", "Priority", "enhancement"]);
        assert_eq!(params.draft.as_deref(), Some("only"));
        assert_eq!(params.review, None);
        assert_eq!(params.number, None);
        let selected = params.selected.expect("selected ref");
        assert_eq!(selected.project_id, 7);
        assert_eq!(selected.number, 42);

        // Incomplete selection drops to no detail.
        let query = PullRequestInboxQuery {
            selected_project_id: Some("7".to_string()),
            selected_number: Some(42),
            ..Default::default()
        };
        assert!(normalize_pr_inbox(&query).selected.is_none());
    }

    #[test]
    fn diff_split_pairs_deletions_with_additions_and_numbers_lines() {
        let diff = "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n one\n-two\n-TWO2\n+2\n+22\n three\n";
        let prefs = crate::settings_ui::DiffPrefs {
            split: true,
            collapsed: false,
            blue_orange: true,
        };
        let html = render_diff_html(diff, &prefs);
        assert!(html.contains("diff-layout-split"), "{html}");
        assert!(html.contains("diff-colors-blue-orange"), "{html}");
        assert!(html.contains("class=\"diff-file\" open"), "{html}");
        // Context row carries both numbers; changed rows pair del/add.
        assert!(html.contains(">2</td>"), "old line number 2: {html}");
        assert!(html.contains(">two</td>"), "deleted text in its own cell: {html}");
        assert!(html.contains(">2</td>"), "{html}");

        let collapsed = crate::settings_ui::DiffPrefs {
            split: false,
            collapsed: true,
            blue_orange: false,
        };
        let html = render_diff_html(diff, &collapsed);
        assert!(html.contains("<details class=\"diff-file\">"), "collapsed: {html}");
        assert!(html.contains("class=\"diff-line diff-del\">-two</div>"), "{html}");
        assert!(html.contains("class=\"diff-line diff-add\">+2</div>"), "{html}");
    }

    #[test]
    fn pr_inbox_query_matching_ports_upstream_haystack_and_label_terms() {
        let entry = serde_json::json!({
            "number": 42,
            "title": "Fix the Frobnicate",
            "repository": "example/repo",
            "headBranch": "fix/frob",
            "author": {"login": "octocat"},
            "labels": [{"name": "bug"}],
        });
        assert!(pr_entry_matches_query(&entry, "frobnicate"));
        assert!(pr_entry_matches_query(&entry, "#42 repo"));
        assert!(pr_entry_matches_query(&entry, "octocat fix/frob"));
        assert!(pr_entry_matches_query(&entry, "label:BUG"));
        assert!(!pr_entry_matches_query(&entry, "label:feature"));
        assert!(!pr_entry_matches_query(&entry, "frobnicate missing"));
        assert_eq!(pr_entry_score(&entry, "#42"), 100);
        assert_eq!(pr_entry_score(&entry, "fix the frobnicate"), 90);
    }
}
