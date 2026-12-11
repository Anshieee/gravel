use std::fmt::Write;

use axum::{
    Form, Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, Redirect},
    routing::{get, post},
};
use serde::Deserialize;

use crate::{
    issue_tracker::{
        self as tracker, CommentAudience, CommentsPage, CreatedIssue, ErrorReason, IssueActor,
        IssueCandidates, IssueDetail, IssueListInput, IssueListState, IssuePage, IssueReaction,
        IssueState, IssueSummary, IssueUpdatePatch, JiraConfig, LinearConfig, ReactionContent,
        TrackerAvailability,
        TrackerError, TrackerKind, TrackerProbe,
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
        .route("/issues/update", post(update_form))
        .route("/issues/state", post(state_form))
        .route("/issues/reaction", post(reaction_form))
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
    fn configured(app: &App, kind: TrackerKind) -> Result<Self> {
        // Same resolution chain as the WS issues methods: first stored
        // account, else the host-env credential.
        match crate::ws::resolve_tracker_connection(app, kind) {
            Ok(crate::ws::WsTracker::Linear(config)) => Ok(Self::Linear(config)),
            Ok(crate::ws::WsTracker::Jira(config)) => Ok(Self::Jira(config)),
            Err(error) => Err(ApiError::conflict(error)),
        }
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

    async fn update(&self, scope: &str, key: &str, patch: &IssueUpdatePatch) -> Result<()> {
        match self {
            Self::Linear(config) => tracker::linear_update_issue(config, scope, key, patch).await,
            Self::Jira(config) => tracker::jira_update_issue(config, scope, key, patch).await,
        }
        .map_err(tracker_error)
    }

    async fn set_state(&self, scope: &str, key: &str, state: &str) -> Result<()> {
        match self {
            Self::Linear(config) => tracker::linear_set_state(config, scope, key, state).await,
            Self::Jira(config) => tracker::jira_set_state(config, scope, key, state).await,
        }
        .map_err(tracker_error)
    }

    async fn react(
        &self,
        scope: &str,
        key: &str,
        subject_id: Option<&str>,
        content: ReactionContent,
        reacted: bool,
    ) -> Result<()> {
        match self {
            Self::Linear(config) => {
                tracker::linear_set_reaction(config, scope, key, subject_id, content, reacted)
                    .await
                    .map_err(tracker_error)
            }
            Self::Jira(_) => Err(ApiError::bad(
                "This issue tracker does not support reactions",
            )),
        }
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

async fn probe(
    State(app): State<App>,
    Path(kind): Path<TrackerKind>,
) -> Result<Json<TrackerProbe>> {
    Ok(Json(Connection::configured(&app, kind)?.probe().await?))
}

async fn list(
    State(app): State<App>,
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Query(search): Query<Search>,
) -> Result<Json<IssuePage>> {
    Ok(Json(
        Connection::configured(&app, kind)?
            .list(&scope, search.input())
            .await?,
    ))
}

async fn detail(
    State(app): State<App>,
    Path((kind, key)): Path<(TrackerKind, String)>,
) -> Result<Json<IssueDetail>> {
    Ok(Json(Connection::configured(&app, kind)?.detail(&key).await?))
}

async fn comments(
    State(app): State<App>,
    Path((kind, key)): Path<(TrackerKind, String)>,
    Query(cursor): Query<Cursor>,
) -> Result<Json<CommentsPage>> {
    let cursor = cursor.cursor.as_deref();
    let page = match Connection::configured(&app, kind)? {
        Connection::Linear(config) => tracker::linear_list_comments(&config, &key, cursor).await,
        Connection::Jira(config) => tracker::jira_list_comments(&config, &key, cursor).await,
    }
    .map_err(tracker_error)?;
    Ok(Json(page))
}

async fn candidates(
    State(app): State<App>,
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Query(search): Query<Search>,
) -> Result<Json<IssueCandidates>> {
    let options = match Connection::configured(&app, kind)? {
        Connection::Linear(config) => tracker::linear_candidates(&config, &scope).await,
        Connection::Jira(config) => {
            tracker::jira_candidates(&config, &scope, search.q.as_deref()).await
        }
    }
    .map_err(tracker_error)?;
    Ok(Json(options))
}

async fn create(
    State(app): State<App>,
    Path((kind, scope)): Path<(TrackerKind, String)>,
    Json(body): Json<NewIssue>,
) -> Result<(StatusCode, Json<CreatedIssue>)> {
    let issue = Connection::configured(&app, kind)?.create(&scope, body).await?;
    Ok((StatusCode::CREATED, Json(issue)))
}

async fn comment(
    State(app): State<App>,
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<NewComment>,
) -> Result<StatusCode> {
    Connection::configured(&app, kind)?
        .comment(&scope, &key, body)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn update(
    State(app): State<App>,
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(patch): Json<IssueUpdatePatch>,
) -> Result<StatusCode> {
    Connection::configured(&app, kind)?
        .update(&scope, &key, &patch)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_state(
    State(app): State<App>,
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<NewState>,
) -> Result<StatusCode> {
    Connection::configured(&app, kind)?
        .set_state(&scope, &key, &body.state)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reaction(
    State(app): State<App>,
    Path((kind, scope, key)): Path<(TrackerKind, String, String)>,
    Json(body): Json<Reaction>,
) -> Result<StatusCode> {
    Connection::configured(&app, kind)?
        .react(
            &scope,
            &key,
            body.subject_id.as_deref(),
            body.content,
            body.reacted,
        )
        .await?;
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
    // A stored account (Settings → Integrations connect) counts as
    // configured here too, not just the host-env credential.
    let available: Vec<TrackerAvailability> = tracker::tracker_availability()
        .into_iter()
        .map(|mut item| {
            if !item.configured
                && crate::ws::resolve_tracker_connection(&app, item.tracker).is_ok()
            {
                item.configured = true;
                item.detail = None;
            }
            item
        })
        .collect();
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
    let connection = Connection::configured(&app, kind)?;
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
        let candidates = if (issue.capabilities.labels && issue.viewer_permissions.labels)
            || (issue.capabilities.assignees && issue.viewer_permissions.assignees)
        {
            match &connection {
                Connection::Linear(config) => {
                    tracker::linear_candidates(config, &issue.summary.scope).await.ok()
                }
                Connection::Jira(config) => {
                    tracker::jira_candidates(config, &issue.summary.scope, None)
                        .await
                        .ok()
                }
            }
        } else {
            None
        };
        render_detail(body, &app, &issue, page, candidates.as_ref(), locale);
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
        let candidates = match &connection {
            Connection::Linear(config) => tracker::linear_candidates(config, scope).await.ok(),
            Connection::Jira(config) => tracker::jira_candidates(config, scope, None).await.ok(),
        };
        render_results(body, kind, scope, view, page, candidates.as_ref(), locale);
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
    candidates: Option<&IssueCandidates>,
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
    let mut pickers = String::new();
    if let Some(candidates) = candidates {
        if !candidates.labels.is_empty() {
            pickers.push_str(&format!("<p>{}</p>", tr(locale, "local.labels")));
            for label in &candidates.labels {
                let _ = write!(
                    pickers,
                    r#"<label class="checkbox-row"><input type="checkbox" name="label" value="{}"> {}</label>"#,
                    esc(&label.name),
                    esc(&label.name),
                );
            }
        }
        if !candidates.assignees.is_empty() {
            pickers.push_str(&format!("<p>{}</p>", tr(locale, "local.assignees")));
            for assignee in &candidates.assignees {
                let _ = write!(
                    pickers,
                    r#"<label class="checkbox-row"><input type="checkbox" name="assignee" value="{}"> @{} {}</label>"#,
                    esc(&assignee.id),
                    esc(&assignee.login),
                    esc(assignee.name.as_deref().unwrap_or_default()),
                );
            }
        }
    }
    write!(
        body,
        r#"</section>
<details class="panel workspace-output"><summary>{}</summary>
<form class="workspace-forms" action="/issues/create" method="post">
<input type="hidden" name="kind" value="{kind}">
<input type="hidden" name="scope" value="{scope}">
<label>{} <input type="text" name="title" required maxlength="1024"></label>
<label>{} <textarea name="body" rows="5"></textarea></label>
{pickers}
<button class="btn btn-primary" type="submit">{}</button></form></details>"#,
        tr(locale, "local.create_issue"),
        tr(locale, "title"),
        tr(locale, "description"),
        tr(locale, "local.create_issue"),
        pickers = pickers,
    )
    .unwrap();
}

fn reaction_emoji_for(content: &str) -> &'static str {
    match content {
        "thumbs-up" => ReactionContent::ThumbsUp.emoji(),
        "thumbs-down" => ReactionContent::ThumbsDown.emoji(),
        "laugh" => ReactionContent::Laugh.emoji(),
        "hooray" => ReactionContent::Hooray.emoji(),
        "confused" => ReactionContent::Confused.emoji(),
        "heart" => ReactionContent::Heart.emoji(),
        "rocket" => ReactionContent::Rocket.emoji(),
        "eyes" => ReactionContent::Eyes.emoji(),
        _ => "",
    }
}

const REACTION_CONTENTS: [&str; 8] = [
    "thumbs-up",
    "thumbs-down",
    "laugh",
    "hooray",
    "confused",
    "heart",
    "rocket",
    "eyes",
];

fn render_reactions(
    body: &mut String,
    kind: TrackerKind,
    scope: &str,
    key: &str,
    subject_id: &str,
    reactions: &[IssueReaction],
    locale: &str,
) {
    for reaction in reactions {
        let reacted = if reaction.viewer_has_reacted { "false" } else { "true" };
        let pressed = if reaction.viewer_has_reacted {
            "true"
        } else {
            "false"
        };
        let _ = write!(
            body,
            r#"<form class="inline-form" method="post" action="/issues/reaction">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}"><input type="hidden" name="subject_id" value="{}">
<input type="hidden" name="content" value="{}"><input type="hidden" name="reacted" value="{reacted}">
<button type="submit" aria-pressed="{pressed}" title="{}">{}{} ×{}</button></form>"#,
            kind.as_str(),
            esc(scope),
            esc(key),
            esc(subject_id),
            esc(&reaction.content),
            esc(&reaction.actors.join(", ")),
            reaction_emoji_for(&reaction.content),
            esc(&reaction.content),
            reaction.count,
        );
    }
    let mut options = String::new();
    for content in REACTION_CONTENTS {
        let _ = write!(
            options,
            "<option value=\"{content}\">{} {content}</option>",
            reaction_emoji_for(content)
        );
    }
    let _ = write!(
        body,
        r#"<form class="inline-form" method="post" action="/issues/reaction">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}"><input type="hidden" name="subject_id" value="{}">
<input type="hidden" name="reacted" value="true">
<label>{} <select name="content">{options}</select></label>
<button type="submit">{}</button></form>"#,
        kind.as_str(),
        esc(scope),
        esc(key),
        esc(subject_id),
        tr(locale, "local.add_reaction"),
        tr(locale, "local.add_reaction"),
    );
}

fn actor_label(actor: &IssueActor) -> String {
    match &actor.name {
        Some(name) if !name.trim().is_empty() => format!("{name} (@{})", actor.login),
        _ => format!("@{}", actor.login),
    }
}

fn linked_thread_rows(app: &App, issue: &IssueSummary) -> Vec<(i64, String, i64)> {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut threads = app.store.threads(false).unwrap_or_default();
    threads.extend(app.store.threads(true).unwrap_or_default());
    for thread in threads {
        if !seen.insert(thread.id) {
            continue;
        }
        let Ok(snapshot) = app.snapshot(thread.id) else {
            continue;
        };
        for link in &snapshot.issues {
            let host_matches = link.host.is_empty()
                || issue.host.is_empty()
                || link.host.eq_ignore_ascii_case(&issue.host);
            if link.tracker == issue.tracker.as_str()
                && link.scope == issue.scope
                && link.key == issue.key
                && host_matches
            {
                rows.push((thread.id, thread.title.clone(), link.id));
            }
        }
    }
    rows
}

fn render_detail(
    body: &mut String,
    app: &App,
    issue: &IssueDetail,
    older_comments: Option<CommentsPage>,
    candidates: Option<&IssueCandidates>,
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
<p><span class="badge">{}</span> <span>{}</span> "#,
        esc(&summary.display_key),
        esc(&summary.title),
        esc(&summary.state.name),
        esc(&summary.scope),
    )
    .unwrap();
    remote_link(
        body,
        &summary.url,
        &crate::i18n::t_with(locale, "local.open_in", &[("label", label)]),
    );
    body.push_str("</p>");
    if let Some(author) = &summary.author {
        let _ = write!(
            body,
            "<p>{}: {}</p>",
            tr(locale, "local.author"),
            esc(&actor_label(author))
        );
    }
    let _ = write!(
        body,
        "<p>{}: {} · {}: {}</p>",
        tr(locale, "local.created"),
        esc(&summary.created_at),
        tr(locale, "local.updated"),
        esc(&summary.updated_at),
    );
    if let Some(closed_at) = &summary.closed_at {
        let _ = write!(
            body,
            "<p>{}: {}</p>",
            tr(locale, "local.closed_at"),
            esc(closed_at)
        );
    }
    if !summary.assignees.is_empty() {
        let names = summary
            .assignees
            .iter()
            .map(actor_label)
            .collect::<Vec<_>>()
            .join(", ");
        let _ = write!(
            body,
            "<p>{}: {}</p>",
            tr(locale, "local.assignees"),
            esc(&names)
        );
    }
    if !summary.labels.is_empty() {
        body.push_str(&format!("<p>{}:", tr(locale, "local.labels")));
        for issue_label in &summary.labels {
            body.push(' ');
            body.push_str(&pr_badge_label(&issue_label.name));
        }
        body.push_str("</p>");
    }
    if issue.capabilities.reactions {
        render_reactions(body, kind, &summary.scope, &summary.key, "", &issue.reactions, locale);
    }
    // State control: upstream's menu lists the *other* states.
    let other_states: Vec<&IssueState> = issue
        .states
        .iter()
        .filter(|state| state.name != summary.state.name)
        .collect();
    if issue.viewer_permissions.set_state && !other_states.is_empty() {
        let mut options = String::new();
        for state in &other_states {
            let _ = write!(
                options,
                "<option value=\"{}\">{}</option>",
                esc(&state.name),
                esc(&state.name)
            );
        }
        let _ = write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/issues/state">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}">
<label>{} <select name="state">{options}</select></label>
<button class="btn btn-primary" type="submit">{}</button></form>"#,
            kind.as_str(),
            scope,
            key,
            tr(locale, "local.move_to_state"),
            tr(locale, "local.move_to_state"),
        );
    }
    // Description, editable in place when the viewer may edit.
    if issue.capabilities.edit && issue.viewer_permissions.edit {
        let _ = write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/issues/update">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}">
<label>{} <input type="text" name="title" required maxlength="1024" value="{}"></label>
<label>{} <textarea name="body" rows="6">{}</textarea></label>
<button class="btn btn-primary" type="submit">{}</button></form>"#,
            kind.as_str(),
            scope,
            key,
            tr(locale, "title"),
            esc(&summary.title),
            tr(locale, "description"),
            esc(&issue.body),
            tr(locale, "save"),
        );
    } else if issue.body.trim().is_empty() {
        let _ = write!(
            body,
            "<p><em>{}</em></p>",
            esc(&tr(locale, "local.no_description_provided"))
        );
    } else {
        write!(body, "<pre>{}</pre>", esc(&issue.body)).unwrap();
    }
    // Labels picker (whole set replaces, like the drivers write them).
    if issue.capabilities.labels
        && issue.viewer_permissions.labels
        && let Some(candidates) = candidates
        && !candidates.labels.is_empty()
    {
        body.push_str(&format!("<h3>{}</h3>", tr(locale, "local.labels")));
        let _ = write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/issues/update">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}"><input type="hidden" name="labels_form" value="1">"#,
            kind.as_str(),
            scope,
            key,
        );
        for candidate in &candidates.labels {
            let checked = if summary
                .labels
                .iter()
                .any(|issue_label| issue_label.name.eq_ignore_ascii_case(&candidate.name))
            {
                " checked"
            } else {
                ""
            };
            let _ = write!(
                body,
                r#"<label class="checkbox-row"><input type="checkbox" name="label" value="{}"{checked}> {}</label>"#,
                esc(&candidate.name),
                esc(&candidate.name),
            );
        }
        let _ = write!(
            body,
            r#"<button class="btn btn-primary" type="submit">{}</button></form>"#,
            tr(locale, "save")
        );
    }
    // Assignees picker (whole set replaces).
    if issue.capabilities.assignees
        && issue.viewer_permissions.assignees
        && let Some(candidates) = candidates
        && !candidates.assignees.is_empty()
    {
        body.push_str(&format!("<h3>{}</h3>", tr(locale, "local.assignees")));
        let _ = write!(
            body,
            r#"<form class="workspace-forms" method="post" action="/issues/update">
<input type="hidden" name="kind" value="{}"><input type="hidden" name="scope" value="{}">
<input type="hidden" name="key" value="{}"><input type="hidden" name="assignees_form" value="1">"#,
            kind.as_str(),
            scope,
            key,
        );
        for candidate in &candidates.assignees {
            let checked = if summary
                .assignees
                .iter()
                .any(|assignee| assignee.login.eq_ignore_ascii_case(&candidate.login))
            {
                " checked"
            } else {
                ""
            };
            let _ = write!(
                body,
                r#"<label class="checkbox-row"><input type="checkbox" name="assignee" value="{}"{checked}> @{} {}</label>"#,
                esc(&candidate.id),
                esc(&candidate.login),
                esc(candidate.name.as_deref().unwrap_or_default()),
            );
        }
        let _ = write!(
            body,
            r#"<button class="btn btn-primary" type="submit">{}</button></form>"#,
            tr(locale, "save")
        );
    }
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
        if issue.capabilities.reactions {
            render_reactions(
                body,
                kind,
                &summary.scope,
                &summary.key,
                &comment.id,
                &comment.reactions,
                locale,
            );
        }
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
    if !issue.events.is_empty() {
        body.push_str(&format!("<h3>{}</h3><ul>", tr(locale, "local.activity")));
        for event in &issue.events {
            let actor = event
                .actor
                .as_ref()
                .map_or_else(String::new, |actor| format!(" · {}", actor_label(actor)));
            let detail = event
                .detail
                .as_ref()
                .map_or_else(String::new, |text| format!(" · {text}"));
            let _ = write!(
                body,
                "<li>{} · {}{} · {}</li>",
                esc(&event.kind),
                esc(&event.created_at),
                esc(&actor),
                detail,
            );
        }
        body.push_str("</ul>");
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
    let linked_threads = linked_thread_rows(app, summary);
    if !linked_threads.is_empty() {
        body.push_str(&format!(
            "<h3>{}</h3><ul>",
            tr(locale, "local.linked_threads")
        ));
        for (thread_id, thread_title, link_id) in &linked_threads {
            let _ = write!(
                body,
                r#"<li><a href="/?thread={thread_id}">{}</a> <form class="inline-form" method="post" action="/thread/{thread_id}/issues/{link_id}/remove"><button type="submit">{}</button></form></li>"#,
                esc(thread_title),
                tr(locale, "local.unlink"),
            );
        }
        body.push_str("</ul>");
    }
    body.push_str("</article>");
}

fn pr_badge_label(text: &str) -> String {
    format!("<span class=\"badge pr-label\">{}</span>", esc(text))
}

fn url_decode(input: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Ordered (key, value) pairs from a urlencoded form body. Repeated
/// keys collect in submission order (serde_urlencoded will not build
/// a `Vec` from repeated plain keys, so the multi-value forms parse
/// pairs by hand); both `label` and `label[]` spellings are accepted.
fn form_pairs(body: &[u8]) -> Vec<(String, String)> {
    String::from_utf8_lossy(body)
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Some((url_decode(key), url_decode(value)))
        })
        .collect()
}

fn form_value(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.clone())
}

fn form_values(pairs: &[(String, String)], key: &str) -> Vec<String> {
    let bracketed = format!("{key}[]");
    pairs
        .iter()
        .filter(|(name, _)| name == key || name == &bracketed)
        .map(|(_, value)| value.clone())
        .collect()
}

fn form_kind(pairs: &[(String, String)]) -> Result<TrackerKind> {
    match form_value(pairs, "kind").as_deref() {
        Some("linear") => Ok(TrackerKind::Linear),
        Some("jira") => Ok(TrackerKind::Jira),
        other => Err(ApiError::bad(format!(
            "Choose a tracker (got {other:?})"
        ))),
    }
}

#[derive(Deserialize)]
struct IssueForm {
    kind: TrackerKind,
    scope: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    label: Vec<String>,
    #[serde(default)]
    assignee: Vec<String>,
}

async fn create_form(State(app): State<App>, body: Bytes) -> Result<Redirect> {
    let pairs = form_pairs(&body);
    let form = IssueForm {
        kind: form_kind(&pairs)?,
        scope: form_value(&pairs, "scope").unwrap_or_default(),
        title: form_value(&pairs, "title").unwrap_or_default(),
        body: form_value(&pairs, "body").unwrap_or_default(),
        label: form_values(&pairs, "label"),
        assignee: form_values(&pairs, "assignee"),
    };
    let issue = Connection::configured(&app, form.kind)?
        .create(
            &form.scope,
            NewIssue {
                title: form.title,
                body: form.body,
                labels: form.label,
                assignees: form.assignee,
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

async fn comment_form(State(app): State<App>, Form(form): Form<CommentForm>) -> Result<Redirect> {
    Connection::configured(&app, form.kind)?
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
struct UpdateForm {
    kind: TrackerKind,
    scope: String,
    key: String,
    title: Option<String>,
    body: Option<String>,
    labels_form: Option<String>,
    #[serde(default)]
    label: Vec<String>,
    assignees_form: Option<String>,
    #[serde(default)]
    assignee: Vec<String>,
}

async fn update_form(State(app): State<App>, body: Bytes) -> Result<Redirect> {
    let pairs = form_pairs(&body);
    let form = UpdateForm {
        kind: form_kind(&pairs)?,
        scope: form_value(&pairs, "scope").unwrap_or_default(),
        key: form_value(&pairs, "key").unwrap_or_default(),
        title: form_value(&pairs, "title"),
        body: form_value(&pairs, "body"),
        labels_form: form_value(&pairs, "labels_form"),
        label: form_values(&pairs, "label"),
        assignees_form: form_value(&pairs, "assignees_form"),
        assignee: form_values(&pairs, "assignee"),
    };
    let mut patch = IssueUpdatePatch::default();
    if form.title.is_some() || form.body.is_some() {
        patch.title = form.title;
        patch.body = form.body;
    }
    if form.labels_form.is_some() {
        patch.labels = Some(form.label);
    }
    if form.assignees_form.is_some() {
        patch.assignees = Some(form.assignee);
    }
    Connection::configured(&app, form.kind)?
        .update(&form.scope, &form.key, &patch)
        .await?;
    Ok(Redirect::to(&issue_url(
        form.kind,
        &[("scope", &form.scope), ("key", &form.key)],
    )))
}

#[derive(Deserialize)]
struct StateForm {
    kind: TrackerKind,
    scope: String,
    key: String,
    state: String,
}

async fn state_form(State(app): State<App>, Form(form): Form<StateForm>) -> Result<Redirect> {
    Connection::configured(&app, form.kind)?
        .set_state(&form.scope, &form.key, &form.state)
        .await?;
    Ok(Redirect::to(&issue_url(
        form.kind,
        &[("scope", &form.scope), ("key", &form.key)],
    )))
}

#[derive(Deserialize)]
struct ReactionForm {
    kind: TrackerKind,
    scope: String,
    key: String,
    #[serde(default)]
    subject_id: String,
    content: ReactionContent,
    reacted: bool,
}

async fn reaction_form(
    State(app): State<App>,
    Form(form): Form<ReactionForm>,
) -> Result<Redirect> {
    let subject = (!form.subject_id.trim().is_empty()).then_some(form.subject_id.trim());
    Connection::configured(&app, form.kind)?
        .react(
            &form.scope,
            &form.key,
            subject,
            form.content,
            form.reacted,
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
    let detail = Connection::configured(&app, form.kind)?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_pairs_collect_repeated_keys_in_order() {
        let pairs = form_pairs(
            b"kind=linear&title=Fix+the%20bug&label=bug&label=urgent&assignee%5B%5D=u2&empty=",
        );
        assert_eq!(form_value(&pairs, "title").as_deref(), Some("Fix the bug"));
        assert_eq!(form_values(&pairs, "label"), vec!["bug", "urgent"]);
        assert_eq!(form_values(&pairs, "assignee"), vec!["u2"]);
        assert_eq!(form_value(&pairs, "empty").as_deref(), Some(""));
        assert_eq!(form_kind(&pairs).unwrap(), TrackerKind::Linear);
        assert_eq!(url_decode("%41+%42"), "A B");
        assert_eq!(url_decode("%zz"), "%zz");
    }
}
