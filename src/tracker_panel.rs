use std::fmt::Write;

use axum::{
    Form, Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, Redirect},
    routing::{get, post},
};
use serde::Deserialize;

use crate::{
    issue_tracker::{
        self as tracker, CommentAudience, CommentsPage, CreatedIssue, ErrorReason, IssueCandidates,
        IssueDetail, IssueListInput, IssueListState, IssuePage, IssueUpdatePatch, JiraConfig,
        LinearConfig, ReactionContent, TrackerAvailability, TrackerError, TrackerKind,
        TrackerProbe,
    },
    panels::{document_localized, remote_link},
    server::{ApiError, App},
    store::ThreadIssue,
    web::esc,
};

fn tr(locale: &str, id: &str) -> String {
    crate::i18n::t(locale, id)
}

type Result<T> = std::result::Result<T, ApiError>;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/issues", get(issues))
        .route("/issues/create", post(create_form))
        .route("/issues/comment", post(comment_form))
        .route("/issues/link", post(link_form))
        .route("/thread/{id}/issues/{link_id}/remove", post(unlink_form))
        .route("/api/v1/threads/{id}/issues", post(link_json))
        .route(
            "/api/v1/threads/{id}/issues/{link_id}/remove",
            post(unlink_json),
        )
        .route("/api/v1/issue-trackers", get(available))
        .route("/api/v1/issue-trackers/{kind}", get(probe))
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/issues",
            get(list).post(create),
        )
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/candidates",
            get(candidates),
        )
        .route("/api/v1/issue-trackers/{kind}/issues/{key}", get(detail))
        .route(
            "/api/v1/issue-trackers/{kind}/issues/{key}/comments",
            get(comments),
        )
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/issues/{key}/comment",
            post(comment),
        )
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/issues/{key}/update",
            post(update),
        )
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/issues/{key}/state",
            post(set_state),
        )
        .route(
            "/api/v1/issue-trackers/{kind}/scopes/{scope}/issues/{key}/reaction",
            post(reaction),
        )
}

enum Connection {
    Linear(LinearConfig),
    Jira(JiraConfig),
}

impl Connection {
    fn configured(kind: TrackerKind) -> Result<Self> {
        let connection = match kind {
            TrackerKind::Linear => LinearConfig::from_env().map(|config| config.map(Self::Linear)),
            TrackerKind::Jira => JiraConfig::from_env().map(|config| config.map(Self::Jira)),
        };
        connection.map_err(tracker_error)?.ok_or_else(|| {
            ApiError::conflict(format!(
                "Configure the {} connection on the T3 Code host",
                kind_label(kind)
            ))
        })
    }

    async fn probe(&self) -> Result<TrackerProbe> {
        match self {
            Self::Linear(config) => tracker::linear_probe(config).await,
            Self::Jira(config) => tracker::jira_probe(config).await,
        }
        .map_err(tracker_error)
    }

    async fn list(&self, scope: &str, query: IssueListInput) -> Result<IssuePage> {
        match self {
            Self::Linear(config) => tracker::linear_list_issues(config, scope, &query).await,
            Self::Jira(config) => tracker::jira_list_issues(config, scope, &query).await,
        }
        .map_err(tracker_error)
    }

    async fn detail(&self, key: &str) -> Result<IssueDetail> {
        match self {
            Self::Linear(config) => tracker::linear_get_issue(config, key).await,
            Self::Jira(config) => tracker::jira_get_issue(config, key).await,
        }
        .map_err(tracker_error)
    }

    async fn create(&self, scope: &str, body: NewIssue) -> Result<CreatedIssue> {
        match self {
            Self::Linear(config) => {
                tracker::linear_create_issue(
                    config,
                    scope,
                    &body.title,
                    &body.body,
                    &body.labels,
                    &body.assignees,
                )
                .await
            }
            Self::Jira(config) => {
                tracker::jira_create_issue(
                    config,
                    scope,
                    &body.title,
                    &body.body,
                    &body.labels,
                    &body.assignees,
                    body.issue_type_id.as_deref(),
                )
                .await
            }
        }
        .map_err(tracker_error)
    }

    async fn comment(&self, scope: &str, key: &str, body: NewComment) -> Result<()> {
        match self {
            Self::Linear(config) => {
                tracker::linear_create_comment(config, scope, key, &body.body).await
            }
            Self::Jira(config) => {
                tracker::jira_add_comment(config, scope, key, &body.body, body.audience).await
            }
        }
        .map_err(tracker_error)
    }
}

fn tracker_error(error: TrackerError) -> ApiError {
    if error.reason == ErrorReason::NotFound {
        ApiError::missing(error.to_string())
    } else {
        ApiError::operation(error.into())
    }
}

fn kind_label(kind: TrackerKind) -> &'static str {
    match kind {
        TrackerKind::Linear => "Linear",
        TrackerKind::Jira => "Jira",
    }
}

#[derive(Default, Deserialize)]
struct Search {
    q: Option<String>,
    state: Option<IssueListState>,
    cursor: Option<String>,
    limit: Option<usize>,
}

impl Search {
    fn input(&self) -> IssueListInput {
        IssueListInput {
            query: self.q.clone(),
            state: self.state.unwrap_or(IssueListState::Open),
            cursor: self.cursor.clone(),
            limit: self.limit.unwrap_or(tracker::DEFAULT_LIMIT),
            ..IssueListInput::default()
        }
    }
}

#[derive(Deserialize)]
struct NewIssue {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    assignees: Vec<String>,
    issue_type_id: Option<String>,
}

#[derive(Deserialize)]
struct NewComment {
    body: String,
    audience: Option<CommentAudience>,
}

#[derive(Deserialize)]
struct Cursor {
    cursor: Option<String>,
}

#[derive(Deserialize)]
struct NewState {
    state: String,
}

#[derive(Deserialize)]
struct Reaction {
    subject_id: Option<String>,
    content: ReactionContent,
    reacted: bool,
}

async fn available() -> Json<Vec<TrackerAvailability>> {
    Json(tracker::tracker_availability())
}

async fn probe(Path(kind): Path<TrackerKind>) -> Result<Json<TrackerProbe>> {
    Ok(Json(Connection::configured(kind)?.probe().await?))
}

async fn list(
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Query(search): Query<Search>,
) -> Result<Json<IssuePage>> {
    Ok(Json(
        Connection::configured(kind)?
            .list(&scope, search.input())
            .await?,
    ))
}

async fn detail(Path((kind, key)): Path<(TrackerKind, String)>) -> Result<Json<IssueDetail>> {
    Ok(Json(Connection::configured(kind)?.detail(&key).await?))
}

async fn comments(
    Path((kind, key)): Path<(TrackerKind, String)>,
    Query(cursor): Query<Cursor>,
) -> Result<Json<CommentsPage>> {
    let cursor = cursor.cursor.as_deref();
    let page = match Connection::configured(kind)? {
        Connection::Linear(config) => tracker::linear_list_comments(&config, &key, cursor).await,
        Connection::Jira(config) => tracker::jira_list_comments(&config, &key, cursor).await,
    }
    .map_err(tracker_error)?;
    Ok(Json(page))
}

async fn candidates(
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Query(search): Query<Search>,
) -> Result<Json<IssueCandidates>> {
    let options = match Connection::configured(kind)? {
        Connection::Linear(config) => tracker::linear_candidates(&config, &scope).await,
        Connection::Jira(config) => {
            tracker::jira_candidates(&config, &scope, search.q.as_deref()).await
        }
    }
    .map_err(tracker_error)?;
    Ok(Json(options))
}

async fn create(
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Json(body): Json<NewIssue>,
) -> Result<(StatusCode, Json<CreatedIssue>)> {
    let issue = Connection::configured(kind)?.create(&scope, body).await?;
    Ok((StatusCode::CREATED, Json(issue)))
}

async fn comment(
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<NewComment>,
) -> Result<StatusCode> {
    Connection::configured(kind)?
        .comment(&scope, &key, body)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update(
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(patch): Json<IssueUpdatePatch>,
) -> Result<StatusCode> {
    match Connection::configured(kind)? {
        Connection::Linear(config) => {
            tracker::linear_update_issue(&config, &scope, &key, &patch).await
        }
        Connection::Jira(config) => tracker::jira_update_issue(&config, &scope, &key, &patch).await,
    }
    .map_err(tracker_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_state(
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<NewState>,
) -> Result<StatusCode> {
    match Connection::configured(kind)? {
        Connection::Linear(config) => {
            tracker::linear_set_state(&config, &scope, &key, &body.state).await
        }
        Connection::Jira(config) => {
            tracker::jira_set_state(&config, &scope, &key, &body.state).await
        }
    }
    .map_err(tracker_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reaction(
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<Reaction>,
) -> Result<StatusCode> {
    let Connection::Linear(config) = Connection::configured(kind)? else {
        return Err(ApiError::bad(
            "This issue tracker does not support reactions",
        ));
    };
    tracker::linear_set_reaction(
        &config,
        &scope,
        &key,
        body.subject_id.as_deref(),
        body.content,
        body.reacted,
    )
    .await
    .map_err(tracker_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct IssueView {
    kind: Option<TrackerKind>,
    scope: Option<String>,
    key: Option<String>,
    q: Option<String>,
    cursor: Option<String>,
    comments_cursor: Option<String>,
    #[serde(default)]
    all: bool,
}

fn issue_url(kind: TrackerKind, pairs: &[(&str, &str)]) -> String {
    let mut url =
        reqwest::Url::parse("http://localhost/issues").expect("Static issue URL is valid");
    url.query_pairs_mut()
        .append_pair("kind", kind.as_str())
        .extend_pairs(pairs.iter().copied());
    format!(
        "/issues?{}",
        url.query().expect("The query includes the tracker kind")
    )
}

pub(crate) fn linked_issue_url(issue: &ThreadIssue) -> String {
    let kind = match issue.tracker.as_str() {
        "linear" => TrackerKind::Linear,
        "jira" => TrackerKind::Jira,
        _ => return "/issues".into(),
    };
    issue_url(kind, &[("scope", &issue.scope), ("key", &issue.key)])
}

fn tracker_option(locale: &str, available: &TrackerAvailability, kind: Option<TrackerKind>) -> String {
    let label = kind_label(available.tracker);
    let value = available.tracker.as_str();
    let selection = if Some(available.tracker) == kind {
        " selected"
    } else {
        ""
    };
    let disabled = if available.configured {
        ""
    } else {
        " disabled"
    };
    let suffix = if available.configured {
        String::new()
    } else {
        format!(" ({})", tr(locale, "local.not_configured"))
    };
    format!(r#"<option value="{value}"{selection}{disabled}>{label}{suffix}</option>"#)
}

async fn issues(
    State(app): State<App>,
    headers: HeaderMap,
    Query(view): Query<IssueView>,
) -> Html<String> {
    let locale = crate::settings_ui::locale_for_request(&app, &headers);
    let available = tracker::tracker_availability();
    let placeholder = if view.kind.is_none() {
        format!(
            r#"<option value="" disabled selected>{}</option>"#,
            tr(locale, "local.select_a_tracker")
        )
    } else {
        String::new()
    };
    let options = format!(
        "{placeholder}{}",
        available
            .iter()
            .map(|item| tracker_option(locale, item, view.kind))
            .collect::<String>()
    );
    let q = esc(view.q.as_deref().unwrap_or_default());
    let scope = esc(view.scope.as_deref().unwrap_or_default());
    let checked = if view.all { " checked" } else { "" };
    let mut body = format!(
        r#"<nav aria-label="Workspace"><a href="/">{}</a> <a href="/pull-requests">{}</a> <a href="/usage">{}</a></nav>
<h1>{}</h1><form class="panel stacked-form" action="/issues" method="get">
<div class="field"><label for="issues-tracker">{}</label><select id="issues-tracker" name="kind" required>{options}</select></div>
<div class="field"><label for="issues-scope">{}</label><input id="issues-scope" type="text" name="scope" value="{scope}" required autocomplete="off"></div>
<div class="field"><label for="issues-q">{}</label><input id="issues-q" type="text" name="q" value="{q}" maxlength="200" autocomplete="off"></div>
<label class="checkbox-row"><input type="checkbox" value="true" name="all"{checked}> {}</label>
<button class="btn btn-primary" type="submit">{}</button></form>"#,
        tr(locale, "threads"),
        tr(locale, "pull_requests"),
        tr(locale, "usage"),
        tr(locale, "issue_trackers"),
        tr(locale, "local.tracker"),
        tr(locale, "local.team_or_project_key"),
        tr(locale, "search_issues"),
        tr(locale, "local.include_closed_issues"),
        tr(locale, "search"),
    );
    for unavailable in available.iter().filter(|item| !item.configured) {
        if let Some(reason) = &unavailable.detail {
            write!(body, "<p>{}</p>", esc(reason)).unwrap();
        }
    }
    for configured in available.iter().filter(|item| item.configured) {
        let link = esc(&issue_url(configured.tracker, &[]));
        let label = kind_label(configured.tracker);
        let browse = crate::i18n::t_with(locale, "local.browse_teams", &[("label", label)]);
        write!(body, r#"<p><a href="{link}">{browse}</a></p>"#).unwrap();
    }
    if let Some(kind) = view.kind
        && let Err(error) = render_issues(&mut body, &app, kind, &view, locale).await
    {
        write!(body, r#"<p role="alert">{}</p>"#, esc(error.message())).unwrap();
    }
    Html(document_localized(locale, &tr(locale, "issue_trackers"), &body))
}

async fn render_issues(
    body: &mut String,
    app: &App,
    kind: TrackerKind,
    view: &IssueView,
    locale: &str,
) -> Result<()> {
    let connection = Connection::configured(kind)?;
    if let Some(key) = view.key.as_deref() {
        let issue = connection.detail(key).await?;
        let page = if let Some(cursor) = view.comments_cursor.as_deref() {
            let page = match &connection {
                Connection::Linear(config) => {
                    tracker::linear_list_comments(config, key, Some(cursor)).await
                }
                Connection::Jira(config) => {
                    tracker::jira_list_comments(config, key, Some(cursor)).await
                }
            }
            .map_err(tracker_error)?;
            Some(page)
        } else {
            None
        };
        render_detail(body, &issue, page, locale);
        let threads = app.store.threads(false)?;
        if !threads.is_empty() {
            let summary = &issue.summary;
            write!(
                body,
                r#"<section class="panel workspace-output"><h2>{}</h2>
<form class="workspace-forms" action="/issues/link" method="post">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="key" value="{}">
<label>{} <select name="thread_id" required>"#,
                tr(locale, "local.link_to_thread"),
                kind.as_str(),
                esc(&summary.key),
                tr(locale, "thread"),
            )
            .unwrap();
            for thread in threads {
                write!(
                    body,
                    r#"<option value="{}">#{} {}</option>"#,
                    thread.id,
                    thread.id,
                    esc(&thread.title)
                )
                .unwrap();
            }
            write!(
                body,
                r#"</select></label><button class="btn btn-primary" type="submit">{}</button></form></section>"#,
                tr(locale, "local.link_issue")
            )
            .unwrap();
        }
    } else if let Some(scope) = view
        .scope
        .as_deref()
        .filter(|scope| !scope.trim().is_empty())
    {
        let query = IssueListInput {
            state: if view.all {
                IssueListState::All
            } else {
                IssueListState::Open
            },
            query: view.q.clone(),
            cursor: view.cursor.clone(),
            ..IssueListInput::default()
        };
        let page = connection.list(scope, query).await?;
        render_results(body, kind, scope, view, page, locale);
    } else {
        let profile = connection.probe().await?;
        write!(
            body,
            r#"<section class="panel workspace-output"><h2>{}</h2>"#,
            kind_label(kind)
        )
        .unwrap();
        if profile.scopes.is_empty() {
            write!(
                body,
                "<p>{}</p>",
                tr(locale, "local.no_teams_or_projects")
            )
            .unwrap();
        }
        for scope in profile.scopes {
            let link = esc(&issue_url(kind, &[("scope", &scope.key)]));
            write!(
                body,
                r#"<p><a href="{link}">{} {}</a></p>"#,
                esc(&scope.key),
                esc(&scope.name)
            )
            .unwrap();
        }
        body.push_str("</section>");
    }
    Ok(())
}

fn render_results(
    body: &mut String,
    kind: TrackerKind,
    scope: &str,
    view: &IssueView,
    page: IssuePage,
    locale: &str,
) {
    write!(
        body,
        r#"<section class="panel workspace-output"><h2>{}</h2>"#,
        tr(locale, "issues")
    )
    .unwrap();
    if page.items.is_empty() {
        write!(body, "<p>{}</p>", tr(locale, "local.no_matching_issues")).unwrap();
    }
    for issue in page.items {
        let link = esc(&issue_url(kind, &[("scope", scope), ("key", &issue.key)]));
        write!(
            body,
            r#"<p><a href="{link}">{} {}</a> <span class="badge">{}</span></p>"#,
            esc(&issue.display_key),
            esc(&issue.title),
            esc(&issue.state.name)
        )
        .unwrap();
    }
    if let Some(cursor) = page.next_cursor {
        let link = esc(&issue_url(
            kind,
            &[
                ("scope", scope),
                ("cursor", &cursor),
                ("q", view.q.as_deref().unwrap_or_default()),
                ("all", if view.all { "true" } else { "false" }),
            ],
        ));
        write!(
            body,
            r#"<p><a href="{link}">{}</a></p>"#,
            tr(locale, "next_page")
        )
        .unwrap();
    }
    let scope = esc(scope);
    let kind = kind.as_str();
    write!(
        body,
        r#"</section>
<details class="panel workspace-output"><summary>{}</summary>
<form class="workspace-forms" action="/issues/create" method="post">
<input type="hidden" name="kind" value="{kind}">
<input type="hidden" name="scope" value="{scope}">
<label>{} <input type="text" name="title" required maxlength="1024"></label>
<label>{} <textarea name="body" rows="5"></textarea></label>
<button class="btn btn-primary" type="submit">{}</button></form></details>"#,
        tr(locale, "local.create_issue"),
        tr(locale, "title"),
        tr(locale, "description"),
        tr(locale, "local.create_issue"),
    )
    .unwrap();
}

fn render_detail(
    body: &mut String,
    issue: &IssueDetail,
    older_comments: Option<CommentsPage>,
    locale: &str,
) {
    let summary = &issue.summary;
    let kind = summary.tracker;
    let key = esc(&summary.key);
    let scope = esc(&summary.scope);
    let label = kind_label(kind);
    write!(
        body,
        r#"<article class="panel workspace-output"><h2>{} {}</h2>
<p><span class="badge">{}</span> "#,
        esc(&summary.display_key),
        esc(&summary.title),
        esc(&summary.state.name)
    )
    .unwrap();
    remote_link(
        body,
        &summary.url,
        &crate::i18n::t_with(locale, "local.open_in", &[("label", label)]),
    );
    write!(body, "</p><pre>{}</pre>", esc(&issue.body)).unwrap();
    for review in &issue.linked_pull_requests {
        body.push_str("<p>");
        remote_link(
            body,
            &review.url,
            &format!("#{} {}", review.number, review.title),
        );
        body.push_str("</p>");
    }
    write!(
        body,
        "<h3>{}</h3>",
        tr(locale, "comments")
    )
    .unwrap();
    let (comments, cursor) = older_comments.as_ref().map_or(
        (&issue.comments, issue.comments_cursor.as_deref()),
        |page| (&page.comments, page.next_cursor.as_deref()),
    );
    if comments.is_empty() {
        write!(body, "<p>{}</p>", tr(locale, "no_comments_yet")).unwrap();
    }
    for comment in comments {
        let user = comment
            .author
            .as_ref()
            .map_or(tr(locale, "unknown_author"), |author| {
                author
                    .name
                    .clone()
                    .unwrap_or_else(|| author.login.clone())
            });
        let internal = if comment.internal {
            format!(" · {}", tr(locale, "internal_note"))
        } else {
            String::new()
        };
        write!(
            body,
            "<p><strong>{}</strong> {}{internal}</p><pre>{}</pre>",
            esc(&user),
            esc(&comment.created_at),
            esc(&comment.body)
        )
        .unwrap();
    }
    if let Some(cursor) = cursor {
        let link = esc(&issue_url(
            kind,
            &[
                ("scope", &summary.scope),
                ("key", &summary.key),
                ("comments_cursor", cursor),
            ],
        ));
        write!(
            body,
            r#"<p><a href="{link}">{}</a></p>"#,
            tr(locale, "load_older_comments")
        )
        .unwrap();
    }
    if issue.capabilities.comment && issue.viewer_permissions.comment {
        let audience = if issue.comment_audiences {
            format!(
                r#"<label>{} <select name="audience"><option value="internal">{}</option><option value="public">{}</option></select></label>"#,
                tr(locale, "local.audience"),
                tr(locale, "local.internal_note"),
                tr(locale, "local.customer"),
            )
        } else {
            String::new()
        };
        let kind = kind.as_str();
        write!(body, r#"<form class="workspace-forms" action="/issues/comment" method="post">
<input type="hidden" name="kind" value="{kind}"><input type="hidden" name="scope" value="{scope}">
<input type="hidden" name="key" value="{key}">{audience}
<label>{} <textarea name="body" required rows="4"></textarea></label><button class="btn btn-primary" type="submit">{}</button>
</form>"#, tr(locale, "local.new_comment"), tr(locale, "post_comment")).unwrap();
    }
    body.push_str("</article>");
}

#[derive(Deserialize)]
struct IssueForm {
    kind: TrackerKind,
    scope: String,
    title: String,
    #[serde(default)]
    body: String,
}

async fn create_form(Form(form): Form<IssueForm>) -> Result<Redirect> {
    let issue = Connection::configured(form.kind)?
        .create(
            &form.scope,
            NewIssue {
                title: form.title,
                body: form.body,
                labels: vec![],
                assignees: vec![],
                issue_type_id: None,
            },
        )
        .await?;
    Ok(Redirect::to(&issue_url(
        form.kind,
        &[("scope", &form.scope), ("key", &issue.key)],
    )))
}

#[derive(Deserialize)]
struct CommentForm {
    kind: TrackerKind,
    scope: String,
    key: String,
    body: String,
    audience: Option<CommentAudience>,
}

async fn comment_form(Form(form): Form<CommentForm>) -> Result<Redirect> {
    Connection::configured(form.kind)?
        .comment(
            &form.scope,
            &form.key,
            NewComment {
                body: form.body,
                audience: form.audience,
            },
        )
        .await?;
    Ok(Redirect::to(&issue_url(
        form.kind,
        &[("scope", &form.scope), ("key", &form.key)],
    )))
}

#[derive(Deserialize)]
struct IssueLink {
    kind: TrackerKind,
    key: String,
}

#[derive(Deserialize)]
struct LinkForm {
    thread_id: i64,
    kind: TrackerKind,
    key: String,
}

async fn link_issue(app: &App, thread_id: i64, form: IssueLink) -> Result<()> {
    app.thread(thread_id)?;
    let detail = Connection::configured(form.kind)?
        .detail(&form.key)
        .await?
        .summary;
    if !app.store.link_issue_with_host(
        thread_id,
        form.kind.as_str(),
        &detail.host,
        &detail.scope,
        &detail.key,
        &detail.title,
    )? {
        return Err(ApiError::conflict(
            "This thread already has 100 linked issues",
        ));
    }
    let _ = app.updates.send(thread_id);
    Ok(())
}

async fn link_form(State(app): State<App>, Form(form): Form<LinkForm>) -> Result<Redirect> {
    link_issue(
        &app,
        form.thread_id,
        IssueLink {
            kind: form.kind,
            key: form.key,
        },
    )
    .await?;
    Ok(Redirect::to(&format!("/?thread={}", form.thread_id)))
}

async fn link_json(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(form): Json<IssueLink>,
) -> Result<StatusCode> {
    link_issue(&app, id, form).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn unlink_issue(app: &App, thread_id: i64, link_id: i64) -> Result<()> {
    if !app.store.unlink_issue(thread_id, link_id)? {
        return Err(ApiError::missing("Linked issue not found"));
    }
    let _ = app.updates.send(thread_id);
    Ok(())
}

async fn unlink_form(
    State(app): State<App>,
    Path((id, link_id)): Path<(i64, i64)>,
) -> Result<Redirect> {
    unlink_issue(&app, id, link_id)?;
    Ok(Redirect::to(&format!("/?thread={id}")))
}

async fn unlink_json(
    State(app): State<App>,
    Path((id, link_id)): Path<(i64, i64)>,
) -> Result<StatusCode> {
    unlink_issue(&app, id, link_id)?;
    Ok(StatusCode::NO_CONTENT)
}
