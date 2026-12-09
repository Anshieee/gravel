use std::path::Path;

use axum::{
    Form, Router,
    extract::{Path as RoutePath, Query, State},
    response::{Html, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    forge, panels,
    server::{ApiError, App, draft_url, form_response, valid_draft_id, validate_label},
    store::{Project, ProjectScript},
    web::esc,
    workspace::{self, StatusDetail},
    ws,
};

type Result<T> = std::result::Result<T, ApiError>;

pub(crate) struct DraftWorkspace {
    pub status: Option<StatusDetail>,
    pub branches: Vec<String>,
    pub editors: Vec<&'static str>,
    pub scripts: Vec<ProjectScript>,
}

impl DraftWorkspace {
    pub async fn load(app: &App, project: &Project) -> Result<Self> {
        let cwd = Path::new(&project.path);
        let status = workspace::status_detail(cwd)
            .await
            .ok()
            .filter(|status| status.is_repo);
        let branches = if status.is_some() {
            workspace::list_refs(cwd, false)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|branch| branch.name)
                .collect()
        } else {
            Vec::new()
        };
        Ok(Self {
            status,
            branches,
            editors: ws::available_editor_ids(),
            scripts: app.store.project_scripts(project.id)?,
        })
    }
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/project/{id}/editor", post(open_editor))
        .route("/project/{id}/branch", post(switch_branch))
        .route("/project/{id}/publish", post(publish))
        .route("/project/{id}/changes", get(changes))
        .route("/project/{id}/scripts", post(add_script))
        .route("/project/{id}/scripts/{script}/delete", post(delete_script))
}

pub(crate) async fn ensure_scratch(app: &App) -> Result<Project> {
    let dir = ws::data_base(app).join("scratch");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(anyhow::Error::from)?;
    let dir = dir
        .to_str()
        .ok_or_else(|| ApiError::bad("Scratch path must be UTF-8"))?;
    Ok(app.store.add_project(dir, "Scratch")?)
}

fn project(app: &App, id: i64) -> Result<Project> {
    app.store
        .project(id)?
        .ok_or_else(|| ApiError::missing("Project not found"))
}

#[derive(Deserialize)]
struct ReturnToDraft {
    draft: Option<String>,
}

impl ReturnToDraft {
    fn project_url(&self, id: i64) -> String {
        match self.draft.as_deref().filter(|id| valid_draft_id(id)) {
            Some(draft) => draft_url(draft, Some(id), false),
            None => format!("/?project={id}"),
        }
    }
}

#[derive(Deserialize)]
struct EditorForm {
    editor: String,
}

async fn open_editor(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(context): Query<ReturnToDraft>,
    Form(form): Form<EditorForm>,
) -> Response {
    let url = context.project_url(id);
    let result = async {
        let project = project(&app, id)?;
        ws::open_in_editor(&json!({"cwd": project.path, "editor": form.editor}))
            .await
            .map_err(ApiError::bad)?;
        Ok(url.clone())
    }
    .await;
    form_response(result, &url)
}

#[derive(Deserialize)]
struct BranchForm {
    branch: String,
}

async fn switch_branch(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(context): Query<ReturnToDraft>,
    Form(form): Form<BranchForm>,
) -> Response {
    let url = context.project_url(id);
    let result = async {
        let project = project(&app, id)?;
        let cwd = Path::new(&project.path);
        let branches = workspace::list_refs(cwd, false)
            .await
            .map_err(ApiError::operation)?;
        if !branches.iter().any(|branch| branch.name == form.branch) {
            return Err(ApiError::bad("Choose an existing local branch"));
        }
        workspace::switch_ref(cwd, &form.branch)
            .await
            .map_err(ApiError::operation)?;
        Ok(url.clone())
    }
    .await;
    form_response(result, &url)
}

#[derive(Deserialize)]
struct PublishForm {
    name: String,
    visibility: String,
}

async fn publish(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(context): Query<ReturnToDraft>,
    Form(form): Form<PublishForm>,
) -> Response {
    let url = context.project_url(id);
    let result = async {
        let project = project(&app, id)?;
        let name = form.name.trim();
        if name.len() > 200
            || !(1..=2).contains(&name.split('/').count())
            || !name.split('/').all(|part| {
                !part.is_empty()
                    && !part.starts_with('-')
                    && !matches!(part, "." | "..")
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            })
        {
            return Err(ApiError::bad(
                "Enter a GitHub repository name or owner/name",
            ));
        }
        let cwd = Path::new(&project.path);
        let status = workspace::status_detail(cwd)
            .await
            .map_err(ApiError::operation)?;
        if !status.is_repo || status.has_primary_remote || status.ref_name.is_none() {
            return Err(ApiError::conflict(
                "Publish from a Git branch in a repository without a remote",
            ));
        }
        forge::publish_repository(cwd, name, &form.visibility, "origin")
            .await
            .map_err(ApiError::operation)?;
        Ok(url.clone())
    }
    .await;
    form_response(result, &url)
}

async fn changes(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(context): Query<ReturnToDraft>,
) -> Result<Html<String>> {
    let project = project(&app, id)?;
    let cwd = Path::new(&project.path);
    let status = workspace::status_detail(cwd)
        .await
        .map_err(ApiError::operation)?;
    let diff = workspace::diff(cwd).await.map_err(ApiError::operation)?;
    let mut files = String::new();
    for (path, added, removed) in status.files {
        use std::fmt::Write;
        write!(
            files,
            "<li>{} <span>+{added} −{removed}</span></li>",
            esc(&path)
        )
        .unwrap();
    }
    Ok(Html(panels::document(
        "Uncommitted changes",
        &format!(
            r#"<p><a href="{}">Back to {}</a></p><h1>Uncommitted changes</h1><ul>{files}</ul><pre>{}</pre>"#,
            esc(&context.project_url(id)),
            esc(&project.name),
            esc(&diff),
        ),
    )))
}

#[derive(Deserialize)]
struct ScriptForm {
    name: String,
    command: String,
}

async fn add_script(
    State(app): State<App>,
    RoutePath(id): RoutePath<i64>,
    Query(context): Query<ReturnToDraft>,
    Form(form): Form<ScriptForm>,
) -> Response {
    let url = context.project_url(id);
    let result = (|| {
        project(&app, id)?;
        let name = validate_label(&form.name, 96, "Script name")?;
        let command = form.command.trim();
        if command.is_empty() || command.len() > 4096 || command.contains('\0') {
            return Err(ApiError::bad("Enter a command of up to 4096 bytes"));
        }
        if !app.store.add_project_script(id, name, command)? {
            return Err(ApiError::conflict(
                "This project already has a script with that name",
            ));
        }
        Ok(url.clone())
    })();
    form_response(result, &url)
}

async fn delete_script(
    State(app): State<App>,
    RoutePath((id, script)): RoutePath<(i64, i64)>,
    Query(context): Query<ReturnToDraft>,
) -> Response {
    let url = context.project_url(id);
    let result = app
        .store
        .delete_project_script(id, script)
        .map(|()| url.clone())
        .map_err(ApiError::from);
    form_response(result, &url)
}
