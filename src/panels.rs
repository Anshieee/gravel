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

type PanelResult<T> = Result<T, ApiError>;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/pull-requests", get(pull_requests_panel))
        .route("/usage", get(usage_panel))
        .route("/search", get(search_panel))
        .route("/api/v1/search", get(search_json))
        .route(
            "/thread/{id}/files",
            get(files_panel)
                .post(save_file_form)
                .layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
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
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let schedules = app.store.schedules(id)?;
    let mut body = String::new();
    if !thread.archived {
        write!(body, r#"<form class="workspace-forms panel" method="post" action="/thread/{id}/schedules">
<label>Prompt <textarea name="prompt" rows="4" required></textarea></label>
<label>Delay in seconds <input type="number" name="delay_seconds" min="0" max="31536000" value="300" required></label>
<label>Repeat <select name="interval_seconds"><option value="0">Once</option>
<option value="900">Every 15 minutes</option><option value="3600">Every hour</option>
<option value="86400">Every day</option><option value="604800">Every week</option></select></label>
<button type="submit">Schedule prompt</button></form>"#).unwrap();
    }
    for schedule in schedules {
        let schedule_id = schedule.id;
        let state = if schedule.enabled {
            "Scheduled"
        } else {
            "Inactive"
        };
        let prompt = escape(&schedule.prompt);
        write!(
            body,
            r#"<section class="workspace-output panel"><h2>{state}</h2><pre>{prompt}</pre>"#
        )
        .unwrap();
        if schedule.enabled {
            let due = crate::web::format_timestamp(schedule.next_at);
            write!(body, "<p>Next run {due}</p>").unwrap();
        }
        write!(
            body,
            r#"<form method="post" action="/thread/{id}/schedules/{schedule_id}/stop">
<button type="submit">Stop future or queued runs</button></form></section>"#
        )
        .unwrap();
    }
    Ok(Html(panel("Schedules", &thread, &body)))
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

async fn search_panel(
    State(app): State<App>,
    Query(query): Query<Search>,
) -> PanelResult<Html<String>> {
    let matches = search(&app, &query.q)?;
    let value = escape(&query.q);
    let mut body = format!(
        r#"<nav aria-label="Navigation"><a href="/">Threads</a></nav><h1>Search</h1>
<form class="panel workspace-forms" method="get" action="/search">
<label for="q">Search thread titles and messages</label>
<input type="search" id="q" name="q" maxlength="256" value="{value}" required>
<button type="submit">Search</button></form>"#
    );
    if !query.q.trim().is_empty() && matches.is_empty() {
        body.push_str("<p>No matching titles or messages.</p>");
    }
    for result in matches {
        let href = match result.message_id {
            Some(message) => format!("/transcript/{}#message-{message}", result.thread_id),
            None => format!("/?thread={}", result.thread_id),
        };
        let title = escape(&result.title);
        let project = escape(&result.project);
        let archived = if result.archived { " · Archived" } else { "" };
        let excerpt = escape(&result.excerpt);
        write!(
            body,
            r#"<article class="panel workspace-output"><h2><a href="{href}">{title}</a></h2>
<p>{project}{archived}</p><p>{excerpt}</p></article>"#
        )
        .unwrap();
    }
    Ok(Html(document("Search", &body)))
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
    Form(form): Form<FileSave>,
) -> Response {
    let path = form.path.clone();
    let href = file_url(id, &path, true);
    let draft = form.text.clone();
    match save_file(&app, id, form, true).await {
        Ok(_) => Redirect::to(&href).into_response(),
        Err(error) => {
            let reason = escape(error.message());
            let back = escape(&href);
            let draft = escape(&draft);
            let content = document(
                "File save failed",
                &format!(
                    r#"<h1>File save failed</h1>
<p role="alert">{reason}</p><p><a href="{back}">Reload file</a></p>
<label for="unsaved-draft">Unsaved draft</label>
<textarea id="unsaved-draft" rows="16" readonly>
{draft}</textarea>"#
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
    Query(selection): Query<FileSelection>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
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
        write!(body, r#"<p><a href="{up}">Parent folder</a></p>"#).unwrap();
    }
    match file_content(&thread, &selection).await {
        Ok(FileContent::Directory { entries }) if entries.is_empty() => {
            body.push_str("<p>This folder is empty.</p>");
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
            pre(&mut body, "File contents", &text);
            if html_file(path) {
                let href = escape(&path_url(&format!("/thread/{id}/preview"), path, None));
                write!(body, r#"<p><a href="{href}">Preview HTML</a></p>"#).unwrap();
            }
            if !thread.archived {
                let path = escape(path);
                let text = escape(&text);
                write!(body, r#"<details class="workspace-forms panel"><summary>Edit file</summary>
<form method="post" action="/thread/{id}/files" class="workspace-forms">
<input type="hidden" name="path" value="{path}"><input type="hidden" name="revision" value="{revision}">
<label for="file-text">File contents</label><textarea id="file-text" name="text" rows="16" spellcheck="false">
{text}</textarea><button type="submit">Save file</button></form></details>"#).unwrap();
            }
        }
        Err(error) => write!(body, "<p role=\"alert\">{}</p>", escape(error.message())).unwrap(),
    }
    Ok(Html(panel("Files", &thread, &body)))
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
        let mut body = format!(
            r#"<section class="live-browser" data-browser="{id}" data-tab="{}">
<div class="browser-tab-bar"><a class="btn" href="?tab=new{embed}" aria-label="New tab" title="New tab">{}</a>"#,
            escape(tab),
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
        for (command, label, icon) in [
            ("back", "Go back", "left"),
            ("forward", "Go forward", "right"),
            ("reload", "Reload", "refresh"),
        ] {
            write!(body, r#"<button class="icon-control" type="button" data-browser-command="{command}" aria-label="{label}" title="{label}" disabled>{}</button>"#,
                crate::web::symbol(icon)).unwrap();
        }
        write!(body, r#"<form data-browser-address><input name="url" type="text" aria-label="Browser address" placeholder="Search or enter URL" value="{}" required maxlength="2048">
<button class="visually-hidden" type="submit">Go</button></form>"#, escape(url)).unwrap();
        if selected.is_some() {
            write!(body, r#"<select data-browser-size aria-label="Viewport size"><option value="">Fill</option><option>390x844</option><option>768x1024</option><option>1440x900</option></select>
<button class="btn" type="button" data-browser-command="takeControl" hidden>Take control</button>
<button class="icon-control" type="button" data-browser-command="close" aria-label="Close tab" title="Close tab">{}</button>"#,
                crate::web::symbol("close")).unwrap();
        }
        body.push_str(r#"</div><p class="browser-status" data-browser-status role="status"></p>"#);
        if selected.is_some() {
            body.push_str(r#"<div class="browser-canvas"><img data-browser-frame hidden alt="Interactive browser" tabindex="0" draggable="false"></div>"#);
        } else {
            let servers = crate::local_servers::scan(&app, Some(id)).await;
            write!(body, r#"<section class="preview-local-servers"><header><h2>{}Local servers</h2>
<a class="icon-control" href="?tab=new{embed}" aria-label="Refresh local servers" title="Refresh local servers">{}</a>
</header>"#,
                crate::web::symbol("globe"), crate::web::symbol("refresh")).unwrap();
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
                r#"<a class="btn" href="/thread/{id}/terminal">Open terminal</a></section>"#
            )
            .unwrap();
        }
        body.push_str(r#"</section><script src="/workbench-browser.js" defer></script>"#);
        let html = if selection.embed {
            document("Browser", &body).replacen(
                "class=\"workspace-panel\"",
                "class=\"browser-embedded\"",
                1,
            )
        } else {
            panel("Browser", &thread, &body)
        };
        let appearance = crate::settings_ui::theme_from_headers(&headers).as_str();
        let html = html.replacen(
            "<html lang=\"en\">",
            &format!("<html lang=\"en\" data-appearance-mode=\"{appearance}\">"),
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
    Ok(Html(panel("HTML preview", &thread, &body)).into_response())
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
<title>T3 Code preview recording</title><style>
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
    Commit,
    Push,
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
        GitOperation::Commit => workspace::commit(cwd, &action.value).await,
        GitOperation::Push => workspace::push(cwd).await,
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
    Ok(Html(
        render_git(&app, &app.thread(id)?, None, diff_ignore_whitespace(&headers)).await,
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
    Ok(Html(
        render_git(&app, &thread, Some(result), diff_ignore_whitespace(&headers)).await,
    ))
}

async fn render_git(
    app: &App,
    thread: &Thread,
    result: Option<PanelResult<Output>>,
    ignore_whitespace: bool,
) -> String {
    let id = thread.id;
    let mut body = String::new();
    output(&mut body, result);
    match git_view(thread, ignore_whitespace).await {
        Ok(view) => {
            pre(&mut body, "Working tree", &view.status);
            if !thread.archived && thread.status != "running" {
                write!(
                    body,
                    r#"
<section class="panel workspace-forms">
    <h2>Changes</h2>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="stage">
        <label>Path <input name="value" placeholder="src/lib.rs" required></label>
        <button type="submit">Stage path</button>
    </form>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="commit">
        <label>Commit message <input name="value" required></label>
        <button type="submit">Commit staged changes</button>
    </form>
    <form method="post" action="/thread/{id}/git">
        <input type="hidden" name="operation" value="push">
        <button type="submit">Push branch</button>
    </form>
</section>"#
                )
                .unwrap();
            }
            pre(&mut body, "Diff", &view.diff);
            pre(&mut body, "Recent commits", &view.log);
        }
        Err(error) => {
            write!(body, "<p role=\"alert\">{}</p>", escape(error.message())).unwrap();
        }
    }
    if let Ok(snapshot) = app.snapshot(id)
        && !snapshot.runs.is_empty()
    {
        body.push_str(r#"<section class="panel workspace-output"><h2>Run changes</h2><ul>"#);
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
    panel("Git", thread, &body)
}

fn run_diff(app: &App, id: i64, run_id: i64) -> PanelResult<RunDiff> {
    app.store
        .run_diff(id, run_id)?
        .ok_or_else(|| ApiError::missing("Run not found"))
}

async fn run_diff_panel(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let diff = run_diff(&app, id, run_id)?;
    let mut body = format!("<p>Run {run_id}</p>");
    if diff.before.is_some() || diff.after.is_some() {
        pre(
            &mut body,
            "Working tree before the run",
            diff.before.as_deref().unwrap_or("Unavailable"),
        );
        pre(
            &mut body,
            "Working tree after the run",
            diff.after.as_deref().unwrap_or("Unavailable"),
        );
    } else {
        body.push_str("<p>Working tree snapshots are unavailable for this run.</p>");
    }
    Ok(Html(panel("Run changes", &thread, &body)))
}

async fn run_diff_json(
    State(app): State<App>,
    RoutePath((id, run_id)): RoutePath<(i64, i64)>,
) -> PanelResult<Json<RunDiff>> {
    Ok(Json(run_diff(&app, id, run_id)?))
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
) -> PanelResult<Html<String>> {
    Ok(Html(render_terminal(
        &app.thread(id)?,
        app.terminals.snapshot(id).await,
        None,
    )))
}

async fn terminal_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<Command>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let result = run_terminal(&thread, form).await;
    Ok(Html(render_terminal(
        &thread,
        app.terminals.snapshot(id).await,
        Some(result),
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
    rows: Option<u16>,
    columns: Option<u16>,
}

async fn interactive_terminal(app: &App, thread: &Thread, form: TerminalAction) -> PanelResult<()> {
    let id = thread.id;
    if thread.archived && !matches!(form.operation, TerminalOperation::Close) {
        return Err(ApiError::conflict(
            "Restore this thread before using the terminal",
        ));
    }
    let terminal = &app.terminals;
    match form.operation {
        TerminalOperation::Open => terminal.open(id, thread.cwd.clone().into()).await,
        TerminalOperation::Input => {
            let mut input = form.input.unwrap_or_default();
            if input.len() > 16_384 || input.contains('\0') {
                return Err(ApiError::bad(
                    "Terminal input must contain at most 16,384 bytes of text",
                ));
            }
            if !input.ends_with('\n') {
                input.push('\n');
            }
            terminal.write(id, input.into_bytes()).await
        }
        TerminalOperation::Interrupt => terminal.write(id, vec![3]).await,
        TerminalOperation::Resize => {
            let rows = form
                .rows
                .filter(|rows| (1..=500).contains(rows))
                .ok_or_else(|| ApiError::bad("Rows must be between 1 and 500"))?;
            let columns = form
                .columns
                .filter(|columns| (1..=500).contains(columns))
                .ok_or_else(|| ApiError::bad("Columns must be between 1 and 500"))?;
            terminal.resize(id, rows, columns).await
        }
        TerminalOperation::Close => terminal.close(id).await,
    }
    .map_err(ApiError::operation)
}

async fn terminal_session_get(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Json<Option<TerminalSnapshot>>> {
    app.thread(id)?;
    Ok(Json(app.terminals.snapshot(id).await))
}

async fn terminal_session_json(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Json(form): Json<TerminalAction>,
) -> PanelResult<Json<Option<TerminalSnapshot>>> {
    interactive_terminal(&app, &app.thread(id)?, form).await?;
    Ok(Json(app.terminals.snapshot(id).await))
}

async fn terminal_session_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<TerminalAction>,
) -> PanelResult<Response> {
    let thread = app.thread(id)?;
    let result = interactive_terminal(&app, &thread, form).await;
    if let Err(error) = result {
        return Ok(Html(render_terminal(
            &thread,
            app.terminals.snapshot(id).await,
            Some(Err(error)),
        ))
        .into_response());
    }
    Ok(Redirect::to(&format!("/thread/{id}/terminal")).into_response())
}

async fn terminal_output(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Html<String>> {
    app.thread(id)?;
    let mut content = String::new();
    let refresh = if let Some(snapshot) = app.terminals.snapshot(id).await {
        let plain = strip_ansi_escapes::strip_str(&snapshot.text);
        pre(&mut content, "Terminal output", &plain);
        if snapshot.running {
            r#"<meta http-equiv="refresh" content="2">"#
        } else {
            ""
        }
    } else {
        content.push_str("<p>Terminal closed.</p>");
        ""
    };
    Ok(Html(document_with_head(
        "Terminal output",
        refresh,
        &content,
    )))
}

async fn terminal_events(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<impl IntoResponse> {
    app.thread(id)?;
    let (snapshot, mut updates) = app
        .terminals
        .subscribe(id)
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
                result = updates.recv() => result,
            };
            match update {
                Ok(bytes) => {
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
) -> String {
    let mut body = String::new();
    let id = thread.id;
    write!(
        body,
        "<p>Working directory <code>{}</code></p>",
        escape(&thread.cwd)
    )
    .unwrap();
    let running = session.as_ref().is_some_and(|session| session.running);
    if session.is_some() {
        write!(body, r#"<iframe class="transcript-frame" src="/thread/{id}/terminal/output" title="Terminal output"></iframe>
<form class="workspace-forms" method="post" action="/thread/{id}/terminal/session">
<button type="submit" name="operation" value="close">Close terminal</button></form>"#).unwrap();
    }
    if !thread.archived && running {
        write!(body, r#"<form class="panel workspace-forms" method="post" action="/thread/{id}/terminal/session">
<label for="terminal-input">Terminal input</label>
<input id="terminal-input" name="input" maxlength="16384" spellcheck="false">
<button type="submit" name="operation" value="input">Send input</button>
<button type="submit" name="operation" value="interrupt">Send Ctrl+C</button></form>"#).unwrap();
    } else if !thread.archived {
        write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/thread/{id}/terminal/session">
<button type="submit" name="operation" value="open">Open interactive terminal</button></form>"#
        )
        .unwrap();
    }
    if !thread.archived {
        write!(body, r#"<form class="panel workspace-forms" method="post" action="/thread/{id}/terminal">
<label for="command">One-off command</label>
<textarea id="command" name="command" rows="4" required maxlength="16384" spellcheck="false"></textarea>
<button type="submit">Run command</button>
</form>"#).unwrap();
    }
    output(&mut body, result);
    panel("Terminal", thread, &body)
}

fn pre(body: &mut String, title: &str, text: &str) {
    if text.trim().is_empty() {
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{title}</h2><p>No output.</p></section>"#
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
        .link_pull_request(thread.id, &identity.host, &identity.repository, number)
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
    Form(form): Form<NewPullRequest>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    ensure_forge_edit(&thread)?;
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    let result = backend.create_review(&thread, form).await;
    if let Ok(created) = &result {
        link_created_pull_request(&app, &thread, &created.url).await;
    }
    Ok(Html(render_forge_result(
        &thread,
        backend.label(),
        backend.review_label(),
        result,
    )))
}

async fn create_issue_form(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Form(form): Form<NewIssue>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    ensure_forge_edit(&thread)?;
    let cwd = Path::new(&thread.cwd);
    let backend = RemoteForge::detect(cwd).await?;
    let result = backend.create_issue(cwd, form).await;
    Ok(Html(render_forge_result(
        &thread,
        backend.label(),
        "issue",
        result,
    )))
}

fn render_forge_result(
    thread: &Thread,
    label: &str,
    item: &str,
    result: PanelResult<CreatedPullRequest>,
) -> String {
    let mut body = String::new();
    match result {
        Ok(created) => {
            write!(body, "<p>Created {item}.</p>").unwrap();
            remote_link(&mut body, &created.url, &format!("Open {item}"));
        }
        Err(error) => pre(
            &mut body,
            &format!("Could not create {item}"),
            error.message(),
        ),
    }
    panel(label, thread, &body)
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
    Form(form): Form<NewPullRequest>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let mut body = String::new();
    match create_pr(&thread, form).await {
        Ok(pr) => {
            body.push_str("<p>Pull request created.</p>");
            remote_link(&mut body, &pr.url, "Open pull request");
        }
        Err(error) => pre(&mut body, "Could not create pull request", error.message()),
    }
    Ok(Html(panel("GitHub", &thread, &body)))
}

async fn github_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    Ok(Html(
        render_forge_panel(&thread, RemoteForge::GitHub, "github").await,
    ))
}

async fn source_control_panel(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
) -> PanelResult<Html<String>> {
    let thread = app.thread(id)?;
    let backend = RemoteForge::detect(Path::new(&thread.cwd)).await?;
    Ok(Html(
        render_forge_panel(&thread, backend, "source-control").await,
    ))
}

async fn render_forge_panel(thread: &Thread, backend: RemoteForge, route: &str) -> String {
    let id = thread.id;
    let cwd = Path::new(&thread.cwd);
    let label = backend.label();
    let item = backend.review_label();
    let items = if item == "merge request" {
        "Merge requests"
    } else {
        "Pull requests"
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
                write!(body, "<p>No open {item}s.</p>").unwrap();
            }
            for pr in prs {
                body.push_str("<div>");
                remote_link(&mut body, &pr.url, &format!("#{} {}", pr.number, pr.title));
                body.push_str("</div>");
            }
            body.push_str("</section>");
        }
        Err(error) => pre(
            &mut body,
            &format!("Could not list {item}s"),
            &format!("{error:#}"),
        ),
    }
    match issues {
        Ok(_) if !list_issues => {
            write!(body, "<p>Issue tracking is unavailable for {label}.</p>").unwrap();
        }
        Ok(issues) => {
            body.push_str(r#"<section class="panel workspace-output"><h2>Issues</h2>"#);
            if issues.is_empty() {
                body.push_str("<p>No open issues.</p>");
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
        Err(error) => pre(&mut body, "Could not list issues", &format!("{error:#}")),
    }
    if !thread.archived && thread.status != "running" {
        let draft = if capabilities.as_ref().is_none_or(|caps| caps.create_draft_review) {
            r#"<label><input name="draft" type="checkbox" value="true"> Draft</label>"#
        } else {
            ""
        };
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>Create a {item}</h2>
<p>Push the topic branch before creating a {item}.</p>
<form class="workspace-forms" method="post" action="/thread/{id}/{route}">
<label>Title <input type="text" name="title" required></label>
<label>Description <textarea name="body" rows="5"></textarea></label>
<label>Base branch <input type="text" name="base" placeholder="Repository default"></label>
{draft}
<button class="btn btn-primary" type="submit">Create {item}</button></form></section>"#
        )
        .unwrap();
        if route == "source-control" && capabilities.as_ref().is_none_or(|caps| caps.create_issue) {
            write!(
                body,
                r#"<section class="panel workspace-output"><h2>Create an issue</h2>
<form class="workspace-forms" method="post" action="/thread/{id}/source-control/issues">
<label>Title <input type="text" name="title" required></label>
<label>Description <textarea name="body" rows="5"></textarea></label>
<button class="btn btn-primary" type="submit">Create issue</button></form></section>"#
            )
            .unwrap();
        }
    }
    panel(label, thread, &body)
}

async fn pull_requests_panel(State(app): State<App>) -> PanelResult<Html<String>> {
    let threads = app.store.threads(false)?;
    let mut body = String::from(
        r#"<nav aria-label="Workspace"><a href="/">Threads</a> <a href="/issues">Issues</a> <a href="/usage">Usage</a> <a href="/workflows">Workflows</a></nav>
<h1>Pull requests</h1><p class="form-hint">Open reviews across your threads, grouped by thread. Each thread reads its own repository remote.</p>"#,
    );
    if threads.is_empty() {
        body.push_str("<p>No threads yet.</p>");
        return Ok(Html(document("Pull requests", &body)));
    }
    for thread in &threads {
        let cwd = Path::new(&thread.cwd);
        let backend = match RemoteForge::detect(cwd).await {
            Ok(backend) => backend,
            Err(error) => {
                write!(
                    body,
                    r#"<section class="panel workspace-output"><h2><a href="/?thread={}">{}</a></h2><p role="alert">{}</p></section>"#,
                    thread.id,
                    escape(&thread.title),
                    escape(error.message())
                )
                .unwrap();
                continue;
            }
        };
        let label = backend.label();
        let item = backend.review_label();
        write!(
            body,
            r#"<section class="panel workspace-output"><h2><a href="/?thread={}">{}</a> <span class="badge">{label}</span></h2>"#,
            thread.id,
            escape(&thread.title)
        )
        .unwrap();
        match backend.reviews(cwd).await {
            Ok(prs) => {
                if prs.is_empty() {
                    write!(body, "<p>No open {item}s.</p>").unwrap();
                }
                for pr in prs {
                    body.push_str("<div>");
                    remote_link(&mut body, &pr.url, &format!("#{} {}", pr.number, pr.title));
                    body.push_str("</div>");
                }
            }
            Err(error) => {
                write!(body, "<p>{}</p>", escape(&format!("{error:#}"))).unwrap();
            }
        }
        write!(
            body,
            r#"<p><a href="/thread/{}/source-control">Open source control for this thread</a></p></section>"#,
            thread.id
        )
        .unwrap();
    }
    Ok(Html(document("Pull requests", &body)))
}

async fn usage_panel(State(app): State<App>) -> PanelResult<Html<String>> {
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
    let plural = |count: usize, singular: &'static str, plural: &'static str| {
        if count == 1 { singular } else { plural }
    };
    let mut body = format!(
        r#"<nav aria-label="Workspace"><a href="/">Threads</a> <a href="/pull-requests">Pull requests</a> <a href="/issues">Issues</a> <a href="/workflows">Workflows</a></nav>
<h1>Usage</h1><section class="panel workspace-output"><h2>Workspace</h2><ul>
<li>{} {}</li><li>{} active {} ({} running)</li><li>{} archived {}</li><li>{} recorded {}</li></ul>
<p class="form-hint">Token usage, pricing, limits, and reset credits are reported by each provider. T3 Code records thread and message counts locally; it does not estimate provider billing.</p></section>"#,
        projects.len(),
        plural(projects.len(), "project", "projects"),
        active.len(),
        plural(active.len(), "thread", "threads"),
        running,
        archived.len(),
        plural(archived.len(), "thread", "threads"),
        messages,
        plural(messages, "message", "messages")
    );
    body.push_str(r#"<section class="panel workspace-output"><h2>Threads by provider</h2>"#);
    if by_provider.is_empty() {
        body.push_str("<p>No threads yet.</p>");
    } else {
        body.push_str("<ul>");
        for (provider, count) in &by_provider {
            write!(body, "<li>{} — {count}</li>", escape(provider)).unwrap();
        }
        body.push_str("</ul>");
    }
    body.push_str("</section>");
    Ok(Html(document("Usage", &body)))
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

fn output(body: &mut String, result: Option<PanelResult<Output>>) {
    match result {
        Some(Ok(result)) => pre(body, "Output", &result.output),
        Some(Err(error)) => pre(body, "Command failed", error.message()),
        None => {}
    }
}

fn panel(title: &str, thread: &Thread, body: &str) -> String {
    let id = thread.id;
    document(
        title,
        &format!(
            r#"<nav aria-label="Workspace">
<a href="/?thread={id}">Thread</a> <a href="/thread/{id}/git">Git</a>
<a href="/thread/{id}/files">Files</a> <a href="/thread/{id}/terminal">Terminal</a>
<a href="/thread/{id}/schedules">Schedules</a> <a href="/thread/{id}/source-control">Source control</a>
</nav><header><h1>{title}</h1><p>{}</p></header>{body}"#,
            escape(&thread.title),
        ),
    )
}

pub(crate) fn error_panel(reason: &str, back: &str) -> String {
    document(
        "Request failed",
        &format!(
            r#"<h1>Request failed</h1><p role="alert">{}</p><p><a href="{}">Back to T3 Code</a></p>"#,
            escape(reason),
            escape(back)
        ),
    )
}

pub(crate) fn document(title: &str, body: &str) -> String {
    document_with_head(title, "", body)
}

fn document_with_head(title: &str, head: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · T3 Code</title><link rel="stylesheet" href="/workbench.css">{head}</head>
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
