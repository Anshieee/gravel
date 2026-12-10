//! Linear and Jira Cloud issue-tracker adapters over `reqwest`, modelled on
//! the pinned upstream `issue-tracker-linear` / `issue-tracker-jira` packages
//! and the server's `apps/server/src/issue` contracts.
//!
//! Upstream shape this module follows:
//! - **Linear** is reached at its GraphQL endpoint (`https://api.linear.app/graphql`
//!   by default) with a personal API key sent as the `Authorization` header
//!   value as-is (never `Bearer`). A scope is a team key (`ENG`), an issue key
//!   its identifier (`ENG-123`). Listing uses the `T3Issues` operation with a
//!   typed `IssueFilter`; detail uses `T3Issue` (description, first comments
//!   page, states, reactions, attachments, history). A workflow state is
//!   closed when its type is `completed`, `canceled`, or `duplicate`.
//! - **Jira Cloud** is reached at one site origin over REST v3 with HTTP
//!   Basic auth (`email:API token`). A scope is a project key (`ENG`), an issue
//!   key `ENG-123`. Listing/search is `POST /rest/api/3/search/jql` with a JQL
//!   string built from project, state category, involvement, assignee, labels
//!   and free text; detail reads the issue (with `transitions,changelog`),
//!   its first comments page, `mypermissions`, and `myself`. A status is
//!   closed when its category is `done`. Bodies are Atlassian Document Format
//!   (ADF) on the wire and markdown in this API (see the ADF limits below).
//! - The neutral result types mirror upstream's `IssueSummary` /
//!   `IssueDetail` / `TrackerIssuePage` contracts (tracker, descriptor host,
//!   scope, key/displayKey, state category + name, actor, labels, comments,
//!   events, linked pull requests), without project/thread context, which
//!   the integrating server attaches itself.
//!
//! Configuration is manual and environment-only (no settings store is read):
//! - Linear: `WORKBENCH_LINEAR_TOKEN` (required). `WORKBENCH_LINEAR_API_URL`
//!   optionally overrides the endpoint (default
//!   `https://api.linear.app/graphql`); loopback `http://` endpoints are
//!   accepted so a local stub can stand in for tests.
//! - Jira: `WORKBENCH_JIRA_BASE_URL`, `WORKBENCH_JIRA_EMAIL`, and
//!   `WORKBENCH_JIRA_TOKEN` are all required together. The base URL may be a
//!   bare site name (`acme` -> `https://acme.atlassian.net`), a hostname, or
//!   an `https://` origin URL; it is normalised to that origin and a path
//!   other than `/` is refused.
//!
//! Safety model:
//! - Tokens come only from the environment (or an explicit
//!   [`LinearConfig::new`] / [`JiraConfig::new`] argument) and are scoped to
//!   the one configured endpoint/origin: every request URL is re-checked
//!   against that origin before the credential header is attached, tokens
//!   travel in headers only (never in URLs), and the config types never
//!   print their token (`Debug` shows `[redacted]`). Server-refused text,
//!   transport errors, and parse failures are scrubbed of the token (and,
//!   for Jira, of its base64 Basic form) before they can reach a caller.
//! - Plaintext `http://` is accepted only for loopback hosts; credentials
//!   are never sent over cleartext to a remote server. URLs with embedded
//!   credentials, queries, or fragments are refused.
//! - Redirects are never followed (`Policy::none`): a 3xx answer is an
//!   error, so a credential cannot be replayed to a redirect target.
//! - Every request is time-bounded (30s total, 10s connect) and every
//!   response body is read with a hard byte cap; oversized answers are
//!   refused rather than parsed partially. Page sizes are clamped
//!   ([`MAX_LIMIT`]), cursors/queries/labels are length-checked before any
//!   network use, and returned pages are truncated to the requested limit.
//! - Reads are the default surface. The write functions
//!   (`*_create_issue`, `*_update_issue`, `*_set_state`, comment and Linear
//!   reaction writes) do exactly one explicit operation each, resolve only
//!   within the caller's stated scope, and never run automatically. Nothing
//!   here polls.
//!
//! Deliberate limitations versus upstream:
//! - No accounts/bindings/settings integration: one manually configured
//!   credential per tracker, discovered from the environment.
//! - Linear issue templates are not read (`templates: false`); Jira has no
//!   reactions, templates, or linked-PR panel upstream either.
//! - Jira markdown <-> ADF conversion is a plain-text subset (paragraphs,
//!   headings, lists, quotes, code blocks, tables, links and basic marks on
//!   read; paragraphs with hard breaks on write). Updating a Jira body is
//!   refused when the stored ADF holds node types this subset cannot write
//!   back (media, mentions, panels, merged cells, exotic marks), matching
//!   upstream's refusal rather than guessing.
//! - Jira timestamps come back normalised (`+0000` -> `+00:00`) but are not
//!   re-validated as dates; they are passed through as the server sent them.

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use reqwest::{
    Client, Method, StatusCode, Url,
    header::{ACCEPT, HeaderValue},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Constants and environment names
// ---------------------------------------------------------------------------

/// Default page size when an input leaves `limit` at zero via struct update
/// patterns; [`IssueListInput::default`] uses this value.
pub(crate) const DEFAULT_LIMIT: usize = 50;
/// Hard upper bound on any single requested page (upstream's Jira page).
pub(crate) const MAX_LIMIT: usize = 100;
/// Comments read with a detail, and per comments-page request (upstream).
pub(crate) const COMMENTS_PAGE: usize = 50;
/// Timeout for a whole HTTP request, including reading the body.
pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for establishing a connection.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum bytes read from any single HTTP response.
pub(crate) const MAX_RESPONSE_BYTES: usize = 4_194_304;
/// Maximum accepted issue/comment body size (bytes) on writes.
pub(crate) const MAX_BODY_BYTES: usize = 65_536;
/// Maximum accepted issue title length (characters).
pub(crate) const MAX_TITLE_CHARS: usize = 1_024;
/// Maximum accepted free-text query length (characters, upstream's bound).
pub(crate) const MAX_QUERY_CHARS: usize = 200;
/// Maximum labels accepted on a write (upstream's bound).
pub(crate) const MAX_LABELS: usize = 50;
/// Maximum labels accepted on a listing filter (upstream's bound).
pub(crate) const MAX_LIST_LABELS: usize = 20;
/// Maximum accepted cursor length (characters, upstream's bound).
pub(crate) const MAX_CURSOR_CHARS: usize = 4_096;
/// Pages read for picker/catalogue endpoints (upstream's `MAX_PAGES`).
pub(crate) const MAX_PAGES: usize = 5;
/// Page size for catalogue paging (projects, labels, assignable users).
pub(crate) const CATALOGUE_PAGE: usize = 100;

/// Environment variable holding the Linear personal API key.
pub const LINEAR_TOKEN_ENV: &str = "WORKBENCH_LINEAR_TOKEN";
/// Environment variable optionally overriding the Linear GraphQL endpoint.
pub const LINEAR_API_URL_ENV: &str = "WORKBENCH_LINEAR_API_URL";
/// Environment variable holding the Jira site (name, host, or origin URL).
pub const JIRA_BASE_URL_ENV: &str = "WORKBENCH_JIRA_BASE_URL";
/// Environment variable holding the Jira account email.
pub const JIRA_EMAIL_ENV: &str = "WORKBENCH_JIRA_EMAIL";
/// Environment variable holding the Jira API token.
pub const JIRA_TOKEN_ENV: &str = "WORKBENCH_JIRA_TOKEN";

/// Linear's descriptor host: where its issue URLs live (upstream).
pub(crate) const LINEAR_HOST: &str = "linear.app";
/// Jira's descriptor host: every Cloud site sits under it (upstream).
pub(crate) const JIRA_HOST: &str = "atlassian.net";
/// Linear's default GraphQL endpoint.
pub(crate) const DEFAULT_LINEAR_API_URL: &str = "https://api.linear.app/graphql";

/// Closed Linear workflow-state types (upstream's `CLOSED_STATE_TYPES`).
const LINEAR_CLOSED_STATE_TYPES: [&str; 3] = ["completed", "canceled", "duplicate"];
/// The order Linear lists a workflow in, for sorting a team's states.
const LINEAR_STATE_TYPE_ORDER: [&str; 7] = [
    "triage",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
    "duplicate",
];
/// Fields requested for every Jira issue read (upstream's `ISSUE_FIELDS`).
const JIRA_ISSUE_FIELDS: [&str; 9] = [
    "summary",
    "status",
    "project",
    "reporter",
    "assignee",
    "labels",
    "created",
    "updated",
    "resolutiondate",
];

// ---------------------------------------------------------------------------
// Errors (upstream's IssueTrackerError reasons)
// ---------------------------------------------------------------------------

/// Why a tracker call failed, mirroring upstream's `IssueTrackerError.reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorReason {
    /// No usable credential is configured, or the server rejected it.
    Unauthenticated,
    /// The server rate-limited the request; `retry_at_ms` may say when to retry.
    RateLimited,
    /// The named issue (or endpoint) does not exist or is not visible.
    NotFound,
    /// Anything else: validation, transport, unexpected body, refusal.
    Failed,
}

/// The one failure shape every function in this module returns. `detail` is
/// scrubbed of credential material before it is stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerError {
    pub tracker: TrackerKind,
    pub operation: String,
    pub reason: ErrorReason,
    pub detail: String,
    /// Epoch milliseconds at which a rate-limited call may be retried.
    pub retry_at_ms: Option<i64>,
}

impl TrackerError {
    fn new(
        tracker: TrackerKind,
        operation: impl Into<String>,
        reason: ErrorReason,
        detail: impl Into<String>,
    ) -> Self {
        TrackerError {
            tracker,
            operation: operation.into(),
            reason,
            detail: detail.into(),
            retry_at_ms: None,
        }
    }

    fn with_retry_at(mut self, retry_at_ms: Option<i64>) -> Self {
        self.retry_at_ms = retry_at_ms;
        self
    }
}

impl fmt::Display for TrackerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} failed in {}: {}",
            self.tracker.as_str(),
            self.operation,
            self.detail
        )?;
        if let Some(retry_at_ms) = self.retry_at_ms {
            write!(f, " (retry at epoch-ms {retry_at_ms})")?;
        }
        Ok(())
    }
}

impl std::error::Error for TrackerError {}

/// Result alias for every fallible operation in this module.
pub type Result<T> = std::result::Result<T, TrackerError>;

fn fail(
    tracker: TrackerKind,
    operation: &str,
    reason: ErrorReason,
    detail: impl Into<String>,
) -> TrackerError {
    TrackerError::new(tracker, operation, reason, detail)
}

// ---------------------------------------------------------------------------
// Neutral contract types (upstream IssueSummary / IssueDetail vocabulary)
// ---------------------------------------------------------------------------

/// Which standalone tracker an issue lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackerKind {
    Linear,
    Jira,
}

impl TrackerKind {
    /// Upstream's kind spelling (`"linear"` / `"jira"`).
    pub fn as_str(self) -> &'static str {
        match self {
            TrackerKind::Linear => "linear",
            TrackerKind::Jira => "jira",
        }
    }

    /// The descriptor host issue URLs are served from (upstream): `linear.app`
    /// for Linear, `atlassian.net` for every Jira Cloud site.
    pub fn host(self) -> &'static str {
        match self {
            TrackerKind::Linear => LINEAR_HOST,
            TrackerKind::Jira => JIRA_HOST,
        }
    }
}

/// Whether an issue's state counts as open or closed for filtering/colouring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueStateCategory {
    Open,
    Closed,
}

/// One workflow state in a tracker's own naming, plus its category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueState {
    pub category: IssueStateCategory,
    pub name: String,
    /// How a closed state ended, where the tracker says (`completed`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_reason: Option<String>,
}

/// A person or bot as a tracker names them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueActor {
    /// The handle filters and writes are named by for this tracker.
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_bot: bool,
}

/// A label name with its tracker colour, where the tracker reports one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueLabel {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// One row of a listing: everything a list needs, nothing a detail needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueSummary {
    pub tracker: TrackerKind,
    /// Descriptor host ([`TrackerKind::host`]).
    pub host: String,
    /// The tracker's container: a Linear team key or a Jira project key.
    pub scope: String,
    /// The issue's native id within the scope (`ENG-123`).
    pub key: String,
    /// How the tracker writes the key for people (`ENG-123` here).
    pub display_key: String,
    pub title: String,
    pub url: String,
    pub author: Option<IssueActor>,
    pub state: IssueState,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
    pub assignees: Vec<IssueActor>,
    pub labels: Vec<IssueLabel>,
    pub comment_count: u64,
}

/// A grouped reaction on an issue or comment (Linear only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueReaction {
    /// Upstream's reaction vocabulary (`thumbs-up`, `heart`, ...).
    pub content: String,
    pub count: u64,
    /// Actors other than the viewer, as the tracker names them.
    pub actors: Vec<String>,
    pub viewer_has_reacted: bool,
}

/// One comment on an issue detail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueComment {
    pub id: String,
    pub author: Option<IssueActor>,
    pub body: String,
    pub created_at: String,
    pub url: Option<String>,
    /// Grouped reactions; empty where the tracker has none (Jira).
    #[serde(default)]
    pub reactions: Vec<IssueReaction>,
    /// Hidden from the customer: a Jira Service Management internal note.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub internal: bool,
}

/// Something that happened to an issue that nobody wrote words for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueEvent {
    pub id: String,
    /// Upstream's event kinds: `closed`, `reopened`, `labeled`, ... .
    pub kind: String,
    pub actor: Option<IssueActor>,
    pub created_at: String,
    pub detail: Option<String>,
}

/// A pull/merge request an attachment names (Linear GitHub/GitLab links).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueLinkedPullRequest {
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub url: String,
    /// `open` / `closed` / `merged` as reported by the attachment metadata.
    pub state: String,
    pub is_draft: bool,
    pub closes_issue: bool,
}

/// What the signed-in account may do with one issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewerPermissions {
    pub set_state: bool,
    pub comment: bool,
    pub edit: bool,
    pub labels: bool,
    pub assignees: bool,
}

impl ViewerPermissions {
    /// Everything granted: what a tracker that reports no per-issue
    /// permissions answers (upstream's default).
    pub fn all_granted() -> Self {
        ViewerPermissions {
            set_state: true,
            comment: true,
            edit: true,
            labels: true,
            assignees: true,
        }
    }
}

/// What a tracker adapter can do at all, so a surface never offers an action
/// that would fail. Returned on every [`IssueDetail`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCapabilities {
    pub create: bool,
    pub edit: bool,
    pub comment: bool,
    pub labels: bool,
    pub assignees: bool,
    /// Reactions can be read and written (Linear only here).
    pub reactions: bool,
    /// Issue templates can be listed (not implemented here).
    pub templates: bool,
    /// Linked change requests are reported (Linear attachments here).
    pub linked_pull_requests: bool,
    /// State changes arrive as events beside the comments.
    pub events: bool,
    /// Free text narrows a listing server-side.
    pub search: bool,
    /// Some issues keep internal notes apart from customer replies (Jira).
    pub internal_comments: bool,
}

/// A full issue read: its summary plus body, states, comments and events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueDetail {
    #[serde(flatten)]
    pub summary: IssueSummary,
    pub body: String,
    /// The signed-in account's handle, when it could be read.
    pub viewer: Option<String>,
    #[serde(rename = "viewerPermissions")]
    pub viewer_permissions: ViewerPermissions,
    pub capabilities: IssueCapabilities,
    /// Every state this issue can be in, in workflow order; empty where a
    /// move cannot be offered from here.
    pub states: Vec<IssueState>,
    /// Reactions on the issue itself (Linear only; empty for Jira).
    #[serde(default)]
    pub reactions: Vec<IssueReaction>,
    /// The first page of the conversation.
    pub comments: Vec<IssueComment>,
    /// Where older comments carry on; `None` once the conversation is whole.
    #[serde(rename = "commentsCursor")]
    pub comments_cursor: Option<String>,
    /// A new comment here is an internal note unless its audience is public
    /// (Jira Service Management projects).
    #[serde(rename = "commentAudiences")]
    pub comment_audiences: bool,
    pub events: Vec<IssueEvent>,
    #[serde(rename = "linkedPullRequests")]
    pub linked_pull_requests: Vec<IssueLinkedPullRequest>,
}

/// One page of a listing, with the opaque cursor for the next slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuePage {
    pub items: Vec<IssueSummary>,
    pub next_cursor: Option<String>,
}

/// One page of older comments past a cursor a detail handed over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentsPage {
    pub comments: Vec<IssueComment>,
    pub next_cursor: Option<String>,
}

/// A label a scope offers, for a picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelCandidate {
    pub name: String,
    pub color: Option<String>,
    pub description: Option<String>,
}

/// A person a scope offers as an assignee, with the id writes are named by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssigneeCandidate {
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_bot: bool,
    pub id: String,
}

/// The labels and people a scope offers, read when a picker opens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueCandidates {
    pub labels: Vec<LabelCandidate>,
    pub assignees: Vec<AssigneeCandidate>,
    /// `assignees` is incomplete; the rest are searched by name/query (Jira).
    pub assignee_search: bool,
    /// A catalogue was truncated, so somebody missing may still be eligible.
    pub truncated: bool,
}

/// One container a connected account can reach (`ENG` / Engineering).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerScope {
    pub key: String,
    pub name: String,
}

/// What a credential probe answers (upstream's `probeCredential`): who it
/// signs in as, the workspace its issue URLs name, and its scopes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackerProbe {
    pub tracker: TrackerKind,
    pub host: String,
    pub account: String,
    pub workspace: Option<String>,
    pub scopes: Vec<TrackerScope>,
}

/// Whether a tracker has a manual configuration from the environment,
/// without any network probe. `detail` names what is missing (never a value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerAvailability {
    pub tracker: TrackerKind,
    pub host: String,
    pub configured: bool,
    pub detail: Option<String>,
}

/// The result of filing an issue: its key and canonical URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedIssue {
    pub key: String,
    pub display_key: String,
    pub url: String,
}

/// One starting point a scope offers for a new issue, in the body-shaped
/// form a composer can hold (upstream `IssueTemplate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueTemplate {
    pub key: String,
    pub name: String,
    pub about: String,
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
}

/// A starting point only the tracker's own site can render (upstream
/// `IssueExternalTemplate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueExternalTemplate {
    pub name: String,
    pub about: String,
    /// Opens the exact template on the tracker, ready to fill in.
    pub url: String,
}

/// What a scope offers for filing from nothing (upstream `IssueTemplateList`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueTemplateList {
    pub templates: Vec<IssueTemplate>,
    /// Absent from a tracker whose every template is body-shaped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_templates: Option<Vec<IssueExternalTemplate>>,
    /// False where the scope's config forbids an issue filed from nothing.
    pub blank_issues_enabled: bool,
}

/// Who a new Jira comment is for where the issue has a customer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommentAudience {
    Internal,
    Public,
}

/// Linear reaction vocabulary (upstream's `IssueReactionContent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReactionContent {
    ThumbsUp,
    ThumbsDown,
    Laugh,
    Hooray,
    Confused,
    Heart,
    Rocket,
    Eyes,
}

impl ReactionContent {
    /// The contract spelling (`"thumbs-up"`, ...).
    pub fn content(self) -> &'static str {
        match self {
            ReactionContent::ThumbsUp => "thumbs-up",
            ReactionContent::ThumbsDown => "thumbs-down",
            ReactionContent::Laugh => "laugh",
            ReactionContent::Hooray => "hooray",
            ReactionContent::Confused => "confused",
            ReactionContent::Heart => "heart",
            ReactionContent::Rocket => "rocket",
            ReactionContent::Eyes => "eyes",
        }
    }

    /// The emoji Linear writes (upstream's `EMOJI_BY_CONTENT`).
    pub fn emoji(self) -> &'static str {
        match self {
            ReactionContent::ThumbsUp => "👍",
            ReactionContent::ThumbsDown => "👎",
            ReactionContent::Laugh => "😄",
            ReactionContent::Hooray => "🎉",
            ReactionContent::Confused => "😕",
            ReactionContent::Heart => "❤️",
            ReactionContent::Rocket => "🚀",
            ReactionContent::Eyes => "👀",
        }
    }
}

/// What a listing asks for: either state category, or both.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueListState {
    #[default]
    All,
    Open,
    Closed,
}

/// Newest first by the named date.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueListSort {
    #[default]
    Updated,
    Created,
}

/// Whose issues a listing keeps. A narrowed listing compares against the
/// signed-in account: supply it as `viewer`, or leave it `None` and the
/// adapter reads it (one extra viewer request) before listing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Involvement {
    #[default]
    All,
    Assigned,
    Authored,
    Mentioned,
}

/// One listing/search request against a single scope.
///
/// `limit` is clamped to `1..=MAX_LIMIT`; `query` is the tracker's free text
/// (Linear title/description contains plus identifier number, Jira
/// `text ~` plus key); `cursor` is an opaque value a previous page handed
/// back (`None` asks for the first page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueListInput {
    pub state: IssueListState,
    pub involvement: Involvement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    pub sort: IssueListSort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    pub limit: usize,
}

impl Default for IssueListInput {
    fn default() -> Self {
        IssueListInput {
            state: IssueListState::All,
            involvement: Involvement::All,
            viewer: None,
            query: None,
            labels: Vec::new(),
            assignee: None,
            sort: IssueListSort::Updated,
            cursor: None,
            limit: DEFAULT_LIMIT,
        }
    }
}

/// The fields an update rewrites; only the present ones are written, and
/// `labels`/`assignees` are the whole set (how both trackers write them).
/// An update with nothing present is refused before any network use.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueUpdatePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
}

impl IssueUpdatePatch {
    fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.body.is_none()
            && self.labels.is_none()
            && self.assignees.is_none()
    }
}

/// An issue URL decomposed (upstream's `parseIssueUrl` result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedIssueUrl {
    pub host: String,
    /// The workspace the URL names (Linear urlKey, Jira site hostname).
    pub workspace: String,
    pub scope: String,
    pub key: String,
}

/// Linear's capabilities as implemented here (templates are not read).
pub(crate) fn linear_capabilities() -> IssueCapabilities {
    IssueCapabilities {
        create: true,
        edit: true,
        comment: true,
        labels: true,
        assignees: true,
        reactions: true,
        templates: false,
        linked_pull_requests: true,
        events: true,
        search: true,
        internal_comments: false,
    }
}

/// Jira's capabilities as implemented here (upstream: no reactions,
/// templates, or linked-PR panel; internal notes on Service Management).
pub(crate) fn jira_capabilities() -> IssueCapabilities {
    IssueCapabilities {
        create: true,
        edit: true,
        comment: true,
        labels: true,
        assignees: true,
        reactions: false,
        templates: false,
        linked_pull_requests: false,
        events: true,
        search: true,
        internal_comments: true,
    }
}

// ---------------------------------------------------------------------------
// Secrets and manual configuration
// ---------------------------------------------------------------------------

/// A credential held for exactly one configured origin. Never serialised,
/// never printed: `Debug` is a fixed redaction.
#[derive(Clone, PartialEq, Eq)]
struct Secret(String);

impl Secret {
    fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Environment access for config discovery, so tests can supply a fixed
/// table instead of mutating the process environment.
type EnvFn<'a> = &'a (dyn Fn(&str) -> Option<String> + Send + Sync);

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Validate a credential value: trimmed, non-empty, and free of whitespace
/// or control characters (a header value must be able to carry it). The
/// error names the variable, never its value.
fn validate_secret(tracker: TrackerKind, value: &str, env_name: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(fail(
            tracker,
            "config",
            ErrorReason::Unauthenticated,
            format!("set {env_name} to a non-empty value"),
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(fail(
            tracker,
            "config",
            ErrorReason::Unauthenticated,
            format!(
                "{env_name} contains whitespace or control characters; set it to the bare credential"
            ),
        ));
    }
    Ok(trimmed.to_string())
}

/// Read one optional secret from the environment: an unset or empty-trimming
/// variable is absent; a present but malformed one is an error.
fn env_secret(tracker: TrackerKind, env: EnvFn<'_>, env_name: &str) -> Result<Option<String>> {
    match env(env_name) {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => Ok(Some(validate_secret(tracker, &raw, env_name)?)),
    }
}

/// A manually configured Linear account: a personal API key and the one
/// GraphQL endpoint it may be sent to. Construct via [`LinearConfig::new`]
/// or [`LinearConfig::from_env`]; the token is never exposed again.
#[derive(Clone, PartialEq, Eq)]
pub struct LinearConfig {
    api_url: Url,
    token: Secret,
}

impl fmt::Debug for LinearConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinearConfig")
            .field("api_url", &self.api_url.to_string())
            .field("token", &self.token)
            .finish()
    }
}

impl LinearConfig {
    /// Build from an explicit token and endpoint URL. The endpoint must be
    /// `https://` (or `http://` on loopback, for a local stub), carry no
    /// embedded credentials/query/fragment, and is used exactly as given.
    pub fn new(token: impl Into<String>, api_url: impl AsRef<str>) -> Result<Self> {
        let token = validate_secret(TrackerKind::Linear, &token.into(), LINEAR_TOKEN_ENV)?;
        let api_url = parse_linear_api_url(api_url.as_ref())?;
        Ok(LinearConfig {
            api_url,
            token: Secret(token),
        })
    }

    /// Discover from the environment: `Ok(None)` when `WORKBENCH_LINEAR_TOKEN`
    /// is unset (tracker unavailable), `Err` when it is set but malformed or
    /// `WORKBENCH_LINEAR_API_URL` is not a usable endpoint.
    pub fn from_env() -> Result<Option<Self>> {
        linear_config_from_env_with(&env_var)
    }

    /// The configured GraphQL endpoint (contains no credential).
    pub fn api_url(&self) -> &Url {
        &self.api_url
    }

    /// The origin the token is scoped to; every request is checked against it.
    pub fn origin(&self) -> Url {
        url_origin(&self.api_url)
    }
}

fn linear_config_from_env_with(env: EnvFn<'_>) -> Result<Option<LinearConfig>> {
    let Some(token) = env_secret(TrackerKind::Linear, env, LINEAR_TOKEN_ENV)? else {
        return Ok(None);
    };
    let api_url = match env(LINEAR_API_URL_ENV) {
        Some(raw) if !raw.trim().is_empty() => parse_linear_api_url(raw.trim())?,
        _ => Url::parse(DEFAULT_LINEAR_API_URL).expect("default Linear endpoint parses"),
    };
    Ok(Some(LinearConfig::new(token, api_url.as_str())?))
}

/// A manually configured Jira account: a site origin, the account email,
/// and the API token. The credential is scoped to that one origin.
/// Construct via [`JiraConfig::new`] or [`JiraConfig::from_env`].
#[derive(Clone, PartialEq, Eq)]
pub struct JiraConfig {
    origin: Url,
    email: String,
    token: Secret,
}

impl fmt::Debug for JiraConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JiraConfig")
            .field("origin", &self.origin.to_string())
            .field("email", &self.email)
            .field("token", &self.token)
            .finish()
    }
}

impl JiraConfig {
    /// Build from an explicit site (bare name, hostname, or origin URL),
    /// account email, and API token. See the module docs for accepted
    /// site spellings; the result is normalised to a bare origin.
    pub fn new(
        base_url: impl AsRef<str>,
        email: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self> {
        let origin = parse_jira_origin(base_url.as_ref())?;
        let email = validate_jira_email(&email.into())?;
        let token = validate_secret(TrackerKind::Jira, &token.into(), JIRA_TOKEN_ENV)?;
        Ok(JiraConfig {
            origin,
            email,
            token: Secret(token),
        })
    }

    /// Discover from the environment: `Ok(None)` when none of the three
    /// `WORKBENCH_JIRA_*` variables is set, `Err` when only some are (the
    /// detail names the missing variable, never a value), or when a value
    /// is malformed.
    pub fn from_env() -> Result<Option<Self>> {
        jira_config_from_env_with(&env_var)
    }

    /// The configured site origin (contains no credential).
    pub fn origin(&self) -> &Url {
        &self.origin
    }

    /// The site hostname (`acme.atlassian.net`).
    pub fn host(&self) -> String {
        self.origin
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase()
    }

    /// The account email the Basic credential is built with.
    pub fn email(&self) -> &str {
        &self.email
    }
}

fn jira_config_from_env_with(env: EnvFn<'_>) -> Result<Option<JiraConfig>> {
    let base_url = env(JIRA_BASE_URL_ENV).filter(|v| !v.trim().is_empty());
    let email_raw = env(JIRA_EMAIL_ENV).filter(|v| !v.trim().is_empty());
    let token = env_secret(TrackerKind::Jira, env, JIRA_TOKEN_ENV)?;
    if base_url.is_none() && email_raw.is_none() && token.is_none() {
        return Ok(None);
    }
    let missing = [
        (JIRA_BASE_URL_ENV, base_url.is_none()),
        (JIRA_EMAIL_ENV, email_raw.is_none()),
        (JIRA_TOKEN_ENV, token.is_none()),
    ]
    .into_iter()
    .find(|(_, is_missing)| *is_missing)
    .map(|(name, _)| name);
    if let Some(name) = missing {
        return Err(fail(
            TrackerKind::Jira,
            "config",
            ErrorReason::Unauthenticated,
            format!(
                "Jira is partly configured; set {name} as well (all of {JIRA_BASE_URL_ENV}, {JIRA_EMAIL_ENV} and {JIRA_TOKEN_ENV} are needed together)"
            ),
        ));
    }
    Ok(Some(JiraConfig::new(
        base_url.as_deref().expect("checked present"),
        email_raw.as_deref().expect("checked present"),
        token.expect("checked present"),
    )?))
}

fn validate_jira_email(raw: &str) -> Result<String> {
    let email = raw.trim();
    let valid = !email.is_empty()
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && email
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty());
    if !valid {
        return Err(fail(
            TrackerKind::Jira,
            "config",
            ErrorReason::Unauthenticated,
            format!("set {JIRA_EMAIL_ENV} to the Jira account's email address"),
        ));
    }
    Ok(email.to_string())
}

/// Environment-only availability for both trackers, in kind order, without
/// contacting either server. A stored-but-invalid configuration reports
/// `configured: false` with the (value-free) reason as its detail.
pub(crate) fn tracker_availability() -> Vec<TrackerAvailability> {
    availability_with_env(&env_var)
}

fn availability_with_env(env: EnvFn<'_>) -> Vec<TrackerAvailability> {
    let linear = match linear_config_from_env_with(env) {
        Ok(Some(_)) => TrackerAvailability {
            tracker: TrackerKind::Linear,
            host: TrackerKind::Linear.host().to_string(),
            configured: true,
            detail: None,
        },
        Ok(None) => TrackerAvailability {
            tracker: TrackerKind::Linear,
            host: TrackerKind::Linear.host().to_string(),
            configured: false,
            detail: Some(format!(
                "Linear is not configured; set {LINEAR_TOKEN_ENV} to a personal API key"
            )),
        },
        Err(err) => TrackerAvailability {
            tracker: TrackerKind::Linear,
            host: TrackerKind::Linear.host().to_string(),
            configured: false,
            detail: Some(err.detail),
        },
    };
    let jira = match jira_config_from_env_with(env) {
        Ok(Some(config)) => TrackerAvailability {
            tracker: TrackerKind::Jira,
            host: config.host(),
            configured: true,
            detail: None,
        },
        Ok(None) => TrackerAvailability {
            tracker: TrackerKind::Jira,
            host: TrackerKind::Jira.host().to_string(),
            configured: false,
            detail: Some(format!(
                "Jira is not configured; set {JIRA_BASE_URL_ENV}, {JIRA_EMAIL_ENV} and {JIRA_TOKEN_ENV}"
            )),
        },
        Err(err) => TrackerAvailability {
            tracker: TrackerKind::Jira,
            host: TrackerKind::Jira.host().to_string(),
            configured: false,
            detail: Some(err.detail),
        },
    };
    vec![linear, jira]
}

// ---------------------------------------------------------------------------
// URL and identifier validation
// ---------------------------------------------------------------------------

fn is_valid_hostname(hostname: &str) -> bool {
    if hostname.parse::<IpAddr>().is_ok() {
        return true;
    }
    if hostname.is_empty() || hostname.len() > 253 {
        return false;
    }
    hostname.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn is_loopback_hostname(hostname: &str) -> bool {
    hostname == "localhost"
        || hostname.ends_with(".localhost")
        || hostname.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn wrap_ipv6(hostname: &str) -> String {
    if hostname.contains(':') {
        format!("[{hostname}]")
    } else {
        hostname.to_string()
    }
}

fn authority_of_url(url: &Url) -> String {
    let host = wrap_ipv6(
        url.host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase()
            .as_str(),
    );
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

/// `scheme://authority` for a URL, with no path, query, or credentials.
fn url_origin(url: &Url) -> Url {
    Url::parse(&format!("{}://{}", url.scheme(), authority_of_url(url)))
        .expect("origin rebuilt from a parsed URL parses")
}

fn origin_string(url: &Url) -> String {
    format!("{}://{}", url.scheme(), authority_of_url(url))
}

/// Reject credential/query/fragment carriers and enforce https-except-loopback.
fn validate_url_shape(tracker: TrackerKind, url: &Url, what: &str) -> Result<String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(fail(
            tracker,
            "config",
            ErrorReason::Failed,
            format!(
                "{what} must not contain credentials; tokens belong in the environment, never in a URL"
            ),
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(fail(
            tracker,
            "config",
            ErrorReason::Failed,
            format!("{what} must not contain a query or fragment"),
        ));
    }
    let hostname = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if hostname.is_empty() || !is_valid_hostname(&hostname) {
        return Err(fail(
            tracker,
            "config",
            ErrorReason::Failed,
            format!("{what} does not name a valid host"),
        ));
    }
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_hostname(&hostname) => {}
        "http" => {
            return Err(fail(
                tracker,
                "config",
                ErrorReason::Failed,
                format!(
                    "refusing plaintext HTTP for {what}: credentials must not travel in the clear (use HTTPS, or loopback for a local stub)"
                ),
            ));
        }
        scheme => {
            return Err(fail(
                tracker,
                "config",
                ErrorReason::Failed,
                format!("{what} scheme {scheme:?} is not supported (expected https)"),
            ));
        }
    }
    Ok(hostname)
}

/// Parse and validate a Linear GraphQL endpoint URL (used exactly as given).
fn parse_linear_api_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|_| {
        fail(
            TrackerKind::Linear,
            "config",
            ErrorReason::Failed,
            format!("{LINEAR_API_URL_ENV} is not a valid endpoint URL"),
        )
    })?;
    validate_url_shape(TrackerKind::Linear, &url, "the Linear API URL")?;
    Ok(url)
}

/// Upstream's `siteOrigin`, hardened: `acme`, `acme.atlassian.net`, or any
/// `https://` origin URL becomes the bare origin requests go to. A path
/// other than `/` is refused rather than silently dropped, loopback `http://`
/// is allowed for local stubs, and remote plaintext is refused.
fn parse_jira_origin(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    let invalid = || {
        fail(
            TrackerKind::Jira,
            "config",
            ErrorReason::Failed,
            format!(
                "Enter the Jira site as yourteam.atlassian.net in {JIRA_BASE_URL_ENV} (a bare name, hostname, or https:// origin; no path, query, or embedded credentials)"
            ),
        )
    };
    if trimmed.is_empty() {
        return Err(invalid());
    }
    // A bare localhost names a loopback stub, never a Jira site: refusing it
    // here keeps the bare-site expansion below from inventing one.
    if trimmed.eq_ignore_ascii_case("localhost") {
        return Err(invalid());
    }
    let candidate = if !trimmed.contains("://")
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        format!("https://{}.atlassian.net", trimmed.to_ascii_lowercase())
    } else if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&candidate).map_err(|_| invalid())?;
    let hostname = validate_url_shape(TrackerKind::Jira, &url, "the Jira site")?;
    // Upstream requires a dotted hostname (a bare word is read as a site
    // name above; loopback IPs qualify, a bare `localhost` does not).
    if !hostname.contains('.') {
        return Err(invalid());
    }
    if !(url.path().is_empty() || url.path() == "/") {
        return Err(invalid());
    }
    Ok(url_origin(&url))
}

/// Percent-encode one URL path segment (everything but unreserved chars).
fn encode_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// A Linear scope is a team key: trimmed and upper-cased, checked for the
/// characters a key may carry before it is ever put in a filter.
fn normalize_team_key(scope: &str) -> Result<String> {
    let key = scope.trim().to_uppercase();
    let valid = !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Err(fail(
            TrackerKind::Linear,
            "listIssues",
            ErrorReason::Failed,
            format!("invalid Linear team key {scope:?} (expected a team key like ENG)"),
        ));
    }
    Ok(key)
}

/// A Jira scope is a project key: trimmed and upper-cased.
fn normalize_project_key(scope: &str) -> Result<String> {
    let key = scope.trim().to_uppercase();
    let mut chars = key.chars();
    let valid = !key.is_empty()
        && key.len() <= 64
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        return Err(fail(
            TrackerKind::Jira,
            "listIssues",
            ErrorReason::Failed,
            format!("invalid Jira project key {scope:?} (expected a project key like ENG)"),
        ));
    }
    Ok(key)
}

/// `ENG-123` normalised, or `None` for anything that is not a Linear
/// identifier (upstream's `parseIdentifier`).
fn normalize_linear_identifier(key: &str) -> Option<String> {
    let trimmed = key.trim();
    let (prefix, number) = trimmed.split_once('-')?;
    let valid = !prefix.is_empty()
        && prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !number.is_empty()
        && number
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
        && number.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| trimmed.to_uppercase())
}

/// `ENG-123` normalised, or `None` (upstream's Jira key pattern).
fn normalize_jira_key(key: &str) -> Option<String> {
    let trimmed = key.trim().to_uppercase();
    let (prefix, number) = trimmed.split_once('-')?;
    let valid = !prefix.is_empty()
        && prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !number.is_empty()
        && number
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
        && number.bytes().all(|b| b.is_ascii_digit());
    valid.then_some(trimmed)
}

/// The issue number a free-text query names (`ENG-12`, `#12`, `12`), if any.
/// For Linear any team prefix is recognised here and the caller scopes it;
/// for Jira the prefix must be the project itself (upstream's regexes).
fn reference_number(query: &str, required_prefix: Option<&str>) -> Option<u64> {
    let trimmed = query.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        return parse_issue_number(rest);
    }
    if let Some((prefix, rest)) = trimmed.split_once('-') {
        let prefix_ok = required_prefix
            .is_none_or(|required| prefix.eq_ignore_ascii_case(required))
            && !prefix.is_empty()
            && prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_');
        if prefix_ok {
            return parse_issue_number(rest);
        }
        return None;
    }
    parse_issue_number(trimmed)
}

fn parse_issue_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok()
}

fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIMIT)
}

fn validate_query(
    query: Option<&str>,
    tracker: TrackerKind,
    operation: &str,
) -> Result<Option<String>> {
    match query {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > MAX_QUERY_CHARS || trimmed.chars().any(|c| c.is_control())
            {
                return Err(fail(
                    tracker,
                    operation,
                    ErrorReason::Failed,
                    format!(
                        "search text is too long or contains control characters (limit {MAX_QUERY_CHARS} characters)"
                    ),
                ));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

fn validate_cursor(
    cursor: Option<&str>,
    tracker: TrackerKind,
    operation: &str,
) -> Result<Option<String>> {
    match cursor {
        None => Ok(None),
        Some(raw)
            if raw.chars().count() <= MAX_CURSOR_CHARS && !raw.chars().any(|c| c.is_control()) =>
        {
            Ok(Some(raw.to_string()))
        }
        Some(_) => Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "cursor is too long or contains control characters",
        )),
    }
}

fn validate_list_labels(
    labels: &[String],
    tracker: TrackerKind,
    operation: &str,
) -> Result<Vec<String>> {
    if labels.len() > MAX_LIST_LABELS {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!("too many label filters (limit {MAX_LIST_LABELS})"),
        ));
    }
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        let trimmed = label.trim();
        if trimmed.is_empty()
            || trimmed.chars().count() > MAX_QUERY_CHARS
            || trimmed.chars().any(|c| c.is_control())
        {
            return Err(fail(
                tracker,
                operation,
                ErrorReason::Failed,
                "a label filter is empty, too long, or contains control characters",
            ));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

fn validate_assignee_filter(
    assignee: Option<&str>,
    tracker: TrackerKind,
    operation: &str,
) -> Result<Option<String>> {
    match assignee {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.chars().count() > 320 || trimmed.chars().any(|c| c.is_control()) {
                return Err(fail(
                    tracker,
                    operation,
                    ErrorReason::Failed,
                    "assignee filter is too long or contains control characters",
                ));
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

fn validate_title(title: &str, tracker: TrackerKind, operation: &str) -> Result<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "an issue title must not be empty",
        ));
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "an issue title must not contain control characters (including newlines)",
        ));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!("an issue title is too long (limit {MAX_TITLE_CHARS} characters)"),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_body(body: &str, tracker: TrackerKind, operation: &str) -> Result<()> {
    if body.len() > MAX_BODY_BYTES || body.contains('\0') {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!("an issue body is too large (limit {MAX_BODY_BYTES} bytes)"),
        ));
    }
    Ok(())
}

fn validate_comment_body(body: &str, tracker: TrackerKind, operation: &str) -> Result<()> {
    if body.trim().is_empty() {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "A comment needs some text.",
        ));
    }
    validate_body(body, tracker, operation)
}

fn validate_write_labels(
    labels: &[String],
    tracker: TrackerKind,
    operation: &str,
) -> Result<Vec<String>> {
    if labels.len() > MAX_LABELS {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!("too many labels (limit {MAX_LABELS})"),
        ));
    }
    let mut out = Vec::with_capacity(labels.len());
    for label in labels {
        let trimmed = label.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return Err(fail(
                tracker,
                operation,
                ErrorReason::Failed,
                "a label must not be empty or contain control characters",
            ));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

fn validate_write_assignees(
    assignees: &[String],
    tracker: TrackerKind,
    operation: &str,
) -> Result<Vec<String>> {
    if assignees.len() > 25 {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "too many assignees (limit 25)",
        ));
    }
    let mut out = Vec::with_capacity(assignees.len());
    for assignee in assignees {
        let trimmed = assignee.trim();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
            return Err(fail(
                tracker,
                operation,
                ErrorReason::Failed,
                "an assignee must not be empty or contain control characters",
            ));
        }
        out.push(trimmed.to_string());
    }
    Ok(out)
}

/// `https://linear.app/<workspace>/issue/<TEAM>-<n>[/<slug>]`, keeping the
/// workspace (upstream's `parseLinearIssueUrl`). `None` for anything else.
/// Contract surface for link resolution by integrators; exercised by tests.
#[allow(dead_code)]
pub(crate) fn parse_linear_issue_url(raw: &str) -> Option<ParsedIssueUrl> {
    let url = Url::parse(raw.trim()).ok()?;
    if url.scheme() != "https"
        || url.host_str().map(|h| h.to_ascii_lowercase()) != Some(LINEAR_HOST.to_string())
    {
        return None;
    }
    let mut segments = url.path().split('/');
    let _empty = segments.next()?;
    let workspace = segments.next()?;
    let resource = segments.next()?;
    let key = segments.next()?;
    if workspace.is_empty() || resource != "issue" {
        return None;
    }
    let scope = issue_url_scope(key)?;
    Some(ParsedIssueUrl {
        host: TrackerKind::Linear.host().to_string(),
        workspace: workspace.to_string(),
        scope,
        key: key.to_string(),
    })
}

/// `https://<site>.atlassian.net/browse/<PROJECT>-<n>`, keeping the site as
/// the workspace (upstream's `parseJiraIssueUrl`). `None` for anything else.
/// Contract surface for link resolution by integrators; exercised by tests.
#[allow(dead_code)]
pub(crate) fn parse_jira_issue_url(raw: &str) -> Option<ParsedIssueUrl> {
    let url = Url::parse(raw.trim()).ok()?;
    let site = url.host_str()?.to_ascii_lowercase();
    if url.scheme() != "https" || !site.ends_with(&format!(".{JIRA_HOST}")) {
        return None;
    }
    let mut segments = url.path().split('/');
    let _empty = segments.next()?;
    let resource = segments.next()?;
    let key = segments.next()?;
    if resource != "browse" {
        return None;
    }
    let scope = issue_url_scope(key)?;
    Some(ParsedIssueUrl {
        host: TrackerKind::Jira.host().to_string(),
        workspace: site,
        scope,
        key: key.to_string(),
    })
}

/// The scope a browse/issue URL segment names: uppercase letters, digits and
/// underscores, a dash, then a positive number (upstream's shared pattern).
fn issue_url_scope(key: &str) -> Option<String> {
    let (prefix, number) = key.split_once('-')?;
    let valid = !prefix.is_empty()
        && prefix
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase())
        && prefix
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !number.is_empty()
        && number
            .bytes()
            .next()
            .is_some_and(|b| (b'1'..=b'9').contains(&b))
        && number.bytes().all(|b| b.is_ascii_digit());
    valid.then(|| prefix.to_string())
}

// ---------------------------------------------------------------------------
// HTTP plumbing: bounded, redirect-free, origin-checked, secret-scrubbed
// ---------------------------------------------------------------------------

fn snippet(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

/// Replace every occurrence of each secret (and derived spellings such as the
/// base64 Basic value, passed in by the caller) with `[redacted]`.
fn scrub(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "[redacted]");
        }
    }
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Linear's reset headers are UTC epoch milliseconds (upstream).
fn epoch_ms_from_header(value: Option<&str>, now: i64) -> Option<i64> {
    let parsed: i64 = value?.trim().parse().ok()?;
    (parsed > now).then_some(parsed)
}

/// Jira's `Retry-After` is seconds-from-now (upstream).
fn retry_after_ms(value: Option<&str>, now: i64) -> Option<i64> {
    let seconds: i64 = value?.trim().parse().ok()?;
    (seconds >= 0).then(|| now.saturating_add(seconds.saturating_mul(1_000)))
}

fn http_client(tracker: TrackerKind, operation: &str) -> Result<Client> {
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-issue-tracker/0.1")
        .build()
        .map_err(|err| {
            fail(
                tracker,
                operation,
                ErrorReason::Failed,
                format!(
                    "failed to build HTTP client: {}",
                    snippet(&err.to_string(), 200)
                ),
            )
        })
}

#[derive(Debug)]
struct HttpResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Send one request to the configured origin and read its (capped) body.
/// The URL's origin is re-checked against `expected_origin` immediately
/// before the credential header is attached, so a token can never be sent
/// to a different origin. Non-success statuses are returned to the caller
/// for tracker-specific mapping; redirects and oversized bodies fail here.
#[allow(clippy::too_many_arguments)]
async fn send_raw(
    client: &Client,
    tracker: TrackerKind,
    operation: &str,
    method: Method,
    expected_origin: &Url,
    url: &Url,
    auth: Option<(&str, String)>,
    body: Option<&Value>,
    max_bytes: usize,
    secrets: &[String],
) -> Result<HttpResponse> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            "refusing to send a request to a URL containing credentials",
        ));
    }
    if url.scheme() != expected_origin.scheme()
        || authority_of_url(url) != authority_of_url(expected_origin)
    {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!(
                "refusing to send a request for {operation} to a different origin than the configured one"
            ),
        ));
    }
    let mut request = client
        .request(method, url.clone())
        .header(ACCEPT, "application/json");
    if let Some((name, value)) = auth {
        let header_value = HeaderValue::from_str(&value).map_err(|_| {
            fail(
                tracker,
                operation,
                ErrorReason::Unauthenticated,
                "the configured credential is not a valid header value; check the token environment variable",
            )
        })?;
        request = request.header(name, header_value);
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let mut response = request.send().await.map_err(|err| {
        let detail = scrub(&format!("{err}"), secrets);
        let detail = if err.is_timeout() {
            format!("timed out ({})", snippet(&detail, 200))
        } else {
            snippet(&detail, 300)
        };
        fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!(
                "could not reach the configured {} server: {detail}",
                tracker.as_str()
            ),
        )
    })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!(
                "returned {status}; redirects are not followed, so no credential was sent to any redirect target"
            ),
        ));
    }
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!(
                "response exceeded the {max_bytes}-byte limit ({length} bytes); refusing to read it"
            ),
        ));
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let chunk = response.chunk().await.map_err(|err| {
            fail(
                tracker,
                operation,
                ErrorReason::Failed,
                format!(
                    "failed reading response body: {}",
                    snippet(&scrub(&err.to_string(), secrets), 200)
                ),
            )
        })?;
        let Some(chunk) = chunk else { break };
        if bytes.len() + chunk.len() > max_bytes {
            return Err(fail(
                tracker,
                operation,
                ErrorReason::Failed,
                format!(
                    "response exceeded the {max_bytes}-byte limit; refusing to parse partial output"
                ),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(HttpResponse {
        status,
        headers,
        body: bytes,
    })
}

/// Flatten a JSON error value (`message`, `error`, arrays/objects of either)
/// into one short line of human text, for refusal details.
fn flatten_message(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => {
            for item in items {
                flatten_message(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                flatten_message(item, out);
            }
        }
        _ => {}
    }
}

/// The first human message in a response body, capped. Used only for error
/// details, always scrubbed by the caller before it is surfaced.
fn extract_body_message(bytes: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        for key in ["message", "error"] {
            if let Some(found) = value.get(key) {
                let mut parts = Vec::new();
                flatten_message(found, &mut parts);
                let joined = parts.join("; ");
                if !joined.trim().is_empty() {
                    return snippet(joined.trim(), 500);
                }
            }
        }
    }
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty response body".to_string()
    } else {
        snippet(trimmed, 500)
    }
}

fn parse_body<T: DeserializeOwned>(
    tracker: TrackerKind,
    operation: &str,
    bytes: &[u8],
    what: &str,
    secrets: &[String],
) -> Result<T> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!("{what} returned an empty body"),
        ));
    }
    serde_json::from_slice(bytes).map_err(|err| {
        fail(
            tracker,
            operation,
            ErrorReason::Failed,
            format!(
                "{what} returned an unexpected body: {}",
                snippet(&scrub(&err.to_string(), secrets), 200)
            ),
        )
    })
}

// ---------------------------------------------------------------------------
// Linear: raw DTOs, GraphQL plumbing, mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearConnection<T> {
    #[serde(default)]
    nodes: Vec<T>,
    #[serde(default)]
    page_info: Option<LinearPageInfo>,
}

// Manual Default: the derived impl would require `T: Default`, which the
// connection shapes below do not all satisfy.
impl<T> Default for LinearConnection<T> {
    fn default() -> Self {
        LinearConnection {
            nodes: Vec::new(),
            page_info: None,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearPageInfo {
    #[serde(default)]
    has_next_page: bool,
    #[serde(default)]
    end_cursor: Option<String>,
}

fn connection_next_cursor<T>(connection: &LinearConnection<T>) -> Option<String> {
    let page_info = connection.page_info.as_ref()?;
    if page_info.has_next_page {
        page_info.end_cursor.clone().filter(|c| !c.is_empty())
    } else {
        None
    }
}

fn connection_has_next<T>(connection: &LinearConnection<T>) -> bool {
    connection
        .page_info
        .as_ref()
        .is_some_and(|info| info.has_next_page)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearUserRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearBotRaw {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    user_display_name: Option<String>,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearWorkflowStateRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default, rename = "type")]
    state_type: String,
    #[serde(default)]
    position: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearLabelRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearReactionRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    emoji: String,
    #[serde(default)]
    user: Option<LinearUserRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearCommentRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    user: Option<LinearUserRaw>,
    #[serde(default)]
    bot_actor: Option<LinearBotRaw>,
    #[serde(default)]
    reactions: Vec<LinearReactionRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssueTeamRaw {
    #[serde(default)]
    key: String,
    #[serde(default)]
    states: Option<LinearConnection<LinearWorkflowStateRaw>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssueRaw {
    id: String,
    identifier: String,
    title: String,
    url: String,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    completed_at: Option<String>,
    #[serde(default)]
    canceled_at: Option<String>,
    state: LinearWorkflowStateRaw,
    team: LinearIssueTeamRaw,
    #[serde(default)]
    creator: Option<LinearUserRaw>,
    #[serde(default)]
    bot_actor: Option<LinearBotRaw>,
    #[serde(default)]
    assignee: Option<LinearUserRaw>,
    #[serde(default)]
    labels: LinearConnection<LinearLabelRaw>,
    #[serde(default, rename = "allLabels")]
    all_labels: Option<LinearConnection<LinearLabelRaw>>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    comments: Option<LinearConnection<LinearCommentRaw>>,
    #[serde(default)]
    reactions: Option<Vec<LinearReactionRaw>>,
    #[serde(default)]
    attachments: Option<LinearConnection<LinearAttachmentRaw>>,
    #[serde(default)]
    history: Option<LinearConnection<LinearHistoryRaw>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearAttachmentRaw {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    metadata: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearHistoryRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    actor: Option<LinearUserRaw>,
    #[serde(default)]
    bot_actor: Option<LinearBotRaw>,
    #[serde(default)]
    from_state: Option<LinearWorkflowStateRaw>,
    #[serde(default)]
    to_state: Option<LinearWorkflowStateRaw>,
    #[serde(default)]
    from_assignee: Option<LinearUserRaw>,
    #[serde(default)]
    to_assignee: Option<LinearUserRaw>,
    #[serde(default)]
    added_labels: Vec<LinearLabelRaw>,
    #[serde(default)]
    removed_labels: Vec<LinearLabelRaw>,
    #[serde(default)]
    from_title: Option<String>,
    #[serde(default)]
    to_title: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearTeamRefRaw {
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearTeamRaw {
    id: String,
    #[serde(default)]
    states: LinearConnection<LinearWorkflowStateRaw>,
    #[serde(default)]
    labels: LinearConnection<LinearLabelRaw>,
    #[serde(default)]
    members: LinearConnection<LinearUserRaw>,
    #[serde(default)]
    templates: LinearConnection<LinearTemplateRaw>,
}

/// One Linear template as the team query reads it. `templateData` arrives
/// as a JSON-encoded string upstream, and has been sent as an object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearTemplateRaw {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default, rename = "type")]
    template_type: String,
    #[serde(default)]
    has_form_fields: bool,
    #[serde(default)]
    template_data: Value,
}

/// A team with the workspace-wide labels any of its issues may also carry.
#[derive(Debug, Clone)]
struct LinearTeamScopeInternal {
    team: LinearTeamRaw,
    workspace_labels: Vec<LinearLabelRaw>,
    truncated: bool,
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct GraphQlEnvelope<T> {
    #[serde(default)]
    data: Option<T>,
    #[serde(default)]
    errors: Option<Vec<GraphQlErrorRaw>>,
}

#[derive(Debug, Deserialize)]
struct GraphQlErrorRaw {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    extensions: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearViewerData {
    viewer: LinearUserRaw,
    organization: LinearOrganizationRaw,
    teams: LinearConnection<LinearTeamRefRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearOrganizationRaw {
    #[serde(default, rename = "urlKey")]
    url_key: String,
}

#[derive(Debug, Deserialize)]
struct LinearIssuesData {
    issues: LinearConnection<LinearIssueRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearIssueData {
    issue: Option<Box<LinearIssueRaw>>,
}

#[derive(Debug, Deserialize)]
struct LinearCommentsData {
    issue: Option<LinearCommentsOnlyRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearCommentsOnlyRaw {
    comments: LinearConnection<LinearCommentRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearTeamData {
    teams: LinearConnection<LinearTeamRaw>,
    #[serde(default, rename = "issueLabels")]
    issue_labels: LinearConnection<LinearLabelRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearAppliedPayload {
    #[serde(default)]
    success: bool,
}

#[derive(Debug, Deserialize)]
struct LinearIssueUpdateData {
    #[serde(rename = "issueUpdate")]
    issue_update: LinearAppliedPayload,
}

#[derive(Debug, Deserialize)]
struct LinearCommentCreateData {
    #[serde(rename = "commentCreate")]
    comment_create: LinearAppliedPayload,
}

#[derive(Debug, Deserialize)]
struct LinearReactionCreateData {
    #[serde(rename = "reactionCreate")]
    reaction_create: LinearAppliedPayload,
}

#[derive(Debug, Deserialize)]
struct LinearReactionDeleteData {
    #[serde(rename = "reactionDelete")]
    reaction_delete: LinearAppliedPayload,
}

#[derive(Debug, Deserialize)]
struct LinearIssueCreateData {
    #[serde(rename = "issueCreate")]
    issue_create: LinearIssueCreatePayload,
}

#[derive(Debug, Deserialize)]
struct LinearIssueCreatePayload {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    issue: Option<LinearCreatedRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearCreatedRaw {
    identifier: String,
    url: String,
}

#[derive(Debug, Deserialize)]
struct LinearIssueReactionsData {
    issue: Option<LinearIssueReactionsOnlyRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearIssueReactionsOnlyRaw {
    #[serde(default)]
    reactions: Vec<LinearReactionRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearCommentReactionsData {
    comment: Option<LinearCommentReactionsOnlyRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinearCommentReactionsOnlyRaw {
    #[serde(default)]
    issue: Option<LinearCommentIssueRefRaw>,
    #[serde(default)]
    reactions: Vec<LinearReactionRaw>,
}

#[derive(Debug, Deserialize)]
struct LinearCommentIssueRefRaw {
    id: String,
}

const LINEAR_USER_FRAGMENT: &str =
    "fragment LinearUser on User { id name displayName email avatarUrl }";
const LINEAR_BOT_FRAGMENT: &str =
    "fragment LinearBot on ActorBot { name userDisplayName avatarUrl }";
const LINEAR_STATE_FRAGMENT: &str =
    "fragment LinearWorkflowState on WorkflowState { id name type position }";
const LINEAR_LABEL_FRAGMENT: &str = "fragment LinearLabel on IssueLabel { id name color }";
const LINEAR_TEAM_LABEL_FRAGMENT: &str =
    "fragment LinearTeamLabel on IssueLabel { ...LinearLabel description }";
const LINEAR_REACTION_FRAGMENT: &str =
    "fragment LinearReaction on Reaction { id emoji user { ...LinearUser } }";
const LINEAR_COMMENT_FRAGMENT: &str = "fragment LinearComment on Comment { id body createdAt url user { ...LinearUser } botActor { ...LinearBot } reactions { ...LinearReaction } }";
const LINEAR_ISSUE_FRAGMENT: &str = "fragment LinearIssue on Issue { id identifier title url createdAt updatedAt completedAt canceledAt state { ...LinearWorkflowState } team { key } creator { ...LinearUser } botActor { ...LinearBot } assignee { ...LinearUser } labels { nodes { ...LinearLabel } } }";
const LINEAR_PAGE_FRAGMENT: &str = "fragment LinearPageInfo on PageInfo { hasNextPage endCursor }";

fn gql(fragments: &[&str], operation: &str) -> String {
    format!("{} {operation}", fragments.join(" "))
}

fn linear_secrets(config: &LinearConfig) -> Vec<String> {
    vec![config.token.expose().to_string()]
}

/// One GraphQL call. A rate-limit refusal (HTTP 429 or a `RATELIMITED`
/// GraphQL error) maps to `RateLimited` with Linear's epoch-ms reset header;
/// an `AUTHENTICATION_ERROR` (or 401/403) maps to `Unauthenticated` with a
/// fixed detail, so a server message can never echo the key back (upstream).
async fn linear_graphql<T: DeserializeOwned>(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
    query: String,
    variables: Value,
) -> Result<T> {
    let tracker = TrackerKind::Linear;
    let secrets = linear_secrets(config);
    let body = json!({ "query": query, "variables": variables });
    let origin = config.origin();
    let response = send_raw(
        client,
        tracker,
        operation,
        Method::POST,
        &origin,
        config.api_url(),
        Some(("authorization", config.token.expose().to_string())),
        Some(&body),
        MAX_RESPONSE_BYTES,
        &secrets,
    )
    .await?;
    let status = response.status.as_u16();
    let envelope: GraphQlEnvelope<T> = match serde_json::from_slice(&response.body) {
        Ok(envelope) => envelope,
        Err(_) => {
            let now = now_ms();
            if status == 429 {
                let retry_at_ms = epoch_ms_from_header(
                    response
                        .header("x-ratelimit-requests-reset")
                        .or_else(|| response.header("x-ratelimit-complexity-reset")),
                    now,
                );
                return Err(fail(
                    tracker,
                    operation,
                    ErrorReason::RateLimited,
                    "Linear's rate limit was reached.",
                )
                .with_retry_at(retry_at_ms));
            }
            if status == 401 || status == 403 {
                return Err(fail(
                    tracker,
                    operation,
                    ErrorReason::Unauthenticated,
                    "Linear rejected the API key.",
                ));
            }
            return Err(fail(
                tracker,
                operation,
                ErrorReason::Failed,
                format!(
                    "Linear returned HTTP {status} with an unexpected body: {}",
                    snippet(&scrub(&extract_body_message(&response.body), &secrets), 200)
                ),
            ));
        }
    };
    let errors = envelope.errors.unwrap_or_default();
    let codes: Vec<String> = errors
        .iter()
        .filter_map(|error| {
            error
                .extensions
                .as_ref()
                .and_then(|ext| ext.get("code"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let first_message = errors
        .first()
        .and_then(|error| error.message.clone())
        .map(|message| snippet(&scrub(message.trim(), &secrets), 500))
        .filter(|message| !message.is_empty());
    let now = now_ms();
    let retry_at_ms = epoch_ms_from_header(
        response
            .header("x-ratelimit-requests-reset")
            .or_else(|| response.header("x-ratelimit-complexity-reset")),
        now,
    );
    if status == 429 || codes.iter().any(|code| code == "RATELIMITED") {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::RateLimited,
            "Linear's rate limit was reached.",
        )
        .with_retry_at(retry_at_ms));
    }
    if status == 401 || status == 403 || codes.iter().any(|code| code == "AUTHENTICATION_ERROR") {
        return Err(fail(
            tracker,
            operation,
            ErrorReason::Unauthenticated,
            "Linear rejected the API key.",
        ));
    }
    match envelope.data {
        Some(data) if errors.is_empty() || (200..300).contains(&status) => Ok(data),
        Some(data) if status < 400 => Ok(data),
        _ => Err(fail(
            tracker,
            operation,
            ErrorReason::Failed,
            first_message.unwrap_or_else(|| {
                format!("Linear returned HTTP {status} with an unexpected body")
            }),
        )),
    }
}

fn linear_failed_not_found(err: &TrackerError) -> bool {
    err.reason == ErrorReason::Failed && err.detail.to_ascii_lowercase().contains("not found")
}

async fn linear_viewer_data(client: &Client, config: &LinearConfig) -> Result<LinearViewerData> {
    let query = gql(
        &[LINEAR_USER_FRAGMENT],
        "query T3Viewer { viewer { ...LinearUser } organization { urlKey } teams(first: 250) { nodes { key name } } }",
    );
    linear_graphql(client, config, "viewer", query, json!({})).await
}

async fn linear_issues_data(
    client: &Client,
    config: &LinearConfig,
    first: usize,
    after: Option<&str>,
    filter: Value,
    order_by: &str,
) -> Result<LinearIssuesData> {
    let query = gql(
        &[
            LINEAR_USER_FRAGMENT,
            LINEAR_BOT_FRAGMENT,
            LINEAR_STATE_FRAGMENT,
            LINEAR_LABEL_FRAGMENT,
            LINEAR_ISSUE_FRAGMENT,
            LINEAR_PAGE_FRAGMENT,
        ],
        "query T3Issues($first: Int!, $after: String, $filter: IssueFilter!, $orderBy: PaginationOrderBy!) { issues(first: $first, after: $after, filter: $filter, orderBy: $orderBy) { nodes { ...LinearIssue } pageInfo { ...LinearPageInfo } } }",
    );
    linear_graphql(
        client,
        config,
        "listIssues",
        query,
        json!({ "first": first, "after": after, "filter": filter, "orderBy": order_by }),
    )
    .await
}

async fn linear_issue_raw(
    client: &Client,
    config: &LinearConfig,
    identifier: &str,
    comments: usize,
) -> Result<Option<LinearIssueRaw>> {
    let query = gql(
        &[
            LINEAR_USER_FRAGMENT,
            LINEAR_BOT_FRAGMENT,
            LINEAR_STATE_FRAGMENT,
            LINEAR_LABEL_FRAGMENT,
            LINEAR_REACTION_FRAGMENT,
            LINEAR_COMMENT_FRAGMENT,
            LINEAR_ISSUE_FRAGMENT,
            LINEAR_PAGE_FRAGMENT,
        ],
        "query T3Issue($id: String!, $comments: Int!) { issue(id: $id) { ...LinearIssue allLabels: labels(first: 250) { nodes { ...LinearLabel } } description team { states(first: 100) { nodes { ...LinearWorkflowState } } } comments(first: $comments, orderBy: createdAt) { nodes { ...LinearComment } pageInfo { ...LinearPageInfo } } reactions { ...LinearReaction } attachments(first: 50) { nodes { url title metadata } } history(first: 100, orderBy: createdAt) { nodes { id createdAt actor { ...LinearUser } botActor { ...LinearBot } fromState { ...LinearWorkflowState } toState { ...LinearWorkflowState } fromAssignee { ...LinearUser } toAssignee { ...LinearUser } addedLabels { ...LinearLabel } removedLabels { ...LinearLabel } fromTitle toTitle } } } }",
    );
    let data: LinearIssueData = match linear_graphql(
        client,
        config,
        "getIssue",
        query,
        json!({ "id": identifier, "comments": comments }),
    )
    .await
    {
        Ok(data) => data,
        Err(err) if linear_failed_not_found(&err) => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(data.issue.map(|boxed| *boxed))
}

async fn linear_comments_connection(
    client: &Client,
    config: &LinearConfig,
    identifier: &str,
    first: usize,
    after: Option<&str>,
) -> Result<LinearConnection<LinearCommentRaw>> {
    let query = gql(
        &[
            LINEAR_USER_FRAGMENT,
            LINEAR_BOT_FRAGMENT,
            LINEAR_REACTION_FRAGMENT,
            LINEAR_COMMENT_FRAGMENT,
            LINEAR_PAGE_FRAGMENT,
        ],
        "query T3Comments($id: String!, $first: Int!, $after: String) { issue(id: $id) { comments(first: $first, after: $after, orderBy: createdAt) { nodes { ...LinearComment } pageInfo { ...LinearPageInfo } } } }",
    );
    let data: LinearCommentsData = linear_graphql(
        client,
        config,
        "getComments",
        query,
        json!({ "id": identifier, "first": first, "after": after }),
    )
    .await?;
    match data.issue {
        Some(issue) => Ok(issue.comments),
        None => Err(fail(
            TrackerKind::Linear,
            "getComments",
            ErrorReason::NotFound,
            "This issue no longer exists.",
        )),
    }
}

async fn linear_team_scope(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
    team_key: &str,
) -> Result<Option<LinearTeamScopeInternal>> {
    let query = gql(
        &[
            LINEAR_USER_FRAGMENT,
            LINEAR_STATE_FRAGMENT,
            LINEAR_LABEL_FRAGMENT,
            LINEAR_TEAM_LABEL_FRAGMENT,
            LINEAR_PAGE_FRAGMENT,
        ],
        "query T3Team($key: String!) { teams(first: 1, filter: { key: { eq: $key } }) { nodes { id states(first: 100) { nodes { ...LinearWorkflowState } pageInfo { ...LinearPageInfo } } labels(first: 250) { nodes { ...LinearTeamLabel } pageInfo { ...LinearPageInfo } } members(first: 250) { nodes { ...LinearUser } pageInfo { ...LinearPageInfo } } templates { nodes { id name description content type hasFormFields templateData } } } } issueLabels(first: 250, filter: { team: { null: true } }) { nodes { ...LinearTeamLabel } pageInfo { ...LinearPageInfo } } }",
    );
    let data: LinearTeamData =
        linear_graphql(client, config, operation, query, json!({ "key": team_key })).await?;
    let Some(team) = data.teams.nodes.into_iter().next() else {
        return Ok(None);
    };
    let truncated = connection_has_next(&team.states)
        || connection_has_next(&team.labels)
        || connection_has_next(&team.members)
        || connection_has_next(&data.issue_labels);
    Ok(Some(LinearTeamScopeInternal {
        team,
        workspace_labels: data.issue_labels.nodes,
        truncated,
    }))
}

async fn linear_require_team(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
    scope: &str,
) -> Result<(String, LinearTeamScopeInternal)> {
    let key = normalize_team_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    match linear_team_scope(client, config, operation, &key).await? {
        Some(scope) => Ok((key, scope)),
        None => Err(fail(
            TrackerKind::Linear,
            operation,
            ErrorReason::Failed,
            format!("No Linear team has the key \"{key}\"."),
        )),
    }
}

fn linear_is_closed_type(state_type: &str) -> bool {
    LINEAR_CLOSED_STATE_TYPES.contains(&state_type)
}

fn linear_to_state(state: &LinearWorkflowStateRaw) -> IssueState {
    let closed = linear_is_closed_type(&state.state_type);
    IssueState {
        category: if closed {
            IssueStateCategory::Closed
        } else {
            IssueStateCategory::Open
        },
        name: state.name.clone(),
        close_reason: closed.then(|| state.state_type.clone()),
    }
}

fn linear_to_actor(user: &LinearUserRaw) -> IssueActor {
    IssueActor {
        login: nonempty(user.display_name.clone()).unwrap_or_else(|| user.id.clone()),
        name: nonempty(user.name.clone()),
        avatar_url: nonempty(user.avatar_url.clone()),
        is_bot: false,
    }
}

fn linear_actor_of(user: Option<&LinearUserRaw>, bot: Option<&LinearBotRaw>) -> Option<IssueActor> {
    if let Some(user) = user {
        return Some(linear_to_actor(user));
    }
    let bot = bot?;
    let name = nonempty(bot.user_display_name.clone()).or_else(|| nonempty(bot.name.clone()))?;
    Some(IssueActor {
        login: nonempty(bot.name.clone()).unwrap_or_else(|| name.clone()),
        name: Some(name),
        avatar_url: nonempty(bot.avatar_url.clone()),
        is_bot: true,
    })
}

fn linear_user_name(user: &LinearUserRaw) -> String {
    nonempty(user.display_name.clone())
        .or_else(|| nonempty(user.name.clone()))
        .or_else(|| nonempty(user.email.clone()))
        .unwrap_or_else(|| user.id.clone())
}

fn linear_to_summary(issue: &LinearIssueRaw, comment_count: u64) -> IssueSummary {
    let label_nodes = issue
        .all_labels
        .as_ref()
        .map(|all| &all.nodes)
        .unwrap_or(&issue.labels.nodes);
    let scope = if issue.team.key.trim().is_empty() {
        issue
            .identifier
            .split('-')
            .next()
            .unwrap_or_default()
            .to_uppercase()
    } else {
        issue.team.key.clone()
    };
    IssueSummary {
        tracker: TrackerKind::Linear,
        host: TrackerKind::Linear.host().to_string(),
        scope,
        key: issue.identifier.clone(),
        display_key: issue.identifier.clone(),
        title: issue.title.clone(),
        url: issue.url.clone(),
        author: linear_actor_of(issue.creator.as_ref(), issue.bot_actor.as_ref()),
        state: linear_to_state(&issue.state),
        created_at: issue.created_at.clone(),
        updated_at: issue.updated_at.clone(),
        closed_at: issue
            .completed_at
            .clone()
            .or_else(|| issue.canceled_at.clone()),
        assignees: issue
            .assignee
            .as_ref()
            .map(|assignee| vec![linear_to_actor(assignee)])
            .unwrap_or_default(),
        labels: label_nodes
            .iter()
            .map(|label| IssueLabel {
                name: label.name.clone(),
                color: nonempty(label.color.clone()),
            })
            .collect(),
        comment_count,
    }
}

fn linear_reaction_content(emoji: &str) -> Option<&'static str> {
    match emoji {
        "👍" | "+1" => Some(ReactionContent::ThumbsUp.content()),
        "👎" | "-1" => Some(ReactionContent::ThumbsDown.content()),
        "😄" | "smile" => Some(ReactionContent::Laugh.content()),
        "🎉" | "tada" => Some(ReactionContent::Hooray.content()),
        "😕" | "confused" => Some(ReactionContent::Confused.content()),
        "❤️" | "heart" => Some(ReactionContent::Heart.content()),
        "🚀" | "rocket" => Some(ReactionContent::Rocket.content()),
        "👀" | "eyes" => Some(ReactionContent::Eyes.content()),
        _ => None,
    }
}

fn linear_to_reactions(
    reactions: &[LinearReactionRaw],
    viewer_id: Option<&str>,
) -> Vec<IssueReaction> {
    let mut grouped: Vec<IssueReaction> = Vec::new();
    for reaction in reactions {
        let Some(content) = linear_reaction_content(&reaction.emoji) else {
            continue;
        };
        let mine = reaction
            .user
            .as_ref()
            .is_some_and(|user| Some(user.id.as_str()) == viewer_id);
        let actor_for_group: Option<String> = match &reaction.user {
            Some(user) if !mine => Some(linear_user_name(user)),
            _ => None,
        };
        match grouped.iter_mut().find(|entry| entry.content == content) {
            Some(existing) => {
                existing.count += 1;
                if let Some(actor) = actor_for_group {
                    existing.actors.push(actor);
                }
                existing.viewer_has_reacted = existing.viewer_has_reacted || mine;
            }
            None => {
                grouped.push(IssueReaction {
                    content: content.to_string(),
                    count: 1,
                    actors: actor_for_group.into_iter().collect(),
                    viewer_has_reacted: mine,
                });
            }
        }
    }
    grouped
}

fn linear_to_comment(comment: &LinearCommentRaw, viewer_id: Option<&str>) -> IssueComment {
    IssueComment {
        id: comment.id.clone(),
        author: linear_actor_of(comment.user.as_ref(), comment.bot_actor.as_ref()),
        body: comment.body.clone(),
        created_at: comment.created_at.clone(),
        url: comment.url.clone(),
        reactions: linear_to_reactions(&comment.reactions, viewer_id),
        internal: false,
    }
}

fn linear_state_order(state_type: &str) -> i32 {
    LINEAR_STATE_TYPE_ORDER
        .iter()
        .position(|known| *known == state_type)
        .map(|index| index as i32)
        .unwrap_or(-1)
}

fn linear_to_events(history: &[LinearHistoryRaw]) -> Vec<IssueEvent> {
    let mut events = Vec::new();
    for entry in history {
        let actor = linear_actor_of(entry.actor.as_ref(), entry.bot_actor.as_ref());
        let mut add = |kind: &str, detail: Option<String>, suffix: String| {
            events.push(IssueEvent {
                id: format!("{}:{suffix}", entry.id),
                kind: kind.to_string(),
                actor: actor.clone(),
                created_at: entry.created_at.clone(),
                detail,
            });
        };
        if let Some(to_state) = &entry.to_state {
            let same = entry
                .from_state
                .as_ref()
                .is_some_and(|from| from.id == to_state.id);
            if !same {
                let was_closed = entry
                    .from_state
                    .as_ref()
                    .is_some_and(|from| linear_is_closed_type(&from.state_type));
                let is_closed = linear_is_closed_type(&to_state.state_type);
                let kind = if is_closed && !was_closed {
                    "closed"
                } else if was_closed && !is_closed {
                    "reopened"
                } else {
                    "state-changed"
                };
                add(kind, Some(to_state.name.clone()), "state".to_string());
            }
        }
        for label in &entry.added_labels {
            add(
                "labeled",
                Some(label.name.clone()),
                format!("label+{}", label.id),
            );
        }
        for label in &entry.removed_labels {
            add(
                "unlabeled",
                Some(label.name.clone()),
                format!("label-{}", label.id),
            );
        }
        if let Some(from) = &entry.from_assignee {
            let same = entry
                .to_assignee
                .as_ref()
                .is_some_and(|to| to.id == from.id);
            if !same {
                add(
                    "unassigned",
                    Some(linear_user_name(from)),
                    "unassigned".to_string(),
                );
            }
        }
        if let Some(to) = &entry.to_assignee {
            let same = entry
                .from_assignee
                .as_ref()
                .is_some_and(|from| from.id == to.id);
            if !same {
                add(
                    "assigned",
                    Some(linear_user_name(to)),
                    "assigned".to_string(),
                );
            }
        }
        if let Some(to_title) = &entry.to_title
            && entry.from_title.as_deref() != Some(to_title.as_str())
        {
            add("renamed", Some(to_title.clone()), "title".to_string());
        }
    }
    events
}

fn parse_linked_pr_url(raw_url: &str) -> Option<(String, u64)> {
    let url = raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .trim_end_matches('/');
    if let Some(rest) = url.strip_prefix("https://github.com/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() != 4 || parts[0].is_empty() || parts[1].is_empty() || parts[2] != "pull" {
            return None;
        }
        let number = parse_issue_number(parts[3])?;
        if number == 0 {
            return None;
        }
        return Some((format!("{}/{}", parts[0], parts[1]), number));
    }
    if let Some(rest) = url.strip_prefix("https://gitlab.com/") {
        let (repo, number) = rest.split_once("/-/merge_requests/")?;
        if repo.is_empty() {
            return None;
        }
        let number = parse_issue_number(number)?;
        if number == 0 {
            return None;
        }
        return Some((repo.to_string(), number));
    }
    None
}

fn linear_to_linked_pull_requests(
    attachments: &[LinearAttachmentRaw],
) -> Vec<IssueLinkedPullRequest> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for attachment in attachments {
        if seen.contains(&attachment.url) {
            continue;
        }
        let Some((repository, number)) = parse_linked_pr_url(&attachment.url) else {
            continue;
        };
        seen.push(attachment.url.clone());
        let metadata = attachment.metadata.clone().unwrap_or(Value::Null);
        let status = metadata
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let title = attachment.title.trim();
        out.push(IssueLinkedPullRequest {
            repository,
            number,
            title: if title.is_empty() {
                attachment.url.clone()
            } else {
                title.to_string()
            },
            url: attachment.url.clone(),
            state: match status {
                "merged" => "merged".to_string(),
                "closed" => "closed".to_string(),
                _ => "open".to_string(),
            },
            is_draft: status == "draft"
                || metadata.get("draft").and_then(Value::as_bool) == Some(true),
            closes_issue: false,
        });
    }
    out
}

fn linear_not_found(operation: &str, detail: &str) -> TrackerError {
    fail(
        TrackerKind::Linear,
        operation,
        ErrorReason::NotFound,
        detail,
    )
}

fn linear_failed(operation: &str, detail: impl Into<String>) -> TrackerError {
    fail(TrackerKind::Linear, operation, ErrorReason::Failed, detail)
}

async fn linear_viewer_login(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
) -> Result<String> {
    let _ = operation;
    let data = linear_viewer_data(client, config).await?;
    Ok(linear_to_actor(&data.viewer).login)
}

async fn linear_probe_with(client: &Client, config: &LinearConfig) -> Result<TrackerProbe> {
    let data = linear_viewer_data(client, config).await?;
    Ok(TrackerProbe {
        tracker: TrackerKind::Linear,
        host: TrackerKind::Linear.host().to_string(),
        account: linear_user_name(&data.viewer),
        workspace: nonempty(Some(data.organization.url_key.clone())),
        scopes: data
            .teams
            .nodes
            .into_iter()
            .map(|team| TrackerScope {
                key: team.key,
                name: team.name,
            })
            .collect(),
    })
}

/// Probe a Linear credential (upstream's `probeCredential`): who it signs
/// in as, its workspace urlKey, and the teams it reaches. Uses the config's
/// configured endpoint only.
pub(crate) async fn linear_probe(config: &LinearConfig) -> Result<TrackerProbe> {
    let client = http_client(TrackerKind::Linear, "viewer")?;
    linear_probe_with(&client, config).await
}

/// The signed-in Linear account's handle (its display name, or id), which
/// involvement filtering compares against (upstream's `getViewer`).
/// Contract surface for integrators; exercised by tests.
#[allow(dead_code)]
pub(crate) async fn linear_viewer(config: &LinearConfig) -> Result<String> {
    let client = http_client(TrackerKind::Linear, "viewer")?;
    linear_viewer_login(&client, config, "viewer").await
}

async fn linear_list_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    input: &IssueListInput,
) -> Result<IssuePage> {
    let tracker = TrackerKind::Linear;
    let operation = "listIssues";
    let team = normalize_team_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let query = validate_query(input.query.as_deref(), tracker, operation)?;
    let labels = validate_list_labels(&input.labels, tracker, operation)?;
    let assignee = validate_assignee_filter(input.assignee.as_deref(), tracker, operation)?;
    let cursor = validate_cursor(input.cursor.as_deref(), tracker, operation)?;
    let limit = clamp_limit(input.limit);

    let viewer: Option<String> = match input.involvement {
        Involvement::All => None,
        _ => match nonempty(input.viewer.clone()) {
            Some(viewer) => Some(viewer),
            None => Some(linear_viewer_login(client, config, operation).await?),
        },
    };

    let mut filter = Map::new();
    filter.insert("team".to_string(), json!({ "key": { "eq": team } }));
    match (input.involvement, viewer.as_deref()) {
        (Involvement::Assigned, Some(viewer)) => {
            filter.insert(
                "assignee".to_string(),
                json!({ "displayName": { "eq": viewer } }),
            );
        }
        (Involvement::Authored, Some(viewer)) => {
            filter.insert(
                "creator".to_string(),
                json!({ "displayName": { "eq": viewer } }),
            );
        }
        (Involvement::Mentioned, Some(viewer)) => {
            filter.insert(
                "subscribers".to_string(),
                json!({ "some": { "displayName": { "eq": viewer } } }),
            );
        }
        _ => {}
    }
    match input.state {
        IssueListState::All => {}
        IssueListState::Closed => {
            filter.insert(
                "state".to_string(),
                json!({ "type": { "in": LINEAR_CLOSED_STATE_TYPES } }),
            );
        }
        IssueListState::Open => {
            filter.insert(
                "state".to_string(),
                json!({ "type": { "nin": LINEAR_CLOSED_STATE_TYPES } }),
            );
        }
    }
    let mut clauses: Vec<Value> = Vec::new();
    if let Some(assignee) = &assignee {
        clauses.push(json!({ "assignee": { "displayName": { "eq": assignee } } }));
    }
    for label in &labels {
        clauses.push(json!({ "labels": { "some": { "name": { "eq": label } } } }));
    }
    if !clauses.is_empty() {
        filter.insert("and".to_string(), Value::Array(clauses));
    }
    if let Some(query) = &query {
        let mut or_clauses = vec![
            json!({ "title": { "containsIgnoreCase": query } }),
            json!({ "description": { "containsIgnoreCase": query } }),
        ];
        if let Some(number) = linear_query_number(query, &team) {
            or_clauses.push(json!({ "number": { "eq": number } }));
        }
        filter.insert("or".to_string(), Value::Array(or_clauses));
    }
    let order_by = match input.sort {
        IssueListSort::Created => "createdAt",
        IssueListSort::Updated => "updatedAt",
    };
    let data = linear_issues_data(
        client,
        config,
        limit,
        cursor.as_deref(),
        Value::Object(filter),
        order_by,
    )
    .await?;
    let next_cursor = connection_next_cursor(&data.issues);
    let mut items: Vec<IssueSummary> = data
        .issues
        .nodes
        .iter()
        .map(|issue| linear_to_summary(issue, 0))
        .collect();
    items.truncate(limit);
    Ok(IssuePage { items, next_cursor })
}

/// A qualified issue number in a query applies only to its own team
/// (upstream: `(?:TEAM-|#)?\d+` against the bound team).
fn linear_query_number(query: &str, team: &str) -> Option<u64> {
    let trimmed = query.trim();
    if let Some(rest) = trimmed.strip_prefix('#') {
        return parse_issue_number(rest);
    }
    if let Some((prefix, rest)) = trimmed.split_once('-') {
        if !prefix.eq_ignore_ascii_case(team) {
            return None;
        }
        return parse_issue_number(rest);
    }
    parse_issue_number(trimmed)
}

/// List/search one Linear team's issues (upstream's `listIssues`).
pub(crate) async fn linear_list_issues(
    config: &LinearConfig,
    scope: &str,
    input: &IssueListInput,
) -> Result<IssuePage> {
    let client = http_client(TrackerKind::Linear, "listIssues")?;
    linear_list_with(&client, config, scope, input).await
}

async fn linear_get_issue_with(
    client: &Client,
    config: &LinearConfig,
    key: &str,
) -> Result<IssueDetail> {
    let operation = "getIssue";
    let Some(identifier) = normalize_linear_identifier(key) else {
        return Err(linear_not_found(
            operation,
            "Linear has no issue by that identifier, or this account cannot see it.",
        ));
    };
    let Some(issue) = linear_issue_raw(client, config, &identifier, COMMENTS_PAGE).await? else {
        return Err(linear_not_found(
            operation,
            "Linear has no issue by that identifier, or this account cannot see it.",
        ));
    };
    let viewer_data = linear_viewer_data(client, config).await.ok();
    let viewer_id = viewer_data.as_ref().map(|data| data.viewer.id.clone());
    let viewer = viewer_data
        .as_ref()
        .map(|data| linear_to_actor(&data.viewer).login);
    let comments_connection = issue.comments.clone().unwrap_or_default();
    let mut states: Vec<LinearWorkflowStateRaw> = issue
        .team
        .states
        .as_ref()
        .map(|states| states.nodes.clone())
        .unwrap_or_default();
    states.sort_by(|a, b| {
        linear_state_order(&a.state_type)
            .cmp(&linear_state_order(&b.state_type))
            .then_with(|| {
                a.position
                    .unwrap_or(0.0)
                    .partial_cmp(&b.position.unwrap_or(0.0))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let summary = linear_to_summary(&issue, comments_connection.nodes.len() as u64);
    Ok(IssueDetail {
        summary,
        body: issue.description.clone().unwrap_or_default(),
        viewer,
        viewer_permissions: ViewerPermissions::all_granted(),
        capabilities: linear_capabilities(),
        states: states.iter().map(linear_to_state).collect(),
        reactions: linear_to_reactions(
            issue.reactions.as_deref().unwrap_or(&[]),
            viewer_id.as_deref(),
        ),
        comments: comments_connection
            .nodes
            .iter()
            .map(|comment| linear_to_comment(comment, viewer_id.as_deref()))
            .collect(),
        comments_cursor: connection_next_cursor(&comments_connection),
        comment_audiences: false,
        events: linear_to_events(
            issue
                .history
                .as_ref()
                .map(|h| h.nodes.as_slice())
                .unwrap_or(&[]),
        ),
        linked_pull_requests: linear_to_linked_pull_requests(
            issue
                .attachments
                .as_ref()
                .map(|attachments| attachments.nodes.as_slice())
                .unwrap_or(&[]),
        ),
    })
}

/// Read one Linear issue with its first comments page (upstream's
/// `getIssue`). The scope is taken from the issue's own team.
pub(crate) async fn linear_get_issue(config: &LinearConfig, key: &str) -> Result<IssueDetail> {
    let client = http_client(TrackerKind::Linear, "getIssue")?;
    linear_get_issue_with(&client, config, key).await
}

async fn linear_list_comments_with(
    client: &Client,
    config: &LinearConfig,
    key: &str,
    cursor: Option<&str>,
) -> Result<CommentsPage> {
    let operation = "getComments";
    let Some(identifier) = normalize_linear_identifier(key) else {
        return Err(linear_not_found(
            operation,
            "Linear has no issue by that identifier, or this account cannot see it.",
        ));
    };
    let after = validate_cursor(cursor, TrackerKind::Linear, operation)?;
    let connection =
        linear_comments_connection(client, config, &identifier, COMMENTS_PAGE, after.as_deref())
            .await?;
    let viewer_id: Option<String> = if connection
        .nodes
        .iter()
        .any(|comment| !comment.reactions.is_empty())
    {
        linear_viewer_data(client, config)
            .await
            .ok()
            .map(|data| data.viewer.id)
    } else {
        None
    };
    Ok(CommentsPage {
        comments: connection
            .nodes
            .iter()
            .map(|comment| linear_to_comment(comment, viewer_id.as_deref()))
            .collect(),
        next_cursor: connection_next_cursor(&connection),
    })
}

/// One page of older Linear comments past a cursor a detail handed over.
pub(crate) async fn linear_list_comments(
    config: &LinearConfig,
    key: &str,
    cursor: Option<&str>,
) -> Result<CommentsPage> {
    let client = http_client(TrackerKind::Linear, "getComments")?;
    linear_list_comments_with(&client, config, key, cursor).await
}

async fn linear_candidates_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
) -> Result<IssueCandidates> {
    let operation = "listCandidates";
    let (_key, team_scope) = linear_require_team(client, config, operation, scope).await?;
    let mut candidates = IssueCandidates {
        labels: Vec::new(),
        assignees: Vec::new(),
        assignee_search: false,
        truncated: team_scope.truncated,
    };
    for label in team_scope
        .team
        .labels
        .nodes
        .iter()
        .chain(team_scope.workspace_labels.iter())
    {
        candidates.labels.push(LabelCandidate {
            name: label.name.clone(),
            color: nonempty(label.color.clone()),
            description: label.description.clone(),
        });
    }
    for member in &team_scope.team.members.nodes {
        let actor = linear_to_actor(member);
        candidates.assignees.push(AssigneeCandidate {
            login: actor.login,
            name: actor.name,
            avatar_url: actor.avatar_url,
            is_bot: actor.is_bot,
            id: member.id.clone(),
        });
    }
    Ok(candidates)
}

/// The labels and members a Linear team offers (upstream's `listCandidates`;
/// Linear ignores a people query, so none is taken here).
pub(crate) async fn linear_candidates(
    config: &LinearConfig,
    scope: &str,
) -> Result<IssueCandidates> {
    let client = http_client(TrackerKind::Linear, "listCandidates")?;
    linear_candidates_with(&client, config, scope).await
}

/// Read one template's `templateData`: Linear sends it as a JSON-encoded
/// string, and has sent an object; anything undecodable reads as `{}`.
fn linear_template_data(raw: &Value) -> Value {
    match raw {
        Value::String(text) => serde_json::from_str(text).unwrap_or(Value::Null),
        Value::Object(_) => raw.clone(),
        _ => Value::Null,
    }
}

async fn linear_templates_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
) -> Result<IssueTemplateList> {
    let operation = "listTemplates";
    let (key, team_scope) = linear_require_team(client, config, operation, scope).await?;
    let label_names: std::collections::HashMap<&str, &str> = team_scope
        .team
        .labels
        .nodes
        .iter()
        .chain(team_scope.workspace_labels.iter())
        .map(|label| (label.id.as_str(), label.name.as_str()))
        .collect();
    let mut templates = Vec::new();
    let mut external_templates = Vec::new();
    for template in &team_scope.team.templates.nodes {
        if template.template_type != "issue" {
            continue;
        }
        let data = linear_template_data(&template.template_data);
        let description_text = data
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let body = template
            .content
            .clone()
            .or(description_text);
        let has_description_data = data
            .get("descriptionData")
            .is_some_and(|value| !value.is_null());
        // Ported from upstream `toTemplate`: a form template, or one with
        // no markdown body but rich description data, can only be offered
        // as a link into Linear where the exact template renders.
        if template.has_form_fields || (body.is_none() && has_description_data) {
            external_templates.push(IssueExternalTemplate {
                name: template.name.clone(),
                about: template.description.clone().unwrap_or_default(),
                url: format!(
                    "https://linear.app/team/{}/new?template={}",
                    encode_segment(&key),
                    encode_segment(&template.id)
                ),
            });
            continue;
        }
        let labels = data
            .get("labelIds")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .filter_map(|id| label_names.get(id))
                    .map(|name| (*name).to_string())
                    .collect()
            })
            .unwrap_or_default();
        let assignees = data
            .get("assigneeId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(|id| id.to_string())
            .into_iter()
            .collect();
        templates.push(IssueTemplate {
            key: template.id.clone(),
            name: template.name.clone(),
            about: template.description.clone().unwrap_or_default(),
            title: data
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            body: body.unwrap_or_default(),
            labels,
            assignees,
        });
    }
    Ok(IssueTemplateList {
        templates,
        external_templates: Some(external_templates),
        blank_issues_enabled: true,
    })
}

/// The templates a Linear team offers for a new issue, body-shaped ones
/// inline and form ones as links (upstream's `listTemplates`).
pub(crate) async fn linear_templates(
    config: &LinearConfig,
    scope: &str,
) -> Result<IssueTemplateList> {
    let client = http_client(TrackerKind::Linear, "listTemplates")?;
    linear_templates_with(&client, config, scope).await
}

// ---------------------------------------------------------------------------
// Linear: writes (explicit only; upstream LinearIssueTracker.create/comment/
// update/setState/setReaction, resolved within the bound team)
// ---------------------------------------------------------------------------

async fn linear_issue_create_mutation(
    client: &Client,
    config: &LinearConfig,
    input: Value,
) -> Result<LinearCreatedRaw> {
    let query = gql(
        &[],
        "mutation T3IssueCreate($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { identifier url } } }",
    );
    let data: LinearIssueCreateData = linear_graphql(
        client,
        config,
        "createIssue",
        query,
        json!({ "input": input }),
    )
    .await?;
    match data.issue_create.issue {
        Some(created) if data.issue_create.success => Ok(created),
        _ => Err(linear_failed(
            "createIssue",
            "Linear did not create the issue.",
        )),
    }
}

async fn linear_issue_update_mutation(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
    identifier: &str,
    input: Value,
) -> Result<()> {
    let query = gql(
        &[],
        "mutation T3IssueUpdate($id: String!, $input: IssueUpdateInput!) { issueUpdate(id: $id, input: $input) { success } }",
    );
    let data: LinearIssueUpdateData = linear_graphql(
        client,
        config,
        operation,
        query,
        json!({ "id": identifier, "input": input }),
    )
    .await?;
    if data.issue_update.success {
        Ok(())
    } else {
        Err(linear_failed(operation, "Linear did not apply the change."))
    }
}

async fn linear_comment_create_mutation(
    client: &Client,
    config: &LinearConfig,
    issue_id: &str,
    body: &str,
) -> Result<()> {
    let query = gql(
        &[],
        "mutation T3CommentCreate($input: CommentCreateInput!) { commentCreate(input: $input) { success } }",
    );
    let data: LinearCommentCreateData = linear_graphql(
        client,
        config,
        "comment",
        query,
        json!({ "input": { "issueId": issue_id, "body": body } }),
    )
    .await?;
    if data.comment_create.success {
        Ok(())
    } else {
        Err(linear_failed("comment", "Linear did not apply the change."))
    }
}

async fn linear_reaction_create_mutation(
    client: &Client,
    config: &LinearConfig,
    input: Value,
) -> Result<()> {
    let query = gql(
        &[],
        "mutation T3ReactionCreate($input: ReactionCreateInput!) { reactionCreate(input: $input) { success } }",
    );
    let data: LinearReactionCreateData = linear_graphql(
        client,
        config,
        "setReaction",
        query,
        json!({ "input": input }),
    )
    .await?;
    if data.reaction_create.success {
        Ok(())
    } else {
        Err(linear_failed(
            "setReaction",
            "Linear did not apply the change.",
        ))
    }
}

async fn linear_reaction_delete_mutation(
    client: &Client,
    config: &LinearConfig,
    id: &str,
) -> Result<()> {
    let query = gql(
        &[],
        "mutation T3ReactionDelete($id: String!) { reactionDelete(id: $id) { success } }",
    );
    let data: LinearReactionDeleteData =
        linear_graphql(client, config, "setReaction", query, json!({ "id": id })).await?;
    if data.reaction_delete.success {
        Ok(())
    } else {
        Err(linear_failed(
            "setReaction",
            "Linear did not apply the change.",
        ))
    }
}

async fn linear_issue_reactions_only(
    client: &Client,
    config: &LinearConfig,
    identifier: &str,
) -> Result<Vec<LinearReactionRaw>> {
    let query = gql(
        &[LINEAR_USER_FRAGMENT, LINEAR_REACTION_FRAGMENT],
        "query T3IssueReactions($id: String!) { issue(id: $id) { reactions { ...LinearReaction } } }",
    );
    let data: LinearIssueReactionsData = linear_graphql(
        client,
        config,
        "setReaction",
        query,
        json!({ "id": identifier }),
    )
    .await?;
    match data.issue {
        Some(issue) => Ok(issue.reactions),
        None => Err(linear_not_found(
            "setReaction",
            "Linear has no issue by that identifier, or this account cannot see it.",
        )),
    }
}

async fn linear_comment_reactions_only(
    client: &Client,
    config: &LinearConfig,
    comment_id: &str,
) -> Result<LinearCommentReactionsOnlyRaw> {
    let query = gql(
        &[LINEAR_USER_FRAGMENT, LINEAR_REACTION_FRAGMENT],
        "query T3CommentReactions($id: String!) { comment(id: $id) { issue { id } reactions { ...LinearReaction } } }",
    );
    let data: LinearCommentReactionsData = linear_graphql(
        client,
        config,
        "setReaction",
        query,
        json!({ "id": comment_id }),
    )
    .await?;
    data.comment
        .ok_or_else(|| linear_failed("setReaction", "Linear has no comment by that id."))
}

/// Names to label ids within the team's and the workspace's labels.
fn linear_resolve_label_ids(
    operation: &'static str,
    scope: &LinearTeamScopeInternal,
    names: &[String],
) -> Result<Vec<String>> {
    let mut ids = Vec::with_capacity(names.len());
    for name in names {
        let wanted = name.trim().to_lowercase();
        let found = scope
            .team
            .labels
            .nodes
            .iter()
            .chain(scope.workspace_labels.iter())
            .find(|label| label.name.to_lowercase() == wanted)
            .map(|label| label.id.clone());
        match found {
            Some(id) => ids.push(id),
            None => {
                return Err(linear_failed(
                    operation,
                    format!("Linear has no label named \"{name}\" for this team."),
                ));
            }
        }
    }
    Ok(ids)
}

/// One assignee at most: Linear issues have a single assignee. The name may
/// be a member id, email, or display name (upstream's resolution).
fn linear_resolve_assignee_id(
    operation: &'static str,
    scope: &LinearTeamScopeInternal,
    assignees: &[String],
) -> Result<Option<String>> {
    let [first, rest @ ..] = assignees else {
        return Ok(None);
    };
    if !rest.is_empty() {
        return Err(linear_failed(
            operation,
            "A Linear issue has one assignee at most.",
        ));
    }
    let found = scope
        .team
        .members
        .nodes
        .iter()
        .find(|user| {
            user.id.eq_ignore_ascii_case(first)
                || user
                    .email
                    .as_deref()
                    .is_some_and(|email| email.eq_ignore_ascii_case(first))
                || user
                    .display_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(first))
        })
        .map(|user| user.id.clone());
    match found {
        Some(id) => Ok(Some(id)),
        None => Err(linear_failed(
            operation,
            format!("\"{first}\" is not a member of this Linear team."),
        )),
    }
}

/// The issue a write names, refused unless it sits in the bound team: an
/// identifier from another team still resolves in Linear (upstream).
async fn linear_require_team_issue(
    client: &Client,
    config: &LinearConfig,
    operation: &'static str,
    scope: &str,
    key: &str,
) -> Result<LinearIssueRaw> {
    let team = normalize_team_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let Some(identifier) = normalize_linear_identifier(key) else {
        return Err(linear_not_found(
            operation,
            "Linear has no issue by that identifier, or this account cannot see it.",
        ));
    };
    // One comment, not none: Linear refuses a page of zero.
    let Some(issue) = linear_issue_raw(client, config, &identifier, 1).await? else {
        return Err(linear_not_found(
            operation,
            "Linear has no issue by that identifier, or this account cannot see it.",
        ));
    };
    if !issue.team.key.eq_ignore_ascii_case(&team) {
        return Err(linear_failed(
            operation,
            format!(
                "{} belongs to Linear team {}, not {team}.",
                issue.identifier, issue.team.key
            ),
        ));
    }
    Ok(issue)
}

async fn linear_create_issue_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> Result<CreatedIssue> {
    let operation = "createIssue";
    let tracker = TrackerKind::Linear;
    let title = validate_title(title, tracker, operation)?;
    validate_body(body, tracker, operation)?;
    let labels = validate_write_labels(labels, tracker, operation)?;
    let assignees = validate_write_assignees(assignees, tracker, operation)?;
    let (_key, team_scope) = linear_require_team(client, config, operation, scope).await?;
    let label_ids = linear_resolve_label_ids(operation, &team_scope, &labels)?;
    let assignee_id = linear_resolve_assignee_id(operation, &team_scope, &assignees)?;
    let mut input = Map::new();
    input.insert(
        "teamId".to_string(),
        Value::String(team_scope.team.id.clone()),
    );
    input.insert("title".to_string(), Value::String(title));
    input.insert("description".to_string(), Value::String(body.to_string()));
    input.insert(
        "labelIds".to_string(),
        Value::Array(label_ids.into_iter().map(Value::String).collect()),
    );
    if let Some(assignee_id) = assignee_id {
        input.insert("assigneeId".to_string(), Value::String(assignee_id));
    }
    let created = linear_issue_create_mutation(client, config, Value::Object(input)).await?;
    Ok(CreatedIssue {
        key: created.identifier.clone(),
        display_key: created.identifier,
        url: created.url,
    })
}

/// File a Linear issue in `scope` (a team key), resolving label names and
/// the single assignee within that team (upstream's `create`).
pub(crate) async fn linear_create_issue(
    config: &LinearConfig,
    scope: &str,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
) -> Result<CreatedIssue> {
    let client = http_client(TrackerKind::Linear, "createIssue")?;
    linear_create_issue_with(&client, config, scope, title, body, labels, assignees).await
}

async fn linear_create_comment_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    key: &str,
    body: &str,
) -> Result<()> {
    let operation = "comment";
    validate_comment_body(body, TrackerKind::Linear, operation)?;
    let issue = linear_require_team_issue(client, config, operation, scope, key).await?;
    linear_comment_create_mutation(client, config, &issue.id, body).await
}

/// Comment on a Linear issue that sits in `scope` (upstream's `comment`).
pub(crate) async fn linear_create_comment(
    config: &LinearConfig,
    scope: &str,
    key: &str,
    body: &str,
) -> Result<()> {
    let client = http_client(TrackerKind::Linear, "comment")?;
    linear_create_comment_with(&client, config, scope, key, body).await
}

async fn linear_update_issue_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    key: &str,
    patch: &IssueUpdatePatch,
) -> Result<()> {
    let operation = "updateIssue";
    let tracker = TrackerKind::Linear;
    if patch.is_empty() {
        return Err(linear_failed(operation, "Nothing to change."));
    }
    let title = match &patch.title {
        Some(title) => Some(validate_title(title, tracker, operation)?),
        None => None,
    };
    if let Some(body) = &patch.body {
        validate_body(body, tracker, operation)?;
    }
    let labels = match &patch.labels {
        Some(labels) => Some(validate_write_labels(labels, tracker, operation)?),
        None => None,
    };
    let assignees = match &patch.assignees {
        Some(assignees) => Some(validate_write_assignees(assignees, tracker, operation)?),
        None => None,
    };
    let issue = linear_require_team_issue(client, config, operation, scope, key).await?;
    let mut input = Map::new();
    if let Some(title) = title {
        input.insert("title".to_string(), Value::String(title));
    }
    if let Some(body) = &patch.body {
        input.insert("description".to_string(), Value::String(body.clone()));
    }
    if labels.is_some() || assignees.is_some() {
        let (_key, team_scope) = linear_require_team(client, config, operation, scope).await?;
        if let Some(labels) = &labels {
            let label_ids = linear_resolve_label_ids(operation, &team_scope, labels)?;
            input.insert(
                "labelIds".to_string(),
                Value::Array(label_ids.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(assignees) = &assignees {
            let assignee_id = linear_resolve_assignee_id(operation, &team_scope, assignees)?;
            input.insert(
                "assigneeId".to_string(),
                assignee_id.map(Value::String).unwrap_or(Value::Null),
            );
        }
    }
    let identifier = issue.identifier.clone();
    linear_issue_update_mutation(client, config, operation, &identifier, Value::Object(input)).await
}

/// Rewrite the present fields of a Linear issue in `scope` (upstream's
/// `update`): labels and assignees are resolved within the team and replace
/// the whole set; an empty assignee list unassigns.
pub(crate) async fn linear_update_issue(
    config: &LinearConfig,
    scope: &str,
    key: &str,
    patch: &IssueUpdatePatch,
) -> Result<()> {
    let client = http_client(TrackerKind::Linear, "updateIssue")?;
    linear_update_issue_with(&client, config, scope, key, patch).await
}

async fn linear_set_state_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    key: &str,
    state: &str,
) -> Result<()> {
    let operation = "setState";
    if state.trim().is_empty() || state.chars().any(|c| c.is_control()) {
        return Err(linear_failed(operation, "a state name must not be empty"));
    }
    let issue = linear_require_team_issue(client, config, operation, scope, key).await?;
    let (_key, team_scope) = linear_require_team(client, config, operation, scope).await?;
    let Some(wanted) = team_scope
        .team
        .states
        .nodes
        .iter()
        .find(|candidate| candidate.name == state)
    else {
        return Err(linear_failed(
            operation,
            format!("This team's workflow has no \"{state}\" state."),
        ));
    };
    let state_id = wanted.id.clone();
    let identifier = issue.identifier.clone();
    linear_issue_update_mutation(
        client,
        config,
        operation,
        &identifier,
        json!({ "stateId": state_id }),
    )
    .await
}

/// Move a Linear issue in `scope` to the named workflow state (upstream's
/// `setState`): the name must be one of the team's states.
pub(crate) async fn linear_set_state(
    config: &LinearConfig,
    scope: &str,
    key: &str,
    state: &str,
) -> Result<()> {
    let client = http_client(TrackerKind::Linear, "setState")?;
    linear_set_state_with(&client, config, scope, key, state).await
}

async fn linear_set_reaction_with(
    client: &Client,
    config: &LinearConfig,
    scope: &str,
    key: &str,
    subject_id: Option<&str>,
    content: ReactionContent,
    reacted: bool,
) -> Result<()> {
    let operation = "setReaction";
    let subject = match subject_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control()) {
                return Err(linear_failed(operation, "a comment id must not be empty"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let issue = linear_require_team_issue(client, config, operation, scope, key).await?;
    let emoji = content.emoji();

    // Reactions already on the target (upstream finds the viewer's own this
    // way, and proves a comment belongs to this issue before writing).
    let mut existing: Option<Vec<LinearReactionRaw>> = None;
    if let Some(comment_id) = &subject {
        let found = linear_comment_reactions_only(client, config, comment_id).await?;
        let belongs = found
            .issue
            .as_ref()
            .is_some_and(|owner| owner.id == issue.id);
        if !belongs {
            return Err(linear_failed(
                operation,
                "The comment does not belong to the selected issue.",
            ));
        }
        existing = Some(found.reactions);
    } else if !reacted {
        existing = Some(linear_issue_reactions_only(client, config, &issue.identifier).await?);
    }

    if reacted {
        let input = match &subject {
            Some(comment_id) => json!({ "commentId": comment_id, "emoji": emoji }),
            None => json!({ "issueId": issue.id, "emoji": emoji }),
        };
        return linear_reaction_create_mutation(client, config, input).await;
    }
    let Some(existing) = existing else {
        return Ok(());
    };
    let Ok(viewer) = linear_viewer_data(client, config).await else {
        return Ok(());
    };
    let own = existing.iter().find(|reaction| {
        linear_reaction_content(&reaction.emoji) == Some(content.content())
            && reaction
                .user
                .as_ref()
                .is_some_and(|user| user.id == viewer.viewer.id)
    });
    match own {
        Some(reaction) => {
            let id = reaction.id.clone();
            linear_reaction_delete_mutation(client, config, &id).await
        }
        None => Ok(()),
    }
}

/// Add or take back a Linear reaction on an issue in `scope`, or on one of
/// its comments when `subject_id` names one (upstream's `setReaction`).
pub(crate) async fn linear_set_reaction(
    config: &LinearConfig,
    scope: &str,
    key: &str,
    subject_id: Option<&str>,
    content: ReactionContent,
    reacted: bool,
) -> Result<()> {
    let client = http_client(TrackerKind::Linear, "setReaction")?;
    linear_set_reaction_with(&client, config, scope, key, subject_id, content, reacted).await
}

// ---------------------------------------------------------------------------
// Jira: raw DTOs, REST plumbing, ADF conversion, mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraUserRaw {
    #[serde(default, rename = "accountId")]
    account_id: String,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    email_address: Option<String>,
    #[serde(default)]
    account_type: Option<String>,
    #[serde(default)]
    avatar_urls: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraStatusCategoryRaw {
    #[serde(default)]
    key: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraStatusRaw {
    #[serde(default)]
    name: String,
    #[serde(default)]
    status_category: Option<JiraStatusCategoryRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraProjectRefRaw {
    #[serde(default)]
    key: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    project_type_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraTransitionRaw {
    id: String,
    #[serde(default)]
    name: String,
    to: JiraStatusRaw,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraHistoryItemRaw {
    #[serde(default)]
    field: String,
    #[serde(default)]
    from_string: Option<String>,
    #[serde(default)]
    to_string: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraHistoryRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    author: Option<JiraUserRaw>,
    #[serde(default)]
    created: String,
    #[serde(default)]
    items: Vec<JiraHistoryItemRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraFieldsRaw {
    #[serde(default)]
    summary: String,
    #[serde(default)]
    status: JiraStatusRaw,
    #[serde(default)]
    project: Option<JiraProjectRefRaw>,
    #[serde(default)]
    reporter: Option<JiraUserRaw>,
    #[serde(default)]
    assignee: Option<JiraUserRaw>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    created: String,
    #[serde(default)]
    updated: String,
    #[serde(default, rename = "resolutiondate")]
    resolutiondate: Option<String>,
    #[serde(default)]
    description: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraIssueRaw {
    key: String,
    fields: JiraFieldsRaw,
    #[serde(default)]
    transitions: Option<Vec<JiraTransitionRaw>>,
    #[serde(default)]
    changelog: Option<JiraChangelogRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraChangelogRaw {
    #[serde(default)]
    histories: Vec<JiraHistoryRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraCommentRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    author: Option<JiraUserRaw>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    created: String,
    #[serde(default, rename = "jsdPublic")]
    jsd_public: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraSearchRawPage {
    #[serde(default)]
    issues: Vec<JiraIssueRaw>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraCommentsRawPage {
    #[serde(default)]
    comments: Vec<JiraCommentRaw>,
    #[serde(default)]
    total: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraProjectsRawPage {
    #[serde(default)]
    values: Vec<JiraProjectRefRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraLabelsRawPage {
    #[serde(default)]
    values: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraIssueTypesRawPage {
    #[serde(default, rename = "issueTypes")]
    issue_types: Vec<JiraIssueTypeRaw>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraIssueTypeRaw {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    subtask: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraPermissionsRaw {
    #[serde(default)]
    permissions: HashMap<String, JiraPermissionRaw>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraPermissionRaw {
    #[serde(default)]
    have_permission: bool,
}

#[derive(Debug, Deserialize)]
struct JiraCreatedRaw {
    key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraProjectOnlyRaw {
    fields: JiraProjectOnlyFields,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JiraProjectOnlyFields {
    #[serde(default)]
    project: Option<JiraProjectRefRaw>,
}

fn jira_basic_value(config: &JiraConfig) -> String {
    BASE64_STANDARD.encode(format!("{}:{}", config.email(), config.token.expose()))
}

fn jira_secrets(config: &JiraConfig) -> Vec<String> {
    let basic = jira_basic_value(config);
    vec![
        config.token.expose().to_string(),
        basic.clone(),
        format!("Basic {basic}"),
    ]
}

fn jira_not_found(operation: &str) -> TrackerError {
    fail(
        TrackerKind::Jira,
        operation,
        ErrorReason::NotFound,
        "Jira has no issue by that key, or this account cannot see it.",
    )
}

fn jira_failed(operation: &str, detail: impl Into<String>) -> TrackerError {
    fail(TrackerKind::Jira, operation, ErrorReason::Failed, detail)
}

/// Jira writes its refusals for people, so they pass through (upstream):
/// `errorMessages`, then `errors` values, then `message`, first non-empty.
fn extract_jira_error_message(bytes: &[u8]) -> Option<String> {
    let value = serde_json::from_slice::<Value>(bytes)
        .ok()?
        .as_object()?
        .clone();
    let mut candidates: Vec<String> = Vec::new();
    if let Some(messages) = value.get("errorMessages").and_then(Value::as_array) {
        candidates.extend(
            messages
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_object) {
        candidates.extend(
            errors
                .values()
                .filter_map(Value::as_str)
                .map(str::to_string),
        );
    }
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        candidates.push(message.to_string());
    }
    candidates
        .into_iter()
        .find(|message| !message.trim().is_empty())
        .map(|message| snippet(message.trim(), 500))
}

fn jira_refusal(operation: &str, response: &HttpResponse, secrets: &[String]) -> TrackerError {
    let tracker = TrackerKind::Jira;
    let said = extract_jira_error_message(&response.body).map(|message| scrub(&message, secrets));
    let status = response.status.as_u16();
    if status == 429 {
        let retry_at_ms = retry_after_ms(response.header("retry-after"), now_ms());
        return fail(
            tracker,
            operation,
            ErrorReason::RateLimited,
            "Jira's rate limit was reached.",
        )
        .with_retry_at(retry_at_ms);
    }
    if status == 401 {
        return fail(
            tracker,
            operation,
            ErrorReason::Unauthenticated,
            "Jira rejected the email or API token.",
        );
    }
    if status == 404 {
        return fail(
            tracker,
            operation,
            ErrorReason::NotFound,
            said.unwrap_or_else(|| "Jira has nothing at that address.".to_string()),
        );
    }
    fail(
        tracker,
        operation,
        ErrorReason::Failed,
        said.unwrap_or_else(|| {
            if status == 403 {
                "This Jira account is not allowed to do that.".to_string()
            } else {
                format!("Jira returned HTTP {status}.")
            }
        }),
    )
}

/// One Jira REST call to the configured origin. Non-2xx answers become the
/// mapped refusal above; a 204 write answer has an empty body by design.
async fn jira_request(
    client: &Client,
    config: &JiraConfig,
    operation: &'static str,
    method: Method,
    path: &str,
    query: &[(&str, String)],
    body: Option<&Value>,
) -> Result<HttpResponse> {
    let mut url = Url::parse(&format!(
        "{}/{}",
        origin_string(config.origin()),
        path.trim_start_matches('/')
    ))
    .map_err(|_| {
        jira_failed(
            operation,
            "invalid Jira URL constructed from the configured origin",
        )
    })?;
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in query {
            pairs.append_pair(key, value);
        }
    }
    let secrets = jira_secrets(config);
    let auth = format!("Basic {}", jira_basic_value(config));
    let response = send_raw(
        client,
        TrackerKind::Jira,
        operation,
        method,
        config.origin(),
        &url,
        Some(("authorization", auth)),
        body,
        MAX_RESPONSE_BYTES,
        &secrets,
    )
    .await?;
    if response.status.is_success() {
        Ok(response)
    } else {
        Err(jira_refusal(operation, &response, &secrets))
    }
}

async fn jira_json<T: DeserializeOwned>(
    client: &Client,
    config: &JiraConfig,
    operation: &'static str,
    method: Method,
    path: &str,
    query: &[(&str, String)],
    body: Option<&Value>,
) -> Result<T> {
    let response = jira_request(client, config, operation, method, path, query, body).await?;
    if response.body.is_empty() {
        return serde_json::from_slice::<T>(b"null")
            .map_err(|_| jira_failed(operation, "Jira returned an unexpected empty body"));
    }
    let secrets = jira_secrets(config);
    parse_body(
        TrackerKind::Jira,
        operation,
        &response.body,
        "Jira",
        &secrets,
    )
}

const ADF_ATTACHMENT_NOTE: &str = "_(attachment, open in Jira to view)_";

fn adf_children(node: &Value) -> Vec<&Value> {
    node.get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|child| child.get("type").and_then(Value::as_str).is_some())
                .collect()
        })
        .unwrap_or_default()
}

fn adf_type(node: &Value) -> &str {
    node.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn adf_attr_str(node: &Value, key: &str) -> Option<String> {
    node.get("attrs")?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn adf_attr_u64(node: &Value, key: &str) -> Option<u64> {
    node.get("attrs")?.get(key)?.as_u64()
}

fn adf_escape_text(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('`', "\\`")
        .replace('*', "\\*")
        .replace('~', "\\~")
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('<', "\\<")
        .replace('&', "\\&")
}

fn adf_escape_line_start(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (index, line) in text.lines().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
        let (indent, rest) = line.split_at(indent_len);
        out.push_str(indent);
        if rest.starts_with(['#', '>', '+', '=', '-']) {
            out.push('\\');
        }
        out.push_str(rest);
    }
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn longest_backtick_run(text: &str) -> usize {
    let mut best = 0;
    let mut current = 0;
    for ch in text.chars() {
        if ch == '`' {
            current += 1;
            best = best.max(current);
        } else {
            current = 0;
        }
    }
    best
}

fn adf_code_span(code: &str) -> String {
    let ticks = "`".repeat(longest_backtick_run(code) + 1);
    let pad = if code.starts_with('`') || code.ends_with('`') {
        " "
    } else {
        ""
    };
    format!("{ticks}{pad}{code}{pad}{ticks}")
}

fn adf_link_wrap(text: String, href: Option<String>) -> String {
    match href {
        None => text,
        Some(href) => {
            if href.chars().any(|c| c.is_whitespace()) {
                format!("[{text}](<{href}>)")
            } else {
                let escaped = href
                    .replace('\\', "\\\\")
                    .replace('(', "\\(")
                    .replace(')', "\\)");
                format!("[{text}]({escaped})")
            }
        }
    }
}

fn adf_inline(node: &Value, depth: usize) -> String {
    if depth > 100 {
        return String::new();
    }
    match adf_type(node) {
        "text" => {
            let raw = node.get("text").and_then(Value::as_str).unwrap_or_default();
            let marks: Vec<&Value> = node
                .get("marks")
                .and_then(Value::as_array)
                .map(|items| items.iter().collect())
                .unwrap_or_default();
            let href = marks.iter().find_map(|mark| {
                if adf_type(mark) == "link" {
                    adf_attr_str(mark, "href")
                } else {
                    None
                }
            });
            if marks.iter().any(|mark| adf_type(mark) == "code") {
                return adf_link_wrap(adf_code_span(raw), href);
            }
            let leading_len = raw.len() - raw.trim_start().len();
            let core_len = raw.trim().len();
            if core_len == 0 {
                return raw.to_string();
            }
            let (before, rest) = raw.split_at(leading_len);
            let (core, after) = rest.split_at(core_len);
            let mut text = adf_escape_text(core);
            for mark in &marks {
                match adf_type(mark) {
                    "strong" => text = format!("**{text}**"),
                    "em" => text = format!("*{text}*"),
                    "strike" => text = format!("~~{text}~~"),
                    _ => {}
                }
            }
            format!("{before}{}{after}", adf_link_wrap(text, href))
        }
        "hardBreak" => "\\\n".to_string(),
        "mention" => adf_attr_str(node, "text").unwrap_or_else(|| "@someone".to_string()),
        "emoji" => adf_attr_str(node, "text")
            .or_else(|| adf_attr_str(node, "shortName"))
            .unwrap_or_default(),
        "inlineCard" => adf_attr_str(node, "url").unwrap_or_default(),
        "status" => adf_attr_str(node, "text").unwrap_or_default(),
        "date" => String::new(),
        "mediaInline" => ADF_ATTACHMENT_NOTE.to_string(),
        _ => adf_children(node)
            .iter()
            .map(|child| adf_inline(child, depth + 1))
            .collect(),
    }
}

fn adf_blocks(nodes: &[&Value], separator: &str, depth: usize) -> String {
    nodes
        .iter()
        .map(|node| adf_block(node, depth))
        .filter(|text| !text.is_empty())
        .collect::<Vec<String>>()
        .join(separator)
}

fn adf_indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                prefix.trim_end().to_string()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect::<Vec<String>>()
        .join("\n")
}

fn adf_list(node: &Value, depth: usize, start: Option<u64>) -> String {
    let items = adf_children(node);
    let rendered: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let marker = match start {
                Some(first) => format!("{}. ", first + index as u64),
                None => "- ".to_string(),
            };
            let body = adf_blocks(&adf_children(item), "\n", depth + 1);
            let mut lines = body.lines();
            let first_line = lines.next().unwrap_or_default();
            let mut out = format!("{marker}{first_line}");
            let pad = " ".repeat(marker.len());
            for line in lines {
                out.push('\n');
                if !line.is_empty() {
                    out.push_str(&pad);
                    out.push_str(line);
                }
            }
            out
        })
        .collect();
    rendered.join("\n")
}

fn adf_table(node: &Value, depth: usize) -> String {
    let rows: Vec<Vec<String>> = adf_children(node)
        .iter()
        .map(|row| {
            adf_children(row)
                .iter()
                .map(|cell| {
                    adf_blocks(&adf_children(cell), " ", depth + 1)
                        .replace("\\\n", " ")
                        .replace('\n', " ")
                        .replace('|', "\\|")
                })
                .collect()
        })
        .collect();
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let Some((head, rest)) = rows.split_first() else {
        return String::new();
    };
    if width == 0 {
        return String::new();
    }
    let line = |cells: &[String]| {
        let mut padded: Vec<String> = cells.to_vec();
        while padded.len() < width {
            padded.push(String::new());
        }
        format!("| {} |", padded.join(" | "))
    };
    let mut lines = vec![line(head), line(&vec!["---".to_string(); width])];
    lines.extend(rest.iter().map(|row| line(row)));
    lines.join("\n")
}

fn adf_block(node: &Value, depth: usize) -> String {
    if depth > 100 {
        return String::new();
    }
    match adf_type(node) {
        "paragraph" => {
            let text: String = adf_children(node)
                .iter()
                .map(|child| adf_inline(child, depth + 1))
                .collect();
            adf_escape_line_start(&text)
        }
        "heading" => {
            let level = adf_attr_u64(node, "level").unwrap_or(1).clamp(1, 6);
            let text: String = adf_children(node)
                .iter()
                .map(|child| adf_inline(child, depth + 1))
                .collect();
            let trailing_hashes = text.len() - text.trim_end_matches('#').len();
            let escaped = if trailing_hashes > 0 && text.trim_end_matches('#').len() < text.len() {
                format!(
                    "{}\\{}",
                    text.trim_end_matches('#'),
                    "\\#".repeat(trailing_hashes)
                )
            } else {
                text
            };
            format!("{} {escaped}", "#".repeat(level as usize))
        }
        "bulletList" => adf_list(node, depth, None),
        "orderedList" => adf_list(node, depth, Some(adf_attr_u64(node, "order").unwrap_or(1))),
        "taskList" => adf_children(node)
            .iter()
            .map(|item| {
                let done = adf_attr_str(item, "state").as_deref() == Some("DONE");
                let text: String = adf_children(item)
                    .iter()
                    .map(|child| adf_inline(child, depth + 1))
                    .collect();
                format!("- [{}] {text}", if done { "x" } else { " " })
            })
            .collect::<Vec<String>>()
            .join("\n"),
        "codeBlock" => {
            let code: String = adf_children(node)
                .iter()
                .filter_map(|child| child.get("text").and_then(Value::as_str))
                .collect();
            let ticks = "`".repeat((longest_backtick_run(&code) + 1).max(3));
            format!(
                "{ticks}{}\n{code}\n{ticks}",
                adf_attr_str(node, "language").unwrap_or_default()
            )
        }
        "blockquote" | "panel" => {
            adf_indent(&adf_blocks(&adf_children(node), "\n\n", depth + 1), "> ")
        }
        "rule" => "---".to_string(),
        "expand" | "nestedExpand" => {
            let title = adf_attr_str(node, "title")
                .map(|title| format!("**{title}**"))
                .unwrap_or_default();
            let body = adf_blocks(&adf_children(node), "\n\n", depth + 1);
            [title, body]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<String>>()
                .join("\n\n")
        }
        "table" => adf_table(node, depth),
        "mediaSingle" | "mediaGroup" => ADF_ATTACHMENT_NOTE.to_string(),
        "blockCard" | "embedCard" => adf_attr_str(node, "url").unwrap_or_default(),
        _ => {
            if node.get("content").is_some() {
                adf_blocks(&adf_children(node), "\n\n", depth + 1)
            } else {
                adf_inline(node, depth + 1)
            }
        }
    }
}

/// Markdown for a Jira description or comment body; empty for none. Jira
/// sends `null` for no text and a string for plain-text fields, both handled.
pub(crate) fn adf_to_markdown(document: Option<&Value>) -> String {
    match document {
        Some(Value::String(text)) => text.clone(),
        Some(node) if node.is_object() => adf_blocks(&adf_children(node), "\n\n", 0),
        _ => String::new(),
    }
}

/// Jira writes `+0000` where ISO 8601 has `+00:00` (upstream's `iso`).
fn jira_iso(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 5 {
        let tail = &bytes[bytes.len() - 5..];
        if (tail[0] == b'+' || tail[0] == b'-')
            && tail[1].is_ascii_digit()
            && tail[2].is_ascii_digit()
            && tail[3].is_ascii_digit()
            && tail[4].is_ascii_digit()
        {
            let split = value.len() - 5;
            return format!(
                "{}{}{}:{}",
                &value[..split],
                tail[0] as char,
                &value[split + 1..split + 3],
                &value[split + 3..]
            );
        }
    }
    value.to_string()
}

fn jira_is_closed(status: &JiraStatusRaw) -> bool {
    status
        .status_category
        .as_ref()
        .is_some_and(|category| category.key == "done")
}

fn jira_to_state(status: &JiraStatusRaw) -> IssueState {
    IssueState {
        category: if jira_is_closed(status) {
            IssueStateCategory::Closed
        } else {
            IssueStateCategory::Open
        },
        name: status.name.clone(),
        close_reason: None,
    }
}

fn jira_to_actor(user: &JiraUserRaw) -> IssueActor {
    IssueActor {
        login: nonempty(user.display_name.clone())
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| user.account_id.clone()),
        name: nonempty(user.display_name.clone()),
        avatar_url: user
            .avatar_urls
            .as_ref()
            .and_then(|urls| urls.get("48x48"))
            .cloned()
            .filter(|url| !url.is_empty()),
        is_bot: user.account_type.as_deref() == Some("app"),
    }
}

fn jira_actor_of(user: Option<&JiraUserRaw>) -> Option<IssueActor> {
    user.map(jira_to_actor)
}

fn jira_to_summary(issue: &JiraIssueRaw, origin: &Url, comment_count: u64) -> IssueSummary {
    let fields = &issue.fields;
    let scope = fields
        .project
        .as_ref()
        .map(|project| project.key.clone())
        .filter(|key| !key.trim().is_empty())
        .unwrap_or_else(|| issue.key.split('-').next().unwrap_or_default().to_string());
    IssueSummary {
        tracker: TrackerKind::Jira,
        host: TrackerKind::Jira.host().to_string(),
        scope,
        key: issue.key.clone(),
        display_key: issue.key.clone(),
        title: fields.summary.clone(),
        url: format!(
            "{}/browse/{}",
            origin_string(origin),
            encode_segment(&issue.key)
        ),
        author: jira_actor_of(fields.reporter.as_ref()),
        state: jira_to_state(&fields.status),
        created_at: jira_iso(&fields.created),
        updated_at: jira_iso(&fields.updated),
        closed_at: if jira_is_closed(&fields.status) {
            fields.resolutiondate.as_deref().map(jira_iso)
        } else {
            None
        },
        assignees: fields
            .assignee
            .as_ref()
            .map(|assignee| vec![jira_to_actor(assignee)])
            .unwrap_or_default(),
        labels: fields
            .labels
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|name| IssueLabel { name, color: None })
            .collect(),
        comment_count,
    }
}

/// Where the issue stands and everywhere its workflow lets this account
/// move it, in board order (upstream's `toStates`).
fn jira_to_states(issue: &JiraIssueRaw) -> Vec<IssueState> {
    let transitions = issue.transitions.as_deref().unwrap_or(&[]);
    if transitions.is_empty() {
        return Vec::new();
    }
    let mut statuses: Vec<JiraStatusRaw> = Vec::new();
    let mut push_unique = |status: &JiraStatusRaw| {
        if !statuses.iter().any(|known| known.name == status.name) {
            statuses.push(status.clone());
        }
    };
    push_unique(&issue.fields.status);
    for transition in transitions {
        push_unique(&transition.to);
    }
    let rank = |status: &JiraStatusRaw| -> i32 {
        match status
            .status_category
            .as_ref()
            .map(|category| category.key.as_str())
        {
            Some("new") => 0,
            Some("done") => 2,
            _ => 1,
        }
    };
    statuses.sort_by_key(|status| rank(status));
    statuses.iter().map(jira_to_state).collect()
}

fn jira_to_comment(comment: &JiraCommentRaw, issue_url: &str) -> IssueComment {
    IssueComment {
        id: comment.id.clone(),
        author: jira_actor_of(comment.author.as_ref()),
        body: adf_to_markdown(comment.body.as_ref()),
        created_at: jira_iso(&comment.created),
        url: Some(format!(
            "{issue_url}?focusedCommentId={}",
            encode_segment(&comment.id)
        )),
        reactions: Vec::new(),
        internal: comment.jsd_public == Some(false),
    }
}

fn jira_to_events(histories: &[JiraHistoryRaw]) -> Vec<IssueEvent> {
    let mut events = Vec::new();
    for entry in histories {
        let resolution = entry.items.iter().find(|item| item.field == "resolution");
        for (index, item) in entry.items.iter().enumerate() {
            let from = item.from_string.clone();
            let to = item.to_string.clone();
            let mut add = |kind: &str, detail: Option<String>, suffix: String| {
                events.push(IssueEvent {
                    id: format!("{}:{suffix}", entry.id),
                    kind: kind.to_string(),
                    actor: jira_actor_of(entry.author.as_ref()),
                    created_at: jira_iso(&entry.created),
                    detail: detail.filter(|text| !text.trim().is_empty()),
                });
            };
            match item.field.as_str() {
                "status" => {
                    let kind = match resolution {
                        None => "state-changed",
                        Some(resolution) if resolution.to_string.is_some() => "closed",
                        Some(_) => "reopened",
                    };
                    add(kind, to.clone(), format!("status{index}"));
                }
                "labels" => {
                    let words = |value: &Option<String>| -> Vec<String> {
                        value
                            .as_deref()
                            .unwrap_or_default()
                            .split_whitespace()
                            .map(str::to_string)
                            .collect()
                    };
                    let before = words(&from);
                    let after = words(&to);
                    for label in &after {
                        if !before.contains(label) {
                            add("labeled", Some(label.clone()), format!("label+{label}"));
                        }
                    }
                    for label in &before {
                        if !after.contains(label) {
                            add("unlabeled", Some(label.clone()), format!("label-{label}"));
                        }
                    }
                }
                "assignee" => {
                    if let Some(from) = &from {
                        add(
                            "unassigned",
                            Some(from.clone()),
                            format!("unassigned{index}"),
                        );
                    }
                    if let Some(to) = &to {
                        add("assigned", Some(to.clone()), format!("assigned{index}"));
                    }
                }
                "summary" => {
                    if let Some(to) = &to {
                        add("renamed", Some(to.clone()), format!("summary{index}"));
                    }
                }
                _ => {}
            }
        }
    }
    events
}

async fn jira_myself_raw(client: &Client, config: &JiraConfig) -> Result<JiraUserRaw> {
    jira_json(
        client,
        config,
        "myself",
        Method::GET,
        "/rest/api/3/myself",
        &[],
        None,
    )
    .await
}

async fn jira_projects_paged(
    client: &Client,
    config: &JiraConfig,
) -> Result<(Vec<JiraProjectRefRaw>, bool)> {
    let mut items: Vec<JiraProjectRefRaw> = Vec::new();
    for page in 0..MAX_PAGES {
        let start_at = page * CATALOGUE_PAGE;
        let page_data: JiraProjectsRawPage = jira_json(
            client,
            config,
            "projects",
            Method::GET,
            "/rest/api/3/project/search",
            &[
                ("startAt", start_at.to_string()),
                ("maxResults", CATALOGUE_PAGE.to_string()),
                ("orderBy", "name".to_string()),
            ],
            None,
        )
        .await?;
        let count = page_data.values.len();
        items.extend(page_data.values);
        if count < CATALOGUE_PAGE {
            return Ok((items, false));
        }
    }
    Ok((items, true))
}

async fn jira_probe_with(client: &Client, config: &JiraConfig) -> Result<TrackerProbe> {
    let me = jira_myself_raw(client, config).await?;
    let (projects, _truncated) = jira_projects_paged(client, config).await?;
    let account = nonempty(me.display_name.clone())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| nonempty(me.email_address.clone()))
        .unwrap_or_else(|| me.account_id.clone());
    Ok(TrackerProbe {
        tracker: TrackerKind::Jira,
        host: TrackerKind::Jira.host().to_string(),
        account,
        workspace: Some(config.host()),
        scopes: projects
            .into_iter()
            .filter(|project| {
                !project.key.trim().is_empty()
                    && !project
                        .name
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
            })
            .map(|project| TrackerScope {
                key: project.key,
                name: project.name.unwrap_or_default(),
            })
            .collect(),
    })
}

/// Probe a Jira credential (upstream's `probeCredential`): the account from
/// `myself`, the site hostname, and the projects it can see.
pub(crate) async fn jira_probe(config: &JiraConfig) -> Result<TrackerProbe> {
    let client = http_client(TrackerKind::Jira, "myself")?;
    jira_probe_with(&client, config).await
}

async fn jira_viewer_login(client: &Client, config: &JiraConfig) -> Result<String> {
    let me = jira_myself_raw(client, config).await?;
    Ok(jira_to_actor(&me).login)
}

/// The signed-in Jira account's handle (its display name, or account id),
/// which involvement filtering compares against (upstream's `getViewer`).
/// Contract surface for integrators; exercised by tests.
#[allow(dead_code)]
pub(crate) async fn jira_viewer(config: &JiraConfig) -> Result<String> {
    let client = http_client(TrackerKind::Jira, "myself")?;
    jira_viewer_login(&client, config).await
}

async fn jira_search_raw(
    client: &Client,
    config: &JiraConfig,
    jql: &str,
    limit: usize,
    page_token: Option<&str>,
) -> Result<JiraSearchRawPage> {
    let mut body = Map::new();
    body.insert("jql".to_string(), Value::String(jql.to_string()));
    body.insert("maxResults".to_string(), json!(limit));
    body.insert(
        "fields".to_string(),
        Value::Array(
            JIRA_ISSUE_FIELDS
                .iter()
                .map(|field| Value::String((*field).to_string()))
                .collect(),
        ),
    );
    if let Some(token) = page_token {
        body.insert(
            "nextPageToken".to_string(),
            Value::String(token.to_string()),
        );
    }
    jira_json(
        client,
        config,
        "search",
        Method::POST,
        "/rest/api/3/search/jql",
        &[],
        Some(&Value::Object(body)),
    )
    .await
}

async fn jira_find_users_raw(
    client: &Client,
    config: &JiraConfig,
    query: &str,
) -> Result<Vec<JiraUserRaw>> {
    jira_json(
        client,
        config,
        "findUsers",
        Method::GET,
        "/rest/api/3/user/search",
        &[
            ("query", query.to_string()),
            ("maxResults", "20".to_string()),
        ],
        None,
    )
    .await
}

fn jira_quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn jira_involvement_clause(involvement: Involvement) -> Option<&'static str> {
    match involvement {
        Involvement::Assigned => Some("assignee = currentUser()"),
        Involvement::Authored => Some("reporter = currentUser()"),
        // Jira cannot search for mentions of a person; watching is nearest.
        Involvement::Mentioned => Some("watcher = currentUser()"),
        Involvement::All => None,
    }
}

fn same_jira_text(value: Option<&str>, expected: &str) -> bool {
    value.is_some_and(|text| text.trim().eq_ignore_ascii_case(expected.trim()))
}

fn matches_jira_user(user: &JiraUserRaw, named: &str) -> bool {
    user.account_id == named
        || same_jira_text(user.display_name.as_deref(), named)
        || same_jira_text(user.email_address.as_deref(), named)
}

#[allow(clippy::too_many_arguments)]
fn build_jira_jql(
    project: &str,
    state: IssueListState,
    involvement: Involvement,
    assignee_account: Option<&str>,
    labels: &[String],
    query: Option<&str>,
    reference: Option<u64>,
    with_reference: bool,
    sort: IssueListSort,
) -> String {
    let mut clauses: Vec<String> = vec![format!("project = {}", jira_quoted(project))];
    match state {
        IssueListState::All => {}
        IssueListState::Closed => clauses.push("statusCategory = Done".to_string()),
        IssueListState::Open => clauses.push("statusCategory != Done".to_string()),
    }
    if let Some(clause) = jira_involvement_clause(involvement) {
        clauses.push(clause.to_string());
    }
    if let Some(assignee) = assignee_account {
        clauses.push(format!("assignee = {}", jira_quoted(assignee)));
    }
    for label in labels {
        clauses.push(format!("labels = {}", jira_quoted(label)));
    }
    if let Some(query) = query {
        if with_reference {
            if let Some(number) = reference {
                clauses.push(format!(
                    "(text ~ {} OR key = {})",
                    jira_quoted(query),
                    jira_quoted(&format!("{project}-{number}"))
                ));
            } else {
                clauses.push(format!("text ~ {}", jira_quoted(query)));
            }
        } else {
            clauses.push(format!("text ~ {}", jira_quoted(query)));
        }
    }
    let order_field = match sort {
        IssueListSort::Created => "created",
        IssueListSort::Updated => "updated",
    };
    format!("{} ORDER BY {order_field} DESC", clauses.join(" AND "))
}

async fn jira_list_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    input: &IssueListInput,
) -> Result<IssuePage> {
    let tracker = TrackerKind::Jira;
    let operation = "listIssues";
    let project = normalize_project_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let query = validate_query(input.query.as_deref(), tracker, operation)?;
    let labels = validate_list_labels(&input.labels, tracker, operation)?;
    let assignee_filter = validate_assignee_filter(input.assignee.as_deref(), tracker, operation)?;
    let cursor = validate_cursor(input.cursor.as_deref(), tracker, operation)?;
    let limit = clamp_limit(input.limit);

    // The filter names a person as issues do; JQL is exact only about an
    // account id, so a display name is resolved first (upstream).
    let assignee_account: Option<String> = match &assignee_filter {
        None => None,
        Some(named) => {
            let users = jira_find_users_raw(client, config, named).await?;
            let found = users
                .iter()
                .find(|user| same_jira_text(user.display_name.as_deref(), named))
                .map(|user| user.account_id.clone());
            Some(found.unwrap_or_else(|| named.clone()))
        }
    };
    let reference = query
        .as_deref()
        .and_then(|text| reference_number(text, Some(&project)))
        .filter(|number| *number > 0);
    let jql_with_reference = build_jira_jql(
        &project,
        input.state,
        input.involvement,
        assignee_account.as_deref(),
        &labels,
        query.as_deref(),
        reference,
        true,
        input.sort,
    );
    let page = match jira_search_raw(
        client,
        config,
        &jql_with_reference,
        limit,
        cursor.as_deref(),
    )
    .await
    {
        Ok(page) => page,
        Err(err) if reference.is_some() && err.reason == ErrorReason::Failed => {
            // Jira refuses the whole query over a key that names no issue.
            let jql_without_reference = build_jira_jql(
                &project,
                input.state,
                input.involvement,
                assignee_account.as_deref(),
                &labels,
                query.as_deref(),
                reference,
                false,
                input.sort,
            );
            jira_search_raw(
                client,
                config,
                &jql_without_reference,
                limit,
                cursor.as_deref(),
            )
            .await?
        }
        Err(err) => return Err(err),
    };
    let mut items: Vec<IssueSummary> = page
        .issues
        .iter()
        .map(|issue| jira_to_summary(issue, config.origin(), 0))
        .collect();
    items.truncate(limit);
    Ok(IssuePage {
        items,
        next_cursor: nonempty(page.next_page_token),
    })
}

/// Search/list one Jira project's issues (upstream's `listIssues`: JQL over
/// project, state category, involvement, assignee, labels, and free text).
pub(crate) async fn jira_list_issues(
    config: &JiraConfig,
    scope: &str,
    input: &IssueListInput,
) -> Result<IssuePage> {
    let client = http_client(TrackerKind::Jira, "listIssues")?;
    jira_list_with(&client, config, scope, input).await
}

async fn jira_issue_raw(client: &Client, config: &JiraConfig, key: &str) -> Result<JiraIssueRaw> {
    let fields = format!("{},description", JIRA_ISSUE_FIELDS.join(","));
    jira_json(
        client,
        config,
        "getIssue",
        Method::GET,
        &format!("/rest/api/3/issue/{}", encode_segment(key)),
        &[
            ("fields", fields),
            ("expand", "transitions,changelog".to_string()),
        ],
        None,
    )
    .await
}

async fn jira_comments_raw(
    client: &Client,
    config: &JiraConfig,
    key: &str,
    start_at: usize,
    limit: usize,
) -> Result<JiraCommentsRawPage> {
    jira_json(
        client,
        config,
        "getComments",
        Method::GET,
        &format!("/rest/api/3/issue/{}/comment", encode_segment(key)),
        &[
            ("startAt", start_at.to_string()),
            ("maxResults", limit.to_string()),
            ("orderBy", "-created".to_string()),
        ],
        None,
    )
    .await
}

async fn jira_permissions_map(
    client: &Client,
    config: &JiraConfig,
    key: &str,
    names: &[&str],
) -> Result<HashMap<String, bool>> {
    let raw: JiraPermissionsRaw = jira_json(
        client,
        config,
        "permissions",
        Method::GET,
        "/rest/api/3/mypermissions",
        &[
            ("issueKey", key.to_string()),
            ("permissions", names.join(",")),
        ],
        None,
    )
    .await?;
    Ok(names
        .iter()
        .map(|name| {
            (
                (*name).to_string(),
                raw.permissions
                    .get(*name)
                    .is_some_and(|permission| permission.have_permission),
            )
        })
        .collect())
}

async fn jira_get_issue_with(
    client: &Client,
    config: &JiraConfig,
    key: &str,
) -> Result<IssueDetail> {
    let operation = "getIssue";
    let Some(issue_key) = normalize_jira_key(key) else {
        return Err(jira_not_found(operation));
    };
    let issue = jira_issue_raw(client, config, &issue_key).await?;
    let page = jira_comments_raw(client, config, &issue_key, 0, COMMENTS_PAGE).await?;
    let permission_names = [
        "TRANSITION_ISSUES",
        "ADD_COMMENTS",
        "EDIT_ISSUES",
        "ASSIGN_ISSUES",
    ];
    let allowed = jira_permissions_map(client, config, &issue_key, &permission_names)
        .await
        .ok();
    let me = jira_myself_raw(client, config).await.ok();
    let summary = jira_to_summary(&issue, config.origin(), page.total);
    let viewer_permissions = match &allowed {
        None => ViewerPermissions::all_granted(),
        Some(map) => ViewerPermissions {
            set_state: map.get("TRANSITION_ISSUES").copied().unwrap_or(false),
            comment: map.get("ADD_COMMENTS").copied().unwrap_or(false),
            edit: map.get("EDIT_ISSUES").copied().unwrap_or(false),
            labels: map.get("EDIT_ISSUES").copied().unwrap_or(false),
            assignees: map.get("ASSIGN_ISSUES").copied().unwrap_or(false),
        },
    };
    let comments_len = page.comments.len();
    Ok(IssueDetail {
        summary: summary.clone(),
        body: adf_to_markdown(issue.fields.description.as_ref()),
        viewer: me.as_ref().map(|user| jira_to_actor(user).login),
        viewer_permissions,
        capabilities: jira_capabilities(),
        states: jira_to_states(&issue),
        reactions: Vec::new(),
        comments: page
            .comments
            .iter()
            .map(|comment| jira_to_comment(comment, &summary.url))
            .collect(),
        comments_cursor: if (page.total as usize) > comments_len {
            Some(comments_len.to_string())
        } else {
            None
        },
        comment_audiences: issue
            .fields
            .project
            .as_ref()
            .and_then(|project| project.project_type_key.as_deref())
            == Some("service_desk"),
        events: jira_to_events(
            issue
                .changelog
                .as_ref()
                .map(|changelog| changelog.histories.as_slice())
                .unwrap_or(&[]),
        ),
        linked_pull_requests: Vec::new(),
    })
}

/// Read one Jira issue with description, transitions, first comments page,
/// permissions, and change history (upstream's `getIssue`).
pub(crate) async fn jira_get_issue(config: &JiraConfig, key: &str) -> Result<IssueDetail> {
    let client = http_client(TrackerKind::Jira, "getIssue")?;
    jira_get_issue_with(&client, config, key).await
}

async fn jira_list_comments_with(
    client: &Client,
    config: &JiraConfig,
    key: &str,
    cursor: Option<&str>,
) -> Result<CommentsPage> {
    let operation = "getComments";
    let Some(issue_key) = normalize_jira_key(key) else {
        return Err(jira_not_found(operation));
    };
    // Newest first, `startAt` counting from the newest; a cursor that is not
    // a plain offset reads from the top (upstream).
    let start_at = cursor
        .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<usize>().ok())
        .unwrap_or(0);
    let page = jira_comments_raw(client, config, &issue_key, start_at, COMMENTS_PAGE).await?;
    let read = start_at + page.comments.len();
    let issue_url = format!(
        "{}/browse/{}",
        origin_string(config.origin()),
        encode_segment(&issue_key)
    );
    Ok(CommentsPage {
        comments: page
            .comments
            .iter()
            .map(|comment| jira_to_comment(comment, &issue_url))
            .collect(),
        next_cursor: if !page.comments.is_empty() && (read as u64) < page.total {
            Some(read.to_string())
        } else {
            None
        },
    })
}

/// One page of older Jira comments past a numeric cursor (upstream's
/// `getComments`).
pub(crate) async fn jira_list_comments(
    config: &JiraConfig,
    key: &str,
    cursor: Option<&str>,
) -> Result<CommentsPage> {
    let client = http_client(TrackerKind::Jira, "getComments")?;
    jira_list_comments_with(&client, config, key, cursor).await
}

async fn jira_issue_types_raw(
    client: &Client,
    config: &JiraConfig,
    project: &str,
) -> Result<Vec<JiraIssueTypeRaw>> {
    let page: JiraIssueTypesRawPage = jira_json(
        client,
        config,
        "issueTypes",
        Method::GET,
        &format!(
            "/rest/api/3/issue/createmeta/{}/issuetypes",
            encode_segment(project)
        ),
        &[("maxResults", CATALOGUE_PAGE.to_string())],
        None,
    )
    .await?;
    Ok(page.issue_types)
}

/// Assignable users, paging until an empty page (Jira filters entries after
/// paging, so only an empty page ends it — upstream's `paged(_, true)`).
async fn jira_assignable_raw(
    client: &Client,
    config: &JiraConfig,
    project: &str,
    query: Option<&str>,
    account_id: Option<&str>,
) -> Result<(Vec<JiraUserRaw>, bool)> {
    let mut items: Vec<JiraUserRaw> = Vec::new();
    for page in 0..MAX_PAGES {
        let start_at = page * CATALOGUE_PAGE;
        let mut params: Vec<(&str, String)> = vec![
            ("project", project.to_string()),
            ("startAt", start_at.to_string()),
            ("maxResults", CATALOGUE_PAGE.to_string()),
        ];
        if let Some(query) = query {
            params.push(("query", query.to_string()));
        }
        if let Some(account_id) = account_id {
            params.push(("accountId", account_id.to_string()));
        }
        let batch: Vec<JiraUserRaw> = jira_json(
            client,
            config,
            "assignable",
            Method::GET,
            "/rest/api/3/user/assignable/search",
            &params,
            None,
        )
        .await?;
        let empty = batch.is_empty();
        items.extend(batch);
        if empty {
            return Ok((items, false));
        }
    }
    Ok((items, true))
}

async fn jira_labels_catalogue(
    client: &Client,
    config: &JiraConfig,
) -> Result<(Vec<String>, bool)> {
    let mut items: Vec<String> = Vec::new();
    for page in 0..MAX_PAGES {
        let start_at = page * CATALOGUE_PAGE;
        let page_data: JiraLabelsRawPage = jira_json(
            client,
            config,
            "labels",
            Method::GET,
            "/rest/api/3/label",
            &[
                ("startAt", start_at.to_string()),
                ("maxResults", CATALOGUE_PAGE.to_string()),
            ],
            None,
        )
        .await?;
        let count = page_data.values.len();
        items.extend(page_data.values);
        if count < CATALOGUE_PAGE {
            return Ok((items, false));
        }
    }
    Ok((items, true))
}

async fn jira_candidates_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    query: Option<&str>,
) -> Result<IssueCandidates> {
    let operation = "listCandidates";
    let project = normalize_project_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let query = validate_query(query, TrackerKind::Jira, operation)?;
    // A person search does not need the label catalogue (upstream).
    let (label_names, labels_truncated) = match &query {
        Some(_) => (Vec::new(), false),
        None => jira_labels_catalogue(client, config).await?,
    };
    let (users, people_truncated) =
        jira_assignable_raw(client, config, &project, query.as_deref(), None).await?;
    Ok(IssueCandidates {
        labels: label_names
            .into_iter()
            .filter(|name| !name.trim().is_empty())
            .map(|name| LabelCandidate {
                name,
                color: None,
                description: None,
            })
            .collect(),
        assignees: users
            .iter()
            .map(|user| {
                let actor = jira_to_actor(user);
                AssigneeCandidate {
                    login: actor.login,
                    name: actor.name,
                    avatar_url: actor.avatar_url,
                    is_bot: actor.is_bot,
                    id: user.account_id.clone(),
                }
            })
            .collect(),
        assignee_search: true,
        truncated: labels_truncated || people_truncated,
    })
}

/// The labels and assignable people a Jira project offers (upstream's
/// `listCandidates`); `query` searches people by name/email.
pub(crate) async fn jira_candidates(
    config: &JiraConfig,
    scope: &str,
    query: Option<&str>,
) -> Result<IssueCandidates> {
    let client = http_client(TrackerKind::Jira, "listCandidates")?;
    jira_candidates_with(&client, config, scope, query).await
}

// ---------------------------------------------------------------------------
// Jira: writes (explicit only; upstream JiraIssueTracker.create/comment/
// update/setState over JiraApi, resolved within the bound project)
// ---------------------------------------------------------------------------

/// Markdown to ADF for writes: a deliberate plain-text subset of upstream's
/// converter. Blank-line blocks become paragraphs; single newlines inside a
/// block become `hardBreak` nodes; inline formatting is written as literal
/// text (the server renders it verbatim). Empty input is an empty document.
pub(crate) fn markdown_to_adf(markdown: &str) -> Value {
    let normalized = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in normalized.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                blocks.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line.to_string());
        }
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    let content: Vec<Value> = blocks
        .iter()
        .map(|lines| {
            let mut nodes: Vec<Value> = Vec::new();
            for (index, line) in lines.iter().enumerate() {
                if index > 0 {
                    nodes.push(json!({ "type": "hardBreak" }));
                }
                if !line.is_empty() {
                    nodes.push(json!({ "type": "text", "text": line }));
                }
            }
            json!({ "type": "paragraph", "content": nodes })
        })
        .collect();
    json!({ "version": 1, "type": "doc", "content": content })
}

const UNWRITABLE_ADF_TYPES: [&str; 19] = [
    "media",
    "mediaSingle",
    "mediaGroup",
    "mediaInline",
    "extension",
    "bodiedExtension",
    "inlineExtension",
    "layoutSection",
    "decisionList",
    "mention",
    "emoji",
    "status",
    "date",
    "expand",
    "nestedExpand",
    "panel",
    "inlineCard",
    "blockCard",
    "embedCard",
];
const WRITABLE_ADF_MARKS: [&str; 5] = ["link", "code", "strong", "em", "strike"];

fn adf_value_has_unwritable(value: &Value, depth: usize) -> bool {
    if depth > 100 {
        return false;
    }
    match value {
        Value::Array(items) => items
            .iter()
            .any(|item| adf_value_has_unwritable(item, depth + 1)),
        Value::Object(map) => {
            let node_type = map.get("type").and_then(Value::as_str).unwrap_or_default();
            if UNWRITABLE_ADF_TYPES.contains(&node_type) {
                return true;
            }
            if let Some(attrs) = map.get("attrs").and_then(Value::as_object) {
                for key in ["colspan", "rowspan"] {
                    if attrs
                        .get(key)
                        .and_then(Value::as_u64)
                        .is_some_and(|n| n > 1)
                    {
                        return true;
                    }
                }
            }
            if let Some(marks) = map.get("marks").and_then(Value::as_array)
                && marks.iter().any(|mark| {
                    let mark_type = mark.get("type").and_then(Value::as_str).unwrap_or_default();
                    !WRITABLE_ADF_MARKS.contains(&mark_type)
                })
            {
                return true;
            }
            map.values()
                .any(|child| adf_value_has_unwritable(child, depth + 1))
        }
        _ => false,
    }
}

/// What [`markdown_to_adf`] cannot write back, so rewriting a Jira body
/// would drop content (upstream's guard, applied before a body update).
pub(crate) fn has_unwritable_adf(document: Option<&Value>) -> bool {
    document.is_some_and(|value| adf_value_has_unwritable(value, 0))
}

fn validate_jira_write_labels(labels: &[String], operation: &'static str) -> Result<Vec<String>> {
    let labels = validate_write_labels(labels, TrackerKind::Jira, operation)?;
    for label in &labels {
        if label.chars().any(|c| c.is_whitespace()) {
            return Err(jira_failed(
                operation,
                format!("A Jira label has no spaces: \"{label}\"."),
            ));
        }
    }
    Ok(labels)
}

/// The account a caller named by display name, email, or id, among those
/// the project assigns (upstream's `accountId`, with its beyond-the-pages
/// fallbacks through user search and an account-id assignable lookup).
async fn jira_resolve_account_id(
    client: &Client,
    config: &JiraConfig,
    operation: &'static str,
    project: &str,
    assignees: &[String],
) -> Result<Option<String>> {
    let [first, rest @ ..] = assignees else {
        return Ok(None);
    };
    if !rest.is_empty() {
        return Err(jira_failed(
            operation,
            "A Jira issue has one assignee at most.",
        ));
    }
    let (users, _truncated) = jira_assignable_raw(client, config, project, None, None).await?;
    if let Some(found) = users.iter().find(|user| matches_jira_user(user, first)) {
        return Ok(Some(found.account_id.clone()));
    }
    let by_name = jira_find_users_raw(client, config, first)
        .await?
        .into_iter()
        .find(|user| matches_jira_user(user, first))
        .map(|user| user.account_id.clone());
    if let Some(account_id) = by_name {
        return Ok(Some(account_id));
    }
    // A picker search past the pages read sends an account id, which user
    // search does not match (upstream).
    if !first.chars().any(|c| c.is_whitespace() || c == '@') {
        let (by_account, _truncated) =
            jira_assignable_raw(client, config, project, None, Some(first)).await?;
        if let Some(found) = by_account.iter().find(|user| user.account_id == *first) {
            return Ok(Some(found.account_id.clone()));
        }
    }
    Err(jira_failed(
        operation,
        format!("\"{first}\" cannot be assigned issues in this Jira project."),
    ))
}

fn jira_require_project_key(operation: &'static str, scope: &str, key: &str) -> Result<String> {
    let project = normalize_project_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let Some(issue_key) = normalize_jira_key(key) else {
        return Err(jira_not_found(operation));
    };
    if !issue_key.starts_with(&format!("{project}-")) {
        return Err(jira_failed(
            operation,
            format!("{issue_key} does not belong to Jira project {project}."),
        ));
    }
    Ok(issue_key)
}

#[allow(clippy::too_many_arguments)]
async fn jira_create_issue_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
    issue_type_id: Option<&str>,
) -> Result<CreatedIssue> {
    let operation = "createIssue";
    let tracker = TrackerKind::Jira;
    let title = validate_title(title, tracker, operation)?;
    validate_body(body, tracker, operation)?;
    let labels = validate_jira_write_labels(labels, operation)?;
    let assignees = validate_write_assignees(assignees, tracker, operation)?;
    let project = normalize_project_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    let type_id: String = match issue_type_id {
        Some(raw) if !raw.trim().is_empty() => {
            let trimmed = raw.trim();
            if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return Err(jira_failed(
                    operation,
                    "an issue type id must not contain whitespace",
                ));
            }
            trimmed.to_string()
        }
        _ => {
            let types = jira_issue_types_raw(client, config, &project).await?;
            // Jira files nothing without a type; a Task is the one nearly
            // every project has (upstream).
            let found = types
                .iter()
                .find(|candidate| candidate.name == "Task")
                .or_else(|| {
                    types
                        .iter()
                        .find(|candidate| candidate.subtask != Some(true))
                });
            match found {
                Some(candidate) => candidate.id.clone(),
                None => {
                    return Err(jira_failed(
                        operation,
                        format!(
                            "Jira project {project} has no issue type this account can create."
                        ),
                    ));
                }
            }
        }
    };
    let assignee_id =
        jira_resolve_account_id(client, config, operation, &project, &assignees).await?;
    let mut fields = Map::new();
    fields.insert("project".to_string(), json!({ "key": project }));
    fields.insert("issuetype".to_string(), json!({ "id": type_id }));
    fields.insert("summary".to_string(), Value::String(title));
    if !body.trim().is_empty() {
        fields.insert("description".to_string(), markdown_to_adf(body));
    }
    if !labels.is_empty() {
        fields.insert(
            "labels".to_string(),
            Value::Array(labels.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(assignee_id) = assignee_id {
        fields.insert("assignee".to_string(), json!({ "accountId": assignee_id }));
    }
    let created: JiraCreatedRaw = jira_json(
        client,
        config,
        operation,
        Method::POST,
        "/rest/api/3/issue",
        &[],
        Some(&json!({ "fields": Value::Object(fields) })),
    )
    .await?;
    Ok(CreatedIssue {
        url: format!(
            "{}/browse/{}",
            origin_string(config.origin()),
            encode_segment(&created.key)
        ),
        display_key: created.key.clone(),
        key: created.key,
    })
}

/// File a Jira issue in `scope` (a project key). Without an explicit
/// `issue_type_id`, the project's Task type (or first non-subtask type) is
/// used; label names and the single assignee are resolved within the
/// project (upstream's `create`).
pub(crate) async fn jira_create_issue(
    config: &JiraConfig,
    scope: &str,
    title: &str,
    body: &str,
    labels: &[String],
    assignees: &[String],
    issue_type_id: Option<&str>,
) -> Result<CreatedIssue> {
    let client = http_client(TrackerKind::Jira, "createIssue")?;
    jira_create_issue_with(
        &client,
        config,
        scope,
        title,
        body,
        labels,
        assignees,
        issue_type_id,
    )
    .await
}

async fn jira_add_comment_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    key: &str,
    body: &str,
    audience: Option<CommentAudience>,
) -> Result<()> {
    let operation = "addComment";
    validate_comment_body(body, TrackerKind::Jira, operation)?;
    let issue_key = jira_require_project_key(operation, scope, key)?;
    let project_only: JiraProjectOnlyRaw = jira_json(
        client,
        config,
        operation,
        Method::GET,
        &format!("/rest/api/3/issue/{}", encode_segment(&issue_key)),
        &[("fields", "project".to_string())],
        None,
    )
    .await?;
    let service_desk = project_only
        .fields
        .project
        .as_ref()
        .and_then(|project| project.project_type_key.as_deref())
        == Some("service_desk");
    if !service_desk && audience == Some(CommentAudience::Internal) {
        return Err(jira_failed(
            operation,
            format!(
                "{issue_key} is not in a Service Management project, so it has no internal notes."
            ),
        ));
    }
    let mut payload = Map::new();
    payload.insert("body".to_string(), markdown_to_adf(body));
    if service_desk {
        // A service desk comment is a reply the customer sees unless marked
        // internal (upstream).
        payload.insert(
            "properties".to_string(),
            json!([{
                "key": "sd.public.comment",
                "value": { "internal": audience != Some(CommentAudience::Public) }
            }]),
        );
    }
    jira_request(
        client,
        config,
        operation,
        Method::POST,
        &format!("/rest/api/3/issue/{}/comment", encode_segment(&issue_key)),
        &[],
        Some(&Value::Object(payload)),
    )
    .await?;
    Ok(())
}

/// Comment on a Jira issue in `scope`. On a Service Management project the
/// comment is an internal note unless `audience` is `Public`; `Internal` is
/// refused elsewhere (upstream's `comment`).
pub(crate) async fn jira_add_comment(
    config: &JiraConfig,
    scope: &str,
    key: &str,
    body: &str,
    audience: Option<CommentAudience>,
) -> Result<()> {
    let client = http_client(TrackerKind::Jira, "addComment")?;
    jira_add_comment_with(&client, config, scope, key, body, audience).await
}

async fn jira_update_issue_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    key: &str,
    patch: &IssueUpdatePatch,
) -> Result<()> {
    let operation = "updateIssue";
    let tracker = TrackerKind::Jira;
    if patch.is_empty() {
        return Err(jira_failed(operation, "Nothing to change."));
    }
    let title = match &patch.title {
        Some(title) => Some(validate_title(title, tracker, operation)?),
        None => None,
    };
    if let Some(body) = &patch.body {
        validate_body(body, tracker, operation)?;
    }
    let labels = match &patch.labels {
        Some(labels) => Some(validate_jira_write_labels(labels, operation)?),
        None => None,
    };
    let assignees = match &patch.assignees {
        Some(assignees) => Some(validate_write_assignees(assignees, tracker, operation)?),
        None => None,
    };
    let issue_key = jira_require_project_key(operation, scope, key)?;
    let project = normalize_project_key(scope).map_err(|mut err| {
        err.operation = operation.to_string();
        err
    })?;
    if patch.body.is_some() {
        let current = jira_issue_raw(client, config, &issue_key).await?;
        if has_unwritable_adf(current.fields.description.as_ref()) {
            return Err(jira_failed(
                operation,
                "This description holds formatting Markdown cannot keep, such as attachments, mentions, panels or colored text. Edit it in Jira.",
            ));
        }
    }
    let mut fields = Map::new();
    if let Some(title) = title {
        fields.insert("summary".to_string(), Value::String(title));
    }
    if let Some(body) = &patch.body {
        fields.insert("description".to_string(), markdown_to_adf(body));
    }
    if let Some(labels) = labels {
        fields.insert(
            "labels".to_string(),
            Value::Array(labels.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(assignees) = &assignees {
        let assignee_id =
            jira_resolve_account_id(client, config, operation, &project, assignees).await?;
        fields.insert(
            "assignee".to_string(),
            assignee_id
                .map(|id| json!({ "accountId": id }))
                .unwrap_or(Value::Null),
        );
    }
    jira_request(
        client,
        config,
        operation,
        Method::PUT,
        &format!("/rest/api/3/issue/{}", encode_segment(&issue_key)),
        &[],
        Some(&json!({ "fields": Value::Object(fields) })),
    )
    .await?;
    Ok(())
}

/// Rewrite the present fields of a Jira issue in `scope` (upstream's
/// `update`): labels replace the whole set, a body update is refused when
/// the stored ADF cannot be written back, and an empty assignee list
/// unassigns.
pub(crate) async fn jira_update_issue(
    config: &JiraConfig,
    scope: &str,
    key: &str,
    patch: &IssueUpdatePatch,
) -> Result<()> {
    let client = http_client(TrackerKind::Jira, "updateIssue")?;
    jira_update_issue_with(&client, config, scope, key, patch).await
}

async fn jira_set_state_with(
    client: &Client,
    config: &JiraConfig,
    scope: &str,
    key: &str,
    state: &str,
) -> Result<()> {
    let operation = "setState";
    if state.trim().is_empty() || state.chars().any(|c| c.is_control()) {
        return Err(jira_failed(operation, "a state name must not be empty"));
    }
    let issue_key = jira_require_project_key(operation, scope, key)?;
    let issue = jira_issue_raw(client, config, &issue_key).await?;
    if issue.fields.status.name == state {
        return Ok(());
    }
    let transitions = issue.transitions.clone().unwrap_or_default();
    // A move's own name picks one of several that reach the same status.
    let named = transitions
        .iter()
        .find(|transition| transition.name == state);
    let reaching: Vec<&JiraTransitionRaw> = transitions
        .iter()
        .filter(|transition| transition.to.name == state)
        .collect();
    if named.is_none() && reaching.len() > 1 {
        let names = reaching
            .iter()
            .map(|transition| format!("\"{}\"", transition.name))
            .collect::<Vec<String>>()
            .join(", ");
        return Err(jira_failed(
            operation,
            format!("Several moves reach \"{state}\": {names}. Name the move to make."),
        ));
    }
    let wanted = named.or_else(|| reaching.first().copied());
    let Some(wanted) = wanted else {
        return Err(jira_failed(
            operation,
            format!(
                "This issue's workflow has no move to \"{state}\" from \"{}\".",
                issue.fields.status.name
            ),
        ));
    };
    let transition_id = wanted.id.clone();
    jira_request(
        client,
        config,
        operation,
        Method::POST,
        &format!(
            "/rest/api/3/issue/{}/transitions",
            encode_segment(&issue_key)
        ),
        &[],
        Some(&json!({ "transition": { "id": transition_id } })),
    )
    .await?;
    Ok(())
}

/// Move a Jira issue in `scope` along its workflow (upstream's `setState`):
/// `state` names a transition (preferred) or the status it reaches.
pub(crate) async fn jira_set_state(
    config: &JiraConfig,
    scope: &str,
    key: &str,
    state: &str,
) -> Result<()> {
    let client = http_client(TrackerKind::Jira, "setState")?;
    jira_set_state_with(&client, config, scope, key, state).await
}

// ---------------------------------------------------------------------------
// Tests (local fake HTTP only; no live service is ever contacted)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    // -- helpers --

    type FakeEnvFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

    fn fake_env(pairs: &[(&str, &str)]) -> FakeEnvFn {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |name| map.get(name).cloned())
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        method: String,
        target: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl RecordedRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        }
    }

    #[derive(Debug, Clone)]
    struct StubResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn stub_json(status: u16, value: Value) -> StubResponse {
        StubResponse {
            status,
            headers: Vec::new(),
            body: value.to_string(),
        }
    }

    fn stub_ok(value: Value) -> StubResponse {
        stub_json(200, value)
    }

    struct StubServer {
        base_url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for StubServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    impl StubServer {
        fn recorded(&self) -> Vec<RecordedRequest> {
            self.requests.lock().expect("lock").clone()
        }
        fn recorded_matching(&self, needle: &str) -> Vec<RecordedRequest> {
            self.recorded()
                .into_iter()
                .filter(|request| request.body.contains(needle) || request.target.contains(needle))
                .collect()
        }
    }

    async fn start_stub<F>(handler: F) -> StubServer
    where
        F: Fn(&RecordedRequest) -> StubResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
        let authority = listener.local_addr().expect("addr").to_string();
        let base_url = format!("http://{authority}");
        let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let recorded = recorded.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.len() > 1_048_576 {
                                    return;
                                }
                            }
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_string();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let mut headers: Vec<(String, String)> = Vec::new();
                    let mut content_length: usize = 0;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let value = v.trim().to_string();
                            if key == "content-length" {
                                content_length = value.parse().unwrap_or(0);
                            }
                            headers.push((key, value));
                        }
                    }
                    let body_start = header_end + 4;
                    while buf.len() < body_start + content_length {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = String::from_utf8_lossy(
                        &buf[body_start..usize::min(buf.len(), body_start + content_length)],
                    )
                    .to_string();
                    let recorded_req = RecordedRequest {
                        method,
                        target,
                        headers,
                        body,
                    };
                    recorded
                        .lock()
                        .expect("record lock")
                        .push(recorded_req.clone());
                    let response = handler(&recorded_req);
                    let reason = match response.status {
                        200 => "OK",
                        201 => "Created",
                        204 => "No Content",
                        302 => "Found",
                        400 => "Bad Request",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        _ => "Status",
                    };
                    let mut out = format!(
                        "HTTP/1.1 {} {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
                        response.status,
                        reason,
                        response.body.len()
                    );
                    for (k, v) in &response.headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&response.body);
                    let _ = stream.write_all(out.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        StubServer {
            base_url,
            requests,
            handle,
        }
    }

    fn linear_stub_config(base_url: &str) -> LinearConfig {
        LinearConfig::new("linear-secret-token-123", format!("{base_url}/graphql"))
            .expect("linear stub config")
    }

    fn jira_stub_config(base_url: &str) -> JiraConfig {
        JiraConfig::new(base_url, "ada@example.com", "jira-secret-token-456")
            .expect("jira stub config")
    }

    fn linear_user_json() -> Value {
        serde_json::json!({
            "id": "u1",
            "name": "Ada Lovelace",
            "displayName": "ada",
            "email": "ada@example.com",
            "avatarUrl": null
        })
    }

    fn linear_issue_json() -> Value {
        serde_json::json!({
            "id": "issue-uuid-1",
            "identifier": "ENG-12",
            "number": 12,
            "title": "Fix the frobnicate",
            "url": "https://linear.app/acme/issue/ENG-12/fix-the-frobnicate",
            "createdAt": "2026-12-01T10:00:00Z",
            "updatedAt": "2026-12-02T11:00:00Z",
            "completedAt": "2026-12-03T12:00:00Z",
            "canceledAt": null,
            "state": { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 },
            "team": { "key": "ENG" },
            "creator": linear_user_json(),
            "botActor": null,
            "assignee": linear_user_json(),
            "labels": { "nodes": [ { "id": "l1", "name": "bug", "color": "#ff0000" } ] }
        })
    }

    fn linear_viewer_json() -> Value {
        serde_json::json!({
            "data": {
                "viewer": linear_user_json(),
                "organization": { "urlKey": "acme" },
                "teams": { "nodes": [ { "id": "t1", "key": "ENG", "name": "Engineering" } ] }
            }
        })
    }

    fn jira_user_json(account_id: &str, display_name: &str, email: &str) -> Value {
        serde_json::json!({
            "accountId": account_id,
            "displayName": display_name,
            "emailAddress": email,
            "accountType": "atlassian",
            "avatarUrls": { "48x48": "https://example.invalid/ada.png" }
        })
    }

    fn jira_issue_json() -> Value {
        serde_json::json!({
            "id": "10012",
            "key": "ENG-12",
            "fields": {
                "summary": "Fix the frobnicate",
                "status": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } },
                "project": { "key": "ENG", "projectTypeKey": "software" },
                "reporter": jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"),
                "assignee": jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"),
                "labels": ["bug"],
                "created": "2026-12-01T10:00:00.000+0000",
                "updated": "2026-12-02T11:00:00.000+0000",
                "resolutiondate": null,
                "description": null
            }
        })
    }

    // -- pure config / validation tests --

    #[test]
    fn config_discovery_uses_only_the_documented_env_names() {
        // Nothing set: unavailable, not an error.
        let env = fake_env(&[]);
        assert!(linear_config_from_env_with(&env).expect("none").is_none());
        assert!(jira_config_from_env_with(&env).expect("none").is_none());
        let availability = availability_with_env(&env);
        assert_eq!(availability.len(), 2);
        assert!(!availability[0].configured);
        assert!(
            availability[0]
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("WORKBENCH_LINEAR_TOKEN")
        );
        assert!(!availability[1].configured);

        // Linear token only uses the default endpoint; a token never prints.
        let env = fake_env(&[("WORKBENCH_LINEAR_TOKEN", "lin-secret-1")]);
        let config = linear_config_from_env_with(&env)
            .expect("config")
            .expect("some");
        assert_eq!(config.api_url().to_string(), DEFAULT_LINEAR_API_URL);
        assert!(!format!("{config:?}").contains("lin-secret-1"));
        assert!(linear_available_from(&env));

        // A malformed (whitespace-bearing) token is an error that names the
        // variable but never echoes the value.
        let env = fake_env(&[("WORKBENCH_LINEAR_TOKEN", "two words")]);
        let err = linear_config_from_env_with(&env).expect_err("whitespace token");
        assert_eq!(err.reason, ErrorReason::Unauthenticated);
        assert!(err.detail.contains("WORKBENCH_LINEAR_TOKEN"));
        assert!(!format!("{err}").contains("two words"));

        // Jira: partial config names the missing variable.
        let env = fake_env(&[
            ("WORKBENCH_JIRA_BASE_URL", "acme"),
            ("WORKBENCH_JIRA_EMAIL", "ada@example.com"),
        ]);
        let err = jira_config_from_env_with(&env).expect_err("partial jira");
        assert!(err.detail.contains("WORKBENCH_JIRA_TOKEN"));
        assert!(
            !format!("{err}").contains("ada@example.com"),
            "email value must not be echoed as the missing piece: {err}"
        );

        // Jira: complete config normalises the bare site name.
        let env = fake_env(&[
            ("WORKBENCH_JIRA_BASE_URL", "acme"),
            ("WORKBENCH_JIRA_EMAIL", "ada@example.com"),
            ("WORKBENCH_JIRA_TOKEN", "jir-secret-1"),
        ]);
        let config = jira_config_from_env_with(&env)
            .expect("config")
            .expect("some");
        assert_eq!(config.origin().to_string(), "https://acme.atlassian.net/");
        assert_eq!(config.host(), "acme.atlassian.net");
        assert!(!format!("{config:?}").contains("jir-secret-1"));
    }

    fn linear_available_from(env: EnvFn<'_>) -> bool {
        matches!(linear_config_from_env_with(env), Ok(Some(_)))
    }

    #[test]
    fn jira_origin_spellings_and_rejections() {
        for (input, expected) in [
            ("acme", "https://acme.atlassian.net"),
            ("Acme", "https://acme.atlassian.net"),
            ("acme.atlassian.net", "https://acme.atlassian.net"),
            ("https://acme.atlassian.net/", "https://acme.atlassian.net"),
            (
                "https://jira.example.com:8443",
                "https://jira.example.com:8443",
            ),
            ("http://127.0.0.1:4310", "http://127.0.0.1:4310"),
        ] {
            let origin = parse_jira_origin(input).expect("origin");
            assert_eq!(origin_string(&origin), expected, "{input}");
        }
        for input in [
            "http://jira.example.com",              // plaintext remote
            "https://user:pass@acme.atlassian.net", // embedded credentials
            "https://acme.atlassian.net/browse",    // path beyond root
            "https://acme.atlassian.net?x=1",       // query
            "localhost",                            // no dot, not loopback URL form
            "ftp://acme.atlassian.net",
            "",
        ] {
            assert!(
                parse_jira_origin(input).is_err(),
                "{input:?} must be refused"
            );
        }
        // Error details never echo the offending URL (it may carry secrets).
        let err = parse_jira_origin("https://user:hunter2@acme.atlassian.net").expect_err("creds");
        assert!(!err.detail.contains("hunter2"));
    }

    #[test]
    fn linear_endpoint_validation() {
        assert!(parse_linear_api_url("https://api.linear.app/graphql").is_ok());
        assert!(parse_linear_api_url("http://127.0.0.1:9999/graphql").is_ok());
        assert!(parse_linear_api_url("http://api.linear.app/graphql").is_err());
        assert!(parse_linear_api_url("https://api.linear.app/graphql?token=x").is_err());
        assert!(parse_linear_api_url("not a url").is_err());
    }

    #[test]
    fn issue_url_parsing_matches_upstream() {
        let parsed =
            parse_linear_issue_url("https://linear.app/acme/issue/ENG-123/fix-it").expect("linear");
        assert_eq!(parsed.workspace, "acme");
        assert_eq!(parsed.scope, "ENG");
        assert_eq!(parsed.key, "ENG-123");
        assert_eq!(parsed.host, "linear.app");
        assert!(parse_linear_issue_url("https://linear.app/acme/issue/eng-123").is_none());
        assert!(parse_linear_issue_url("http://linear.app/acme/issue/ENG-123").is_none());
        assert!(parse_linear_issue_url("https://example.com/acme/issue/ENG-123").is_none());

        let parsed =
            parse_jira_issue_url("https://acme.atlassian.net/browse/OPS-42").expect("jira");
        assert_eq!(parsed.workspace, "acme.atlassian.net");
        assert_eq!(parsed.scope, "OPS");
        assert_eq!(parsed.key, "OPS-42");
        assert_eq!(parsed.host, "atlassian.net");
        assert!(parse_jira_issue_url("https://acme.atlassian.net/browse/OPS-0").is_none());
        assert!(parse_jira_issue_url("https://example.com/browse/OPS-42").is_none());
    }

    #[test]
    fn identifier_and_reference_parsing() {
        assert_eq!(
            normalize_linear_identifier(" eng-12 ").as_deref(),
            Some("ENG-12")
        );
        assert_eq!(normalize_linear_identifier("ENG-0"), None);
        assert_eq!(normalize_linear_identifier("12"), None);
        assert_eq!(normalize_linear_identifier("ENG-"), None);
        assert_eq!(normalize_jira_key("eng_2-7").as_deref(), Some("ENG_2-7"));
        assert_eq!(normalize_jira_key("ENG-01"), None);

        assert_eq!(reference_number("ENG-12", Some("ENG")), Some(12));
        assert_eq!(reference_number("eng-12", Some("ENG")), Some(12));
        assert_eq!(reference_number("OPS-12", Some("ENG")), None);
        assert_eq!(reference_number("#12", Some("ENG")), Some(12));
        assert_eq!(reference_number("12", None), Some(12));
        assert_eq!(reference_number("12 items", None), None);
        assert_eq!(linear_query_number("ENG-12", "ENG"), Some(12));
        assert_eq!(linear_query_number("OPS-12", "ENG"), None);
    }

    #[test]
    fn capabilities_reflect_the_implemented_surface() {
        let linear = linear_capabilities();
        assert!(linear.create && linear.edit && linear.comment && linear.search && linear.events);
        assert!(linear.reactions && linear.linked_pull_requests);
        assert!(!linear.templates && !linear.internal_comments);
        let jira = jira_capabilities();
        assert!(jira.create && jira.edit && jira.comment && jira.search && jira.internal_comments);
        assert!(!jira.reactions && !jira.templates && !jira.linked_pull_requests);
    }

    #[test]
    fn adf_conversion_subset_round_trips_plain_content() {
        let document = serde_json::json!({
            "type": "doc", "version": 1,
            "content": [
                { "type": "heading", "attrs": { "level": 2 }, "content": [
                    { "type": "text", "text": "Plan" }
                ]},
                { "type": "paragraph", "content": [
                    { "type": "text", "text": "Ship " },
                    { "type": "text", "text": "bold", "marks": [{ "type": "strong" }] },
                    { "type": "text", "text": " and " },
                    { "type": "text", "text": "docs", "marks": [{ "type": "link", "attrs": { "href": "https://example.invalid/docs" } }] },
                    { "type": "text", "text": "!" }
                ]},
                { "type": "bulletList", "content": [
                    { "type": "listItem", "content": [
                        { "type": "paragraph", "content": [{ "type": "text", "text": "first" }] }
                    ]},
                    { "type": "listItem", "content": [
                        { "type": "paragraph", "content": [{ "type": "text", "text": "second" }] }
                    ]}
                ]}
            ]
        });
        let markdown = adf_to_markdown(Some(&document));
        assert!(markdown.contains("## Plan"), "{markdown}");
        assert!(
            markdown.contains("Ship **bold** and [docs](https://example.invalid/docs)!"),
            "{markdown}"
        );
        assert!(markdown.contains("- first\n- second"), "{markdown}");
        assert!(!has_unwritable_adf(Some(&document)));

        let media = serde_json::json!({
            "type": "doc",
            "content": [{ "type": "mediaSingle", "attrs": {}, "content": [{ "type": "media", "attrs": {} }] }]
        });
        assert!(has_unwritable_adf(Some(&media)));

        let adf = markdown_to_adf("First line\nsecond line\n\nNew paragraph");
        assert_eq!(adf["type"], "doc");
        assert_eq!(adf["version"], 1);
        let paragraphs = adf["content"].as_array().expect("paragraphs");
        assert_eq!(paragraphs.len(), 2);
        assert_eq!(paragraphs[0]["content"][1]["type"], "hardBreak");
        assert_eq!(paragraphs[0]["content"][2]["text"], "second line");
        assert_eq!(
            markdown_to_adf("")["content"]
                .as_array()
                .expect("empty")
                .len(),
            0
        );
        assert_eq!(adf_to_markdown(None), "");
        assert_eq!(adf_to_markdown(Some(&serde_json::json!("plain"))), "plain");
    }

    #[test]
    fn jira_timestamps_and_jql_quoting() {
        assert_eq!(
            jira_iso("2026-12-01T10:00:00.000+0000"),
            "2026-12-01T10:00:00.000+00:00"
        );
        assert_eq!(jira_iso("2026-12-01T10:00:00Z"), "2026-12-01T10:00:00Z");
        assert_eq!(
            jira_iso("2026-12-01T10:00:00-0530"),
            "2026-12-01T10:00:00-05:30"
        );
        assert_eq!(jira_quoted("a\"b\\c"), "\"a\\\"b\\\\c\"");
        let jql = build_jira_jql(
            "ENG",
            IssueListState::Closed,
            Involvement::Assigned,
            Some("u-ada"),
            &["bug".to_string()],
            Some("hello"),
            Some(12),
            true,
            IssueListSort::Created,
        );
        assert_eq!(
            jql,
            "project = \"ENG\" AND statusCategory = Done AND assignee = currentUser() AND assignee = \"u-ada\" AND labels = \"bug\" AND (text ~ \"hello\" OR key = \"ENG-12\") ORDER BY created DESC"
        );
    }

    // -- Linear fake-HTTP tests --

    #[tokio::test]
    async fn linear_list_search_maps_filter_and_summary() {
        let stub = start_stub(|request| {
            if request.body.contains("T3Issues") {
                stub_ok(serde_json::json!({
                    "data": {
                        "issues": {
                            "nodes": [linear_issue_json()],
                            "pageInfo": { "hasNextPage": true, "endCursor": "cursor-2" }
                        }
                    }
                }))
            } else {
                stub_ok(linear_viewer_json())
            }
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let input = IssueListInput {
            state: IssueListState::Open,
            query: Some("ENG-12".to_string()),
            labels: vec!["bug".to_string()],
            assignee: Some("ada".to_string()),
            sort: IssueListSort::Created,
            limit: 10,
            ..IssueListInput::default()
        };
        let page = linear_list_issues(&config, " eng ", &input)
            .await
            .expect("list");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("cursor-2"));
        let item = &page.items[0];
        assert_eq!(item.tracker, TrackerKind::Linear);
        assert_eq!(item.host, "linear.app");
        assert_eq!(item.scope, "ENG");
        assert_eq!(item.key, "ENG-12");
        assert_eq!(item.state.category, IssueStateCategory::Closed);
        assert_eq!(item.state.close_reason.as_deref(), Some("completed"));
        assert_eq!(item.closed_at.as_deref(), Some("2026-12-03T12:00:00Z"));
        assert_eq!(item.author.as_ref().expect("author").login, "ada");
        assert_eq!(item.assignees.len(), 1);
        assert_eq!(item.labels.len(), 1);
        assert_eq!(item.labels[0].name, "bug");
        assert_eq!(item.labels[0].color.as_deref(), Some("#ff0000"));

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 1);
        // The personal key goes in as-is: no Bearer prefix (upstream).
        assert_eq!(
            recorded[0].header("authorization"),
            Some("linear-secret-token-123")
        );
        let sent: Value = serde_json::from_str(&recorded[0].body).expect("request json");
        assert_eq!(sent["variables"]["first"], 10);
        assert_eq!(sent["variables"]["orderBy"], "createdAt");
        let filter = &sent["variables"]["filter"];
        assert_eq!(filter["team"]["key"]["eq"], "ENG");
        assert_eq!(filter["state"]["type"]["nin"][0], "completed");
        assert_eq!(filter["and"][0]["assignee"]["displayName"]["eq"], "ada");
        assert_eq!(filter["and"][1]["labels"]["some"]["name"]["eq"], "bug");
        assert_eq!(filter["or"][0]["title"]["containsIgnoreCase"], "ENG-12");
        assert_eq!(filter["or"][2]["number"]["eq"], 12);
    }

    #[tokio::test]
    async fn linear_detail_and_comment_pages() {
        let mut detail_issue = linear_issue_json();
        detail_issue["description"] = serde_json::json!("Body text here");
        detail_issue["team"] = serde_json::json!({
            "key": "ENG",
            "id": "t1",
            "states": { "nodes": [
                { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 },
                { "id": "s2", "name": "In Progress", "type": "started", "position": 2.0 },
                { "id": "s0", "name": "Triage", "type": "triage", "position": 0.0 }
            ]}
        });
        detail_issue["allLabels"] = serde_json::json!({
            "nodes": [
                { "id": "l1", "name": "bug", "color": null },
                { "id": "l2", "name": "urgent", "color": "#00ff00" }
            ]
        });
        let grace = serde_json::json!({
            "id": "u2", "name": "Grace Hopper", "displayName": "grace",
            "email": "grace@example.invalid", "avatarUrl": null
        });
        detail_issue["comments"] = serde_json::json!({
            "nodes": [{
                "id": "c1", "body": "First comment", "createdAt": "2026-12-01T12:00:00Z",
                "url": "https://linear.app/acme/issue/ENG-12#comment-c1",
                "user": linear_user_json(), "botActor": null,
                "reactions": [
                    { "id": "r1", "emoji": "👍", "user": linear_user_json() },
                    { "id": "r2", "emoji": "👍", "user": grace.clone() }
                ]
            }],
            "pageInfo": { "hasNextPage": true, "endCursor": "cur-2" }
        });
        detail_issue["reactions"] = serde_json::json!([
            { "id": "r3", "emoji": "❤️", "user": grace.clone() }
        ]);
        detail_issue["attachments"] = serde_json::json!({
            "nodes": [{
                "url": "https://github.com/acme/widgets/pull/7",
                "title": "Fix widgets",
                "sourceType": "github",
                "metadata": { "status": "merged" }
            }]
        });
        detail_issue["history"] = serde_json::json!({
            "nodes": [{
                "id": "h1", "createdAt": "2026-12-02T09:00:00Z",
                "actor": linear_user_json(), "botActor": null,
                "fromState": { "id": "s2", "name": "In Progress", "type": "started", "position": 2.0 },
                "toState": { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 },
                "fromAssignee": null,
                "toAssignee": linear_user_json(),
                "addedLabels": [{ "id": "l9", "name": "qa", "color": null }],
                "removedLabels": [],
                "fromTitle": "Old title",
                "toTitle": "Fix the frobnicate"
            }]
        });

        let detail_for_stub = detail_issue.clone();
        let stub = start_stub(move |request| {
            if request.body.contains("query T3Issue(") {
                stub_ok(serde_json::json!({ "data": { "issue": detail_for_stub.clone() } }))
            } else if request.body.contains("T3Comments") {
                stub_ok(serde_json::json!({
                    "data": { "issue": { "comments": {
                        "nodes": [{
                            "id": "c2", "body": "Second comment", "createdAt": "2026-12-01T13:00:00Z",
                            "url": null, "user": linear_user_json(), "botActor": null, "reactions": []
                        }],
                        "pageInfo": { "hasNextPage": false, "endCursor": null }
                    } } }
                }))
            } else {
                stub_ok(linear_viewer_json())
            }
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let detail = linear_get_issue(&config, "eng-12").await.expect("detail");
        assert_eq!(detail.summary.key, "ENG-12");
        assert_eq!(detail.summary.comment_count, 1);
        assert_eq!(
            detail
                .summary
                .labels
                .iter()
                .map(|label| label.name.as_str())
                .collect::<Vec<_>>(),
            vec!["bug", "urgent"]
        );
        assert_eq!(detail.body, "Body text here");
        assert_eq!(detail.viewer.as_deref(), Some("ada"));
        assert!(detail.viewer_permissions.set_state && detail.viewer_permissions.comment);
        assert_eq!(
            detail
                .states
                .iter()
                .map(|state| state.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Triage", "In Progress", "Done"]
        );
        assert_eq!(detail.comments.len(), 1);
        assert_eq!(detail.comments_cursor.as_deref(), Some("cur-2"));
        let comment_reactions = &detail.comments[0].reactions;
        assert_eq!(comment_reactions.len(), 1);
        assert_eq!(comment_reactions[0].content, "thumbs-up");
        assert_eq!(comment_reactions[0].count, 2);
        assert_eq!(comment_reactions[0].actors, vec!["grace".to_string()]);
        assert!(comment_reactions[0].viewer_has_reacted);
        assert_eq!(detail.reactions.len(), 1);
        assert_eq!(detail.reactions[0].content, "heart");
        assert!(!detail.reactions[0].viewer_has_reacted);
        let kinds: Vec<&str> = detail
            .events
            .iter()
            .map(|event| event.kind.as_str())
            .collect();
        assert!(kinds.contains(&"closed"), "{kinds:?}");
        assert!(kinds.contains(&"labeled"), "{kinds:?}");
        assert!(kinds.contains(&"assigned"), "{kinds:?}");
        assert!(kinds.contains(&"renamed"), "{kinds:?}");
        assert_eq!(detail.linked_pull_requests.len(), 1);
        assert_eq!(detail.linked_pull_requests[0].repository, "acme/widgets");
        assert_eq!(detail.linked_pull_requests[0].number, 7);
        assert_eq!(detail.linked_pull_requests[0].state, "merged");

        let page = linear_list_comments(&config, "ENG-12", Some("cur-2"))
            .await
            .expect("comments");
        assert_eq!(page.comments.len(), 1);
        assert_eq!(page.comments[0].body, "Second comment");
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn linear_error_mapping_scrubs_the_key() {
        // Rate limited: HTTP 400 carrying a RATELIMITED GraphQL error whose
        // message (hostilely) echoes the key, plus the epoch-ms reset header.
        let reset_at = now_ms() + 60_000;
        let stub = start_stub(move |_| StubResponse {
            status: 400,
            headers: vec![(
                "x-ratelimit-requests-reset".to_string(),
                reset_at.to_string(),
            )],
            body: serde_json::json!({
                "errors": [{
                    "message": "slow down linear-secret-token-123",
                    "extensions": { "code": "RATELIMITED" }
                }]
            })
            .to_string(),
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let before = now_ms();
        let err = linear_probe(&config).await.expect_err("rate limited");
        assert_eq!(err.reason, ErrorReason::RateLimited);
        assert!(
            err.retry_at_ms
                .is_some_and(|retry| retry > before && retry <= reset_at)
        );
        assert!(
            !format!("{err}").contains("linear-secret-token-123"),
            "{err}"
        );

        // Authentication: fixed detail, body text never surfaces.
        let stub = start_stub(|_| {
            stub_json(
                200,
                serde_json::json!({
                    "errors": [{
                        "message": "bad key linear-secret-token-123",
                        "extensions": { "code": "AUTHENTICATION_ERROR" }
                    }]
                }),
            )
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let err = linear_probe(&config).await.expect_err("unauthenticated");
        assert_eq!(err.reason, ErrorReason::Unauthenticated);
        assert_eq!(err.detail, "Linear rejected the API key.");
        assert!(!format!("{err}").contains("linear-secret-token-123"));
    }

    #[tokio::test]
    async fn linear_probe_reads_viewer_workspace_and_teams() {
        let stub = start_stub(|_| stub_ok(linear_viewer_json())).await;
        let config = linear_stub_config(&stub.base_url);
        let probe = linear_probe(&config).await.expect("probe");
        assert_eq!(probe.account, "ada");
        assert_eq!(probe.workspace.as_deref(), Some("acme"));
        assert_eq!(probe.scopes.len(), 1);
        assert_eq!(probe.scopes[0].key, "ENG");
        assert_eq!(linear_viewer(&config).await.expect("viewer"), "ada");
    }

    #[tokio::test]
    async fn redirects_and_oversized_bodies_are_refused() {
        let stub = start_stub(|_| StubResponse {
            status: 302,
            headers: vec![(
                "location".to_string(),
                "https://evil.example/phish".to_string(),
            )],
            body: String::new(),
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let err = linear_probe(&config).await.expect_err("redirect refused");
        assert_eq!(err.reason, ErrorReason::Failed);
        assert!(err.detail.contains("redirects are not followed"), "{err}");
        assert_eq!(
            stub.recorded().len(),
            1,
            "exactly one request, to the configured origin only"
        );

        let stub = start_stub(|_| StubResponse {
            status: 200,
            headers: Vec::new(),
            body: "x".repeat(100),
        })
        .await;
        let client = http_client(TrackerKind::Linear, "viewer").expect("client");
        let url = Url::parse(&format!("{}/big", stub.base_url)).expect("url");
        let origin = url_origin(&url);
        let err = send_raw(
            &client,
            TrackerKind::Linear,
            "viewer",
            Method::GET,
            &origin,
            &url,
            None,
            None,
            16,
            &[],
        )
        .await
        .expect_err("oversized refused");
        assert!(err.detail.contains("exceeded"), "{err}");
    }

    #[tokio::test]
    async fn invalid_keys_fail_before_any_network_use() {
        let stub = start_stub(|_| stub_ok(serde_json::json!({ "data": {} }))).await;
        let linear = linear_stub_config(&stub.base_url);
        let err = linear_get_issue(&linear, "not-a-key")
            .await
            .expect_err("bad linear key");
        assert_eq!(err.reason, ErrorReason::NotFound);
        let jira = jira_stub_config(&stub.base_url);
        let err = jira_get_issue(&jira, "nope")
            .await
            .expect_err("bad jira key");
        assert_eq!(err.reason, ErrorReason::NotFound);
        assert_eq!(stub.recorded().len(), 0);
    }

    #[tokio::test]
    async fn linear_writes_resolve_within_the_team() {
        let issue_for_stub = linear_issue_json();
        let stub = start_stub(move |request| {
            let body = &request.body;
            if body.contains("T3IssueCreate") {
                stub_ok(serde_json::json!({
                    "data": { "issueCreate": {
                        "success": true,
                        "issue": { "identifier": "ENG-5", "url": "https://linear.app/acme/issue/ENG-5/new" }
                    } }
                }))
            } else if body.contains("T3CommentCreate") {
                stub_ok(serde_json::json!({ "data": { "commentCreate": { "success": true } } }))
            } else if body.contains("T3IssueUpdate") {
                stub_ok(serde_json::json!({ "data": { "issueUpdate": { "success": true } } }))
            } else if body.contains("T3ReactionCreate") {
                stub_ok(serde_json::json!({ "data": { "reactionCreate": { "success": true } } }))
            } else if body.contains("T3Team") {
                stub_ok(serde_json::json!({
                    "data": {
                        "teams": { "nodes": [{
                            "id": "t1", "key": "ENG", "name": "Engineering",
                            "states": {
                                "nodes": [
                                    { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 },
                                    { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 }
                                ],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "labels": {
                                "nodes": [{ "id": "l1", "name": "bug", "color": null, "description": null }],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "members": {
                                "nodes": [linear_user_json()],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "templates": { "nodes": [] }
                        }] },
                        "issueLabels": {
                            "nodes": [],
                            "pageInfo": { "hasNextPage": false, "endCursor": null }
                        }
                    }
                }))
            } else if body.contains("query T3Issue(") {
                stub_ok(serde_json::json!({ "data": { "issue": issue_for_stub.clone() } }))
            } else {
                stub_ok(linear_viewer_json())
            }
        })
        .await;
        let config = linear_stub_config(&stub.base_url);

        let created = linear_create_issue(
            &config,
            "eng",
            "New bug",
            "It broke",
            &["BUG".to_string()],
            &["ada@example.com".to_string()],
        )
        .await
        .expect("create");
        assert_eq!(created.key, "ENG-5");
        assert_eq!(created.url, "https://linear.app/acme/issue/ENG-5/new");
        let creates = stub.recorded_matching("T3IssueCreate");
        assert_eq!(creates.len(), 1);
        let sent: Value = serde_json::from_str(&creates[0].body).expect("json");
        assert_eq!(sent["variables"]["input"]["teamId"], "t1");
        assert_eq!(sent["variables"]["input"]["labelIds"][0], "l1");
        assert_eq!(sent["variables"]["input"]["assigneeId"], "u1");

        linear_create_comment(&config, "ENG", "ENG-12", "Looking into it")
            .await
            .expect("comment");
        let comments = stub.recorded_matching("T3CommentCreate");
        assert_eq!(comments.len(), 1);
        let sent: Value = serde_json::from_str(&comments[0].body).expect("json");
        assert_eq!(sent["variables"]["input"]["issueId"], "issue-uuid-1");
        assert_eq!(sent["variables"]["input"]["body"], "Looking into it");

        // Wrong team: refused after the read, with no mutation sent.
        let err = linear_create_comment(&config, "OPS", "ENG-12", "nope")
            .await
            .expect_err("wrong team");
        assert!(err.detail.contains("belongs to Linear team ENG"), "{err}");
        assert_eq!(stub.recorded_matching("T3CommentCreate").len(), 1);

        linear_set_state(&config, "ENG", "ENG-12", "Done")
            .await
            .expect("set state");
        let updates = stub.recorded_matching("T3IssueUpdate");
        assert_eq!(updates.len(), 1);
        let sent: Value = serde_json::from_str(&updates[0].body).expect("json");
        assert_eq!(sent["variables"]["id"], "ENG-12");
        assert_eq!(sent["variables"]["input"]["stateId"], "s3");

        linear_set_reaction(&config, "ENG", "ENG-12", None, ReactionContent::Heart, true)
            .await
            .expect("reaction");
        let reactions = stub.recorded_matching("T3ReactionCreate");
        assert_eq!(reactions.len(), 1);
        let sent: Value = serde_json::from_str(&reactions[0].body).expect("json");
        assert_eq!(sent["variables"]["input"]["issueId"], "issue-uuid-1");
        assert_eq!(sent["variables"]["input"]["emoji"], "❤️");
    }

    #[tokio::test]
    async fn linear_templates_map_body_external_and_skip_non_issue() {
        let stub = start_stub(|request| {
            if request.body.contains("T3Team") {
                stub_ok(serde_json::json!({
                    "data": {
                        "teams": { "nodes": [{
                            "id": "t1", "key": "ENG", "name": "Engineering",
                            "states": {
                                "nodes": [{ "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 }],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "labels": {
                                "nodes": [{ "id": "l1", "name": "bug", "color": null, "description": null }],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "members": {
                                "nodes": [linear_user_json()],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            },
                            "templates": { "nodes": [
                                {
                                    "id": "tpl-1", "name": "Bug report",
                                    "description": "Broken things",
                                    "content": "## What happened",
                                    "type": "issue", "hasFormFields": false,
                                    "templateData": "{\"title\":\"Bug: \",\"labelIds\":[\"l1\",\"gone\"],\"assigneeId\":\"u1\"}"
                                },
                                {
                                    "id": "tpl-2", "name": "Intake form",
                                    "description": "Answer the form",
                                    "content": null,
                                    "type": "issue", "hasFormFields": true,
                                    "templateData": {}
                                },
                                {
                                    "id": "tpl-3", "name": "Rich only",
                                    "description": "Rich text",
                                    "content": null,
                                    "type": "issue", "hasFormFields": false,
                                    "templateData": { "descriptionData": { "type": "doc" } }
                                },
                                {
                                    "id": "tpl-4", "name": "Project plan",
                                    "description": "Not an issue",
                                    "content": "Plan body",
                                    "type": "project", "hasFormFields": false,
                                    "templateData": {}
                                }
                            ] }
                        }] },
                        "issueLabels": {
                            "nodes": [{ "id": "l2", "name": "urgent", "color": null, "description": null }],
                            "pageInfo": { "hasNextPage": false, "endCursor": null }
                        }
                    }
                }))
            } else {
                stub_ok(linear_viewer_json())
            }
        })
        .await;
        let config = linear_stub_config(&stub.base_url);
        let list = linear_templates(&config, "eng").await.expect("templates");
        assert!(list.blank_issues_enabled);
        assert_eq!(list.templates.len(), 1);
        let template = &list.templates[0];
        assert_eq!(template.key, "tpl-1");
        assert_eq!(template.name, "Bug report");
        assert_eq!(template.about, "Broken things");
        assert_eq!(template.title, "Bug: ");
        assert_eq!(template.body, "## What happened");
        assert_eq!(template.labels, vec!["bug".to_string()]);
        assert_eq!(template.assignees, vec!["u1".to_string()]);
        let external = list.external_templates.expect("external list");
        assert_eq!(external.len(), 2);
        assert_eq!(external[0].name, "Intake form");
        assert_eq!(external[0].about, "Answer the form");
        assert_eq!(
            external[0].url,
            "https://linear.app/team/ENG/new?template=tpl-2"
        );
        assert_eq!(external[1].name, "Rich only");
    }

    // -- Jira fake-HTTP tests --

    #[tokio::test]
    async fn jira_probe_and_list_search() {
        let stub = start_stub(|request| {
            if request.target.contains("/myself") {
                stub_ok(jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"))
            } else if request.target.contains("/project/search") {
                stub_ok(serde_json::json!({
                    "values": [
                        { "key": "ENG", "name": "Engineering" },
                        { "key": "OPS", "name": "Operations" }
                    ],
                    "total": 2
                }))
            } else if request.target.contains("/search/jql") {
                stub_ok(serde_json::json!({
                    "issues": [jira_issue_json()],
                    "nextPageToken": "tok-2"
                }))
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);

        let probe = jira_probe(&config).await.expect("probe");
        assert_eq!(probe.account, "Ada Lovelace");
        assert_eq!(probe.workspace.as_deref(), Some("127.0.0.1"));
        assert_eq!(
            probe
                .scopes
                .iter()
                .map(|scope| scope.key.as_str())
                .collect::<Vec<_>>(),
            vec!["ENG", "OPS"]
        );
        let expected_basic = format!(
            "Basic {}",
            BASE64_STANDARD.encode("ada@example.com:jira-secret-token-456")
        );
        assert_eq!(
            stub.recorded()[0].header("authorization"),
            Some(expected_basic.as_str())
        );

        let input = IssueListInput {
            state: IssueListState::Open,
            query: Some("ENG-12".to_string()),
            labels: vec!["bug".to_string()],
            limit: 5,
            ..IssueListInput::default()
        };
        let page = jira_list_issues(&config, "eng", &input)
            .await
            .expect("list");
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_cursor.as_deref(), Some("tok-2"));
        let item = &page.items[0];
        assert_eq!(item.tracker, TrackerKind::Jira);
        assert_eq!(item.host, "atlassian.net");
        assert_eq!(item.scope, "ENG");
        assert_eq!(item.key, "ENG-12");
        assert_eq!(item.url, format!("{}/browse/ENG-12", stub.base_url));
        assert_eq!(item.state.category, IssueStateCategory::Open);
        assert_eq!(item.created_at, "2026-12-01T10:00:00.000+00:00");
        assert_eq!(item.author.as_ref().expect("author").login, "Ada Lovelace");
        assert_eq!(item.labels.len(), 1);

        let searches = stub.recorded_matching("/search/jql");
        assert_eq!(searches.len(), 1);
        let sent: Value = serde_json::from_str(&searches[0].body).expect("json");
        let jql = sent["jql"].as_str().expect("jql");
        assert!(jql.contains("project = \"ENG\""), "{jql}");
        assert!(jql.contains("statusCategory != Done"), "{jql}");
        assert!(jql.contains("labels = \"bug\""), "{jql}");
        assert!(
            jql.contains("(text ~ \"ENG-12\" OR key = \"ENG-12\")"),
            "{jql}"
        );
        assert!(jql.ends_with("ORDER BY updated DESC"), "{jql}");
        assert_eq!(sent["maxResults"], 5);
        assert!(
            sent["fields"]
                .as_array()
                .expect("fields")
                .iter()
                .any(|f| f == "summary")
        );
    }

    #[tokio::test]
    async fn jira_detail_and_comment_pages() {
        let detail_issue = serde_json::json!({
            "id": "10012",
            "key": "ENG-12",
            "fields": {
                "summary": "Fix the frobnicate",
                "status": { "name": "Done", "statusCategory": { "key": "done" } },
                "project": { "key": "ENG", "projectTypeKey": "service_desk" },
                "reporter": jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"),
                "assignee": null,
                "labels": [],
                "created": "2026-12-01T10:00:00.000+0000",
                "updated": "2026-12-02T11:00:00.000+0000",
                "resolutiondate": "2026-12-02T11:00:00.000+0000",
                "description": {
                    "type": "doc", "version": 1,
                    "content": [
                        { "type": "heading", "attrs": { "level": 1 }, "content": [
                            { "type": "text", "text": "Summary" }
                        ]},
                        { "type": "paragraph", "content": [
                            { "type": "text", "text": "It " },
                            { "type": "text", "text": "broke", "marks": [{ "type": "strong" }] },
                            { "type": "text", "text": "." }
                        ]}
                    ]
                }
            },
            "transitions": [
                { "id": "31", "name": "Done", "to": { "name": "Done", "statusCategory": { "key": "done" } } },
                { "id": "11", "name": "Start", "to": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } } }
            ],
            "changelog": { "histories": [{
                "id": "h1",
                "author": jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"),
                "created": "2026-12-02T11:00:00.000+0000",
                "items": [
                    { "field": "status", "fromString": "In Progress", "toString": "Done" },
                    { "field": "resolution", "fromString": null, "toString": "Done" }
                ]
            }] }
        });
        let first_comment = |id: &str, text: &str, internal_note: bool| {
            serde_json::json!({
                "id": id,
                "author": jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"),
                "body": { "type": "doc", "version": 1, "content": [
                    { "type": "paragraph", "content": [{ "type": "text", "text": text }] }
                ]},
                "created": "2026-12-01T12:00:00.000+0000",
                "jsdPublic": !internal_note
            })
        };
        let detail_for_stub = detail_issue.clone();
        let stub = start_stub(move |request| {
            if request.target.contains("/mypermissions") {
                stub_ok(serde_json::json!({
                    "permissions": {
                        "TRANSITION_ISSUES": { "havePermission": true },
                        "ADD_COMMENTS": { "havePermission": true },
                        "EDIT_ISSUES": { "havePermission": false },
                        "ASSIGN_ISSUES": { "havePermission": true }
                    }
                }))
            } else if request.target.contains("/comment") {
                if request.target.contains("startAt=1") {
                    stub_ok(serde_json::json!({
                        "comments": [first_comment("c2", "Second note", false)],
                        "total": 2
                    }))
                } else {
                    stub_ok(serde_json::json!({
                        "comments": [first_comment("c1", "First note", true)],
                        "total": 2
                    }))
                }
            } else if request.target.contains("/myself") {
                stub_ok(jira_user_json("u-ada", "Ada Lovelace", "ada@example.com"))
            } else if request.target.contains("/issue/ENG-12") {
                stub_ok(detail_for_stub.clone())
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let detail = jira_get_issue(&config, "eng-12").await.expect("detail");
        assert_eq!(detail.summary.state.category, IssueStateCategory::Closed);
        assert_eq!(
            detail.summary.closed_at.as_deref(),
            Some("2026-12-02T11:00:00.000+00:00")
        );
        assert_eq!(detail.summary.comment_count, 2);
        assert!(detail.body.contains("# Summary"), "{}", detail.body);
        assert!(detail.body.contains("It **broke**."), "{}", detail.body);
        assert_eq!(detail.viewer.as_deref(), Some("Ada Lovelace"));
        assert!(detail.viewer_permissions.set_state);
        assert!(detail.viewer_permissions.comment);
        assert!(!detail.viewer_permissions.edit);
        assert!(!detail.viewer_permissions.labels);
        assert!(detail.viewer_permissions.assignees);
        assert_eq!(
            detail
                .states
                .iter()
                .map(|state| state.name.as_str())
                .collect::<Vec<_>>(),
            vec!["In Progress", "Done"]
        );
        assert!(detail.comment_audiences);
        assert_eq!(detail.comments.len(), 1);
        assert_eq!(detail.comments[0].body, "First note");
        assert!(detail.comments[0].internal);
        assert_eq!(
            detail.comments[0].url.as_deref(),
            Some(format!("{}/browse/ENG-12?focusedCommentId=c1", stub.base_url).as_str())
        );
        assert_eq!(detail.comments_cursor.as_deref(), Some("1"));
        // One closed event: the status change carries it, the resolution
        // item beside it adds none (upstream's toEvents).
        assert_eq!(detail.events.len(), 1);
        assert_eq!(detail.events[0].kind, "closed");

        let page = jira_list_comments(&config, "ENG-12", Some("1"))
            .await
            .expect("comments");
        assert_eq!(page.comments.len(), 1);
        assert_eq!(page.comments[0].body, "Second note");
        assert!(!page.comments[0].internal);
        assert_eq!(page.next_cursor, None);
    }

    #[tokio::test]
    async fn jira_search_retries_without_a_key_reference_and_errors_map() {
        // A query naming a missing key is refused whole; the retry without
        // the key clause succeeds (upstream's fallback).
        let search_calls = Arc::new(AtomicUsize::new(0));
        let counter = search_calls.clone();
        let stub = start_stub(move |request| {
            if request.target.contains("/search/jql") {
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    stub_json(
                        400,
                        serde_json::json!({ "errorMessages": ["bad key ENG-99"] }),
                    )
                } else {
                    stub_ok(serde_json::json!({ "issues": [], "nextPageToken": null }))
                }
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let input = IssueListInput {
            query: Some("ENG-99".to_string()),
            ..IssueListInput::default()
        };
        let page = jira_list_issues(&config, "ENG", &input)
            .await
            .expect("retry succeeds");
        assert!(page.items.is_empty());
        let searches = stub.recorded_matching("/search/jql");
        assert_eq!(searches.len(), 2);
        let first: Value = serde_json::from_str(&searches[0].body).expect("json");
        let second: Value = serde_json::from_str(&searches[1].body).expect("json");
        assert!(
            first["jql"]
                .as_str()
                .expect("jql")
                .contains("key = \"ENG-99\"")
        );
        assert!(!second["jql"].as_str().expect("jql").contains("key ="));

        // 401: fixed detail, and neither the token nor its Basic form leaks.
        let stub = start_stub(|_| {
            stub_json(
                401,
                serde_json::json!({ "errorMessages": ["rejected jira-secret-token-456"] }),
            )
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let err = jira_viewer(&config).await.expect_err("401");
        assert_eq!(err.reason, ErrorReason::Unauthenticated);
        let basic = BASE64_STANDARD.encode("ada@example.com:jira-secret-token-456");
        assert!(!format!("{err}").contains("jira-secret-token-456"), "{err}");
        assert!(!format!("{err}").contains(&basic), "{err}");

        // 429 with Retry-After seconds becomes epoch-ms.
        let stub = start_stub(|_| StubResponse {
            status: 429,
            headers: vec![("retry-after".to_string(), "90".to_string())],
            body: serde_json::json!({ "errorMessages": ["slow down"] }).to_string(),
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let before = now_ms();
        let err = jira_list_issues(&config, "ENG", &IssueListInput::default())
            .await
            .expect_err("429");
        assert_eq!(err.reason, ErrorReason::RateLimited);
        let retry_at = err.retry_at_ms.expect("retry at");
        assert!(
            retry_at >= before + 89_000 && retry_at <= before + 91_000,
            "{retry_at} vs {before}"
        );
    }

    #[tokio::test]
    async fn jira_writes_create_comment_and_transition() {
        let transition_reads = Arc::new(AtomicUsize::new(0));
        let counter = transition_reads.clone();
        let stub = start_stub(move |request| {
            let target = &request.target;
            if target.contains("/issue/createmeta/") {
                stub_ok(serde_json::json!({
                    "issueTypes": [
                        { "id": "10009", "name": "Bug", "subtask": false },
                        { "id": "10001", "name": "Task", "subtask": false }
                    ]
                }))
            } else if target.contains("/user/assignable/search") {
                if target.contains("startAt=100") {
                    stub_ok(serde_json::json!([]))
                } else {
                    stub_ok(serde_json::json!([
                        jira_user_json("u-ada", "Ada Lovelace", "ada@example.com")
                    ]))
                }
            } else if request.method == "POST" && target == "/rest/api/3/issue" {
                stub_json(
                    201,
                    serde_json::json!({ "id": "10009", "key": "ENG-9" }),
                )
            } else if target.contains("fields=project") {
                stub_ok(serde_json::json!({
                    "id": "10009", "key": "ENG-9",
                    "fields": { "project": { "key": "ENG", "projectTypeKey": "service_desk" } }
                }))
            } else if request.method == "POST" && target.contains("/comment") {
                stub_json(201, serde_json::json!({ "id": "c9" }))
            } else if request.method == "POST" && target.contains("/transitions") {
                StubResponse { status: 204, headers: Vec::new(), body: String::new() }
            } else if request.method == "GET" && target.contains("/issue/ENG-9") {
                let first_read = counter.fetch_add(1, Ordering::SeqCst) == 0;
                let transitions = if first_read {
                    serde_json::json!([
                        { "id": "31", "name": "Done", "to": { "name": "Done", "statusCategory": { "key": "done" } } }
                    ])
                } else {
                    serde_json::json!([
                        { "id": "31", "name": "Resolve Issue", "to": { "name": "Done", "statusCategory": { "key": "done" } } },
                        { "id": "32", "name": "Close Issue", "to": { "name": "Done", "statusCategory": { "key": "done" } } }
                    ])
                };
                stub_ok(serde_json::json!({
                    "id": "10009",
                    "key": "ENG-9",
                    "fields": {
                        "summary": "New bug",
                        "status": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } },
                        "project": { "key": "ENG", "projectTypeKey": "service_desk" },
                        "created": "2026-12-01T10:00:00.000+0000",
                        "updated": "2026-12-01T10:00:00.000+0000",
                        "description": null
                    },
                    "transitions": transitions
                }))
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);

        let created = jira_create_issue(
            &config,
            "eng",
            "New bug",
            "Line one\nline two\n\nSecond",
            &["bug".to_string()],
            &["Ada Lovelace".to_string()],
            None,
        )
        .await
        .expect("create");
        assert_eq!(created.key, "ENG-9");
        assert_eq!(created.url, format!("{}/browse/ENG-9", stub.base_url));
        let creates: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST" && request.target == "/rest/api/3/issue")
            .collect();
        assert_eq!(creates.len(), 1);
        let sent: Value = serde_json::from_str(&creates[0].body).expect("json");
        assert_eq!(sent["fields"]["project"]["key"], "ENG");
        assert_eq!(
            sent["fields"]["issuetype"]["id"], "10001",
            "Task type preferred"
        );
        assert_eq!(sent["fields"]["labels"][0], "bug");
        assert_eq!(sent["fields"]["assignee"]["accountId"], "u-ada");
        let description = &sent["fields"]["description"];
        assert_eq!(description["type"], "doc");
        assert_eq!(description["content"][0]["content"][1]["type"], "hardBreak");
        assert_eq!(description["content"][1]["content"][0]["text"], "Second");

        jira_add_comment(
            &config,
            "ENG",
            "ENG-9",
            "Thanks",
            Some(CommentAudience::Public),
        )
        .await
        .expect("comment");
        let comments: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST" && request.target.contains("/comment"))
            .collect();
        assert_eq!(comments.len(), 1);
        let sent: Value = serde_json::from_str(&comments[0].body).expect("json");
        assert_eq!(sent["body"]["type"], "doc");
        assert_eq!(sent["properties"][0]["key"], "sd.public.comment");
        assert_eq!(sent["properties"][0]["value"]["internal"], false);

        jira_set_state(&config, "ENG", "ENG-9", "Done")
            .await
            .expect("transition");
        let moves: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST" && request.target.contains("/transitions"))
            .collect();
        assert_eq!(moves.len(), 1);
        let sent: Value = serde_json::from_str(&moves[0].body).expect("json");
        assert_eq!(sent["transition"]["id"], "31");

        // Ambiguous reach: refused, and no second move is sent.
        let err = jira_set_state(&config, "ENG", "ENG-9", "Done")
            .await
            .expect_err("ambiguous");
        assert!(err.detail.contains("Several moves reach"), "{err}");
        assert!(err.detail.contains("Resolve Issue"), "{err}");
        let moves_after: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "POST" && request.target.contains("/transitions"))
            .collect();
        assert_eq!(moves_after.len(), 1);
    }

    #[tokio::test]
    async fn jira_update_refuses_unwritable_descriptions() {
        let stub = start_stub(|request| {
            if request.method == "PUT" {
                StubResponse { status: 204, headers: Vec::new(), body: String::new() }
            } else if request.target.contains("/issue/ENG-2") {
                stub_ok(serde_json::json!({
                    "id": "2", "key": "ENG-2",
                    "fields": {
                        "summary": "With media",
                        "status": { "name": "Todo", "statusCategory": { "key": "new" } },
                        "created": "2026-12-01T10:00:00.000+0000",
                        "updated": "2026-12-01T10:00:00.000+0000",
                        "description": { "type": "doc", "content": [{ "type": "mediaSingle", "attrs": {}, "content": [] }] }
                    }
                }))
            } else if request.target.contains("/issue/ENG-1") {
                stub_ok(serde_json::json!({
                    "id": "1", "key": "ENG-1",
                    "fields": {
                        "summary": "Plain",
                        "status": { "name": "Todo", "statusCategory": { "key": "new" } },
                        "created": "2026-12-01T10:00:00.000+0000",
                        "updated": "2026-12-01T10:00:00.000+0000",
                        "description": { "type": "doc", "content": [
                            { "type": "paragraph", "content": [{ "type": "text", "text": "old" }] }
                        ] }
                    }
                }))
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let patch = IssueUpdatePatch {
            title: Some("Renamed".to_string()),
            body: Some("Replacement body".to_string()),
            ..IssueUpdatePatch::default()
        };
        jira_update_issue(&config, "ENG", "ENG-1", &patch)
            .await
            .expect("update plain");
        let puts: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .collect();
        assert_eq!(puts.len(), 1);
        let sent: Value = serde_json::from_str(&puts[0].body).expect("json");
        assert_eq!(sent["fields"]["summary"], "Renamed");
        assert_eq!(sent["fields"]["description"]["type"], "doc");

        let err = jira_update_issue(&config, "ENG", "ENG-2", &patch)
            .await
            .expect_err("unwritable refused");
        assert!(err.detail.contains("Edit it in Jira"), "{err}");
        let puts_after: Vec<RecordedRequest> = stub
            .recorded()
            .into_iter()
            .filter(|request| request.method == "PUT")
            .collect();
        assert_eq!(puts_after.len(), 1, "no PUT for the unwritable description");
    }

    #[tokio::test]
    async fn jira_candidates_read_labels_and_people() {
        let stub = start_stub(|request| {
            if request.target.contains("/label") {
                if request.target.contains("startAt=100") {
                    stub_ok(serde_json::json!({ "values": [] }))
                } else {
                    // A short page ends the catalogue in one read.
                    stub_ok(serde_json::json!({ "values": ["bug", "urgent"] }))
                }
            } else if request.target.contains("/user/assignable/search") {
                if request.target.contains("startAt=100") {
                    stub_ok(serde_json::json!([]))
                } else {
                    stub_ok(serde_json::json!([jira_user_json(
                        "u-ada",
                        "Ada Lovelace",
                        "ada@example.com"
                    )]))
                }
            } else {
                stub_json(404, serde_json::json!({ "errorMessages": ["unexpected"] }))
            }
        })
        .await;
        let config = jira_stub_config(&stub.base_url);
        let candidates = jira_candidates(&config, "ENG", None)
            .await
            .expect("candidates");
        assert_eq!(candidates.labels.len(), 2);
        assert_eq!(candidates.assignees.len(), 1);
        assert_eq!(candidates.assignees[0].id, "u-ada");
        assert!(candidates.assignee_search);
        assert!(!candidates.truncated);
    }
}
