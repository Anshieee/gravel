use std::fmt::Write;

use axum::{
    Extension, Form, Router,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    auth::Principal,
    provider::{self, ProviderInfo},
    server::{ApiError, App, NewProject},
    settings_ui::theme_from_headers,
    store::Project,
    web::{esc, provider_avatar, symbol},
    ws,
};

const COOKIE: &str = "workbench_onboarded";

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/welcome", get(welcome).post(start))
        .route("/welcome/project", axum::routing::post(add_project))
}

pub(crate) fn completed(headers: &HeaderMap) -> bool {
    headers.get_all(header::COOKIE).iter().any(|field| {
        field.to_str().is_ok_and(|cookies| {
            cookies
                .split(';')
                .any(|cookie| cookie.trim().split_once('=') == Some((COOKIE, "1")))
        })
    })
}

#[derive(Default, Deserialize)]
struct WelcomeQuery {
    #[serde(default)]
    scan: bool,
    project: Option<i64>,
}

async fn welcome(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Query(query): Query<WelcomeQuery>,
) -> Result<Html<String>, ApiError> {
    let projects = app.store.projects()?;
    let scan = if query.scan && principal.operates() {
        Some(ws::agent_sessions_scan(&app).await)
    } else {
        None
    };
    Ok(Html(render(
        &app,
        &headers,
        principal,
        &projects,
        query.project,
        scan.as_ref(),
        None,
    )))
}

pub(crate) fn first_run(app: &App, headers: &HeaderMap, principal: Principal) -> Html<String> {
    Html(render(app, headers, principal, &[], None, None, None))
}

async fn add_project(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<NewProject>,
) -> Result<Response, ApiError> {
    match app.add_project(form).await {
        Ok(project) => {
            Ok(Redirect::to(&format!("/welcome?project={}", project.id)).into_response())
        }
        Err(error) => Ok((
            error.status(),
            Html(render(
                &app,
                &headers,
                principal,
                &app.store.projects()?,
                None,
                None,
                Some(error.message()),
            )),
        )
            .into_response()),
    }
}

#[derive(Deserialize)]
struct StartForm {
    project: Option<i64>,
}

async fn start(State(app): State<App>, Form(form): Form<StartForm>) -> Result<Response, ApiError> {
    let url = match form.project {
        Some(id) if app.store.project(id)?.is_some() => format!("/new?project={id}"),
        Some(_) => return Err(ApiError::missing("Project not found")),
        None => "/".into(),
    };
    let mut response = Redirect::to(&url).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(
            "workbench_onboarded=1; Path=/; Max-Age=31536000; SameSite=Lax; HttpOnly",
        ),
    );
    Ok(response)
}

fn tr(locale: &str, id: &str) -> String {
    crate::i18n::t(locale, id)
}

fn render(
    app: &App,
    headers: &HeaderMap,
    principal: Principal,
    projects: &[Project],
    selected: Option<i64>,
    scan: Option<&Value>,
    error: Option<&str>,
) -> String {
    let locale = crate::settings_ui::locale_for_request(app, headers);
    let providers = provider::providers();
    let primary = ["claude", "codex", "opencode"];
    let installed = providers
        .iter()
        .filter(|row| primary.contains(&row.id) && row.available)
        .count();
    let setup = tr(locale, "set_up_agents");
    let headline = match installed {
        0 => format!("{setup} <span>{}</span>", tr(locale, "local.install_and_sign_in")),
        1 => format!("{setup} <span>{}</span>", tr(locale, "local.one_agent_installed")),
        count => format!(
            "{setup} <span>{}</span>",
            crate::i18n::t_with(
                locale,
                "local.agents_installed",
                &[("count", &count.to_string())],
            )
        ),
    };
    let mut out = format!(
        r#"<!doctype html><html lang="{locale}" data-appearance-mode="{}"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Welcome · T3 Code</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="welcome-page">
<header class="welcome-header"><h1>{headline}</h1><a class="btn" href="/settings/providers">{}</a></header>
<section class="welcome-section" aria-labelledby="welcome-agents"><h2 id="welcome-agents">{}</h2><div>"#,
        theme_from_headers(headers).as_str(),
        tr(locale, "local.manage_agents"),
        tr(locale, "agents"),
    );
    for id in primary {
        if let Some(agent) = providers.iter().find(|item| item.id == id) {
            out.push_str(&agent_row(locale, agent));
        }
    }
    write!(
        out,
        r#"<details class="welcome-extra"><summary>{}</summary>"#,
        tr(locale, "add_more_agents")
    )
    .unwrap();
    for agent in providers
        .iter()
        .filter(|row| !primary.contains(&row.id) && row.id != "codex-app")
    {
        out.push_str(&agent_row(locale, agent));
    }
    write!(
        out,
        r#"</details></div></section>
<section class="welcome-section" aria-labelledby="welcome-projects"><h2 id="welcome-projects">{}</h2><div>"#,
        tr(locale, "projects")
    )
    .unwrap();
    if let Some(error) = error {
        write!(
            out,
            r#"<p class="welcome-error" role="alert">{}</p>"#,
            esc(error)
        )
        .unwrap();
    }
    if principal.operates() {
        write!(
            out,
            r#"<div class="welcome-row">
{}<div><h3>{}</h3><p>{}</p></div>
<a class="btn" href="/welcome?scan=true">{}</a></div>"#,
            symbol("folder"),
            tr(locale, "bring_in_projects"),
            tr(locale, "local.find_session_folders"),
            tr(locale, "find_my_projects"),
        )
        .unwrap();
        if let Some(scan) = scan {
            out.push_str(&discovered_projects(locale, scan));
        }
        write!(
            out,
            r#"<details class="welcome-extra"><summary>{}</summary>
<form class="welcome-add-form" method="post" action="/welcome/project">
<label>{} <input name="path" required autocomplete="off"></label>
<label>{} <input name="name" autocomplete="off"></label>
<button type="submit" class="btn">{}</button>
</form></details>"#,
            tr(locale, "add_a_project"),
            tr(locale, "project_folder"),
            tr(locale, "name"),
            tr(locale, "add_project"),
        )
        .unwrap();
    }
    if principal.operates() && !projects.is_empty() {
        write!(
            out,
            r#"<label class="welcome-project-choice">{} <select name="project" form="welcome-start">
<option value="">{}</option>"#,
            tr(locale, "local.start_in"),
            tr(locale, "workspace"),
        )
        .unwrap();
        for project in projects {
            let selected = if Some(project.id) == selected {
                " selected"
            } else {
                ""
            };
            write!(
                out,
                r#"<option value="{}"{selected}>{}</option>"#,
                project.id,
                esc(&project.name)
            )
            .unwrap();
        }
        out.push_str("</select></label>");
    }
    out.push_str("</div></section>");
    if principal.operates() {
        let label = if installed > 0 {
            tr(locale, "start")
        } else {
            tr(locale, "start_without_agent")
        };
        write!(
            out,
            r#"<form class="welcome-actions" method="post" action="/welcome" id="welcome-start">
<button class="btn btn-primary" type="submit">{label}</button></form>"#
        )
        .unwrap();
    } else {
        write!(
            out,
            r#"<div class="welcome-actions"><a class="btn" href="/">{}</a></div>"#,
            tr(locale, "local.open_workspace")
        )
        .unwrap();
    }
    out.push_str("</main></body></html>");
    out
}

fn agent_row(locale: &str, agent: &ProviderInfo) -> String {
    let status = if agent.available {
        tr(locale, "installed")
    } else {
        tr(locale, "not_installed")
    };
    format!(
        r#"<div class="welcome-row welcome-agent">
{}<div><h3>{}</h3><p data-available="{}">{status}</p></div></div>"#,
        provider_avatar(agent.id, agent.label),
        esc(agent.label),
        agent.available
    )
}

fn discovered_projects(locale: &str, scan: &Value) -> String {
    let mut out = String::new();
    let rows = scan["candidates"].as_array().into_iter().flatten();
    for project in rows {
        let Some(path) = project["path"].as_str() else {
            continue;
        };
        let title = project["title"].as_str().unwrap_or(path);
        let choice = if project["projectId"].is_string() {
            format!("<span>{}</span>", tr(locale, "added"))
        } else {
            format!(
                r#"<form method="post" action="/welcome/project">
<input type="hidden" name="path" value="{}"><button class="btn" type="submit">{}</button></form>"#,
                esc(path),
                tr(locale, "add"),
            )
        };
        let metadata = project["git"]["repository"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map_or_else(
                || path.to_owned(),
                |repository| format!("{path} · {repository}"),
            );
        write!(out, r#"<div class="welcome-row welcome-found">{}<div><h3>{}</h3><p>{}</p></div>{choice}</div>"#,
            symbol("folder"), esc(title), esc(&metadata)).unwrap();
    }
    if out.is_empty() {
        write!(
            out,
            r#"<p class="welcome-note">{}</p>"#,
            tr(locale, "local.no_projects_found")
        )
        .unwrap();
    }
    if scan["truncated"] == true {
        write!(
            out,
            r#"<p class="welcome-note">{}</p>"#,
            tr(locale, "local.scan_limit_reached")
        )
        .unwrap();
    }
    out
}
