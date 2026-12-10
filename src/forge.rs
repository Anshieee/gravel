//! Explicit, authenticated GitHub issue / pull-request operations through
//! the installed GitHub CLI (`gh`).
//!
//! Safety model:
//! - This module is only ever invoked at a user's explicit request (for
//!   example from a UI action). Nothing here runs automatically, polls, or
//!   touches the network except through the single `gh` invocation the
//!   caller asked for.
//! - `gh` (and `git`, for local head resolution) is executed directly with
//!   an argument vector — never through a shell — with stdin closed and
//!   prompts disabled (`GH_PROMPT_DISABLED=1`, `GIT_TERMINAL_PROMPT=0`), so
//!   `gh` cannot block waiting for input or open an editor.
//! - The repository is always the one for the caller-supplied working
//!   directory: commands run with that `cwd` and the ambient `GH_REPO`
//!   override is removed, so a stray environment variable cannot silently
//!   retarget operations at another repository.
//! - Listing is read-only. Pull-request creation is the only mutating
//!   operation, and it never pushes, commits, or merges: the current
//!   branch must already be known on a remote (via its configured upstream
//!   or an existing remote-tracking ref) and that remote head is passed to
//!   `gh pr create --head=...` explicitly. If no remote head is known, the
//!   call fails before `gh` is run, with an explanation.
//! - Every subprocess run is bounded by a timeout and a per-stream output
//!   cap; on timeout the child (and its process group, on Unix) is killed.
//!   Truncated list output is refused rather than parsed partially.
//! - Credentials are never read, passed, or logged by this module: `gh`
//!   uses its own configuration / token environment inherited from the
//!   process environment. Bodies, titles, and subprocess output are not
//!   written to logs, and error snippets are scrubbed of token-shaped
//!   substrings before being returned.
//!
//! The `gh` / `git` programs default to `gh` / `git` on `PATH`. They can be
//! overridden with the `WORKBENCH_GH_BIN` / `WORKBENCH_GIT_BIN` environment
//! variables, which exist primarily so tests can substitute isolated fake
//! binaries; production callers should not set them.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

/// Maximum number of issues / pull requests requested in one listing.
pub(crate) const LIST_LIMIT: u32 = 50;
/// Timeout for a single `gh` listing call.
pub(crate) const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for `gh pr create`.
pub(crate) const CREATE_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for the local `git` queries used to resolve the remote head.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum bytes captured per stream from a listing call.
pub(crate) const MAX_LIST_OUTPUT_BYTES: usize = 1_048_576;
/// Maximum bytes captured per stream from `gh pr create`.
pub(crate) const MAX_CREATE_OUTPUT_BYTES: usize = 262_144;
/// Maximum bytes captured per stream from local `git` queries.
pub(crate) const MAX_GIT_OUTPUT_BYTES: usize = 65_536;
/// Maximum accepted pull-request body size (bytes).
pub(crate) const MAX_BODY_BYTES: usize = 100_000;
/// Maximum accepted pull-request title length (chars).
pub(crate) const MAX_TITLE_CHARS: usize = 1_000;

const PR_FIELDS: &str = "number,title,url,state,isDraft,author,createdAt,updatedAt,headRefName,baseRefName,labels,mergeable,reviewDecision,statusCheckRollup,body";
/// List fields including review-request/last-review logins for the
/// `pullRequests.list` involvement + `viewerReviewRequested` reads.
/// Older `gh` builds reject unknown fields, so list reads retry with
/// `PR_FIELDS` on failure (the logins then simply stay empty).
const PR_FIELDS_WITH_REVIEW: &str = "number,title,url,state,isDraft,author,createdAt,updatedAt,headRefName,baseRefName,labels,mergeable,reviewDecision,statusCheckRollup,body,reviewRequests,latestReviews";
/// Fields for `gh pr view` summary reads. This mirrors the upstream GitHub
/// `PullRequestSummary` GraphQL selection
/// (`packages/source-control-github/src/server/pullRequestBatches.graphql`:
/// number/title/url/state/isDraft/mergeable/reviewDecision/additions/
/// deletions/changedFiles/updatedAt/mergedAt/closedAt/headRefName/
/// baseRefName/author), plus `statusCheckRollup` (the per-check form of the
/// upstream commits-rollup state) and `headRefOid` (the summary contract's
/// optional `headSha`). Stack fields are not requested: `gh` exposes no
/// stack membership, and upstream only reads them on github.com.
const PR_VIEW_FIELDS: &str = "number,title,url,state,isDraft,headRefName,baseRefName,author,additions,deletions,changedFiles,reviewDecision,mergeable,statusCheckRollup,createdAt,updatedAt,closedAt,mergedAt,headRefOid";
/// Summary fields plus `latestReviews` for the review-decision
/// fallback; summary reads retry with `PR_VIEW_FIELDS` on older `gh`.
const PR_VIEW_FIELDS_WITH_REVIEWS: &str = "number,title,url,state,isDraft,headRefName,baseRefName,author,additions,deletions,changedFiles,reviewDecision,mergeable,statusCheckRollup,createdAt,updatedAt,closedAt,mergedAt,headRefOid,latestReviews,autoMergeRequest";
/// Fields for `gh pr view` line-stat reads, mirroring the upstream
/// `PullRequestStats` GraphQL selection (additions/deletions only). GitHub
/// listings omit counts because they cost a separate read upstream; the
/// same separation applies here.
const PR_STATS_FIELDS: &str = "additions,deletions";
/// Fields for `gh pr view` detail reads: the summary selection plus body,
/// labels (name/color/description) — checks ride the roll-up already in
/// `PR_VIEW_FIELDS`. Reviewers/access come from one GraphQL read.
const PR_DETAIL_FIELDS: &str =
    "number,title,url,state,isDraft,headRefName,baseRefName,author,additions,deletions,changedFiles,reviewDecision,mergeable,statusCheckRollup,createdAt,updatedAt,closedAt,mergedAt,headRefOid,body,labels";
/// GraphQL supplement for detail reads, mirroring upstream's
/// `PullRequestCore` selections (repo merge settings, viewer access,
/// review requests, base comparison, merged-by).
const PR_DETAIL_GRAPHQL: &str = "query($owner: String!, $name: String!, $number: Int!, $headRef: String!) { repository(owner: $owner, name: $name) { mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed autoMergeAllowed viewerPermission pullRequest(number: $number) { viewerCanUpdate viewerDidAuthor viewerCanUpdateBranch maintainerCanModify mergeStateStatus isCrossRepository autoMergeRequest { mergeMethod } baseRef { compare(head: $headRef) { behindBy } } headRef { name } headRepository { nameWithOwner viewerPermission } headRepositoryOwner { __typename } mergedBy { login } mergeCommit { oid } reviewRequests(first: 100) { nodes { requestedReviewer { __typename ... on User { login } ... on Bot { login } ... on Team { slug name organization { login } } } } } } } }";
const ISSUE_FIELDS: &str =
    "number,title,url,state,author,createdAt,updatedAt,labels,assignees,body";

// ---------------------------------------------------------------------------
// Public data types (shapes returned by `gh ... --json`, normalised)
// ---------------------------------------------------------------------------

/// A GitHub user as reported by `gh` (login plus optional display name).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Aggregate roll-up of a pull request's status checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    /// Total number of checks in the roll-up.
    pub total: usize,
    /// Checks that succeeded.
    pub passed: usize,
    /// Checks that failed.
    pub failed: usize,
    /// Checks still running / queued.
    pub pending: usize,
    /// Checks that were skipped.
    pub skipped: usize,
    /// Checks in a state this module does not classify.
    pub other: usize,
    /// Human-readable summary, e.g. `"3 passed, 1 failed, 1 pending"`.
    pub summary: String,
}

/// One open pull request in the repository at the requested directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub number: i64,
    pub title: String,
    pub url: String,
    /// `"OPEN"` / `"CLOSED"` / `"MERGED"` as reported by `gh`.
    #[serde(default)]
    pub state: String,
    /// Whether the pull request is a draft.
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub author: Option<Author>,
    /// ISO-8601 timestamps as reported by `gh`.
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub head_ref_name: Option<String>,
    #[serde(default)]
    pub base_ref_name: Option<String>,
    /// Label names (not full label objects).
    #[serde(default)]
    pub labels: Vec<String>,
    /// `"MERGEABLE"` / `"CONFLICTING"` / `"UNKNOWN"` as reported by `gh`.
    #[serde(default)]
    pub mergeable: Option<String>,
    /// `"APPROVED"` / `"CHANGES_REQUESTED"` / `"REVIEW_REQUIRED"` / …
    #[serde(default)]
    pub review_decision: Option<String>,
    /// Roll-up of status checks, when `gh` reported any.
    #[serde(default)]
    pub check_summary: Option<CheckSummary>,
    #[serde(default)]
    pub body: Option<String>,
    /// Logins with a pending review request (`gh` `reviewRequests`),
    /// when the list read could fetch them.
    #[serde(default)]
    pub review_request_logins: Vec<String>,
    /// Logins that authored the latest reviews (`gh` `latestReviews`).
    #[serde(default)]
    pub latest_review_logins: Vec<String>,
}

/// Author of a single pull request as reported by `gh pr view`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrSummaryAuthor {
    pub login: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
}

/// Summary of one pull request (any state) from `gh pr view`, normalised to
/// the upstream `PullRequestSummary` vocabulary: `state` is already
/// `"open"` / `"closed"` / `"merged"` (a non-empty `mergedAt` wins, as in
/// upstream `toState`), `review_decision` is `"approved"` /
/// `"changes-requested"` / `"review-required"` when GitHub reports one,
/// and `checks_state` is `"passing"` / `"failing"` / `"pending"` rolled up
/// from the status check roll-up (upstream `rollupCheckStatuses`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrSummary {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: String,
    pub is_draft: bool,
    pub head_ref_name: String,
    pub base_ref_name: String,
    #[serde(default)]
    pub closed_at: Option<String>,
    #[serde(default)]
    pub merged_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    pub updated_at: String,
    #[serde(default)]
    pub author: Option<PrSummaryAuthor>,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    #[serde(default)]
    pub review_decision: Option<String>,
    #[serde(default)]
    pub checks_state: Option<String>,
    /// `"MERGEABLE"` / `"CONFLICTING"` / `"UNKNOWN"` as reported by `gh`.
    #[serde(default)]
    pub mergeable: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    /// Auto-merge state from `autoMergeRequest` (upstream summary fields).
    #[serde(default)]
    pub auto_merge_enabled: bool,
    #[serde(default)]
    pub auto_merge_method: Option<String>,
}

/// One label on a pull request detail read (upstream `PullRequestLabel`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDetailLabel {
    pub name: String,
    pub color: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// One status check on a pull request detail read (upstream
/// `PullRequestCheck`): `status` is the upstream literal vocabulary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDetailCheck {
    pub name: String,
    pub status: String,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// One requested reviewer (upstream `PullRequestActor`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDetailReviewer {
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_bot: bool,
}

/// Viewer access facts behind upstream `gitHubViewerPermissions` and the
/// detail merge capabilities, from one GraphQL read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrDetailAccess {
    pub merge_allowed: bool,
    pub squash_allowed: bool,
    pub rebase_allowed: bool,
    pub auto_merge_allowed: bool,
    pub viewer_permission: Option<String>,
    pub head_viewer_permission: Option<String>,
    pub viewer_can_update: bool,
    pub viewer_did_author: bool,
    pub viewer_can_update_branch: bool,
    pub maintainer_can_modify: Option<bool>,
    pub can_edit_maintainer_edits: bool,
    pub can_merge_now: bool,
    pub auto_merge_enabled: bool,
    pub auto_merge_method: Option<String>,
    pub behind_by: Option<i64>,
    pub head_repository_name_with_owner: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub merged_by_login: Option<String>,
}

/// Full pull request detail: the `gh pr view` core (any state, real counts)
/// plus body/labels/checks from the same read and the GraphQL access facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDetail {
    pub summary: PrSummary,
    pub body: String,
    pub labels: Vec<PrDetailLabel>,
    pub checks: Vec<PrDetailCheck>,
    pub reviewers: Vec<PrDetailReviewer>,
    pub access: PrDetailAccess,
}

/// Line counts for one pull request from `gh pr view`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrStats {
    pub additions: i64,
    pub deletions: i64,
}

/// One open issue in the repository at the requested directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub number: i64,
    pub title: String,
    pub url: String,
    /// `"OPEN"` / `"CLOSED"` as reported by `gh`.
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub author: Option<Author>,
    /// ISO-8601 timestamps as reported by `gh`.
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    /// Label names (not full label objects).
    #[serde(default)]
    pub labels: Vec<String>,
    /// Assignee logins.
    #[serde(default)]
    pub assignees: Vec<String>,
    #[serde(default)]
    pub body: Option<String>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// List open pull requests for the GitHub repository that the checkout at
/// `cwd` belongs to, via the authenticated `gh` CLI.
pub(crate) async fn pull_requests(cwd: &Path) -> anyhow::Result<Vec<PullRequest>> {
    pull_requests_with_program(cwd, &gh_program()).await
}

/// List pull requests in one upstream list state (`all`, `open`,
/// `closed`, `merged`). `gh pr list --state` predates merged support on
/// some builds, so merged reads list closed and filter client-side and
/// `all` merges the open and closed reads (deduped by number).
pub(crate) async fn pull_requests_for_state(
    cwd: &Path,
    state: &str,
) -> anyhow::Result<Vec<PullRequest>> {
    let gh = gh_program();
    match state {
        "open" | "" => pull_requests_with_program(cwd, &gh).await,
        "closed" => pull_requests_with_program_state(cwd, &gh, "closed").await,
        "merged" => {
            let closed = pull_requests_with_program_state(cwd, &gh, "closed").await?;
            Ok(closed
                .into_iter()
                .filter(|pr| pr.state.trim().eq_ignore_ascii_case("MERGED"))
                .collect())
        }
        "all" => {
            let mut all = pull_requests_with_program(cwd, &gh).await?;
            let closed = pull_requests_with_program_state(cwd, &gh, "closed").await?;
            for pr in closed {
                if !all.iter().any(|existing| existing.number == pr.number) {
                    all.push(pr);
                }
            }
            Ok(all)
        }
        other => bail!("invalid pull request list state: {other}"),
    }
}

/// List open issues for the GitHub repository that the checkout at `cwd`
/// belongs to, via the authenticated `gh` CLI.
pub(crate) async fn issues(cwd: &Path) -> anyhow::Result<Vec<Issue>> {
    issues_with_program(cwd, &gh_program()).await
}

/// Summary of pull request `number` (open, closed, or merged) for the
/// GitHub repository at `cwd`, via a single read-only `gh pr view`.
pub(crate) async fn pr_summary(cwd: &Path, number: i64) -> Result<PrSummary> {
    pr_summary_with_program(cwd, &gh_program(), number).await
}

/// Full detail for pull request `number` (any state) in `repository`
/// (`owner/name`): counts/summary from `gh pr view`, access facts and
/// reviewers from one GraphQL read.
pub(crate) async fn pr_detail(
    cwd: &Path,
    number: i64,
    repository: &str,
) -> Result<PrDetail> {
    pr_detail_with_program(cwd, &gh_program(), number, repository).await
}

/// Addition/deletion counts for pull request `number` via `gh pr view`.
/// This is the read upstream serves separately from listings
/// (`pullRequests.listStats`), because GitHub line counts are not part of
/// the listing rows.
pub(crate) async fn pr_stats(cwd: &Path, number: i64) -> Result<PrStats> {
    pr_stats_with_program(cwd, &gh_program(), number).await
}

/// Publish the checkout at `cwd` as a new GitHub repository via `gh`,
/// pushing the current branch to `remote_name`. Returns the repository URL.
pub(crate) async fn publish_repository(
    cwd: &Path,
    name: &str,
    visibility: &str,
    remote_name: &str,
) -> Result<String> {
    anyhow::ensure!(
        matches!(visibility, "public" | "private"),
        "visibility must be public or private"
    );
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh repo create",
        &[
            "repo".into(),
            "create".into(),
            name.to_string(),
            format!("--{visibility}"),
            "--source=.".into(),
            format!("--remote={remote_name}"),
            "--push".into(),
        ],
        CREATE_TIMEOUT,
        MAX_CREATE_OUTPUT_BYTES,
    )
    .await?;
    let text = String::from_utf8_lossy(&raw.stdout).into_owned()
        + &String::from_utf8_lossy(&raw.stderr);
    text.split_whitespace()
        .find(|token| token.starts_with("https://github.com/"))
        .map(|token| token.trim_end_matches('.').to_string())
        .context("GitHub reported success without a repository URL")
}

/// Comment on a pull request via `gh pr comment`.
pub(crate) async fn pr_comment(cwd: &Path, number: i64, body: &str) -> Result<()> {
    use std::io::Write;
    let mut description = tempfile::NamedTempFile::new()?;
    description.write_all(body.as_bytes())?;
    run_gh(
        cwd,
        &gh_program(),
        "gh pr comment",
        &[
            "pr".into(),
            "comment".into(),
            number.to_string(),
            format!("--body-file={}", description.path().to_string_lossy()),
        ],
        CREATE_TIMEOUT,
        MAX_CREATE_OUTPUT_BYTES,
    )
    .await?;
    Ok(())
}

/// Edit a pull request's title/body via `gh pr edit`.
pub(crate) async fn pr_update(
    cwd: &Path,
    number: i64,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<()> {
    use std::io::Write;
    let mut args: Vec<String> = vec!["pr".into(), "edit".into(), number.to_string()];
    if let Some(title) = title {
        args.push(format!("--title={title}"));
    }
    let mut description = None;
    if let Some(body) = body {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(body.as_bytes())?;
        args.push(format!("--body-file={}", file.path().to_string_lossy()));
        description = Some(file);
    }
    let _ = &description;
    run_gh(cwd, &gh_program(), "gh pr edit", &args, CREATE_TIMEOUT, MAX_CREATE_OUTPUT_BYTES)
        .await?;
    Ok(())
}

/// Add or remove labels on a pull request via `gh pr edit`.
pub(crate) async fn pr_set_labels(
    cwd: &Path,
    number: i64,
    labels: &[String],
    applied: bool,
) -> Result<()> {
    let flag = if applied { "--add-label" } else { "--remove-label" };
    let mut args: Vec<String> = vec!["pr".into(), "edit".into(), number.to_string()];
    for label in labels {
        args.push(flag.into());
        args.push(label.clone());
    }
    run_gh(cwd, &gh_program(), "gh pr edit", &args, CREATE_TIMEOUT, MAX_CREATE_OUTPUT_BYTES)
        .await?;
    Ok(())
}

/// Request or remove reviewers via `gh pr edit --add-reviewer/--remove-reviewer`.
pub(crate) async fn pr_request_reviewers(
    cwd: &Path,
    number: i64,
    reviewers: &[String],
    requested: bool,
) -> Result<()> {
    let flag = if requested {
        "--add-reviewer"
    } else {
        "--remove-reviewer"
    };
    let mut args: Vec<String> = vec!["pr".into(), "edit".into(), number.to_string()];
    for reviewer in reviewers {
        args.push(flag.into());
        args.push(reviewer.clone());
    }
    run_gh(cwd, &gh_program(), "gh pr edit", &args, CREATE_TIMEOUT, MAX_CREATE_OUTPUT_BYTES)
        .await?;
    Ok(())
}

/// Options for `pullRequests.runAction` beyond the action itself
/// (upstream `PullRequestActionInput` fields this server consumes).
#[derive(Debug, Clone, Default)]
pub(crate) struct PrRunActionOptions {
    /// Upstream merge-method literal (`merge`/`squash`/`rebase`/`fast-forward`).
    pub merge_method: Option<String>,
    /// `expectedHeadSha`: merges refuse when the head commit moved.
    pub expected_head_sha: Option<String>,
    /// Native stack scope (`stackNumber`); only environments advertising
    /// stack actions send it, as upstream's contract notes.
    pub stack_number: Option<i64>,
    /// `expectedStackHeads`: `(number, headSha)` pins per stack layer.
    pub expected_stack_heads: Vec<(i64, String)>,
    /// `updateMethod` for update-branch (`merge` | `rebase`).
    pub update_method: Option<String>,
    /// Forge host used to build the stack-rebase remote URL when the
    /// checkout has no usable origin URL.
    pub host: Option<String>,
}

/// Run one upstream pull-request action on GitHub via `gh`.
/// `merge_method` is the upstream merge-method literal; `expected_head_sha`
/// pins a merge to the observed head. With `stack_number` set the action
/// runs through the upstream stack-action protocol instead.
pub(crate) async fn pr_run_action(
    cwd: &Path,
    repository: &str,
    number: i64,
    action: &str,
    options: &PrRunActionOptions,
) -> Result<()> {
    if let Some(stack_number) = options.stack_number {
        return pr_run_stack_action(cwd, repository, number, action, stack_number, options)
            .await;
    }
    let merge_method = options.merge_method.as_deref();
    let expected_head_sha = options.expected_head_sha.as_deref();
    let method_flag = match merge_method {
        Some("squash") => "--squash",
        Some("rebase") => "--rebase",
        Some("fast-forward") => {
            bail!("fast-forward merges are not supported for GitHub pull requests")
        }
        _ => "--merge",
    };
    let run = |args: Vec<String>, label: &'static str| {
        let cwd = cwd.to_path_buf();
        async move {
            run_gh(&cwd, &gh_program(), label, &args, CREATE_TIMEOUT, MAX_CREATE_OUTPUT_BYTES)
                .await
                .map(|_| ())
        }
    };
    match action {
        "merge" => {
            let mut args = vec![
                "pr".to_string(),
                "merge".to_string(),
                number.to_string(),
                method_flag.to_string(),
            ];
            if let Some(sha) = expected_head_sha {
                args.push(format!("--match-head-commit={sha}"));
            }
            run(args, "gh pr merge").await
        }
        "enable-auto-merge" => {
            let mut args = vec![
                "pr".to_string(),
                "merge".to_string(),
                number.to_string(),
                "--auto".to_string(),
                method_flag.to_string(),
            ];
            if let Some(sha) = expected_head_sha {
                args.push(format!("--match-head-commit={sha}"));
            }
            run(args, "gh pr merge --auto").await
        }
        "ready" => {
            run(
                vec!["pr".into(), "ready".into(), number.to_string()],
                "gh pr ready",
            )
            .await
        }
        "draft" => {
            run(
                vec!["pr".into(), "draft".into(), number.to_string()],
                "gh pr draft",
            )
            .await
        }
        "close" => {
            run(
                vec!["pr".into(), "close".into(), number.to_string()],
                "gh pr close",
            )
            .await
        }
        "reopen" => {
            run(
                vec!["pr".into(), "reopen".into(), number.to_string()],
                "gh pr reopen",
            )
            .await
        }
        "disable-auto-merge" => {
            let (owner, name) = split_repository(repository)?;
            let data = gh_api_graphql(
                cwd,
                "query($owner: String!, $name: String!, $number: Int!) \
                 { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } }",
                serde_json::json!({ "owner": owner, "name": name, "number": number }),
            )
            .await?;
            let id = data
                .pointer("/repository/pullRequest/id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("pull request node id not found"))?;
            gh_api_graphql(
                cwd,
                "mutation($id: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $id }) { pullRequest { id } } }",
                serde_json::json!({ "id": id }),
            )
            .await?;
            Ok(())
        }
        "update-branch" => {
            let path = format!("repos/{repository}/pulls/{number}/update-branch");
            gh_api(cwd, "PUT", &path, None).await?;
            Ok(())
        }
        "delete-branch" => {
            let summary = pr_summary(cwd, number).await?;
            let head = summary.head_ref_name.trim();
            anyhow::ensure!(!head.is_empty(), "pull request has no head branch to delete");
            let path = format!("repos/{repository}/git/refs/heads/{head}");
            gh_api(cwd, "DELETE", &path, None).await?;
            Ok(())
        }
        "revert" => {
            // Upstream: GraphQL `revertPullRequest` on the PR node id,
            // opening a revert pull request for a merged PR.
            let node_id = pr_node_id(cwd, repository, number).await?;
            gh_api_graphql(
                cwd,
                "mutation RevertPullRequest($pullRequestId: ID!) \
                 { revertPullRequest(input: { pullRequestId: $pullRequestId }) { revertPullRequest { id } } }",
                serde_json::json!({ "pullRequestId": node_id }),
            )
            .await?;
            Ok(())
        }
        "approve-workflows" => approve_pull_request_workflows(cwd, repository, number).await,
        other => bail!("invalid pull request action: {other}"),
    }
}

// ---------------------------------------------------------------------------
// Stack actions (`includeStack`) and workflow approval: ports of upstream
// `githubStackActions.ts` / `githubStackRebase.ts` and the approve-workflows
// branch of `GitHubPullRequestApi.runPullRequestAction`, over the same
// `gh api` REST + GraphQL surfaces upstream uses. Error strings are
// upstream's typed-error messages verbatim.
// ---------------------------------------------------------------------------

fn stack_changed_error() -> anyhow::Error {
    anyhow::anyhow!("The stack changed. Refresh it before trying again.")
}

fn stack_unsupported_error() -> anyhow::Error {
    anyhow::anyhow!("This operation is not supported for this stack.")
}

fn stack_invalid_error() -> anyhow::Error {
    anyhow::anyhow!("GitHub returned an unreadable stack operation response.")
}

/// Read the stack for `number` and pin it against the caller's expected
/// heads (upstream `runGitHubStackAction` validation): the stack number
/// must match, the target layer must exist (and be the top layer for
/// update-branch), and every open affected layer's head must equal the
/// expected pin. Returns the stack plus its open affected layers.
async fn pin_stack_layers(
    cwd: &Path,
    repository: &str,
    number: i64,
    action: &str,
    stack_number: i64,
    options: &PrRunActionOptions,
) -> Result<(PrStack, Vec<PrStackLayer>, usize)> {
    let Some(stack) = pr_stack(cwd, repository, number).await? else {
        return Err(stack_changed_error());
    };
    let target_index = stack
        .layers
        .iter()
        .position(|layer| layer.number == number)
        .ok_or_else(stack_changed_error)?;
    if stack.number != stack_number
        || (action == "update-branch" && target_index + 1 != stack.layers.len())
    {
        return Err(stack_changed_error());
    }
    let affected: &[PrStackLayer] = if action == "update-branch" {
        &stack.layers
    } else {
        &stack.layers[..=target_index]
    };
    let open: Vec<PrStackLayer> = affected
        .iter()
        .filter(|layer| layer.state != "merged")
        .cloned()
        .collect();
    if action != "update-branch" && stack.layers[target_index].state != "open" {
        return Err(stack_unsupported_error());
    }
    let expected = &options.expected_stack_heads;
    let mut numbers: Vec<i64> = expected.iter().map(|(n, _)| *n).collect();
    numbers.sort_unstable();
    numbers.dedup();
    if expected.is_empty()
        || expected.len() != open.len()
        || numbers.len() != expected.len()
        || open.iter().any(|layer| {
            layer.head_sha.is_none()
                || !expected
                    .iter()
                    .any(|(n, sha)| *n == layer.number && layer.head_sha.as_deref() == Some(sha.as_str()))
        })
    {
        return Err(stack_changed_error());
    }
    if open.is_empty() || open.iter().any(|layer| layer.state != "open") {
        return Err(stack_unsupported_error());
    }
    Ok((stack, open, target_index))
}

fn ensure_no_draft_layers(open: &[PrStackLayer]) -> Result<()> {
    if open.iter().any(|layer| layer.is_draft == Some(true)) {
        return Err(stack_unsupported_error());
    }
    Ok(())
}

/// Decode a stack merge-async response body (`{status, details}`), which
/// arrives either as a JSON object or a JSON string containing one.
fn decode_stack_merge_response(value: &serde_json::Value) -> Result<(String, Option<String>)> {
    let object = match value {
        serde_json::Value::String(text) => {
            serde_json::from_str::<serde_json::Value>(text).map_err(|_| stack_invalid_error())?
        }
        other => other.clone(),
    };
    let status = object
        .get("status")
        .and_then(serde_json::Value::as_str)
        .filter(|s| matches!(*s, "pending" | "merged" | "enqueued" | "failed"))
        .ok_or_else(stack_invalid_error)?
        .to_string();
    let uuid = object
        .pointer("/details/uuid")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    Ok((status, uuid))
}

/// The upstream stack merge: `PUT .../merge-async` on the target layer,
/// then poll the async operation with bounded backoff until it settles.
async fn run_stack_merge(
    cwd: &Path,
    repository: &str,
    number: i64,
    stack_number: i64,
    options: &PrRunActionOptions,
) -> Result<()> {
    let (_stack, open, _target_index) =
        pin_stack_layers(cwd, repository, number, "merge", stack_number, options).await?;
    ensure_no_draft_layers(&open)?;
    let target = open
        .iter()
        .find(|layer| layer.number == number)
        .ok_or_else(stack_changed_error)?;
    let sha = target.head_sha.clone().ok_or_else(stack_invalid_error)?;
    let merge_method = match options.merge_method.as_deref() {
        Some("squash") => "squash",
        Some("rebase") => "rebase",
        Some("fast-forward") => {
            bail!("fast-forward merges are not supported for GitHub stack merges")
        }
        _ => "merge",
    };
    let body = serde_json::json!({
        "merge_method": merge_method,
        "merge_action": "default",
        "sha": sha,
    });
    let path = format!("repos/{repository}/pulls/{number}/merge-async");
    let response = gh_api(cwd, "PUT", &path, Some(&body)).await?;
    let (mut status, mut uuid) = decode_stack_merge_response(&response)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    let mut attempt: u32 = 0;
    while status == "pending" && std::time::Instant::now() < deadline {
        let Some(id) = uuid.take() else {
            return Err(stack_invalid_error());
        };
        let backoff_ms = std::cmp::min(1_000u64 << attempt.min(10), 10_000);
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        attempt += 1;
        let poll_path = format!("{path}/{}", encode_segment(&id));
        let polled = gh_api(cwd, "GET", &poll_path, None).await?;
        let (next_status, next_uuid) = decode_stack_merge_response(&polled)?;
        status = next_status;
        uuid = next_uuid;
    }
    match status.as_str() {
        "pending" => bail!(
            "The merge is still running on GitHub. Check its status there before submitting another request."
        ),
        "failed" => bail!(
            "GitHub refused the stack merge. Check the stack's branch rules and merge requirements."
        ),
        _ => Ok(()),
    }
}

/// GraphQL merge-method mapping (upstream `GRAPHQL_MERGE_METHODS`).
fn graphql_merge_method(merge_method: Option<&str>) -> &'static str {
    match merge_method {
        Some("squash") => "SQUASH",
        Some("rebase") => "REBASE",
        _ => "MERGE",
    }
}

async fn pr_run_stack_action(
    cwd: &Path,
    repository: &str,
    number: i64,
    action: &str,
    stack_number: i64,
    options: &PrRunActionOptions,
) -> Result<()> {
    // Disabling a stack auto-merge goes straight to the mutation with
    // `includeStack: true`; upstream does not pin the stack first.
    if action == "disable-auto-merge" {
        let node_id = pr_node_id(cwd, repository, number).await?;
        gh_api_graphql(
            cwd,
            "mutation($pullRequestId: ID!) { disablePullRequestAutoMerge(input: { pullRequestId: $pullRequestId, includeStack: true }) { pullRequest { id } } }",
            serde_json::json!({ "pullRequestId": node_id }),
        )
        .await?;
        return Ok(());
    }
    if !matches!(action, "merge" | "update-branch" | "enable-auto-merge") {
        return Err(stack_unsupported_error());
    }
    if action == "update-branch" {
        return run_stack_update_branch(cwd, repository, number, stack_number, options).await;
    }
    if action == "merge" {
        return run_stack_merge(cwd, repository, number, stack_number, options).await;
    }
    // enable-auto-merge: pin the stack, then arm auto-merge over the whole
    // stack with the GraphQL mutation (`includeStack: true`). A stack that
    // is already mergeable merges now instead, like `gh pr merge --auto`.
    let (_stack, open, _target_index) =
        pin_stack_layers(cwd, repository, number, action, stack_number, options).await?;
    ensure_no_draft_layers(&open)?;
    let node_id = pr_node_id(cwd, repository, number).await?;
    let mut input = serde_json::json!({
        "pullRequestId": node_id,
        "mergeMethod": graphql_merge_method(options.merge_method.as_deref()),
        "includeStack": true,
    });
    if let Some((_, head_sha)) = options
        .expected_stack_heads
        .iter()
        .find(|(layer_number, _)| *layer_number == number)
    {
        input["expectedHeadOid"] = serde_json::json!(head_sha);
    }
    match gh_api_graphql(
        cwd,
        "mutation EnablePullRequestAutoMerge($input: EnablePullRequestAutoMergeInput!) \
         { enablePullRequestAutoMerge(input: $input) { pullRequest { id } } }",
        serde_json::json!({ "input": input }),
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(error) if format!("{error:#}").contains("already mergeable") => {
            run_stack_merge(cwd, repository, number, stack_number, options).await
        }
        Err(error) => Err(error),
    }
}

/// The checkout's `origin` URL, used as the stack-rebase remote when it
/// resolves (the common case: the caller's own clone of the repository).
async fn origin_remote_url(cwd: &Path) -> Option<String> {
    let raw = run_git_raw(
        cwd,
        &git_program(),
        "git remote get-url origin",
        &["remote".to_string(), "get-url".to_string(), "origin".to_string()],
    )
    .await
    .ok()?;
    if !raw.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// `owner/name` for the repository at `cwd`, parsed from its `origin`
/// remote (https, ssh, and scp-like forms). Used by the web forge panel,
/// which has no WS-resolved identity to read the repository from.
pub(crate) async fn repository_name_with_owner(cwd: &Path) -> Result<String> {
    let url = origin_remote_url(cwd)
        .await
        .ok_or_else(|| anyhow::anyhow!("could not determine the repository from the checkout remote"))?;
    let trimmed = url.trim().trim_end_matches('/');
    let path = if let Some(rest) = trimmed.split("://").nth(1) {
        // scheme://[user@]host/owner/name
        rest.splitn(2, '/').nth(1).unwrap_or_default().to_string()
    } else if let Some((_, path)) = trimmed.split_once(':') {
        // scp-like user@host:owner/name
        path.trim_start_matches('/').to_string()
    } else {
        trimmed.to_string()
    };
    let path = path.trim_end_matches(".git");
    anyhow::ensure!(
        path.split('/').count() == 2 && path.split('/').all(|part| !part.is_empty()),
        "could not determine the repository from the checkout remote"
    );
    Ok(path.to_string())
}

async fn run_stack_update_branch(
    cwd: &Path,
    repository: &str,
    number: i64,
    stack_number: i64,
    options: &PrRunActionOptions,
) -> Result<()> {
    let (stack, open, _target_index) =
        pin_stack_layers(cwd, repository, number, "update-branch", stack_number, options).await?;
    let (owner, name) = split_repository(repository)?;
    // Every open layer's head branch must be writable by the viewer,
    // directly or through maintainerCanModify (upstream branch-access
    // read; current layers report this even when a restack could fix them).
    for layer in &open {
        let data = gh_api_graphql(
            cwd,
            "query PullRequestBranchAccess($owner: String!, $name: String!, $number: Int!) \
             { repository(owner: $owner, name: $name) { pullRequest(number: $number) { headRepository { viewerPermission } maintainerCanModify } } }",
            serde_json::json!({ "owner": owner, "name": name, "number": layer.number }),
        )
        .await?;
        let pr = data
            .pointer("/repository/pullRequest")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let head_repository = pr.get("headRepository").cloned().unwrap_or(serde_json::Value::Null);
        let maintainer = pr
            .get("maintainerCanModify")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let permission = head_repository
            .get("viewerPermission")
            .and_then(serde_json::Value::as_str);
        if head_repository.is_null() || (!maintainer && !permission_can_write(permission)) {
            bail!(
                "You cannot update every branch in this stack. Check write access and fork maintainer permissions before retrying."
            );
        }
    }
    let first_open_index = stack
        .layers
        .iter()
        .position(|layer| Some(layer.number) == open.first().map(|layer| layer.number))
        .unwrap_or(0);
    let merged_head_sha = if first_open_index > 0 {
        stack.layers[first_open_index - 1].head_sha.clone()
    } else {
        None
    };
    let layers: Vec<CascadeLayer> = open
        .iter()
        .map(|layer| {
            layer
                .head_sha
                .clone()
                .ok_or_else(stack_invalid_error)
                .map(|head_sha| CascadeLayer {
                    number: layer.number,
                    head_branch: layer.head_branch.clone(),
                    head_sha,
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let remote = match origin_remote_url(cwd).await {
        Some(url) => url,
        None => {
            let host = options.host.as_deref().unwrap_or("github.com");
            format!("https://{}/{repository}.git", host.trim().to_lowercase())
        }
    };
    // A push takes one credential up front (upstream `credentialFor`); the
    // signed-in `gh` token is this host's equivalent. Local-path remotes
    // need none.
    let auth_header = if remote.starts_with("http://") || remote.starts_with("https://") {
        match run_gh(
            cwd,
            &gh_program(),
            "gh auth token",
            &["auth".to_string(), "token".to_string()],
            LIST_TIMEOUT,
            MAX_LIST_OUTPUT_BYTES,
        )
        .await
        {
            Ok(raw) => {
                let token = String::from_utf8_lossy(&raw.stdout).trim().to_string();
                (!token.is_empty()).then(|| {
                    // Stored only in this process's git config env, never in
                    // URLs, argv, or logs.
                    let encoded = base64_token(&format!("x-access-token:{token}"));
                    format!("AUTHORIZATION: basic {encoded}")
                })
            }
            Err(_) => None,
        }
    } else {
        None
    };
    cascade_rebase_stack(&remote, auth_header.as_deref(), &stack.base, &layers, merged_head_sha.as_deref())
        .await?;
    Ok(())
}

fn base64_token(raw: &str) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { ALPHABET[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { ALPHABET[n as usize & 63] as char } else { '=' });
    }
    out
}

/// One layer of the cascade rebase (upstream `CascadeLayer`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CascadeLayer {
    number: i64,
    head_branch: String,
    head_sha: String,
}

fn cascade_git_command(dir: &Path, program: &Path, remote: &str, auth_header: Option<&str>) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    // Upstream keeps the token in a config header outside URLs, argv and
    // git config files; the rebase identity rides the same env channel.
    if let Some(header) = auth_header {
        cmd.env("GIT_CONFIG_COUNT", "3")
            .env("GIT_CONFIG_KEY_0", format!("http.{remote}.extraheader"))
            .env("GIT_CONFIG_VALUE_0", header)
            .env("GIT_CONFIG_KEY_1", "user.name")
            .env("GIT_CONFIG_VALUE_1", "T3 Code")
            .env("GIT_CONFIG_KEY_2", "user.email")
            .env("GIT_CONFIG_VALUE_2", "noreply@t3.codes");
    } else {
        cmd.env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "user.name")
            .env("GIT_CONFIG_VALUE_0", "T3 Code")
            .env("GIT_CONFIG_KEY_1", "user.email")
            .env("GIT_CONFIG_VALUE_1", "noreply@t3.codes");
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Port of upstream `cascadeRebaseStack`: in a scratch repo, fetch the
/// base and every layer branch, replay each layer onto the new parent
/// (excluding the reviewed parent history), and force-push changed
/// branches with lease pins. Returns the number of rebased layers.
async fn cascade_rebase_stack(
    remote: &str,
    auth_header: Option<&str>,
    base: &str,
    layers: &[CascadeLayer],
    merged_head_sha: Option<&str>,
) -> Result<usize> {
    let first = layers
        .first()
        .ok_or_else(|| anyhow::anyhow!("stack rebase has no layers to update"))?;
    let unique = format!(
        "workbench-stack-rebase-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    );
    let directory = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&directory).with_context(|| {
        format!(
            "Stack rebase stopped at PR #{} while preparing. 0 layers were rebased.",
            first.number
        )
    })?;
    let result = cascade_rebase_inner(&directory, remote, auth_header, base, layers, merged_head_sha).await;
    let _ = std::fs::remove_dir_all(&directory);
    result
}

async fn cascade_rebase_inner(
    directory: &Path,
    remote: &str,
    auth_header: Option<&str>,
    base: &str,
    layers: &[CascadeLayer],
    merged_head_sha: Option<&str>,
) -> Result<usize> {
    let program = git_program();
    let failed = |step: &str, number: i64, completed: usize, cause: anyhow::Error| {
        anyhow::anyhow!(
            "Stack rebase stopped at PR #{number} while {step}. {completed} layers were rebased.: {cause:#}"
        )
    };
    async fn git(
        dir: &Path,
        program: &Path,
        remote: &str,
        auth_header: Option<&str>,
        args: &[String],
        label: &str,
    ) -> Result<RawOutput> {
        let mut cmd = cascade_git_command(dir, program, remote, auth_header);
        cmd.args(args.iter());
        run_bounded(cmd, label, "`git` was not found; install git and try again", Duration::from_secs(120), MAX_GIT_OUTPUT_BYTES)
            .await
    }
    let run_step = |args: &[&str]| {
        args.iter().map(|arg| arg.to_string()).collect::<Vec<String>>()
    };
    let first = layers[0].clone();
    git(directory, &program, remote, auth_header, &run_step(&["init", "--quiet"]), "git init")
        .await
        .and_then(|raw| if raw.status.success() { Ok(()) } else { bail!("git init failed") })
        .map_err(|e| failed("preparing", first.number, 0, e))?;
    git(directory, &program, remote, auth_header, &run_step(&["remote", "add", "origin", remote]), "git remote add")
        .await
        .and_then(|raw| if raw.status.success() { Ok(()) } else { bail!("git remote add failed") })
        .map_err(|e| failed("preparing", first.number, 0, e))?;
    let mut fetch_args = vec![
        "fetch".to_string(),
        "--quiet".to_string(),
        "--no-tags".to_string(),
        "origin".to_string(),
        format!("+refs/heads/{base}:refs/remotes/origin/{base}"),
    ];
    for layer in layers {
        fetch_args.push(format!("+refs/heads/{}:refs/remotes/origin/{}", layer.head_branch, layer.head_branch));
    }
    git(directory, &program, remote, auth_header, &fetch_args, "git fetch")
        .await
        .and_then(|raw| if raw.status.success() { Ok(()) } else { bail!("git fetch failed") })
        .map_err(|e| failed("fetching", first.number, 0, e))?;

    let mut parent_old = format!("origin/{base}");
    let mut parent_new = format!("origin/{base}");
    // A squash or rebase merge leaves the merged layer's commits outside
    // the base's history; replay from that fork point when it is one.
    let merged_parent = match merged_head_sha {
        Some(sha) => {
            let raw = git(
                directory,
                &program,
                remote,
                auth_header,
                &run_step(&["merge-base", "--is-ancestor", sha, &first.head_sha]),
                "git merge-base --is-ancestor",
            )
            .await
            .map_err(|e| failed("reading the fork point", first.number, 0, e))?;
            raw.status.success().then(|| sha.to_string())
        }
        None => None,
    };
    let stdout_of = |raw: &RawOutput| String::from_utf8_lossy(&raw.stdout).trim().to_string();
    for (index, layer) in layers.iter().enumerate() {
        let upstream_ref = if index == 0 {
            match &merged_parent {
                Some(sha) => sha.clone(),
                None => {
                    let raw = git(
                        directory,
                        &program,
                        remote,
                        auth_header,
                        &run_step(&["merge-base", &parent_old, &layer.head_sha]),
                        "git merge-base",
                    )
                    .await
                    .and_then(|raw| {
                        if raw.status.success() { Ok(raw) } else { bail!("git merge-base failed") }
                    })
                    .map_err(|e| failed("reading the fork point", layer.number, index, e))?;
                    stdout_of(&raw)
                }
            }
        } else {
            parent_old.clone()
        };
        git(directory, &program, remote, auth_header, &run_step(&["checkout", "--quiet", "--detach", &layer.head_sha]), "git checkout")
            .await
            .and_then(|raw| if raw.status.success() { Ok(()) } else { bail!("git checkout failed") })
            .map_err(|e| failed("checking out", layer.number, index, e))?;
        let rebase = git(
            directory,
            &program,
            remote,
            auth_header,
            &run_step(&["rebase", "--quiet", "--onto", &parent_new, &upstream_ref]),
            "git rebase",
        )
        .await
        .map_err(|e| failed("rebasing", layer.number, index, e))?;
        if !rebase.status.success() {
            let _ = git(directory, &program, remote, auth_header, &run_step(&["rebase", "--abort"]), "git rebase --abort").await;
            bail!(
                "PR #{} conflicts with the layer below it. {index} layers were rebased; resolve #{} with `gh stack rebase` and push.",
                layer.number,
                layer.number
            );
        }
        let rebased = {
            let raw = git(directory, &program, remote, auth_header, &run_step(&["rev-parse", "HEAD"]), "git rev-parse")
                .await
                .and_then(|raw| if raw.status.success() { Ok(raw) } else { bail!("git rev-parse failed") })
                .map_err(|e| failed("rebasing", layer.number, index, e))?;
            stdout_of(&raw)
        };
        if rebased != layer.head_sha {
            git(
                directory,
                &program,
                remote,
                auth_header,
                &run_step(&[
                    "push",
                    "--quiet",
                    &format!("--force-with-lease=refs/heads/{}:{}", layer.head_branch, layer.head_sha),
                    "origin",
                    &format!("{}:refs/heads/{}", rebased, layer.head_branch),
                ]),
                "git push",
            )
            .await
            .and_then(|raw| if raw.status.success() { Ok(()) } else { bail!("git push failed") })
            .map_err(|e| failed("pushing", layer.number, index, e))?;
        }
        parent_old = layer.head_sha.clone();
        parent_new = rebased;
    }
    Ok(layers.len())
}

/// The head identity workflow approval pins to (upstream detail fields).
struct WorkflowApprovalHead {
    number: i64,
    head_sha: String,
    head_branch: String,
    head_owner: String,
    is_cross: bool,
}

fn head_unavailable(number: i64) -> anyhow::Error {
    anyhow::anyhow!("GitHub did not report a complete head revision for #{number}.")
}

async fn workflow_approval_head(
    cwd: &Path,
    repository: &str,
    number: i64,
) -> Result<WorkflowApprovalHead> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query($owner: String!, $name: String!, $number: Int!) \
         { repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
         number headRefOid isCrossRepository headRepositoryOwner { login } headRef { name } } } }",
        serde_json::json!({"owner": owner, "name": name, "number": number}),
    )
    .await?;
    let pr = data
        .pointer("/repository/pullRequest")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let head_sha = pr
        .get("headRefOid")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| head_unavailable(number))?
        .to_string();
    let head_owner = pr
        .pointer("/headRepositoryOwner/login")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| head_unavailable(number))?
        .to_string();
    Ok(WorkflowApprovalHead {
        number,
        head_sha,
        head_branch: pr
            .pointer("/headRef/name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        head_owner,
        is_cross: pr
            .get("isCrossRepository")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
    })
}

struct BranchHead {
    number: i64,
    head_sha: String,
    is_cross: bool,
    head_owner: Option<String>,
}

/// Every open pull request head on a branch (upstream `listHeadsByBranch`,
/// paged at 100 with the 1000-head safety bound applied by the caller).
async fn list_heads_by_branch(cwd: &Path, repository: &str, head_branch: &str) -> Result<Vec<BranchHead>> {
    let (owner, name) = split_repository(repository)?;
    let mut heads: Vec<BranchHead> = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let data = gh_api_graphql(
            cwd,
            "query PullRequestHeads($owner: String!, $name: String!, $head: String!, $after: String) \
             { repository(owner: $owner, name: $name) { pullRequests(head: $head, first: 100, after: $after) { \
             pageInfo { hasNextPage endCursor } nodes { number headRefOid isCrossRepository headRepositoryOwner { login } } } } }",
            serde_json::json!({"owner": owner, "name": name, "head": head_branch, "after": after}),
        )
        .await?;
        let connection = data
            .pointer("/repository/pullRequests")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let nodes = connection
            .get("nodes")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        for node in &nodes {
            heads.push(BranchHead {
                number: node.get("number").and_then(serde_json::Value::as_i64).unwrap_or_default(),
                head_sha: node
                    .get("headRefOid")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                is_cross: node
                    .get("isCrossRepository")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                head_owner: node
                    .pointer("/headRepositoryOwner/login")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            });
        }
        let page_info = connection.get("pageInfo").cloned().unwrap_or(serde_json::Value::Null);
        let has_next = page_info
            .get("hasNextPage")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let end_cursor = page_info
            .get("endCursor")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if !has_next || heads.len() > 1000 {
            break;
        }
        match end_cursor {
            Some(cursor) if after.as_deref() != Some(cursor.as_str()) => after = Some(cursor),
            _ => break,
        }
    }
    Ok(heads)
}

struct ApprovalRun {
    id: i64,
    pull_request_numbers: Vec<i64>,
}

/// Action-required workflow runs for one head (upstream
/// `listActionRequiredRuns` REST paging; the detail-read cache upstream
/// keeps is an optimization with the same observable result).
async fn list_action_required_runs(
    cwd: &Path,
    repository: &str,
    head: &WorkflowApprovalHead,
) -> Result<Vec<ApprovalRun>> {
    let (owner, name) = split_repository(repository)?;
    let mut runs: Vec<ApprovalRun> = Vec::new();
    let mut page = 1u32;
    loop {
        let path = format!(
            "repos/{owner}/{name}/actions/runs?head_sha={}&branch={}&event=pull_request&status=action_required&per_page=100&page={page}",
            encode_segment(&head.head_sha),
            encode_segment(&head.head_branch),
        );
        let listed = gh_api(cwd, "GET", &path, None).await?;
        let page_runs = listed
            .get("workflow_runs")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = page_runs.len();
        for run in &page_runs {
            let Some(id) = run.get("id").and_then(serde_json::Value::as_i64) else {
                continue;
            };
            let numbers = run
                .get("pull_requests")
                .and_then(serde_json::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("number").and_then(serde_json::Value::as_i64))
                        .collect()
                })
                .unwrap_or_default();
            runs.push(ApprovalRun { id, pull_request_numbers: numbers });
        }
        if runs.len() > 1000 || count < 100 {
            break;
        }
        page += 1;
    }
    Ok(runs)
}

/// Runs still requiring approval for this exact head: the head must match
/// exactly one open pull request (this one), and runs must associate to it
/// (upstream `listWorkflowRunsRequiringApproval`).
async fn list_workflow_runs_requiring_approval(
    cwd: &Path,
    repository: &str,
    head: &WorkflowApprovalHead,
) -> Result<Vec<ApprovalRun>> {
    let heads = list_heads_by_branch(cwd, repository, &head.head_branch).await?;
    if heads.len() > 1000 {
        bail!("GitHub returned more than 1000 pull requests for this head branch.");
    }
    let exact: Vec<&BranchHead> = heads
        .iter()
        .filter(|candidate| {
            candidate.head_sha == head.head_sha
                && candidate.is_cross == head.is_cross
                && candidate
                    .head_owner
                    .as_deref()
                    .is_some_and(|owner| owner.eq_ignore_ascii_case(&head.head_owner))
        })
        .collect();
    if exact.len() != 1 || exact[0].number != head.number {
        bail!(
            "The head revision matched {} pull requests instead of uniquely matching #{}.",
            exact.len(),
            head.number
        );
    }
    let runs = list_action_required_runs(cwd, repository, head).await?;
    if runs.len() > 1000 {
        bail!("GitHub returned more than 1000 workflow runs awaiting approval.");
    }
    if !head.is_cross && runs.iter().any(|run| run.pull_request_numbers.is_empty()) {
        bail!("GitHub omitted workflow run pull-request associations.");
    }
    Ok(runs
        .into_iter()
        .filter(|run| {
            run.pull_request_numbers.is_empty() && head.is_cross
                || run.pull_request_numbers.contains(&head.number)
        })
        .collect())
}

/// Approve every workflow run awaiting approval for this pull request's
/// head, re-verifying the head identity and run list before each approval
/// (upstream `approve-workflows` action).
async fn approve_pull_request_workflows(cwd: &Path, repository: &str, number: i64) -> Result<()> {
    let (owner, name) = split_repository(repository)?;
    let expected = workflow_approval_head(cwd, repository, number).await?;
    let runs = list_workflow_runs_requiring_approval(cwd, repository, &expected).await?;
    for run in &runs {
        let current = workflow_approval_head(cwd, repository, number).await?;
        if current.is_cross != expected.is_cross
            || current.head_sha != expected.head_sha
            || current.head_branch != expected.head_branch
            || !current.head_owner.eq_ignore_ascii_case(&expected.head_owner)
        {
            bail!("The head revision of #{number} changed before its workflows could be approved.");
        }
        let current_runs = list_workflow_runs_requiring_approval(cwd, repository, &current).await?;
        if current_runs.iter().any(|candidate| candidate.id == run.id) {
            let path = format!("repos/{owner}/{name}/actions/runs/{}/approve", run.id);
            gh_api(cwd, "POST", &path, None).await?;
        }
    }
    Ok(())
}

/// Run one GraphQL operation through `gh api graphql`, returning the
/// decoded JSON envelope's `data` value (or the whole envelope when `gh`
/// reports no `data` key, as older versions do not wrap it).
pub(crate) async fn gh_api_graphql(
    cwd: &Path,
    query: &str,
    variables: serde_json::Value,
) -> Result<serde_json::Value> {
    use std::io::Write;
    let body = serde_json::json!({ "query": query, "variables": variables });
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(body.to_string().as_bytes())?;
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh api graphql",
        &[
            "api".to_string(),
            "graphql".to_string(),
            format!("--input={}", file.path().to_string_lossy()),
        ],
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh api graphql", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let value: serde_json::Value = serde_json::from_slice(&raw.stdout)
        .context("GitHub CLI returned non-JSON GraphQL output")?;
    Ok(value.get("data").cloned().unwrap_or(value))
}

/// Run one REST call through `gh api`, returning the decoded JSON body.
/// `body`, when given, is sent as the request payload via a temp file.
pub(crate) async fn gh_api(
    cwd: &Path,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<serde_json::Value> {
    use std::io::Write;
    let mut file = None;
    let mut args = vec![
        "api".to_string(),
        path.to_string(),
        "-X".to_string(),
        method.to_string(),
    ];
    if let Some(body) = body {
        let mut temp = tempfile::NamedTempFile::new()?;
        temp.write_all(body.to_string().as_bytes())?;
        args.push(format!("--input={}", temp.path().to_string_lossy()));
        file = Some(temp);
    }
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh api",
        &args,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    let _ = &file;
    ensure_not_truncated("gh api", &raw, MAX_LIST_OUTPUT_BYTES)?;
    if raw.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&raw.stdout).context("GitHub CLI returned non-JSON API output")
}

/// The signed-in account on `host` as `(accountId, login)`, via `gh api user`.
pub(crate) async fn pr_routing_identity(cwd: &Path, host: &str) -> Result<(String, String)> {
    let mut args = vec!["api".to_string(), "user".to_string()];
    if !host.trim().is_empty() {
        args.push(format!("--hostname={}", host.trim()));
    }
    let raw = run_gh(cwd, &gh_program(), "gh api user", &args, LIST_TIMEOUT, MAX_LIST_OUTPUT_BYTES)
        .await?;
    ensure_not_truncated("gh api user", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let value: serde_json::Value =
        serde_json::from_slice(&raw.stdout).context("GitHub CLI returned non-JSON user output")?;
    let login = value
        .get("login")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub CLI user output has no login"))?
        .to_string();
    let account_id = match value.get("id") {
        Some(serde_json::Value::Number(number)) => number.to_string(),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        _ => bail!("GitHub CLI user output has no account id"),
    };
    Ok((account_id, login))
}

/// Preview read for one pull request: the summary read plus its creation
/// time, which the preview contract requires.
pub(crate) async fn pr_preview(cwd: &Path, number: i64) -> Result<PrSummary> {
    let summary = pr_summary(cwd, number).await?;
    anyhow::ensure!(
        summary.created_at.is_some(),
        "GitHub CLI returned no createdAt for pull request {number}"
    );
    Ok(summary)
}

/// One changed file's line counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrFileStat {
    pub path: String,
    pub additions: i64,
    pub deletions: i64,
}

fn split_repository(repository: &str) -> Result<(String, String)> {
    let (owner, name) = repository
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("repository must be in owner/name form"))?;
    anyhow::ensure!(
        !owner.trim().is_empty() && !name.trim().is_empty() && !name.contains('/'),
        "repository must be in owner/name form"
    );
    Ok((owner.trim().to_string(), name.trim().to_string()))
}

const PR_FILES_MAX_PAGES: usize = 5;

async fn pr_files_pages(
    cwd: &Path,
    repository: &str,
    number: i64,
    selection: &str,
) -> Result<(Vec<serde_json::Value>, bool)> {
    let (owner, name) = split_repository(repository)?;
    let query = format!(
        "query PullRequestFiles($owner: String!, $name: String!, $number: Int!, $after: String) \
         {{ repository(owner: $owner, name: $name) {{ pullRequest(number: $number) \
         {{ files(first: 100, after: $after) {{ pageInfo {{ hasNextPage endCursor }} \
         nodes {{ {selection} }} }} }} }} }}"
    );
    let mut nodes = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..PR_FILES_MAX_PAGES {
        let mut variables = serde_json::json!({
            "owner": owner, "name": name, "number": number,
        });
        if let Some(cursor) = &cursor {
            variables["after"] = serde_json::json!(cursor);
        }
        let data = gh_api_graphql(cwd, &query, variables).await?;
        let files = data
            .get("repository")
            .and_then(|repo| repo.get("pullRequest"))
            .and_then(|pr| pr.get("files"))
            .ok_or_else(|| anyhow::anyhow!("GitHub GraphQL returned no pull request files"))?
            .clone();
        if let Some(items) = files.get("nodes").and_then(serde_json::Value::as_array) {
            nodes.extend(items.iter().cloned());
        }
        let has_next = files
            .get("pageInfo")
            .and_then(|info| info.get("hasNextPage"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if !has_next {
            return Ok((nodes, false));
        }
        cursor = files
            .get("pageInfo")
            .and_then(|info| info.get("endCursor"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        if cursor.is_none() {
            return Ok((nodes, true));
        }
    }
    Ok((nodes, true))
}

/// Per-file line counts for a pull request, or `None` when the file list
/// exceeds the five-page read upstream caps (a partial split would be
/// misleading, so upstream reports no breakdown then).
pub(crate) async fn pr_file_stats(
    cwd: &Path,
    repository: &str,
    number: i64,
) -> Result<Option<Vec<PrFileStat>>> {
    let (nodes, truncated) =
        pr_files_pages(cwd, repository, number, "path additions deletions").await?;
    if truncated {
        return Ok(None);
    }
    let mut stats = Vec::new();
    for node in &nodes {
        let path = node.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        stats.push(PrFileStat {
            path: path.to_string(),
            additions: node
                .get("additions")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default()
                .max(0),
            deletions: node
                .get("deletions")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or_default()
                .max(0),
        });
    }
    Ok(Some(stats))
}

/// Which files the signed-in account has marked viewed on a pull request,
/// as `(path, state)` pairs with upstream's state vocabulary, plus whether
/// the read was truncated at the page cap.
pub(crate) async fn pr_files_viewed(
    cwd: &Path,
    repository: &str,
    number: i64,
) -> Result<(Vec<(String, String)>, bool)> {
    let (nodes, truncated) =
        pr_files_pages(cwd, repository, number, "path viewerViewedState").await?;
    let mut files = Vec::new();
    for node in &nodes {
        let path = node.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        if path.is_empty() {
            continue;
        }
        let raw = node
            .get("viewerViewedState")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        let state = match raw.as_str() {
            "VIEWED" => "viewed",
            "DISMISSED" => "dismissed",
            _ => "unviewed",
        };
        files.push((path.to_string(), state.to_string()));
    }
    Ok((files, truncated))
}

/// Mark files viewed/unviewed on a pull request (host store). `files` is
/// `(path, viewed)`; a repeated path keeps its last mark, upstream-style.
pub(crate) async fn pr_set_files_viewed(
    cwd: &Path,
    repository: &str,
    number: i64,
    files: &[(String, bool)],
) -> Result<()> {
    if files.is_empty() {
        return Ok(());
    }
    let node_id = pr_node_id(cwd, repository, number).await?;
    // Last toggle wins per path, first-seen order kept.
    let mut order: Vec<String> = Vec::new();
    let mut marks: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for (path, viewed) in files {
        if !marks.contains_key(path) {
            order.push(path.clone());
        }
        marks.insert(path.clone(), *viewed);
    }
    let mut mutation = String::from("mutation SetFilesViewed($pullRequestId: ID!");
    for index in 0..order.len() {
        mutation.push_str(&format!(", $path{index}: String!, $viewed{index}: Boolean!"));
    }
    mutation.push_str(") { ");
    let mut variables = serde_json::json!({ "pullRequestId": node_id });
    for (index, path) in order.iter().enumerate() {
        mutation.push_str(&format!(
            "f{index}: markFileAsViewed(input: {{ pullRequestId: $pullRequestId, path: $path{index} }}) @include(if: $viewed{index}) {{ clientMutationId }} \
             u{index}: unmarkFileAsViewed(input: {{ pullRequestId: $pullRequestId, path: $path{index} }}) @skip(if: $viewed{index}) {{ clientMutationId }} "
        ));
        variables[format!("path{index}")] = serde_json::json!(path);
        variables[format!("viewed{index}")] = serde_json::json!(marks[path]);
    }
    mutation.push('}');
    gh_api_graphql(cwd, &mutation, variables).await?;
    Ok(())
}

/// The GraphQL node id of one pull request.
pub(crate) async fn pr_node_id(cwd: &Path, repository: &str, number: i64) -> Result<String> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query PullRequestNodeId($owner: String!, $name: String!, $number: Int!) \
         { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } }",
        serde_json::json!({"owner": owner, "name": name, "number": number}),
    )
    .await?;
    let node_id = data
        .get("repository")
        .and_then(|repo| repo.get("pullRequest"))
        .and_then(|pr| pr.get("id"))
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("GitHub GraphQL returned no pull request node id"))?
        .to_string();
    Ok(node_id)
}

/// Verify a GraphQL subject node hangs on this pull request before a
/// mutation writes through it (upstream `isSubjectOfPullRequest`): the
/// subject's own pull-request id must equal this PR's, an issue comment's
/// issue number must match, and the PR node itself always belongs.
pub(crate) async fn assert_subject_belongs(
    cwd: &Path,
    repository: &str,
    number: i64,
    subject_id: &str,
) -> Result<()> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query PullRequestSubject($owner: String!, $name: String!, $number: Int!, $subjectId: ID!) \
         { repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } \
         node(id: $subjectId) { id \
         ... on PullRequest { number } \
         ... on PullRequestReviewThread { pullRequest { id } } \
         ... on PullRequestReviewComment { pullRequest { id } } \
         ... on PullRequestReview { pullRequest { id } } \
         ... on IssueComment { issue { number } } } }",
        serde_json::json!({"owner": owner, "name": name, "number": number, "subjectId": subject_id}),
    )
    .await?;
    let expected_id = data
        .get("repository")
        .and_then(|repo| repo.get("pullRequest"))
        .and_then(|pr| pr.get("id"))
        .and_then(serde_json::Value::as_str);
    let Some(node) = data.get("node") else {
        bail!("subject not found");
    };
    if node.is_null() {
        bail!("subject not found");
    }
    let node_id = node.get("id").and_then(serde_json::Value::as_str);
    if node_id.is_some() && node_id == expected_id {
        return Ok(());
    }
    if let Some(subject_pr) = node
        .get("pullRequest")
        .and_then(|pr| pr.get("id"))
        .and_then(serde_json::Value::as_str)
    {
        if Some(subject_pr) == expected_id {
            return Ok(());
        }
        bail!("subject does not belong to this pull request");
    }
    if let Some(issue_number) = node
        .get("issue")
        .and_then(|issue| issue.get("number"))
        .and_then(serde_json::Value::as_i64)
    {
        if issue_number == number {
            return Ok(());
        }
        bail!("subject does not belong to this pull request");
    }
    // A PullRequest node for another number, or a node type we cannot
    // place on this PR at all.
    bail!("subject does not belong to this pull request");
}

/// Rewrite an issue or review comment via its GraphQL mutation, after
/// the belongs-to-this-PR check.
pub(crate) async fn pr_update_comment(
    cwd: &Path,
    repository: &str,
    number: i64,
    comment_id: &str,
    kind: &str,
    body: &str,
) -> Result<()> {
    assert_subject_belongs(cwd, repository, number, comment_id).await?;
    let (query, variables) = match kind {
        "issue-comment" => (
            "mutation UpdateIssueComment($commentId: ID!, $body: String!) \
             { updateIssueComment(input: { id: $commentId, body: $body }) { issueComment { id } } }",
            serde_json::json!({"commentId": comment_id, "body": body}),
        ),
        "review-comment" => (
            "mutation UpdateReviewComment($commentId: ID!, $body: String!) \
             { updatePullRequestReviewComment(input: { pullRequestReviewCommentId: $commentId, body: $body }) { pullRequestReviewComment { id } } }",
            serde_json::json!({"commentId": comment_id, "body": body}),
        ),
        other => bail!("unsupported comment kind: {other}"),
    };
    gh_api_graphql(cwd, query, variables).await?;
    Ok(())
}

/// One line position of a review comment draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReviewPosition {
    Added { new_line: i64 },
    Deleted { old_line: i64 },
    Context { old_line: i64, new_line: i64, left: bool },
}

impl ReviewPosition {
    fn line_side(&self) -> (i64, &'static str) {
        match self {
            ReviewPosition::Added { new_line } => (*new_line, "RIGHT"),
            ReviewPosition::Deleted { old_line } => (*old_line, "LEFT"),
            ReviewPosition::Context { old_line, new_line, left } => {
                if *left { (*old_line, "LEFT") } else { (*new_line, "RIGHT") }
            }
        }
    }
}

/// One inline comment of a submitted review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewCommentDraft {
    pub path: String,
    pub position: ReviewPosition,
    pub start_position: Option<ReviewPosition>,
    pub body: String,
}

/// Submit a review via the REST reviews endpoint, porting upstream's
/// `buildReviewSubmission` (event mapping, position sides, one-line
/// range collapse).
pub(crate) async fn pr_submit_review(
    cwd: &Path,
    repository: &str,
    number: i64,
    verdict: &str,
    body: &str,
    comments: &[ReviewCommentDraft],
    expected_head_sha: Option<&str>,
) -> Result<()> {
    let event = match verdict {
        "comment" => "COMMENT",
        "approve" => "APPROVE",
        "request-changes" => "REQUEST_CHANGES",
        other => bail!("unsupported review verdict: {other}"),
    };
    let mut submission = serde_json::json!({
        "event": event,
        "body": body,
        "comments": comments
            .iter()
            .map(|comment| {
                let (line, side) = comment.position.line_side();
                let mut entry = serde_json::json!({
                    "path": comment.path,
                    "line": line,
                    "side": side,
                    "body": comment.body,
                });
                if let Some(start) = &comment.start_position {
                    let (start_line, start_side) = start.line_side();
                    // GitHub refuses a start equal to the end, so a
                    // one-line range is sent as one line.
                    if start_line != line || start_side != side {
                        entry["start_line"] = serde_json::json!(start_line);
                        entry["start_side"] = serde_json::json!(start_side);
                    }
                }
                entry
            })
            .collect::<Vec<_>>(),
    });
    if let Some(sha) = expected_head_sha.filter(|text| !text.trim().is_empty()) {
        submission["commit_id"] = serde_json::json!(sha);
    }
    gh_api(
        cwd,
        "POST",
        &format!("repos/{repository}/pulls/{number}/reviews"),
        Some(&submission),
    )
    .await?;
    Ok(())
}

/// Reply inside a review thread, after the belongs check.
pub(crate) async fn pr_reply_to_thread(
    cwd: &Path,
    repository: &str,
    number: i64,
    thread_id: &str,
    body: &str,
) -> Result<()> {
    assert_subject_belongs(cwd, repository, number, thread_id).await?;
    gh_api_graphql(
        cwd,
        "mutation AddReviewThreadReply($threadId: ID!, $body: String!) \
         { addPullRequestReviewThreadReply(input: { pullRequestReviewThreadId: $threadId, body: $body }) { comment { id } } }",
        serde_json::json!({"threadId": thread_id, "body": body}),
    )
    .await?;
    Ok(())
}

/// Resolve or unresolve a review thread, after the belongs check.
pub(crate) async fn pr_set_thread_resolution(
    cwd: &Path,
    repository: &str,
    number: i64,
    thread_id: &str,
    resolved: bool,
) -> Result<()> {
    assert_subject_belongs(cwd, repository, number, thread_id).await?;
    let query = if resolved {
        "mutation ResolveReviewThread($threadId: ID!) \
         { resolveReviewThread(input: { threadId: $threadId }) { thread { isResolved } } }"
    } else {
        "mutation UnresolveReviewThread($threadId: ID!) \
         { unresolveReviewThread(input: { threadId: $threadId }) { thread { isResolved } } }"
    };
    gh_api_graphql(cwd, query, serde_json::json!({"threadId": thread_id})).await?;
    Ok(())
}

/// Add or remove the viewer's reaction on a pull request (or on a
/// subject comment/review/thread when `subject_id` is given, after the
/// belongs check). Content maps through upstream's reaction table.
pub(crate) async fn pr_set_reaction(
    cwd: &Path,
    repository: &str,
    number: i64,
    subject_id: Option<&str>,
    content: &str,
    reacted: bool,
) -> Result<()> {
    let enum_content = match content {
        "thumbs-up" => "THUMBS_UP",
        "thumbs-down" => "THUMBS_DOWN",
        "laugh" => "LAUGH",
        "hooray" => "HOORAY",
        "confused" => "CONFUSED",
        "heart" => "HEART",
        "rocket" => "ROCKET",
        "eyes" => "EYES",
        other => bail!("unsupported reaction content: {other}"),
    };
    let subject = match subject_id.filter(|text| !text.trim().is_empty()) {
        Some(subject) => {
            assert_subject_belongs(cwd, repository, number, subject).await?;
            subject.to_string()
        }
        None => pr_node_id(cwd, repository, number).await?,
    };
    let query = if reacted {
        "mutation AddReaction($subjectId: ID!, $content: ReactionContent!) \
         { addReaction(input: { subjectId: $subjectId, content: $content }) { reaction { content } } }"
    } else {
        "mutation RemoveReaction($subjectId: ID!, $content: ReactionContent!) \
         { removeReaction(input: { subjectId: $subjectId, content: $content }) { reaction { content } } }"
    };
    gh_api_graphql(
        cwd,
        query,
        serde_json::json!({"subjectId": subject, "content": enum_content}),
    )
    .await?;
    Ok(())
}

/// One layer of a GitHub stack (see `pr_stack`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrStackLayer {
    pub number: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_draft: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub head_branch: String,
    pub state: String,
}

/// A GitHub stack containing one pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrStack {
    pub id: String,
    pub number: i64,
    pub url: String,
    pub base: String,
    pub layers: Vec<PrStackLayer>,
}

fn stack_layers(value: &serde_json::Value) -> Vec<PrStackLayer> {
    let mut layers = Vec::new();
    if let Some(items) = value.get("pull_requests").and_then(serde_json::Value::as_array) {
        for item in items {
            let Some(number) = item.get("number").and_then(serde_json::Value::as_i64) else {
                continue;
            };
            let head_branch = item
                .get("head")
                .and_then(|head| head.get("ref"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let head_sha = item
                .get("head")
                .and_then(|head| head.get("sha"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            layers.push(PrStackLayer {
                number,
                title: item
                    .get("title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
                is_draft: item.get("draft").and_then(serde_json::Value::as_bool),
                head_sha,
                head_branch,
                state: summary_state(
                    item.get("state").and_then(serde_json::Value::as_str),
                    item.get("merged_at").and_then(serde_json::Value::as_str),
                )
                .to_string(),
            });
        }
    }
    layers
}

fn parse_stack(value: &serde_json::Value, fallback: &PrStackLayer) -> PrStack {
    let id = value
        .get("id")
        .and_then(serde_json::Value::as_i64)
        .map(|n| n.to_string())
        .or_else(|| value.get("node_id").and_then(serde_json::Value::as_str).map(str::to_string))
        .or_else(|| value.get("id").and_then(serde_json::Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let number = value
        .get("number")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(fallback.number);
    let url = value
        .get("html_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let base = match value.get("base") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(object) => object
            .get("ref")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        None => String::new(),
    };
    let mut layers = stack_layers(value);
    if layers.is_empty() {
        layers.push(fallback.clone());
    }
    PrStack { id, number, url, base, layers }
}

/// The GitHub stack containing pull request `number`, via the stacks REST
/// endpoints. `None` when the host reports no stack (including a 404,
/// which is how hosts without stacks answer — upstream maps that to null
/// too), so callers can distinguish "no stack" from a read failure only
/// for non-404 errors, which surface as errors.
pub(crate) async fn pr_stack(cwd: &Path, repository: &str, number: i64) -> Result<Option<PrStack>> {
    let path = format!("repos/{repository}/stacks?pull_request={number}");
    let listed = match gh_api(cwd, "GET", &path, None).await {
        Ok(value) => value,
        Err(error) if format!("{error:#}").contains("404") => return Ok(None),
        Err(error) => return Err(error),
    };
    let Some(items) = listed.as_array() else {
        return Ok(None);
    };
    let Some(first) = items.first() else {
        return Ok(None);
    };
    let stack_number = first
        .get("number")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(number);
    let fallback = PrStackLayer {
        number,
        title: None,
        is_draft: None,
        head_sha: None,
        head_branch: String::new(),
        state: "open".to_string(),
    };
    // The detail read carries the layers; fall back to the list row.
    let detail_path = format!("repos/{repository}/stacks/{stack_number}");
    let detail = match gh_api(cwd, "GET", &detail_path, None).await {
        Ok(value) => value,
        Err(error) if format!("{error:#}").contains("404") => first.clone(),
        Err(error) => return Err(error),
    };
    Ok(Some(parse_stack(&detail, &fallback)))
}

/// One reviewer the signed-in account can request (or un-request).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReviewerCandidate {
    pub id: String,
    pub kind: String,
    pub login: String,
    pub name: Option<String>,
    pub avatar_url: Option<String>,
    pub is_requested: bool,
}

fn trimmed_json(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Reviewer candidates for a pull request, porting upstream's
/// `toReviewerCandidates`: requested reviewers (users and teams) stay
/// removable even when not assignable, the author is excluded, and a
/// text query filters to host-matched assignable users.
pub(crate) async fn pr_reviewer_candidates(
    cwd: &Path,
    repository: &str,
    number: i64,
    query: Option<&str>,
) -> Result<(Vec<ReviewerCandidate>, bool)> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query ReviewerCandidates($owner: String!, $name: String!, $number: Int!, $query: String) \
         { repository(owner: $owner, name: $name) { \
         assignableUsers(first: 100, query: $query) { pageInfo { hasNextPage } nodes { login name avatarUrl } } \
         pullRequest(number: $number) { author { login } \
         reviewRequests(first: 100) { nodes { requestedReviewer { \
         ... on User { login name avatarUrl } \
         ... on Team { slug combinedSlug teamName: name teamAvatarUrl: avatarUrl } \
         ... on Bot { login avatarUrl } } } } } } }",
        serde_json::json!({"owner": owner, "name": name, "number": number, "query": query}),
    )
    .await?;
    let repo = data
        .get("repository")
        .ok_or_else(|| anyhow::anyhow!("GitHub GraphQL returned no repository"))?;
    let pr = repo.get("pullRequest");
    let author = pr
        .and_then(|pr| pr.get("author"))
        .and_then(|author| author.get("login"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let mut candidates: Vec<ReviewerCandidate> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(requests) = pr
        .and_then(|pr| pr.get("reviewRequests"))
        .and_then(|requests| requests.get("nodes"))
        .and_then(serde_json::Value::as_array)
    {
        for request in requests {
            let Some(raw) = request.get("requestedReviewer") else {
                continue;
            };
            if raw.is_null() {
                continue;
            }
            let slug = trimmed_json(raw.get("slug"));
            let id = slug
                .clone()
                .or_else(|| trimmed_json(raw.get("login")));
            let Some(id) = id else { continue };
            let kind = if slug.is_some() { "team" } else { "user" };
            let login = if slug.is_some() {
                trimmed_json(raw.get("combinedSlug")).unwrap_or_else(|| id.clone())
            } else {
                id.clone()
            };
            let name_value = if slug.is_some() {
                raw.get("teamName")
            } else {
                raw.get("name")
            };
            let avatar_value = if slug.is_some() {
                raw.get("teamAvatarUrl")
            } else {
                raw.get("avatarUrl")
            };
            seen.insert(format!("{kind} {id}"));
            candidates.push(ReviewerCandidate {
                id,
                kind: kind.to_string(),
                login,
                name: trimmed_json(name_value),
                avatar_url: trimmed_json(avatar_value),
                is_requested: true,
            });
        }
    }
    let mut host_matches: std::collections::HashSet<String> = std::collections::HashSet::new();
    let truncated = repo
        .get("assignableUsers")
        .and_then(|users| users.get("pageInfo"))
        .and_then(|info| info.get("hasNextPage"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if let Some(users) = repo
        .get("assignableUsers")
        .and_then(|users| users.get("nodes"))
        .and_then(serde_json::Value::as_array)
    {
        for user in users {
            let Some(login) = trimmed_json(user.get("login")) else {
                continue;
            };
            host_matches.insert(login.clone());
            if author.as_deref() == Some(login.as_str()) || seen.contains(&format!("user {login}")) {
                continue;
            }
            seen.insert(format!("user {login}"));
            candidates.push(ReviewerCandidate {
                id: login.clone(),
                kind: "user".to_string(),
                login,
                name: trimmed_json(user.get("name")),
                avatar_url: trimmed_json(user.get("avatarUrl")),
                is_requested: false,
            });
        }
    }
    let query_active = query.is_some_and(|text| !text.trim().is_empty());
    if query_active {
        candidates.retain(|candidate| {
            candidate.kind == "user" && host_matches.contains(&candidate.id)
        });
    }
    Ok((candidates, truncated))
}

/// One label a pull request can carry (candidate listing shape).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LabelCandidate {
    pub name: String,
    pub color: Option<String>,
    pub description: Option<String>,
    pub is_applied: bool,
}

/// Labels that can be applied to a pull request, porting upstream's
/// `toLabelCandidates`: labels already applied but missing from the
/// repository page come first (so they stay removable), then the
/// repository's labels with applied marks. `truncated` is approximated:
/// `gh label list --limit 100` reports whether the page was full, where
/// upstream reads `pageInfo.hasNextPage` from its GraphQL page.
pub(crate) async fn pr_label_candidates(
    cwd: &Path,
    number: i64,
) -> Result<(Vec<LabelCandidate>, bool)> {
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh label list",
        &[
            "label".to_string(),
            "list".to_string(),
            "--json=name,description,color".to_string(),
            "--limit=100".to_string(),
        ],
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh label list", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let labels: Vec<serde_json::Value> = serde_json::from_slice(&raw.stdout)
        .context("GitHub CLI returned non-JSON label output")?;
    let truncated = labels.len() >= 100;
    // Applied labels come from the pull request itself.
    let view = run_gh(
        cwd,
        &gh_program(),
        "gh pr view",
        &pr_view_args(number, "labels")?,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr view", &view, MAX_LIST_OUTPUT_BYTES)?;
    let view_value: serde_json::Value =
        serde_json::from_slice(&view.stdout).context("GitHub CLI returned non-JSON PR output")?;
    let mut applied: Vec<String> = Vec::new();
    if let Some(items) = view_value.get("labels").and_then(serde_json::Value::as_array) {
        for item in items {
            if let Some(name) = trimmed_json(item.get("name"))
                && !applied.contains(&name)
            {
                applied.push(name);
            }
        }
    }
    let mut candidates: Vec<LabelCandidate> = Vec::new();
    let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
    for label in &labels {
        let Some(name) = trimmed_json(label.get("name")) else {
            continue;
        };
        known.insert(name.clone());
        candidates.push(LabelCandidate {
            is_applied: applied.contains(&name),
            name,
            color: trimmed_json(label.get("color")),
            description: trimmed_json(label.get("description")),
        });
    }
    let missing: Vec<LabelCandidate> = applied
        .iter()
        .filter(|name| !known.contains(name.as_str()))
        .map(|name| LabelCandidate {
            name: name.clone(),
            color: None,
            description: None,
            is_applied: true,
        })
        .collect();
    let mut merged = missing;
    merged.extend(candidates);
    Ok((merged, truncated))
}

/// One activity comment on a pull request (issue comment or review).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrActivityComment {
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub author: Option<PrSummaryAuthor>,
    pub body: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_state: Option<String>,
}

/// One commit on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrActivityCommit {
    pub oid: String,
    pub message_headline: String,
    pub committed_date: String,
    pub authors: Vec<PrSummaryAuthor>,
}

/// Activity for one pull request from `gh pr view` (comments, reviews,
/// commits). This is the step-1 activity read: review threads and
/// reactions are not exposed by `gh pr view`, so the WS layer reports
/// threads as truncated rather than inventing them.
pub(crate) async fn pr_activity(
    cwd: &Path,
    number: i64,
) -> Result<(Option<PrSummaryAuthor>, Vec<PrActivityComment>, Vec<PrActivityCommit>)> {
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh pr view",
        &pr_view_args(number, "author,comments,reviews,commits")?,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr view", &raw, MAX_LIST_OUTPUT_BYTES)?;
    parse_pr_activity(&raw.stdout, number)
}

fn parse_pr_activity(
    stdout: &[u8],
    number: i64,
) -> Result<(Option<PrSummaryAuthor>, Vec<PrActivityComment>, Vec<PrActivityCommit>)> {
    if stdout.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("GitHub CLI returned no pull request output (expected a JSON object)");
    }
    let value: serde_json::Value = serde_json::from_slice(stdout)
        .context("GitHub CLI returned unexpected pull request output (expected a JSON object)")?;
    let author = value
        .get("author")
        .cloned()
        .and_then(|raw| serde_json::from_value::<RawAuthor>(raw).ok())
        .and_then(pr_summary_author);
    let mut comments: Vec<PrActivityComment> = Vec::new();
    let mut push_comment = |id: String,
                            kind: &str,
                            raw: &serde_json::Value,
                            created_key: &str,
                            review_state: Option<String>| {
        let created_at = raw
            .get(created_key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if created_at.is_empty() {
            return;
        }
        let comment_author = raw
            .get("author")
            .cloned()
            .and_then(|raw_author| serde_json::from_value::<RawAuthor>(raw_author).ok())
            .and_then(pr_summary_author);
        comments.push(PrActivityComment {
            id,
            kind: kind.to_string(),
            author: comment_author,
            body: raw
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            created_at,
            url: trimmed_json(raw.get("url")),
            review_state,
        });
    };
    let gh_id = |raw: &serde_json::Value| -> Option<String> {
        match raw.get("id") {
            Some(serde_json::Value::String(text)) if !text.trim().is_empty() => {
                Some(text.trim().to_string())
            }
            Some(serde_json::Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    };
    if let Some(items) = value.get("comments").and_then(serde_json::Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            let id = gh_id(item).unwrap_or_else(|| format!("{number}-comment-{index}"));
            push_comment(id, "issue-comment", item, "createdAt", None);
        }
    }
    if let Some(items) = value.get("reviews").and_then(serde_json::Value::as_array) {
        for (index, item) in items.iter().enumerate() {
            let id = gh_id(item).unwrap_or_else(|| format!("{number}-review-{index}"));
            let review_state = item
                .get("state")
                .and_then(serde_json::Value::as_str)
                .map(|state| match state.trim().to_ascii_uppercase().as_str() {
                    "APPROVED" => "approved".to_string(),
                    "CHANGES_REQUESTED" => "changes-requested".to_string(),
                    "COMMENTED" => "commented".to_string(),
                    "DISMISSED" => "dismissed".to_string(),
                    "PENDING" => "pending".to_string(),
                    other => other.to_ascii_lowercase(),
                });
            push_comment(id, "review", item, "submittedAt", review_state);
        }
    }
    comments.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    let mut commits = Vec::new();
    if let Some(items) = value.get("commits").and_then(serde_json::Value::as_array) {
        for item in items {
            let oid = trimmed_json(item.get("oid")).unwrap_or_default();
            if oid.is_empty() {
                continue;
            }
            let mut authors = Vec::new();
            if let Some(raw_authors) = item.get("authors").and_then(serde_json::Value::as_array) {
                for raw_author in raw_authors {
                    let name = trimmed_json(raw_author.get("name"));
                    let login = trimmed_json(raw_author.get("login")).or_else(|| name.clone());
                    if let Some(login) = login {
                        authors.push(PrSummaryAuthor {
                            login,
                            name,
                            avatar_url: trimmed_json(raw_author.get("avatarUrl")),
                        });
                    }
                }
            }
            commits.push(PrActivityCommit {
                oid,
                message_headline: item
                    .get("messageHeadline")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                committed_date: item
                    .get("committedDate")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                authors,
            });
        }
    }
    Ok((author, comments, commits))
}

/// One comment inside a review thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrThreadComment {
    pub id: String,
    #[serde(default)]
    pub author: Option<PrSummaryAuthor>,
    pub body: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_url: Option<String>,
    pub reactions: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_edit: Option<bool>,
}

/// Comments of one review thread, via GraphQL, with upstream's
/// belongs-to-this-pull-request check. Minimized comments are skipped and
/// counted in `hidden`. `next_cursor` is the page cursor when more
/// comments remain.
pub(crate) async fn pr_thread_comments(
    cwd: &Path,
    repository: &str,
    number: i64,
    thread_id: &str,
    cursor: &str,
) -> Result<(Vec<PrThreadComment>, Option<String>, usize)> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query ReviewThreadComments($owner: String!, $name: String!, $number: Int!, $threadId: ID!, $cursor: String) \
         { viewer { login } \
         repository(owner: $owner, name: $name) { pullRequest(number: $number) { id } } \
         node(id: $threadId) { ... on PullRequestReviewThread { \
         pullRequest { id } \
         comments(first: 100, after: $cursor) { pageInfo { hasNextPage endCursor } nodes { \
         id isMinimized author { login name avatarUrl } body createdAt lastEditedAt url \
         pullRequestReview { url } \
         reactions(first: 100) { nodes { content actor { login } } } } } } } }",
        serde_json::json!({
            "owner": owner, "name": name, "number": number,
            "threadId": thread_id, "cursor": cursor,
        }),
    )
    .await?;
    let expected_id = data
        .get("repository")
        .and_then(|repo| repo.get("pullRequest"))
        .and_then(|pr| pr.get("id"))
        .and_then(serde_json::Value::as_str);
    let thread = data
        .get("node")
        .ok_or_else(|| anyhow::anyhow!("review thread not found"))?;
    let thread_pr_id = thread
        .get("pullRequest")
        .and_then(|pr| pr.get("id"))
        .and_then(serde_json::Value::as_str);
    if thread_pr_id.is_none() || thread_pr_id != expected_id {
        bail!("review thread does not belong to this pull request");
    }
    let viewer = data
        .pointer("/viewer/login")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let comments_conn = thread
        .get("comments")
        .ok_or_else(|| anyhow::anyhow!("review thread has no comments connection"))?;
    let next_cursor = match comments_conn
        .get("pageInfo")
        .and_then(|info| info.get("hasNextPage"))
        .and_then(serde_json::Value::as_bool)
    {
        Some(true) => comments_conn
            .get("pageInfo")
            .and_then(|info| info.get("endCursor"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        _ => None,
    };
    let mut comments = Vec::new();
    let mut hidden = 0usize;
    if let Some(items) = comments_conn.get("nodes").and_then(serde_json::Value::as_array) {
        for item in items {
            if item
                .get("isMinimized")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                hidden += 1;
                continue;
            }
            let Some(id) = trimmed_json(item.get("id")) else {
                continue;
            };
            let comment_author = item
                .get("author")
                .cloned()
                .and_then(|raw| serde_json::from_value::<RawAuthor>(raw).ok())
                .and_then(pr_summary_author);
            let can_edit = match (&viewer, &comment_author) {
                (Some(viewer), Some(author)) => Some(viewer == &author.login),
                _ => None,
            };
            comments.push(PrThreadComment {
                id,
                author: comment_author,
                body: item
                    .get("body")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                created_at: item
                    .get("createdAt")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                edited_at: trimmed_json(item.get("lastEditedAt")),
                url: trimmed_json(item.get("url")),
                review_url: item
                    .get("pullRequestReview")
                    .and_then(|review| review.get("url"))
                    .cloned()
                    .and_then(|v| trimmed_json(Some(&v))),
                reactions: reaction_groups(item),
                can_edit,
            });
        }
    }
    Ok((comments, next_cursor, hidden))
}

/// One review thread in a pull-request activity read (step 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrActivityThread {
    pub id: String,
    pub path: String,
    pub line: Option<i64>,
    pub side: String,
    pub is_resolved: bool,
    pub is_outdated: bool,
    pub comments: Vec<PrThreadComment>,
}

/// Step-2 activity reads: review threads (with their comments) and the
/// requested reviewers, from one GraphQL read. `truncated` is true when
/// any page (threads or a thread's comments) reported a next page.
pub(crate) async fn pr_review_threads(
    cwd: &Path,
    repository: &str,
    number: i64,
) -> Result<(Vec<PrActivityThread>, Vec<PrDetailReviewer>, bool)> {
    let (owner, name) = split_repository(repository)?;
    let data = gh_api_graphql(
        cwd,
        "query ReviewThreadsActivity($owner: String!, $name: String!, $number: Int!) \
         { viewer { login } \
         repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
         reviewThreads(first: 100) { pageInfo { hasNextPage } nodes { \
         id path line side isResolved isOutdated \
         comments(first: 100) { pageInfo { hasNextPage } nodes { \
         id isMinimized author { login name avatarUrl } body createdAt lastEditedAt url \
         pullRequestReview { url } \
         reactions(first: 100) { nodes { content actor { login } } } } } } } \
         reviewRequests(first: 100) { nodes { requestedReviewer { __typename \
         ... on User { login name avatarUrl } ... on Bot { login name avatarUrl } \
         ... on Team { slug name organization { login } } } } } } } }",
        serde_json::json!({ "owner": owner, "name": name, "number": number }),
    )
    .await?;
    let pr = data
        .pointer("/repository/pullRequest")
        .ok_or_else(|| anyhow::anyhow!("pull request not found in GraphQL response"))?;
    let viewer = data
        .pointer("/viewer/login")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let mut truncated = pr
        .pointer("/reviewThreads/pageInfo/hasNextPage")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut threads = Vec::new();
    if let Some(nodes) = pr
        .pointer("/reviewThreads/nodes")
        .and_then(serde_json::Value::as_array)
    {
        for node in nodes {
            let Some(id) = trimmed_json(node.get("id")) else {
                continue;
            };
            if node
                .pointer("/comments/pageInfo/hasNextPage")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                truncated = true;
            }
            let mut comments = Vec::new();
            if let Some(items) = node
                .pointer("/comments/nodes")
                .and_then(serde_json::Value::as_array)
            {
                for item in items {
                    if item
                        .get("isMinimized")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    let Some(comment_id) = trimmed_json(item.get("id")) else {
                        continue;
                    };
                    let comment_author = item
                        .get("author")
                        .cloned()
                        .and_then(|raw| serde_json::from_value::<RawAuthor>(raw).ok())
                        .and_then(pr_summary_author);
                    let can_edit = match (&viewer, &comment_author) {
                        (Some(viewer), Some(author)) => Some(viewer == &author.login),
                        _ => None,
                    };
                    comments.push(PrThreadComment {
                        id: comment_id,
                        author: comment_author,
                        body: item
                            .get("body")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        created_at: item
                            .get("createdAt")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        edited_at: trimmed_json(item.get("lastEditedAt")),
                        url: trimmed_json(item.get("url")),
                        review_url: item
                            .pointer("/pullRequestReview/url")
                            .cloned()
                            .and_then(|v| trimmed_json(Some(&v))),
                        reactions: reaction_groups(item),
                        can_edit,
                    });
                }
            }
            threads.push(PrActivityThread {
                id,
                path: node
                    .get("path")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                line: node.get("line").and_then(serde_json::Value::as_i64),
                side: match node
                    .get("side")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase()
                    .as_str()
                {
                    "LEFT" => "left".to_string(),
                    _ => "right".to_string(),
                },
                is_resolved: node
                    .get("isResolved")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                is_outdated: node
                    .get("isOutdated")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
                comments,
            });
        }
    }
    let mut reviewers = Vec::new();
    if let Some(nodes) = pr
        .pointer("/reviewRequests/nodes")
        .and_then(serde_json::Value::as_array)
    {
        for node in nodes {
            let Some(reviewer) = node.get("requestedReviewer") else {
                continue;
            };
            let typename = reviewer
                .get("__typename")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if typename == "Team" {
                let slug = reviewer
                    .get("slug")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let org = reviewer
                    .pointer("/organization/login")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if slug.is_empty() {
                    continue;
                }
                reviewers.push(PrDetailReviewer {
                    login: if org.is_empty() {
                        slug.to_string()
                    } else {
                        format!("{org}/{slug}")
                    },
                    name: trimmed_json(reviewer.get("name")),
                    avatar_url: None,
                    is_bot: false,
                });
            } else if let Some(login) = trimmed_json(reviewer.get("login")) {
                reviewers.push(PrDetailReviewer {
                    login,
                    name: trimmed_json(reviewer.get("name")),
                    avatar_url: trimmed_json(reviewer.get("avatarUrl")),
                    is_bot: typename == "Bot",
                });
            }
        }
    }
    Ok((threads, reviewers, truncated))
}

fn reaction_groups(item: &serde_json::Value) -> Vec<serde_json::Value> {
    // Port of upstream `toReactions`: group the viewer's reaction nodes by
    // content, counting actors and flagging the viewer's own reactions is
    // not possible here (nodes carry no viewer flag), so `viewerHasReacted`
    // stays false — the same conservative answer as other hosts without a
    // viewer-scoped read. Actor logins are retained in order.
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if let Some(nodes) = item
        .get("reactions")
        .and_then(|reactions| reactions.get("nodes"))
        .and_then(serde_json::Value::as_array)
    {
        for node in nodes {
            let Some(raw) = node.get("content").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(content) = reaction_content(raw) else {
                continue;
            };
            let actor = node
                .get("actor")
                .and_then(|actor| actor.get("login"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if !groups.contains_key(content) {
                order.push(content.to_string());
            }
            groups.entry(content.to_string()).or_default().push(actor);
        }
    }
    order
        .iter()
        .map(|content| {
            let actors = &groups[content];
            serde_json::json!({
                "content": content,
                "count": actors.len(),
                "actors": actors,
                "viewerHasReacted": false,
            })
        })
        .collect()
}

fn reaction_content(raw: &str) -> Option<&'static str> {
    // Upstream `reactionContent` map (gitHubPullRequestJson.ts).
    match raw.trim().to_ascii_uppercase().as_str() {
        "THUMBS_UP" => Some("thumbs-up"),
        "THUMBS_DOWN" => Some("thumbs-down"),
        "LAUGH" => Some("laugh"),
        "HOORAY" => Some("hooray"),
        "CONFUSED" => Some("confused"),
        "HEART" => Some("heart"),
        "ROCKET" => Some("rocket"),
        "EYES" => Some("eyes"),
        _ => None,
    }
}

/// Classify a changed file by path alone, porting upstream's
/// `classifyChangedFile` (packages/shared/src/changedFileKind.ts) without
/// a regex engine: each upstream pattern is spelled out below. The order
/// matters — generated beats mocks beats tests beats docs beats code.
pub(crate) fn classify_changed_file(path: &str) -> &'static str {
    let mut segments = path.split('/');
    let name = segments.next_back().unwrap_or("");
    let dirs: Vec<String> = segments.map(|s| s.to_lowercase()).collect();
    let in_dir = |set: &[&str]| dirs.iter().any(|dir| set.contains(&dir.as_str()));
    let lower = name.to_lowercase();
    const GENERATED_FILES: &[&str] = &[
        ".terraform.lock.hcl",
        "bun.lock",
        "bun.lockb",
        "cargo.lock",
        "composer.lock",
        "deno.lock",
        "flake.lock",
        "gemfile.lock",
        "go.sum",
        "gradle.lockfile",
        "mix.lock",
        "npm-shrinkwrap.json",
        "package-lock.json",
        "package.resolved",
        "packages.lock.json",
        "pdm.lock",
        "pipfile.lock",
        "pnpm-lock.yaml",
        "podfile.lock",
        "poetry.lock",
        "pubspec.lock",
        "uv.lock",
        "yarn.lock",
    ];
    if GENERATED_FILES.contains(&lower.as_str())
        || generated_name(&lower)
        || in_dir(&["__generated__", "_generated", "generated"])
    {
        return "generated";
    }
    if mock_name(&lower) || mock_prefix(name) || in_dir(MOCK_DIRS) {
        return "mocks";
    }
    if test_name(&lower) || class_test_name(name) || in_dir(TEST_DIRS) {
        return "tests";
    }
    if docs_name(&lower) && !not_docs_name(name, &lower) {
        return "docs";
    }
    "code"
}

const MOCK_DIRS: &[&str] = &[
    "__fixtures__",
    "__mocks__",
    "__snapshots__",
    "fakes",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stubs",
    "testdata",
];
const TEST_DIRS: &[&str] = &[
    "__tests__", "cypress", "e2e", "evals", "spec", "specs", "test", "tests",
];

fn generated_name(lower: &str) -> bool {
    // /\.generated\.|\.gen\.|\.g\.dart$|\.pb\.go$|_pb2(_grpc)?\.py$|
    // _pb\.(js|ts|d\.ts)$|\.pb\.(cc|h)$|\.min\.(js|css)$|
    // \.([cm]?js|jsx|d\.[cm]?ts|css)\.map$/i
    if lower.contains(".generated.") || lower.contains(".gen.") {
        return true;
    }
    for suffix in [
        ".g.dart",
        ".pb.go",
        "_pb.js",
        "_pb.ts",
        "_pb.d.ts",
        ".pb.cc",
        ".pb.h",
        ".min.js",
        ".min.css",
    ] {
        if lower.ends_with(suffix) {
            return true;
        }
    }
    if let Some(stem) = lower.strip_suffix(".py")
        && (stem.ends_with("_pb2") || stem.ends_with("_pb2_grpc"))
    {
        return true;
    }
    if let Some(stem) = lower.strip_suffix(".map") {
        for suffix in [
            ".js", ".mjs", ".cjs", ".jsx", ".ts", ".mts", ".cts", ".tsx", ".css",
        ] {
            if stem.ends_with(suffix) {
                return true;
            }
        }
    }
    false
}

fn mock_name(lower: &str) -> bool {
    // /\.snap$|\.(mocks?|fixtures?|stubs?|fakes?)\.[^.]+$/i
    if lower.ends_with(".snap") {
        return true;
    }
    let Some((stem, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    !ext.is_empty()
        && ["mock", "mocks", "fixture", "fixtures", "stub", "stubs", "fake", "fakes"]
            .iter()
            .any(|keyword| stem.ends_with(&format!(".{keyword}")))
}

fn mock_prefix(name: &str) -> bool {
    // /^([Mm]ocks?|[Ff]ixtures?|[Ss]tubs?|[Ff]akes?)([-_.A-Z]|$)/ — the
    // tail after the first letter stays lowercase in the regex.
    for word in ["mock", "mocks", "fixture", "fixtures", "stub", "stubs", "fake", "fakes"] {
        for variant in [word.to_string(), capitalized(word)] {
            if let Some(rest) = name.strip_prefix(&variant) {
                let next = rest.chars().next();
                if next.is_none()
                    || matches!(next, Some(c) if matches!(c, '-' | '_' | '.') || c.is_ascii_uppercase())
                {
                    return true;
                }
            }
        }
    }
    false
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

const SCRIPT_EXTS: &[&str] = &[
    "ts", "tsx", "js", "jsx", "mts", "mtsx", "mjs", "mjsx", "cts", "ctsx", "cjs", "cjsx",
];

fn test_name(lower: &str) -> bool {
    // /(\.(test|spec|e2e|eval|stories)\.[^.]+$|
    //   \.(test|spec)-d\.[cm]?[jt]sx?$|\.cy\.[cm]?[jt]sx?$|
    //   _(tests?|spec)\.[^.]+$|^test_.+\.py$|^tests\.py$|
    //   ^conftest\.py$|^(vitest|jest)\.setup\.[^.]+$)/i
    if lower == "tests.py" || lower == "conftest.py" {
        return true;
    }
    if lower.starts_with("test_") && lower.ends_with(".py") && lower.len() > "test_.py".len() {
        return true;
    }
    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    if SCRIPT_EXTS.contains(&ext) {
        for marker in [".test-d.", ".spec-d.", ".cy."] {
            if lower.contains(marker) {
                return true;
            }
        }
    }
    // \.(test|spec|e2e|eval|stories)\.[^.]+$ and _(tests?|spec)\.[^.]+$
    let stem = &lower[..lower.len() - ext.len() - 1];
    if !ext.is_empty()
        && (["test", "spec", "e2e", "eval", "stories"]
            .iter()
            .any(|keyword| stem.ends_with(&format!(".{keyword}")))
            || ["test", "tests", "spec"]
                .iter()
                .any(|keyword| stem.ends_with(&format!("_{keyword}"))))
    {
        return true;
    }
    // (vitest|jest).setup.<ext>
    stem.ends_with("vitest.setup") || stem.ends_with("jest.setup")
}

fn class_test_name(name: &str) -> bool {
    // /(Tests?|Spec)\.(java|kt|kts|scala|groovy|cs|php|swift|m)$/ (case-sensitive)
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext,
        "java" | "kt" | "kts" | "scala" | "groovy" | "cs" | "php" | "swift" | "m"
    ) && (stem.ends_with("Test") || stem.ends_with("Tests") || stem.ends_with("Spec"))
}

fn docs_name(lower: &str) -> bool {
    [".md", ".mdx", ".markdown", ".rst", ".adoc", ".txt"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

fn not_docs_name(name: &str, lower: &str) -> bool {
    // /^(requirements.*|constraints.*|CMakeLists|robots|llms)\.txt$/i —
    // note CMakeLists keeps its case because the alternation carries no
    // override; upstream applies /i to the whole pattern, so it matches
    // any case. We follow the regex as written.
    if name == "CMakeLists.txt" {
        return true;
    }
    for prefix in ["requirements", "constraints"] {
        if lower.starts_with(prefix) && lower.ends_with(".txt") {
            return true;
        }
    }
    lower == "robots.txt" || lower == "llms.txt"
}

/// Sum per-file line counts into the change-breakdown buckets, in
/// `code, tests, mocks, generated, docs` order.
pub(crate) fn summarize_changed_files(
    files: &[PrFileStat],
) -> [(&'static str, i64, i64); 5] {
    let mut buckets: [(&'static str, i64, i64); 5] = [
        ("code", 0, 0),
        ("tests", 0, 0),
        ("mocks", 0, 0),
        ("generated", 0, 0),
        ("docs", 0, 0),
    ];
    for file in files {
        let kind = classify_changed_file(&file.path);
        let bucket = buckets
            .iter_mut()
            .find(|(name, _, _)| *name == kind)
            .expect("classifier returns a known bucket");
        bucket.1 += file.additions.max(0);
        bucket.2 += file.deletions.max(0);
    }
    buckets
}

pub(crate) async fn create_issue(cwd: &Path, title: &str, body: &str) -> Result<String> {
    use std::io::Write;

    let (title, body, _) = validate_create_inputs(title, body, None)?;
    let mut description = tempfile::NamedTempFile::new()?;
    description.write_all(body.as_bytes())?;
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh issue create",
        &[
            "issue".into(),
            "create".into(),
            format!("--title={title}"),
            format!("--body-file={}", description.path().to_string_lossy()),
        ],
        CREATE_TIMEOUT,
        MAX_CREATE_OUTPUT_BYTES,
    )
    .await?;
    extract_gh_item_url(&String::from_utf8_lossy(&raw.stdout), "issues")
        .context("GitHub reported success without an issue URL")
}

/// Create a pull request from the branch currently checked out at `cwd`.
///
/// The current branch must already exist on a remote (known via its
/// configured upstream or a remote-tracking ref); that remote head is
/// passed explicitly to `gh pr create --head=...`. This function never
/// pushes, commits, or otherwise mutates the local repository, and it
/// fails with an explanation — before running `gh` — when no remote head
/// is known. `base`, when given, names the base branch; otherwise the
/// repository default branch is used by `gh`. Returns the created pull
/// request URL as printed by `gh`.
pub(crate) async fn create_pull_request(
    cwd: &Path,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> anyhow::Result<String> {
    create_pull_request_with_programs(cwd, &gh_program(), &git_program(), title, body, base, draft)
        .await
}

// ---------------------------------------------------------------------------
// Program resolution (PATH lookup, with a test override)
// ---------------------------------------------------------------------------

fn env_program(var: &str, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from(fallback),
    }
}

fn gh_program() -> PathBuf {
    env_program("WORKBENCH_GH_BIN", "gh")
}

fn git_program() -> PathBuf {
    env_program("WORKBENCH_GIT_BIN", "git")
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

async fn pull_requests_with_program(cwd: &Path, gh: &Path) -> anyhow::Result<Vec<PullRequest>> {
    pull_requests_with_program_state(cwd, gh, "open").await
}

async fn pull_requests_with_program_state(
    cwd: &Path,
    gh: &Path,
    state: &str,
) -> anyhow::Result<Vec<PullRequest>> {
    // Prefer the review-aware field set; older `gh` builds reject the
    // extra fields wholesale, so retry once with the legacy set (the
    // involvement logins then stay empty rather than failing the list).
    match pull_requests_list_once(cwd, gh, state, PR_FIELDS_WITH_REVIEW).await {
        Ok(items) => Ok(items),
        Err(_) => pull_requests_list_once(cwd, gh, state, PR_FIELDS).await,
    }
}

async fn pull_requests_list_once(
    cwd: &Path,
    gh: &Path,
    state: &str,
    fields: &str,
) -> anyhow::Result<Vec<PullRequest>> {
    let raw = run_gh(
        cwd,
        gh,
        "gh pr list",
        &pull_request_list_args_for(state, fields),
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr list", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let items = parse_pull_requests(&raw.stdout)?;
    tracing::debug!(count = items.len(), "parsed pull request list");
    Ok(items)
}

async fn pr_summary_with_program(cwd: &Path, gh: &Path, number: i64) -> Result<PrSummary> {
    match pr_summary_once(cwd, gh, number, PR_VIEW_FIELDS_WITH_REVIEWS).await {
        Ok(summary) => Ok(summary),
        Err(_) => pr_summary_once(cwd, gh, number, PR_VIEW_FIELDS).await,
    }
}

async fn pr_summary_once(
    cwd: &Path,
    gh: &Path,
    number: i64,
    fields: &str,
) -> Result<PrSummary> {
    let raw = run_gh(
        cwd,
        gh,
        "gh pr view",
        &pr_view_args(number, fields)?,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr view", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let summary = parse_pr_summary(&raw.stdout)?;
    if summary.number != number {
        bail!(
            "GitHub CLI returned pull request {} for the requested pull request {number} \
             (expected a single pull request object)",
            summary.number
        );
    }
    Ok(summary)
}

async fn pr_stats_with_program(cwd: &Path, gh: &Path, number: i64) -> Result<PrStats> {
    let raw = run_gh(
        cwd,
        gh,
        "gh pr view",
        &pr_view_args(number, PR_STATS_FIELDS)?,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr view", &raw, MAX_LIST_OUTPUT_BYTES)?;
    parse_pr_stats(&raw.stdout)
}

async fn pr_detail_with_program(
    cwd: &Path,
    gh: &Path,
    number: i64,
    repository: &str,
) -> Result<PrDetail> {
    let raw = run_gh(
        cwd,
        gh,
        "gh pr view",
        &pr_view_args(number, PR_DETAIL_FIELDS)?,
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh pr view", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let parsed: RawPrView = serde_json::from_slice(&raw.stdout).context(
        "GitHub CLI returned unexpected pull request output (expected a JSON object \
         with number, title, and url for the pull request)",
    )?;
    if parsed.number != number {
        bail!(
            "GitHub CLI returned pull request {} for the requested pull request {number} \
             (expected a single pull request object)",
            parsed.number
        );
    }
    let summary = summary_from_raw(&parsed)?;
    let labels = parsed
        .labels
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|label| {
            let name = label.name.as_deref().map(str::trim).filter(|n| !n.is_empty())?;
            Some(PrDetailLabel {
                name: name.to_string(),
                color: label.color.clone(),
                description: label.description.clone(),
            })
        })
        .collect();
    let checks = parsed
        .status_check_rollup
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|check| {
            let name = check.name.as_deref().map(str::trim).filter(|n| !n.is_empty())?;
            Some(PrDetailCheck {
                name: name.to_string(),
                status: check_status(check).to_string(),
                description: check.description.clone(),
                url: check.details_url.clone().or_else(|| check.target_url.clone()),
            })
        })
        .collect();
    let (access, reviewers) =
        pr_detail_access(cwd, repository, number, &summary.head_ref_name, &summary.state).await?;
    Ok(PrDetail {
        summary,
        body: parsed.body.unwrap_or_default(),
        labels,
        checks,
        reviewers,
        access,
    })
}

fn permission_at_least(permission: Option<&str>, levels: &[&str]) -> bool {
    permission.is_some_and(|p| levels.contains(&p))
}

/// `true` when the GraphQL repository permission grants write access.
pub(crate) fn permission_can_write(permission: Option<&str>) -> bool {
    permission_at_least(permission, &["WRITE", "MAINTAIN", "ADMIN"])
}

/// `true` when the GraphQL repository permission grants triage access.
pub(crate) fn permission_can_triage(permission: Option<&str>) -> bool {
    permission_at_least(permission, &["TRIAGE", "WRITE", "MAINTAIN", "ADMIN"])
}

async fn pr_detail_access(
    cwd: &Path,
    repository: &str,
    number: i64,
    head_ref_name: &str,
    state: &str,
) -> Result<(PrDetailAccess, Vec<PrDetailReviewer>)> {
    let mut parts = repository.trim().trim_matches('/').split('/');
    let (owner, name) = match (parts.next(), parts.next(), parts.next()) {
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty() => {
            (owner.to_string(), name.trim_end_matches(".git").to_string())
        }
        _ => bail!("repository must be an owner/name pair: {repository}"),
    };
    let data = gh_api_graphql(
        cwd,
        PR_DETAIL_GRAPHQL,
        serde_json::json!({
            "owner": owner,
            "name": name,
            "number": number,
            "headRef": head_ref_name,
        }),
    )
    .await?;
    let repo = data.get("repository").cloned().unwrap_or(serde_json::Value::Null);
    let pr = repo.get("pullRequest").cloned().unwrap_or(serde_json::Value::Null);
    let flag = |value: &serde_json::Value, key: &str| {
        value.get(key).and_then(serde_json::Value::as_bool).unwrap_or(false)
    };
    let text = |value: &serde_json::Value, key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let head_repository = pr.get("headRepository").cloned().unwrap_or(serde_json::Value::Null);
    let head_ref_present = pr
        .get("headRef")
        .and_then(|h| h.get("name"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|n| !n.is_empty());
    let is_cross = flag(&pr, "isCrossRepository");
    let viewer_did_author = flag(&pr, "viewerDidAuthor");
    let head_owner_typename = pr
        .get("headRepositoryOwner")
        .and_then(|o| o.get("__typename"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let can_edit_maintainer_edits = state == "open"
        && is_cross
        && viewer_did_author
        && head_owner_typename == "User"
        && !head_repository.is_null()
        && head_ref_present;
    let auto_merge_request = pr.get("autoMergeRequest").cloned().unwrap_or(serde_json::Value::Null);
    let auto_merge_method = auto_merge_request
        .get("mergeMethod")
        .and_then(serde_json::Value::as_str)
        .map(|m| m.to_ascii_lowercase());
    let behind_by = pr
        .get("baseRef")
        .and_then(|b| b.get("compare"))
        .and_then(|c| c.get("behindBy"))
        .and_then(serde_json::Value::as_i64);
    let access = PrDetailAccess {
        merge_allowed: flag(&repo, "mergeCommitAllowed"),
        squash_allowed: flag(&repo, "squashMergeAllowed"),
        rebase_allowed: flag(&repo, "rebaseMergeAllowed"),
        auto_merge_allowed: flag(&repo, "autoMergeAllowed"),
        viewer_permission: text(&repo, "viewerPermission"),
        head_viewer_permission: text(&head_repository, "viewerPermission"),
        viewer_can_update: flag(&pr, "viewerCanUpdate"),
        viewer_did_author,
        viewer_can_update_branch: flag(&pr, "viewerCanUpdateBranch"),
        maintainer_can_modify: pr.get("maintainerCanModify").and_then(serde_json::Value::as_bool),
        can_edit_maintainer_edits,
        can_merge_now: text(&pr, "mergeStateStatus").as_deref() == Some("CLEAN"),
        auto_merge_enabled: !auto_merge_request.is_null(),
        auto_merge_method,
        behind_by: if state == "open" { behind_by } else { None },
        head_repository_name_with_owner: text(&head_repository, "nameWithOwner"),
        merge_commit_sha: pr
            .get("mergeCommit")
            .and_then(|m| m.get("oid"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
        merged_by_login: pr
            .get("mergedBy")
            .and_then(|m| m.get("login"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
    };
    let mut reviewers = Vec::new();
    if let Some(nodes) = pr
        .get("reviewRequests")
        .and_then(|r| r.get("nodes"))
        .and_then(serde_json::Value::as_array)
    {
        for node in nodes {
            let Some(reviewer) = node.get("requestedReviewer") else {
                continue;
            };
            let typename = reviewer
                .get("__typename")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let login = match typename {
                "Team" => {
                    let slug = reviewer
                        .get("slug")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let org = reviewer
                        .get("organization")
                        .and_then(|o| o.get("login"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if slug.is_empty() {
                        continue;
                    }
                    if org.is_empty() {
                        slug.to_string()
                    } else {
                        format!("{org}/{slug}")
                    }
                }
                _ => {
                    let login = reviewer
                        .get("login")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|l| !l.is_empty());
                    match login {
                        Some(login) => login.to_string(),
                        None => continue,
                    }
                }
            };
            reviewers.push(PrDetailReviewer {
                login,
                name: if typename == "Team" {
                    text(reviewer, "name")
                } else {
                    None
                },
                avatar_url: None,
                is_bot: typename == "Bot",
            });
        }
    }
    Ok((access, reviewers))
}

/// One file entry from the REST pulls-files endpoint.
#[derive(Debug, Clone, Default)]
struct RawPrFile {
    filename: String,
    previous_filename: Option<String>,
    status: String,
    patch: Option<String>,
}

/// Page through `repos/{repo}/pulls/{n}/files` (100/page, at most 5 pages
/// like upstream's bounded walks).
async fn pr_files_list(
    cwd: &Path,
    repository: &str,
    number: i64,
    page: u32,
) -> Result<Vec<RawPrFile>> {
    let value = gh_api(
        cwd,
        "GET",
        &format!("repos/{repository}/pulls/{number}/files?per_page=100&page={page}"),
        None,
    )
    .await?;
    let Some(rows) = value.as_array() else {
        bail!("unexpected pull request files response (expected a JSON array)");
    };
    Ok(rows
        .iter()
        .map(|row| RawPrFile {
            filename: row
                .get("filename")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            previous_filename: row
                .get("previous_filename")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            status: row
                .get("status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string(),
            patch: row
                .get("patch")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
        })
        .collect())
}

async fn pr_all_files(cwd: &Path, repository: &str, number: i64) -> Result<Vec<RawPrFile>> {
    let mut all = Vec::new();
    for page in 1..=5u32 {
        let files = pr_files_list(cwd, repository, number, page).await?;
        let count = files.len();
        all.extend(files);
        if count < 100 {
            break;
        }
    }
    Ok(all)
}

/// Percent-encode one query value (everything but unreserved chars).
fn encode_segment(value: &str) -> String {
    let mut out = String::new();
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

fn encode_path_segments(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            let mut out = String::new();
            for byte in segment.bytes() {
                match byte {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                        out.push(byte as char)
                    }
                    _ => out.push_str(&format!("%{byte:02X}")),
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Fetch raw bytes through `gh api` with an explicit `Accept` header
/// (contents reads ask for `application/vnd.github.raw+json`).
pub(crate) async fn gh_api_raw(cwd: &Path, path: &str, accept: &str) -> Result<Vec<u8>> {
    let raw = run_gh(
        cwd,
        &gh_program(),
        "gh api raw",
        &[
            "api".to_string(),
            path.to_string(),
            "-X".to_string(),
            "GET".to_string(),
            "-H".to_string(),
            format!("Accept: {accept}"),
        ],
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh api", &raw, MAX_LIST_OUTPUT_BYTES)?;
    Ok(raw.stdout.to_vec())
}

const MAX_CONTENT_BYTES: usize = 1024 * 1024;

async fn pr_file_contents(
    cwd: &Path,
    repository: &str,
    path: &str,
    git_ref: &str,
) -> Result<String> {
    let api_path = format!(
        "repos/{repository}/contents/{}?ref={}",
        encode_path_segments(path),
        git_ref
    );
    let bytes = gh_api_raw(cwd, &api_path, "application/vnd.github.raw+json").await?;
    if bytes.len() > MAX_CONTENT_BYTES {
        bail!("file contents exceed the 1 MiB expansion limit");
    }
    if bytes.contains(&0) {
        bail!("binary file contents are unavailable");
    }
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("file contents are not valid UTF-8"))
}

/// Upstream `pullRequests.diffFileContents`: expand one changed file at
/// its old (merge-base) and new (head) revisions. Unchanged paths are
/// refused so a PR read cannot become an arbitrary repository read.
pub(crate) async fn pr_diff_file_contents(
    cwd: &Path,
    repository: &str,
    number: i64,
    commit: Option<&str>,
    change_type: &str,
    old_path: &str,
    new_path: &str,
) -> Result<(String, String)> {
    anyhow::ensure!(
        matches!(
            change_type,
            "change" | "rename-pure" | "rename-changed" | "new" | "deleted"
        ),
        "invalid changeType: {change_type}"
    );
    let files = pr_all_files(cwd, repository, number).await?;
    let matched = files.iter().any(|file| {
        file.filename == new_path
            && file.previous_filename.as_deref().unwrap_or(&file.filename) == old_path
    });
    anyhow::ensure!(matched, "This file is not part of the change request.");

    let (base_sha, head_ref) = match commit.filter(|s| !s.trim().is_empty()) {
        Some(sha) => {
            let object = gh_api(cwd, "GET", &format!("repos/{repository}/commits/{sha}"), None)
                .await?;
            let parent = object
                .get("parents")
                .and_then(serde_json::Value::as_array)
                .and_then(|parents| parents.first())
                .and_then(|p| p.get("sha"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("commit {sha} has no parent to diff against"))?
                .to_string();
            (parent, sha.to_string())
        }
        None => {
            let pull = gh_api(cwd, "GET", &format!("repos/{repository}/pulls/{number}"), None)
                .await?;
            let base = pull
                .get("base")
                .and_then(|b| b.get("sha"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("pull request {number} has no base sha"))?
                .to_string();
            let head = pull
                .get("head")
                .and_then(|b| b.get("sha"))
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("pull request {number} has no head sha"))?
                .to_string();
            (base, head)
        }
    };
    let compare =
        gh_api(cwd, "GET", &format!("repos/{repository}/compare/{base_sha}...{head_ref}"), None)
            .await?;
    let old_ref = compare
        .get("merge_base_commit")
        .and_then(|m| m.get("sha"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&base_sha)
        .to_string();
    let old_contents = if change_type == "new" {
        String::new()
    } else {
        pr_file_contents(cwd, repository, old_path, &old_ref).await?
    };
    let new_contents = if change_type == "deleted" {
        String::new()
    } else {
        pr_file_contents(cwd, repository, new_path, &head_ref).await?
    };
    Ok((old_contents, new_contents))
}

/// One page of the upstream `POST /api/pull-requests/diff` result.
#[derive(Debug, Clone, Default)]
pub struct PrDiffPatch {
    pub patch: String,
    pub truncated: bool,
    pub next_cursor: Option<String>,
}

/// Assemble the PR patch for one 100-file page (optionally one path) from
/// the REST files endpoint's per-file patches.
pub(crate) async fn pr_diff_patch(
    cwd: &Path,
    repository: &str,
    number: i64,
    cursor: Option<&str>,
    path: Option<&str>,
) -> Result<PrDiffPatch> {
    let page: u32 = cursor
        .and_then(|c| c.trim().parse().ok())
        .unwrap_or(1)
        .max(1);
    let files = pr_files_list(cwd, repository, number, page).await?;
    let total_on_page = files.len();
    let mut truncated = false;
    let mut parts = Vec::new();
    for file in &files {
        if let Some(want) = path
            && file.filename != want
        {
            continue;
        }
        match &file.patch {
            Some(patch) => parts.push(patch.trim_end_matches('\n').to_string()),
            // Binary/oversized files carry no patch upstream; the page is
            // reported truncated rather than silently incomplete.
            None => truncated = true,
        }
    }
    Ok(PrDiffPatch {
        patch: parts.join("\n"),
        truncated,
        next_cursor: (total_on_page >= 100).then(|| (page + 1).to_string()),
    })
}

fn pr_view_args(number: i64, fields: &str) -> Result<Vec<String>> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    Ok(vec![
        "pr".to_string(),
        "view".to_string(),
        number.to_string(),
        format!("--json={fields}"),
    ])
}

async fn issues_with_program(cwd: &Path, gh: &Path) -> anyhow::Result<Vec<Issue>> {
    let raw = run_gh(
        cwd,
        gh,
        "gh issue list",
        &issue_list_args(),
        LIST_TIMEOUT,
        MAX_LIST_OUTPUT_BYTES,
    )
    .await?;
    ensure_not_truncated("gh issue list", &raw, MAX_LIST_OUTPUT_BYTES)?;
    let items = parse_issues(&raw.stdout)?;
    tracing::debug!(count = items.len(), "parsed issue list");
    Ok(items)
}

fn pull_request_list_args() -> Vec<String> {
    pull_request_list_args_for("open", PR_FIELDS)
}

fn pull_request_list_args_for(state: &str, fields: &str) -> Vec<String> {
    vec![
        "pr".to_string(),
        "list".to_string(),
        format!("--state={state}"),
        format!("--limit={LIST_LIMIT}"),
        format!("--json={fields}"),
    ]
}

fn issue_list_args() -> Vec<String> {
    vec![
        "issue".to_string(),
        "list".to_string(),
        "--state=open".to_string(),
        format!("--limit={LIST_LIMIT}"),
        format!("--json={ISSUE_FIELDS}"),
    ]
}

/// Run `gh` with `args` in `cwd`; map its failures to actionable errors.
async fn run_gh(
    cwd: &Path,
    program: &Path,
    label: &str,
    args: &[String],
    timeout_duration: Duration,
    max_per_stream: usize,
) -> Result<RawOutput> {
    ensure_dir(cwd).await?;
    tracing::debug!(op = label, cwd = %cwd.display(), "running GitHub CLI");
    let mut cmd = gh_command(cwd, program);
    cmd.args(args.iter());
    let raw = run_bounded(
        cmd,
        label,
        "GitHub CLI (`gh`) was not found; install the GitHub CLI and run \
         `gh auth login` (or set `GH_TOKEN`), then try again",
        timeout_duration,
        max_per_stream,
    )
    .await?;
    if !raw.status.success() {
        return Err(gh_failure(label, &raw));
    }
    Ok(raw)
}

fn gh_command(cwd: &Path, program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Never prompt (and disable the update notifier, which would only
        // add noise / latency to stderr).
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        // The repository must come from `cwd`, not the ambient environment.
        .env_remove("GH_REPO")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

fn ensure_not_truncated(label: &str, raw: &RawOutput, cap: usize) -> Result<()> {
    if raw.truncated {
        bail!(
            "{label} output exceeded the {cap}-byte limit and was truncated; \
             refusing to parse partial output"
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Pull-request creation
// ---------------------------------------------------------------------------

async fn create_pull_request_with_programs(
    cwd: &Path,
    gh: &Path,
    git: &Path,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> anyhow::Result<String> {
    // Validate everything caller-controlled before touching any process.
    let (title, body, base) = validate_create_inputs(title, body, base)?;
    ensure_dir(cwd).await?;

    // The head must be a branch already known on a remote; gh is never
    // given the chance to prompt for, or perform, a push.
    let head = resolve_remote_head(cwd, git).await?;

    let args = pull_request_create_args(&title, &body, base.as_deref(), &head, draft);
    let raw = run_gh(
        cwd,
        gh,
        "gh pr create",
        &args,
        CREATE_TIMEOUT,
        MAX_CREATE_OUTPUT_BYTES,
    )
    .await?;

    match extract_pull_request_url(&String::from_utf8_lossy(&raw.stdout)) {
        Some(url) => Ok(url),
        None => {
            let snippet = snippet(&redact_secrets(&String::from_utf8_lossy(&raw.stdout)), 500);
            if raw.truncated {
                bail!(
                    "gh pr create reported success but its output exceeded the \
                     {MAX_CREATE_OUTPUT_BYTES}-byte limit and contained no pull \
                     request URL; refusing to guess the created URL"
                );
            }
            bail!(
                "gh pr create reported success but its output did not contain a \
                 pull request URL; refusing to guess the created URL (output: \
                 {})",
                snippet.trim()
            )
        }
    }
}

fn pull_request_create_args(
    title: &str,
    body: &str,
    base: Option<&str>,
    head: &str,
    draft: bool,
) -> Vec<String> {
    // `--flag=value` form everywhere: values are single argv tokens, so
    // titles/bodies beginning with `-` or containing spaces cannot be
    // reinterpreted as flags, and no shell is involved at any point.
    let mut args = vec![
        "pr".to_string(),
        "create".to_string(),
        format!("--title={title}"),
        format!("--body={body}"),
        format!("--head={head}"),
    ];
    if let Some(base) = base {
        args.push(format!("--base={base}"));
    }
    if draft {
        args.push("--draft".to_string());
    }
    args
}

/// Extract the pull-request URL from `gh pr create` stdout: the first
/// whitespace-delimited token that looks like an `https://` URL containing
/// `/pull/`.
fn extract_pull_request_url(stdout: &str) -> Option<String> {
    extract_gh_item_url(stdout, "pull")
}

fn extract_gh_item_url(stdout: &str, item: &str) -> Option<String> {
    stdout.split_whitespace().find_map(|token| {
        let token = token.trim_end_matches(['.', ',', ';']);
        let url = reqwest::Url::parse(token).ok()?;
        let mut parts = url.path_segments()?.rev();
        let number = parts.next()?.parse::<u64>().ok()?;
        if url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && number > 0
            && parts.next() == Some(item)
        {
            Some(url.to_string())
        } else {
            None
        }
    })
}

// ---------------------------------------------------------------------------
// JSON parsing of `gh --json` output
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct RawAuthor {
    #[serde(default)]
    login: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "avatarUrl")]
    avatar_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawLabel {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCheck {
    #[serde(default, rename = "__typename")]
    typename: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default, rename = "detailsUrl")]
    details_url: Option<String>,
    #[serde(default, rename = "targetUrl")]
    target_url: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawPullRequest {
    number: i64,
    title: String,
    url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default, rename = "isDraft")]
    is_draft: bool,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
    #[serde(default, rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(default, rename = "headRefName")]
    head_ref_name: Option<String>,
    #[serde(default, rename = "baseRefName")]
    base_ref_name: Option<String>,
    #[serde(default)]
    labels: Option<Vec<RawLabel>>,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(default, rename = "reviewDecision")]
    review_decision: Option<String>,
    #[serde(default, rename = "statusCheckRollup")]
    status_check_rollup: Option<Vec<RawCheck>>,
    #[serde(default)]
    body: Option<String>,
    /// `gh` `reviewRequests`: login strings on current builds.
    #[serde(default, rename = "reviewRequests")]
    review_requests: Option<Vec<serde_json::Value>>,
    /// `gh` `latestReviews`: objects carrying an `author.login`.
    #[serde(default, rename = "latestReviews")]
    latest_reviews: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct RawIssue {
    number: i64,
    title: String,
    url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
    #[serde(default, rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(default)]
    labels: Option<Vec<RawLabel>>,
    #[serde(default)]
    assignees: Option<Vec<RawAuthor>>,
    #[serde(default)]
    body: Option<String>,
}

fn parse_pull_requests(stdout: &[u8]) -> Result<Vec<PullRequest>> {
    if stdout.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("GitHub CLI returned no pull request output (expected a JSON array)");
    }
    let raw: Vec<RawPullRequest> = serde_json::from_slice(stdout).context(
        "GitHub CLI returned unexpected pull request output (expected a JSON array \
         with number, title, and url for each pull request)",
    )?;
    Ok(raw.into_iter().map(PullRequest::from).collect())
}

fn parse_issues(stdout: &[u8]) -> Result<Vec<Issue>> {
    if stdout.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("GitHub CLI returned no issue output (expected a JSON array)");
    }
    let raw: Vec<RawIssue> = serde_json::from_slice(stdout).context(
        "GitHub CLI returned unexpected issue output (expected a JSON array \
         with number, title, and url for each issue)",
    )?;
    Ok(raw.into_iter().map(Issue::from).collect())
}

#[derive(Debug, Deserialize)]
struct RawPrView {
    number: i64,
    title: String,
    url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default, rename = "isDraft")]
    is_draft: bool,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default, rename = "headRefName")]
    head_ref_name: Option<String>,
    #[serde(default, rename = "baseRefName")]
    base_ref_name: Option<String>,
    #[serde(default, rename = "headRefOid")]
    head_ref_oid: Option<String>,
    #[serde(default)]
    additions: Option<i64>,
    #[serde(default)]
    deletions: Option<i64>,
    #[serde(default, rename = "changedFiles")]
    changed_files: Option<i64>,
    #[serde(default, rename = "reviewDecision")]
    review_decision: Option<String>,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(default, rename = "statusCheckRollup")]
    status_check_rollup: Option<Vec<RawCheck>>,
    #[serde(default, rename = "updatedAt")]
    updated_at: Option<String>,
    #[serde(default, rename = "createdAt")]
    created_at: Option<String>,
    #[serde(default, rename = "closedAt")]
    closed_at: Option<String>,
    #[serde(default, rename = "mergedAt")]
    merged_at: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    labels: Option<Vec<RawLabel>>,
    /// `gh` `latestReviews` entries for the review-decision fallback.
    #[serde(default, rename = "latestReviews")]
    latest_reviews: Option<Vec<RawLatestReview>>,
    #[serde(default, rename = "autoMergeRequest")]
    auto_merge_request: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct RawLatestReview {
    #[serde(default)]
    state: Option<String>,
    #[serde(default, rename = "isMinimized")]
    is_minimized: bool,
}

#[derive(Debug, Deserialize)]
struct RawPrStats {
    #[serde(default)]
    additions: Option<i64>,
    #[serde(default)]
    deletions: Option<i64>,
}

fn trimmed_nonempty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn parse_pr_summary(stdout: &[u8]) -> Result<PrSummary> {
    if stdout.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("GitHub CLI returned no pull request output (expected a JSON object)");
    }
    let raw: RawPrView = serde_json::from_slice(stdout).context(
        "GitHub CLI returned unexpected pull request output (expected a JSON object \
         with number, title, and url for the pull request)",
    )?;
    summary_from_raw(&raw)
}

fn summary_from_raw(raw: &RawPrView) -> Result<PrSummary> {
    let updated_at = trimmed_nonempty(raw.updated_at.clone()).ok_or_else(|| {
        anyhow::anyhow!("GitHub CLI returned unexpected pull request output (missing updatedAt)")
    })?;
    let head_ref_name = trimmed_nonempty(raw.head_ref_name.clone()).ok_or_else(|| {
        anyhow::anyhow!("GitHub CLI returned unexpected pull request output (missing headRefName)")
    })?;
    let base_ref_name = trimmed_nonempty(raw.base_ref_name.clone()).ok_or_else(|| {
        anyhow::anyhow!("GitHub CLI returned unexpected pull request output (missing baseRefName)")
    })?;
    if raw.title.trim().is_empty() || raw.url.trim().is_empty() {
        bail!("GitHub CLI returned unexpected pull request output (empty title or url)");
    }
    let merged_at = trimmed_nonempty(raw.merged_at.clone());
    Ok(PrSummary {
        number: raw.number,
        title: raw.title.clone(),
        url: raw.url.clone(),
        // Upstream `toState`: a merged timestamp settles the state even
        // when the host's own state field says something else.
        state: summary_state(raw.state.as_deref(), merged_at.as_deref()).to_string(),
        is_draft: raw.is_draft,
        head_ref_name,
        base_ref_name,
        closed_at: trimmed_nonempty(raw.closed_at.clone()),
        merged_at,
        created_at: trimmed_nonempty(raw.created_at.clone()),
        updated_at,
        author: raw.author.clone().and_then(pr_summary_author),
        additions: raw.additions.unwrap_or_default().max(0),
        deletions: raw.deletions.unwrap_or_default().max(0),
        changed_files: raw.changed_files.unwrap_or_default().max(0),
        review_decision: review_decision_with_reviews(
            raw.review_decision.as_deref(),
            &raw.latest_reviews
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter(|review| !review.is_minimized)
                .filter_map(|review| review.state.clone())
                .collect::<Vec<_>>(),
        )
        .map(str::to_string),
        checks_state: checks_state(raw.status_check_rollup.as_deref().unwrap_or(&[]))
            .map(str::to_string),
        mergeable: raw.mergeable.clone(),
        head_sha: trimmed_nonempty(raw.head_ref_oid.clone()),
        auto_merge_enabled: raw
            .auto_merge_request
            .as_ref()
            .is_some_and(|request| !request.is_null()),
        auto_merge_method: raw
            .auto_merge_request
            .as_ref()
            .and_then(|request| request.get("mergeMethod"))
            .and_then(serde_json::Value::as_str)
            .map(|method| method.trim().to_ascii_lowercase()),
    })
}

fn parse_pr_stats(stdout: &[u8]) -> Result<PrStats> {
    if stdout.iter().all(|b| b.is_ascii_whitespace()) {
        bail!("GitHub CLI returned no pull request output (expected a JSON object)");
    }
    let raw: RawPrStats = serde_json::from_slice(stdout).context(
        "GitHub CLI returned unexpected pull request output (expected a JSON object \
         with additions and deletions)",
    )?;
    Ok(PrStats {
        additions: raw.additions.unwrap_or_default().max(0),
        deletions: raw.deletions.unwrap_or_default().max(0),
    })
}

fn pr_summary_author(raw: RawAuthor) -> Option<PrSummaryAuthor> {
    let login = trimmed_nonempty(raw.login)?;
    Some(PrSummaryAuthor {
        login,
        name: trimmed_nonempty(raw.name),
        avatar_url: trimmed_nonempty(raw.avatar_url),
    })
}

/// Upstream `toState` (`gitHubPullRequestJson.ts`): `mergedAt` wins, then
/// the host state, defaulting to open.
fn summary_state(state: Option<&str>, merged_at: Option<&str>) -> &'static str {
    if merged_at.is_some_and(|text| !text.trim().is_empty()) {
        return "merged";
    }
    match state
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "MERGED" => "merged",
        "CLOSED" => "closed",
        _ => "open",
    }
}

/// Upstream `toReviewDecision` on the host-reported decision.
fn summary_review_decision(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_uppercase().as_str() {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        _ => None,
    }
}

/// Upstream `toReviewDecisionWithReviews`: the host decision wins when
/// it is approved/changes-requested; a non-minimized changes-requested
/// latest review always surfaces; an approval from latest reviews only
/// fills an absent host decision (e.g. bot approvals). `states` are the
/// already non-minimized latest-review states, upper-case or mixed.
fn review_decision_with_reviews(
    host_value: Option<&str>,
    states: &[String],
) -> Option<&'static str> {
    let summarized = host_value.and_then(summary_review_decision);
    if matches!(summarized, Some("approved") | Some("changes-requested")) {
        return summarized;
    }
    let upper: Vec<String> = states
        .iter()
        .map(|state| state.trim().to_ascii_uppercase())
        .collect();
    if upper.iter().any(|state| state == "CHANGES_REQUESTED") {
        return Some("changes-requested");
    }
    if summarized.is_none() && upper.iter().any(|state| state == "APPROVED") {
        return Some("approved");
    }
    summarized
}

/// Upstream `toCheckStatus` for one roll-up entry.
fn check_status(check: &RawCheck) -> &'static str {
    let status = check
        .status
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase();
    if !status.is_empty() && status != "COMPLETED" {
        return "pending";
    }
    match check
        .conclusion
        .as_deref()
        .or(check.state.as_deref())
        .unwrap_or_default()
        .trim()
        .to_ascii_uppercase()
        .as_str()
    {
        "SUCCESS" => "success",
        "ACTION_REQUIRED" => "action-required",
        "FAILURE" | "ERROR" | "TIMED_OUT" | "STARTUP_FAILURE" => "failure",
        "CANCELLED" | "CANCELED" => "cancelled",
        "SKIPPED" => "skipped",
        "PENDING" | "EXPECTED" => "pending",
        _ => "neutral",
    }
}

/// Upstream `rollupCheckStatuses` over the roll-up entries: failure or
/// cancellation fails the roll-up, then pending/action-required, then a
/// present success passes it; anything else (empty, skipped, neutral)
/// reports no state.
fn checks_state(checks: &[RawCheck]) -> Option<&'static str> {
    if checks.is_empty() {
        return None;
    }
    let mut saw_pending = false;
    let mut saw_success = false;
    for check in checks {
        match check_status(check) {
            "failure" | "cancelled" => return Some("failing"),
            "pending" | "action-required" => saw_pending = true,
            "success" => saw_success = true,
            _ => {}
        }
    }
    if saw_pending {
        Some("pending")
    } else if saw_success {
        Some("passing")
    } else {
        None
    }
}

impl From<RawAuthor> for Option<Author> {
    fn from(raw: RawAuthor) -> Self {
        let login = raw.login.unwrap_or_default();
        let name = raw.name.filter(|n| !n.is_empty());
        if login.is_empty() && name.is_none() {
            None
        } else {
            Some(Author { login, name })
        }
    }
}

fn label_names(labels: Option<Vec<RawLabel>>) -> Vec<String> {
    labels
        .unwrap_or_default()
        .into_iter()
        .filter_map(|label| label.name.filter(|n| !n.is_empty()))
        .collect()
}

impl From<RawPullRequest> for PullRequest {
    fn from(raw: RawPullRequest) -> Self {
        PullRequest {
            number: raw.number,
            title: raw.title,
            url: raw.url,
            state: raw
                .state
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "UNKNOWN".to_string()),
            is_draft: raw.is_draft,
            author: raw.author.and_then(Option::<Author>::from),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            head_ref_name: raw.head_ref_name,
            base_ref_name: raw.base_ref_name,
            labels: label_names(raw.labels),
            mergeable: raw.mergeable,
            review_decision: {
                let states: Vec<String> = raw
                    .latest_reviews
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .filter(|review| {
                        !review
                            .get("isMinimized")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false)
                    })
                    .filter_map(|review| {
                        review
                            .get("state")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_string)
                    })
                    .collect();
                // Stored raw-style (upper-case, underscore) like the
                // host-reported values this field carried before.
                review_decision_with_reviews(raw.review_decision.as_deref(), &states)
                    .map(|decision| decision.to_ascii_uppercase().replace('-', "_"))
            },
            check_summary: summarize_checks(raw.status_check_rollup.as_deref().unwrap_or(&[])),
            body: raw.body,
            review_request_logins: login_values(raw.review_requests.as_deref().unwrap_or(&[])),
            latest_review_logins: login_values(raw.latest_reviews.as_deref().unwrap_or(&[])),
        }
    }
}

/// Extract logins from `gh` list values that may be plain login strings
/// or objects carrying `login` / `author.login`.
fn login_values(values: &[serde_json::Value]) -> Vec<String> {
    values
        .iter()
        .filter_map(|value| {
            if let Some(text) = value.as_str() {
                let text = text.trim();
                return (!text.is_empty()).then(|| text.to_string());
            }
            value
                .pointer("/author/login")
                .or_else(|| value.get("login"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        })
        .collect()
}

impl From<RawIssue> for Issue {
    fn from(raw: RawIssue) -> Self {
        let assignees = raw
            .assignees
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| a.login.filter(|l| !l.is_empty()))
            .collect();
        Issue {
            number: raw.number,
            title: raw.title,
            url: raw.url,
            state: raw
                .state
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "UNKNOWN".to_string()),
            author: raw.author.and_then(Option::<Author>::from),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            labels: label_names(raw.labels),
            assignees,
            body: raw.body,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CheckCategory {
    Passed,
    Failed,
    Pending,
    Skipped,
    Other,
}

fn classify_check_run(status: Option<&str>, conclusion: Option<&str>) -> CheckCategory {
    let status = status.unwrap_or_default().to_ascii_uppercase();
    match status.as_str() {
        "COMPLETED" => match conclusion.unwrap_or_default().to_ascii_uppercase().as_str() {
            "SUCCESS" | "NEUTRAL" => CheckCategory::Passed,
            "SKIPPED" => CheckCategory::Skipped,
            "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE" | "CANCELLED" | "CANCELED"
            | "ACTION_REQUIRED" | "STALE" => CheckCategory::Failed,
            _ => CheckCategory::Other,
        },
        "IN_PROGRESS" | "QUEUED" | "WAITING" | "PENDING" | "REQUESTED" | "STARTED" => {
            CheckCategory::Pending
        }
        _ => CheckCategory::Other,
    }
}

fn classify_status_context(state: Option<&str>) -> CheckCategory {
    match state.unwrap_or_default().to_ascii_uppercase().as_str() {
        "SUCCESS" => CheckCategory::Passed,
        "FAILURE" | "ERROR" => CheckCategory::Failed,
        "PENDING" | "EXPECTED" => CheckCategory::Pending,
        _ => CheckCategory::Other,
    }
}

fn summarize_checks(checks: &[RawCheck]) -> Option<CheckSummary> {
    if checks.is_empty() {
        return None;
    }
    let mut summary = CheckSummary {
        total: checks.len(),
        ..CheckSummary::default()
    };
    for check in checks {
        let category = match check.typename.as_deref() {
            Some("StatusContext") => classify_status_context(check.state.as_deref()),
            Some("CheckRun") => {
                classify_check_run(check.status.as_deref(), check.conclusion.as_deref())
            }
            // Unknown/absent typename: infer from whichever fields exist.
            _ if check.status.is_some() => {
                classify_check_run(check.status.as_deref(), check.conclusion.as_deref())
            }
            _ if check.state.is_some() => classify_status_context(check.state.as_deref()),
            _ => CheckCategory::Other,
        };
        match category {
            CheckCategory::Passed => summary.passed += 1,
            CheckCategory::Failed => summary.failed += 1,
            CheckCategory::Pending => summary.pending += 1,
            CheckCategory::Skipped => summary.skipped += 1,
            CheckCategory::Other => summary.other += 1,
        }
    }
    let mut parts = Vec::new();
    if summary.passed > 0 {
        parts.push(format!("{} passed", summary.passed));
    }
    if summary.failed > 0 {
        parts.push(format!("{} failed", summary.failed));
    }
    if summary.pending > 0 {
        parts.push(format!("{} pending", summary.pending));
    }
    if summary.skipped > 0 {
        parts.push(format!("{} skipped", summary.skipped));
    }
    if summary.other > 0 {
        parts.push(format!("{} other", summary.other));
    }
    summary.summary = if parts.is_empty() {
        "no checks".to_string()
    } else {
        parts.join(", ")
    };
    Some(summary)
}

// ---------------------------------------------------------------------------
// Resolving a known remote head for `gh pr create --head=...`
// ---------------------------------------------------------------------------

/// Determine the branch that should be passed as `--head`: the remote
/// branch this checkout tracks (its configured upstream, verified against
/// the local remote-tracking refs), or — failing that — the current branch
/// if any remote-tracking ref for it exists locally. Fails, without
/// running `gh`, when neither is known; this module never pushes.
async fn resolve_remote_head(cwd: &Path, git: &Path) -> Result<String> {
    let branch = current_branch(cwd, git).await?;
    if let Some(head) = upstream_remote_head(cwd, git, &branch).await {
        return Ok(head);
    }
    let known = remote_tracking_branches(cwd, git).await?;
    if known.iter().any(|candidate| candidate == &branch) {
        return Ok(branch);
    }
    bail!(
        "branch {branch:?} is not known on any remote (no configured upstream and \
         no remote-tracking ref for it); push it first, e.g. `git push -u origin \
         {branch}`, then try again — this tool does not push, and no pull \
         request was created"
    )
}

async fn current_branch(cwd: &Path, git: &Path) -> Result<String> {
    let raw = run_git_raw(
        cwd,
        git,
        "git symbolic-ref",
        &[
            "symbolic-ref".to_string(),
            "--quiet".to_string(),
            "--short".to_string(),
            "HEAD".to_string(),
        ],
    )
    .await?;
    if !raw.status.success() {
        let stderr = String::from_utf8_lossy(&raw.stderr);
        if stderr.contains("not a git repository") {
            bail!(
                "working directory is not inside a git repository: {}",
                cwd.display()
            );
        }
        bail!(
            "could not determine the current branch in {} (detached HEAD or \
             unborn branch); check out a branch that exists on a remote before \
             creating a pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    let branch = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    if branch.is_empty() {
        bail!(
            "could not determine the current branch in {} (detached HEAD); \
             check out a branch that exists on a remote before creating a \
             pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    validate_branch_name(&branch)?;
    Ok(branch)
}

/// The remote branch `<branch>@{upstream}` points at, if that upstream is
/// configured *and* its remote-tracking ref exists locally.
async fn upstream_remote_head(cwd: &Path, git: &Path, branch: &str) -> Option<String> {
    let upstream_rev = format!("{branch}@{{upstream}}");
    let raw = run_git_raw(
        cwd,
        git,
        "git rev-parse",
        &[
            "rev-parse".to_string(),
            "--abbrev-ref".to_string(),
            "--symbolic-full-name".to_string(),
            upstream_rev,
        ],
    )
    .await
    .ok()?;
    if !raw.status.success() {
        return None;
    }
    // e.g. "origin/feature/x" — remote names contain no `/`, so the first
    // component is the remote and the remainder is the branch name.
    let upstream = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    let (_, remote_branch) = upstream.split_once('/')?;
    if remote_branch.is_empty() || validate_branch_name(remote_branch).is_err() {
        return None;
    }
    let refname = format!("refs/remotes/{upstream}");
    let verified = run_git_raw(
        cwd,
        git,
        "git show-ref",
        &[
            "show-ref".to_string(),
            "--verify".to_string(),
            "--quiet".to_string(),
            refname,
        ],
    )
    .await
    .ok()?;
    if verified.status.success() {
        Some(remote_branch.to_string())
    } else {
        None
    }
}

/// Branch names (the part after `refs/remotes/<remote>/`) that have a
/// local remote-tracking ref.
async fn remote_tracking_branches(cwd: &Path, git: &Path) -> Result<Vec<String>> {
    let raw = run_git_raw(
        cwd,
        git,
        "git for-each-ref",
        &[
            "for-each-ref".to_string(),
            "--format=%(refname)".to_string(),
            "refs/remotes/".to_string(),
        ],
    )
    .await?;
    if !raw.status.success() {
        return Ok(Vec::new());
    }
    let stdout = String::from_utf8_lossy(&raw.stdout);
    Ok(stdout
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("refs/remotes/")?;
            let (_, branch) = rest.split_once('/')?;
            if branch.is_empty() {
                None
            } else {
                Some(branch.to_string())
            }
        })
        .collect())
}

async fn run_git_raw(
    cwd: &Path,
    program: &Path,
    label: &str,
    args: &[String],
) -> Result<RawOutput> {
    ensure_dir(cwd).await?;
    let mut cmd = git_command(cwd, program);
    cmd.args(args.iter());
    run_bounded(
        cmd,
        label,
        "`git` was not found; install git and try again",
        GIT_TIMEOUT,
        MAX_GIT_OUTPUT_BYTES,
    )
    .await
}

fn git_command(cwd: &Path, program: &Path) -> Command {
    #[cfg(unix)]
    let hooks_path = "/dev/null";
    #[cfg(not(unix))]
    let hooks_path = "NUL";
    let mut cmd = Command::new(program);
    cmd.arg("--no-pager")
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    for override_arg in [
        "core.pager=cat".to_string(),
        "color.ui=never".to_string(),
        "core.fsmonitor=".to_string(),
        format!("core.hooksPath={hooks_path}"),
        "protocol.ext.allow=never".to_string(),
    ] {
        cmd.arg("-c").arg(override_arg);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

pub(crate) fn validate_create_inputs(
    title: &str,
    body: &str,
    base: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    let title = title.trim();
    if title.is_empty() {
        bail!("pull request title must not be empty");
    }
    if title.chars().any(|c| c.is_control()) {
        bail!("pull request title must not contain control characters (including newlines)");
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        bail!("pull request title is too long (limit {MAX_TITLE_CHARS} characters)");
    }
    if body.contains('\0') {
        bail!("pull request body must not contain NUL bytes");
    }
    if body.len() > MAX_BODY_BYTES {
        bail!(
            "pull request body is too large ({} bytes, limit {MAX_BODY_BYTES})",
            body.len()
        );
    }
    let base = match base {
        Some(base) => {
            let base = base.trim();
            validate_branch_name(base).with_context(|| format!("invalid base branch {base:?}"))?;
            Some(base.to_string())
        }
        None => None,
    };
    Ok((title.to_string(), body.to_string(), base))
}

fn validate_branch_name(branch: &str) -> Result<()> {
    let invalid = |reason: &str| anyhow::anyhow!("invalid branch name {branch:?}: {reason}");
    if branch.is_empty() {
        return Err(invalid("must not be empty"));
    }
    if branch != branch.trim() {
        return Err(invalid("must not have surrounding whitespace"));
    }
    if branch.starts_with('-') {
        return Err(invalid("must not start with '-'"));
    }
    if branch.starts_with('/') || branch.starts_with('.') {
        return Err(invalid("must not start with '/' or '.'"));
    }
    if branch.ends_with('/') || branch.ends_with('.') || branch.ends_with(".lock") {
        return Err(invalid("must not end with '/', '.', or '.lock'"));
    }
    if branch == "@" || branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return Err(invalid("contains a forbidden sequence"));
    }
    for ch in branch.chars() {
        if ch.is_control() || matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\') {
            return Err(invalid("contains a forbidden character"));
        }
    }
    for component in branch.split('/') {
        if component.starts_with('.') || component.ends_with(".lock") {
            return Err(invalid("a component starts with '.' or ends with '.lock'"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Error classification and secret scrubbing
// ---------------------------------------------------------------------------

const AUTH_MARKERS: &[&str] = &[
    "not logged in",
    "you are not logged",
    "failed to log in",
    "gh auth login",
    "authentication failed",
    "failed to authenticate",
    "bad credentials",
    "requires authentication",
    "unauthorized",
    "http 401",
    "status: 401",
    "http 403",
    "resource not accessible",
];

const REPO_MARKERS: &[&str] = &[
    "could not resolve to a repository",
    "failed to determine base repo",
    "no default remote",
    "not a git repository",
];

fn gh_failure(label: &str, raw: &RawOutput) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
    let snippet = snippet(&redact_secrets(stderr.trim()), 2_000);
    let snippet = snippet.trim();
    let lower = snippet.to_lowercase();
    if AUTH_MARKERS.iter().any(|marker| lower.contains(marker)) {
        anyhow::anyhow!(
            "{label} failed: the GitHub CLI is not authenticated, or the \
             credential was rejected / lacks permission; run `gh auth login` \
             (or set `GH_TOKEN`) and try again. gh said: {snippet}"
        )
    } else if REPO_MARKERS.iter().any(|marker| lower.contains(marker)) {
        anyhow::anyhow!(
            "{label} failed: could not determine the GitHub repository for \
             this directory; run it from a checkout with a GitHub remote. \
             gh said: {snippet}"
        )
    } else if snippet.is_empty() {
        anyhow::anyhow!(
            "{label} failed with {} and produced no error output",
            raw.status
        )
    } else {
        anyhow::anyhow!("{label} failed with {}: {snippet}", raw.status)
    }
}

/// Replace token-shaped substrings (GitHub token prefixes, `Authorization:`
/// credentials, `GH_TOKEN=`-style assignments) with `[redacted]` so error
/// messages can never leak a credential that `gh` echoed.
fn redact_secrets(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        if starts_with_ignore_case(&chars, i, "authorization:") {
            out.extend(&chars[i..i + "authorization:".len()]);
            i += "authorization:".len();
            // Copy spaces and the auth scheme (e.g. "Bearer"), then redact
            // the credential itself up to whitespace / end of line.
            while i < chars.len() && chars[i] == ' ' {
                out.push(' ');
                i += 1;
            }
            while i < chars.len() && !chars[i].is_whitespace() {
                out.push(chars[i]);
                i += 1;
            }
            while i < chars.len() && chars[i] == ' ' {
                out.push(' ');
                i += 1;
            }
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            out.push_str("[redacted]");
            continue;
        }
        if let Some(prefix_len) = token_prefix_len(&chars, i) {
            i += prefix_len;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            out.push_str("[redacted]");
            continue;
        }
        if let Some(key_len) = token_assignment_len(&chars, i) {
            out.extend(&chars[i..i + key_len]);
            i += key_len;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            out.push_str("[redacted]");
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn starts_with_ignore_case(chars: &[char], start: usize, prefix: &str) -> bool {
    let prefix_chars: Vec<char> = prefix.chars().collect();
    if start + prefix_chars.len() > chars.len() {
        return false;
    }
    chars[start..start + prefix_chars.len()]
        .iter()
        .zip(prefix_chars.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

const TOKEN_PREFIXES: &[&str] = &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_"];

fn token_prefix_len(chars: &[char], start: usize) -> Option<usize> {
    for prefix in TOKEN_PREFIXES {
        let prefix_chars: Vec<char> = prefix.chars().collect();
        if start + prefix_chars.len() <= chars.len()
            && chars[start..start + prefix_chars.len()] == prefix_chars[..]
        {
            return Some(prefix_chars.len());
        }
    }
    None
}

const TOKEN_ASSIGNMENTS: &[&str] = &["GH_TOKEN=", "GITHUB_TOKEN=", "GH_ENTERPRISE_TOKEN="];

fn token_assignment_len(chars: &[char], start: usize) -> Option<usize> {
    for assignment in TOKEN_ASSIGNMENTS {
        let needle: Vec<char> = assignment.chars().collect();
        if start + needle.len() <= chars.len() && chars[start..start + needle.len()] == needle[..] {
            return Some(needle.len());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Bounded process execution
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RawOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    status: ExitStatus,
}

/// Run `cmd`, draining stdout/stderr concurrently into buffers capped at
/// `max_per_stream` bytes (excess is drained and discarded, flagged via
/// `truncated`). On timeout the child (and, on Unix, its whole process
/// group) is killed and reaped.
async fn run_bounded(
    mut cmd: Command,
    label: &str,
    not_found_hint: &str,
    timeout_duration: Duration,
    max_per_stream: usize,
) -> Result<RawOutput> {
    let mut child: Child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("{label} could not start: {not_found_hint}");
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to start {label}"));
        }
    };
    let stdout_pipe = child.stdout.take().context("child stdout was not piped")?;
    let stderr_pipe = child.stderr.take().context("child stderr was not piped")?;

    let (out_tx, out_rx) = oneshot::channel();
    let (err_tx, err_rx) = oneshot::channel();
    let out_handle = tokio::spawn(drain_capped(stdout_pipe, max_per_stream, out_tx));
    let err_handle = tokio::spawn(drain_capped(stderr_pipe, max_per_stream, err_tx));

    let collect = async {
        let (out_res, err_res, wait_res) = tokio::join!(out_rx, err_rx, child.wait());
        (out_res, err_res, wait_res)
    };
    let (out_res, err_res, wait_res) = match tokio::time::timeout(timeout_duration, collect).await {
        Ok(joined) => joined,
        Err(_) => {
            kill_process_group(child.id());
            // Child::kill sends SIGKILL on Unix; wait() reaps the child.
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_handle.abort();
            err_handle.abort();
            bail!("{label} timed out after {timeout_duration:?}");
        }
    };

    let status = wait_res.context("failed waiting for child process")?;
    let (stdout, stdout_truncated) = out_res.context("stdout reader terminated unexpectedly")?;
    let (stderr, stderr_truncated) = err_res.context("stderr reader terminated unexpectedly")?;
    Ok(RawOutput {
        stdout,
        stderr,
        truncated: stdout_truncated || stderr_truncated,
        status,
    })
}

async fn drain_capped<R>(mut reader: R, cap: usize, tx: oneshot::Sender<(Vec<u8>, bool)>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut buf: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8_192];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                let slice = &chunk[..n];
                if buf.len() < cap {
                    let take = std::cmp::min(cap - buf.len(), n);
                    buf.extend_from_slice(&slice[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    let _ = tx.send((buf, truncated));
}

fn kill_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    {
        if let Some(pid) = pid
            && pid > 1
        {
            // SAFETY: `pid` is our child's pid; `-pid` targets its
            // process group (it was made a group leader via
            // `process_group(0)`). A stale pid can only cause ESRCH.
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

async fn ensure_dir(cwd: &Path) -> Result<()> {
    let metadata = tokio::fs::metadata(cwd)
        .await
        .with_context(|| format!("working directory does not exist: {}", cwd.display()))?;
    if !metadata.is_dir() {
        bail!("working directory is not a directory: {}", cwd.display());
    }
    Ok(())
}

fn snippet(text: &str, max_chars: usize) -> String {
    text.chars().take(max_chars).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const PR_JSON: &str = r#"[
      {
        "number": 42,
        "title": "Fix the frobnicate",
        "url": "https://github.com/example/repo/pull/42",
        "state": "OPEN",
        "isDraft": true,
        "author": {"login": "octocat", "name": "The Octocat"},
        "createdAt": "2026-12-01T10:00:00Z",
        "updatedAt": "2026-12-02T11:00:00Z",
        "headRefName": "fix/frob",
        "baseRefName": "main",
        "labels": [{"name": "bug"}, {"name": "priority: high"}],
        "mergeable": "MERGEABLE",
        "reviewDecision": "APPROVED",
        "statusCheckRollup": [
          {"__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS"},
          {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "FAILURE"},
          {"__typename": "CheckRun", "name": "build", "status": "IN_PROGRESS", "conclusion": ""},
          {"__typename": "StatusContext", "context": "ci/external", "state": "SUCCESS"},
          {"__typename": "StatusContext", "context": "ci/slow", "state": "PENDING"}
        ],
        "body": "details here"
      },
      {
        "number": 7,
        "title": "Second PR",
        "url": "https://github.com/example/repo/pull/7",
        "state": "OPEN",
        "isDraft": false,
        "author": null,
        "labels": [],
        "statusCheckRollup": []
      }
    ]"#;

    const ISSUE_JSON: &str = r#"[
      {
        "number": 3,
        "title": "Something is broken",
        "url": "https://github.com/example/repo/issues/3",
        "state": "OPEN",
        "author": {"login": "hubot"},
        "createdAt": "2026-11-01T09:00:00Z",
        "updatedAt": "2026-11-02T09:00:00Z",
        "labels": [{"name": "bug"}],
        "assignees": [{"login": "octocat"}, {"login": "monalisa"}],
        "body": "it broke"
      }
    ]"#;

    #[test]
    fn pull_request_list_args_are_read_only_and_bounded() {
        let args = pull_request_list_args();
        assert_eq!(
            args,
            vec![
                "pr".to_string(),
                "list".to_string(),
                "--state=open".to_string(),
                format!("--limit={LIST_LIMIT}"),
                format!("--json={PR_FIELDS}"),
            ]
        );
        assert!(
            args.iter().all(|a| !a.starts_with("--repo")),
            "repo must come from cwd, not argv: {args:?}"
        );
    }

    #[test]
    fn issue_list_args_are_read_only_and_bounded() {
        let args = issue_list_args();
        assert_eq!(args[..2], ["issue".to_string(), "list".to_string()]);
        assert!(args.iter().any(|a| a == "--state=open"));
        assert!(args.iter().any(|a| *a == format!("--limit={LIST_LIMIT}")));
        assert!(args.iter().any(|a| *a == format!("--json={ISSUE_FIELDS}")));
    }

    #[test]
    fn create_args_pass_values_as_single_equals_tokens() {
        let args = pull_request_create_args(
            "Title with spaces",
            "Body\nwith lines",
            Some("main"),
            "feature/x",
            true,
        );
        assert_eq!(
            args,
            vec![
                "pr".to_string(),
                "create".to_string(),
                "--title=Title with spaces".to_string(),
                "--body=Body\nwith lines".to_string(),
                "--head=feature/x".to_string(),
                "--base=main".to_string(),
                "--draft".to_string(),
            ]
        );
        // Nothing that could push, prompt, open a browser, or auto-merge.
        for forbidden in [
            "--fill",
            "--fill-verbose",
            "--web",
            "--auto",
            "--push",
            "--editor",
        ] {
            assert!(
                !args
                    .iter()
                    .any(|a| a == forbidden || a.starts_with(&format!("{forbidden}=")))
            );
        }
    }

    #[test]
    fn create_args_omit_optional_flags() {
        let args = pull_request_create_args("t", "", None, "feature/x", false);
        assert!(!args.iter().any(|a| a.starts_with("--base")));
        assert!(!args.iter().any(|a| a == "--draft"));
        assert!(args.iter().any(|a| a == "--body="));
        assert!(args.iter().any(|a| a == "--head=feature/x"));
    }

    #[test]
    fn parse_pull_requests_reads_fields_and_check_summary() {
        let prs = parse_pull_requests(PR_JSON.as_bytes()).expect("parse");
        assert_eq!(prs.len(), 2);

        let first = &prs[0];
        assert_eq!(first.number, 42);
        assert_eq!(first.title, "Fix the frobnicate");
        assert_eq!(first.url, "https://github.com/example/repo/pull/42");
        assert_eq!(first.state, "OPEN");
        assert!(first.is_draft);
        let author = first.author.as_ref().expect("author");
        assert_eq!(author.login, "octocat");
        assert_eq!(author.name.as_deref(), Some("The Octocat"));
        assert_eq!(
            first.labels,
            vec!["bug".to_string(), "priority: high".to_string()]
        );
        assert_eq!(first.head_ref_name.as_deref(), Some("fix/frob"));
        assert_eq!(first.base_ref_name.as_deref(), Some("main"));
        assert_eq!(first.mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(first.review_decision.as_deref(), Some("APPROVED"));

        let summary = first.check_summary.as_ref().expect("check summary");
        assert_eq!(summary.total, 5);
        assert_eq!(summary.passed, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.pending, 2);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.summary, "2 passed, 1 failed, 2 pending");

        let second = &prs[1];
        assert_eq!(second.number, 7);
        assert!(second.author.is_none());
        assert!(
            second.check_summary.is_none(),
            "empty roll-up has no summary"
        );
        assert_eq!(second.state, "OPEN");
    }

    #[test]
    fn review_decision_fallback_matches_upstream_precedence() {
        let states = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Host verdicts approved/changes-requested always win.
        assert_eq!(
            review_decision_with_reviews(Some("APPROVED"), &states(&["CHANGES_REQUESTED"])),
            Some("approved")
        );
        assert_eq!(
            review_decision_with_reviews(Some("CHANGES_REQUESTED"), &states(&["APPROVED"])),
            Some("changes-requested")
        );
        // A changes-requested latest review surfaces over review-required.
        assert_eq!(
            review_decision_with_reviews(Some("REVIEW_REQUIRED"), &states(&["CHANGES_REQUESTED"])),
            Some("changes-requested")
        );
        // Approval fills only an absent host decision (bot approvals).
        assert_eq!(
            review_decision_with_reviews(None, &states(&["APPROVED"])),
            Some("approved")
        );
        assert_eq!(
            review_decision_with_reviews(Some("REVIEW_REQUIRED"), &states(&["APPROVED"])),
            Some("review-required")
        );
        assert_eq!(review_decision_with_reviews(None, &states(&[])), None);
    }

    #[test]
    fn parse_issues_reads_fields() {
        let issues = parse_issues(ISSUE_JSON.as_bytes()).expect("parse");
        assert_eq!(issues.len(), 1);
        let issue = &issues[0];
        assert_eq!(issue.number, 3);
        assert_eq!(issue.title, "Something is broken");
        assert_eq!(issue.url, "https://github.com/example/repo/issues/3");
        assert_eq!(issue.author.as_ref().expect("author").login, "hubot");
        assert_eq!(issue.labels, vec!["bug".to_string()]);
        assert_eq!(
            issue.assignees,
            vec!["octocat".to_string(), "monalisa".to_string()]
        );
        assert_eq!(issue.body.as_deref(), Some("it broke"));
    }

    #[test]
    fn parse_rejects_malformed_output() {
        for bad in [
            "not json at all",
            "",
            "   \n",
            "{}",
            "[{\"number\": 1, \"title\": \"x\"}]", // missing url
            "[{\"number\": \"1\", \"title\": \"x\", \"url\": \"u\"}]", // wrong type
            "[{\"number\": 1, \"title\": \"x\", \"url\": \"u\"}", // truncated
        ] {
            let err = parse_pull_requests(bad.as_bytes()).expect_err("must reject");
            assert!(
                format!("{err:#}").contains("unexpected pull request output")
                    || format!("{err:#}").contains("no pull request output"),
                "unexpected error for {bad:?}: {err:#}"
            );
            let err = parse_issues(bad.as_bytes()).expect_err("must reject");
            assert!(
                format!("{err:#}").contains("unexpected issue output")
                    || format!("{err:#}").contains("no issue output"),
                "unexpected error for {bad:?}: {err:#}"
            );
        }
        // An empty array is a valid, empty listing.
        assert!(parse_pull_requests(b"[]").expect("empty ok").is_empty());
        assert!(parse_issues(b"[]").expect("empty ok").is_empty());
    }

    #[test]
    fn public_types_round_trip_through_serde() {
        let prs = parse_pull_requests(PR_JSON.as_bytes()).expect("parse");
        let encoded = serde_json::to_string(&prs).expect("encode");
        let decoded: Vec<PullRequest> = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, prs);
        assert!(
            encoded.contains("\"isDraft\":true"),
            "camelCase field names: {encoded}"
        );
        assert!(
            encoded.contains("\"checkSummary\""),
            "camelCase field names: {encoded}"
        );
    }

    #[test]
    fn extract_url_finds_pull_url_among_chatter() {
        let stdout = "Creating pull request for feature/x into main in example/repo\n\
                      https://github.com/example/repo/pull/99 \n";
        assert_eq!(
            extract_pull_request_url(stdout).as_deref(),
            Some("https://github.com/example/repo/pull/99")
        );
        assert_eq!(extract_pull_request_url("no url here"), None);
        assert_eq!(
            extract_pull_request_url("see https://github.com/example/repo/issues/3"),
            None
        );
    }

    #[test]
    fn redact_secrets_scrubs_tokens() {
        let dirty = "failed with GH_TOKEN=supersecretvalue and ghp_1234567890abcdef \
                     Authorization: Bearer abcdef0123456789 \
                     github_pat_11ABCDEFG0abcDEF1234 rest";
        let clean = redact_secrets(dirty);
        assert!(!clean.contains("supersecretvalue"), "{clean}");
        assert!(!clean.contains("ghp_1234"), "{clean}");
        assert!(!clean.contains("abcdef0123456789"), "{clean}");
        assert!(!clean.contains("github_pat_"), "{clean}");
        assert!(clean.contains("[redacted]"), "{clean}");
        // Ordinary text is preserved.
        assert_eq!(redact_secrets("plain error text"), "plain error text");
    }

    #[test]
    fn validate_create_inputs_rejects_bad_title_and_base() {
        assert!(validate_create_inputs("  ", "", None).is_err());
        assert!(validate_create_inputs("line\nbreak", "", None).is_err());
        assert!(validate_create_inputs("ok", "body\0nul", None).is_err());
        assert!(validate_create_inputs("ok", "", Some("")).is_err());
        assert!(validate_create_inputs("ok", "", Some("-leading-dash")).is_err());
        assert!(validate_create_inputs("ok", "", Some("bad..name")).is_err());
        assert!(validate_create_inputs("ok", "", Some("has space")).is_err());

        let (title, body, base) =
            validate_create_inputs("  Trimmed title  ", "b", Some(" main ")).expect("valid");
        assert_eq!(title, "Trimmed title");
        assert_eq!(body, "b");
        assert_eq!(base.as_deref(), Some("main"));
    }

    #[test]
    fn branch_name_validation_covers_git_rules() {
        for ok in ["main", "feature/x", "release-1.2", "user/fix_bug"] {
            assert!(validate_branch_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", "-x", "/x", ".x", "x/", "x.", "x.lock", "..", "a//b", "a@{b}", "a b", "a~b", "a:b",
        ] {
            assert!(validate_branch_name(bad).is_err(), "{bad}");
        }
    }

    // -- Fake-binary integration tests (Unix only: fakes are shell scripts) --

    #[cfg(unix)]
    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write fake script");
        let mut perms = std::fs::metadata(&path).expect("stat fake").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod fake");
        path
    }

    /// Write a fake `gh`-style program that records its argv (one per line)
    /// to `gh-args.txt`, then prints the given streams and exits with the
    /// given code. Returns the program path.
    #[cfg(unix)]
    fn write_fake_program(dir: &Path, stdout: &str, stderr: &str, exit_code: i32) -> PathBuf {
        std::fs::write(dir.join("fake-stdout.txt"), stdout).expect("write stdout fixture");
        std::fs::write(dir.join("fake-stderr.txt"), stderr).expect("write stderr fixture");
        let args_file = dir.join("gh-args.txt");
        let body = format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n\
             cat '{}'\n\
             cat '{}' >&2\n\
             exit {}\n",
            args_file.display(),
            dir.join("fake-stdout.txt").display(),
            dir.join("fake-stderr.txt").display(),
            exit_code,
        );
        write_script(dir, "fake-gh", &body)
    }

    #[cfg(unix)]
    fn read_recorded_args(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("gh-args.txt"))
            .expect("fake program should have recorded its argv")
            .lines()
            .map(str::to_string)
            .collect()
    }

    const PR_VIEW_JSON: &str = r#"{
        "number": 42,
        "title": "Fix the frobnicate",
        "url": "https://github.com/example/repo/pull/42",
        "state": "OPEN",
        "isDraft": false,
        "author": {"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"},
        "headRefName": "fix/frob",
        "baseRefName": "main",
        "headRefOid": "abc123def456",
        "additions": 120,
        "deletions": 30,
        "changedFiles": 4,
        "reviewDecision": "REVIEW_REQUIRED",
        "mergeable": "MERGEABLE",
        "statusCheckRollup": [
          {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
          {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "FAILURE"}
        ],
        "updatedAt": "2026-12-02T11:00:00Z",
        "closedAt": null,
        "mergedAt": null
    }"#;

    #[test]
    fn classify_changed_file_matches_upstream_buckets() {
        let cases = [
            // (path, bucket) — mirrors packages/shared/src/changedFileKind.ts
            ("src/main.rs", "code"),
            ("src/main.ts", "code"),
            ("src/main.test.ts", "tests"),
            ("src/main.spec.tsx", "tests"),
            ("src/foo_tests.rs", "tests"),
            ("src/test_widget.py", "tests"),
            ("tests.py", "tests"),
            ("conftest.py", "tests"),
            ("src/WidgetTest.java", "tests"),
            ("src/WidgetTests.kt", "tests"),
            ("__tests__/run.ts", "tests"),
            ("cypress/e2e/login.ts", "tests"),
            ("src/main.mock.ts", "mocks"),
            ("src/__fixtures__/seed.json", "mocks"),
            ("__mocks__/fs.ts", "mocks"),
            ("MockClock.ts", "mocks"),
            ("Mockup.ts", "code"),
            ("src/snapshot.snap", "mocks"),
            ("package-lock.json", "generated"),
            ("Cargo.lock", "generated"),
            ("src/generated/client.ts", "generated"),
            ("src/api.pb.go", "generated"),
            ("src/bundle.min.js", "generated"),
            ("docs/guide.md", "docs"),
            ("README.md", "docs"),
            ("notes.txt", "docs"),
            ("requirements.txt", "code"),
            ("robots.txt", "code"),
            ("CMakeLists.txt", "code"),
        ];
        for (path, expected) in cases {
            assert_eq!(classify_changed_file(path), expected, "{path}");
        }
        let files = vec![
            PrFileStat { path: "src/main.rs".into(), additions: 10, deletions: 2 },
            PrFileStat { path: "src/main.test.ts".into(), additions: 5, deletions: 1 },
            PrFileStat { path: "README.md".into(), additions: 7, deletions: 3 },
        ];
        assert_eq!(
            summarize_changed_files(&files),
            [
                ("code", 10, 2),
                ("tests", 5, 1),
                ("mocks", 0, 0),
                ("generated", 0, 0),
                ("docs", 7, 3),
            ]
        );
    }

    #[test]
    fn parse_pr_summary_reads_upstream_fields() {
        let summary = parse_pr_summary(PR_VIEW_JSON.as_bytes()).expect("parse summary");
        assert_eq!(summary.number, 42);
        assert_eq!(summary.state, "open");
        assert!(!summary.is_draft);
        assert_eq!(summary.head_ref_name, "fix/frob");
        assert_eq!(summary.base_ref_name, "main");
        assert_eq!(summary.closed_at, None);
        assert_eq!(summary.merged_at, None);
        assert_eq!(summary.updated_at, "2026-12-02T11:00:00Z");
        let author = summary.author.as_ref().expect("author");
        assert_eq!(author.login, "octocat");
        assert_eq!(author.name.as_deref(), Some("The Octocat"));
        assert_eq!(
            author.avatar_url.as_deref(),
            Some("https://avatars.example/octocat.png")
        );
        assert_eq!(summary.additions, 120);
        assert_eq!(summary.deletions, 30);
        assert_eq!(summary.changed_files, 4);
        assert_eq!(summary.review_decision.as_deref(), Some("review-required"));
        // One completed failure fails the whole roll-up, upstream-style.
        assert_eq!(summary.checks_state.as_deref(), Some("failing"));
        assert_eq!(summary.mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(summary.head_sha.as_deref(), Some("abc123def456"));
    }

    #[test]
    fn parse_pr_summary_merged_at_wins_over_host_state() {
        let merged = PR_VIEW_JSON
            .replace("\"state\": \"OPEN\"", "\"state\": \"CLOSED\"")
            .replace(
                "\"mergedAt\": null",
                "\"mergedAt\": \"2026-12-03T10:00:00Z\"",
            );
        let summary = parse_pr_summary(merged.as_bytes()).expect("parse merged");
        assert_eq!(summary.state, "merged");
        assert_eq!(summary.merged_at.as_deref(), Some("2026-12-03T10:00:00Z"));
        // An empty roll-up reports no checks state, not a guessed one.
        let no_checks = merged.replace(
            r#""statusCheckRollup": [
          {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"},
          {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "FAILURE"}
        ]"#,
            "\"statusCheckRollup\": []",
        );
        let summary = parse_pr_summary(no_checks.as_bytes()).expect("parse no checks");
        assert_eq!(summary.checks_state, None);
    }

    #[test]
    fn parse_pr_summary_rejects_missing_required_fields() {
        for bad in [
            "{}",
            "[{\"number\": 42}]",
            "{\"number\": 42, \"title\": \"x\", \"url\": \"u\"}",
            "{\"number\": 42, \"title\": \"x\", \"url\": \"u\", \"updatedAt\": \"2026-12-02T11:00:00Z\"}",
        ] {
            let err = parse_pr_summary(bad.as_bytes()).expect_err("must reject");
            assert!(
                format!("{err:#}").contains("unexpected pull request output"),
                "unexpected error for {bad:?}: {err:#}"
            );
        }
        let stats = parse_pr_stats(b"{\"additions\": 12, \"deletions\": 3}").expect("stats");
        assert_eq!(stats.additions, 12);
        assert_eq!(stats.deletions, 3);
        assert!(parse_pr_stats(b"not json").is_err());
    }

    #[test]
    fn checks_state_rolls_up_like_upstream() {
        let raw = |status: &str, conclusion: &str, state: &str| RawCheck {
            typename: Some("CheckRun".to_string()),
            status: Some(status.to_string()),
            conclusion: Some(conclusion.to_string()),
            state: Some(state.to_string()),
            name: None,
            details_url: None,
            target_url: None,
            description: None,
        };
        assert_eq!(checks_state(&[]), None);
        assert_eq!(
            checks_state(&[raw("COMPLETED", "SUCCESS", "")]),
            Some("passing")
        );
        assert_eq!(
            checks_state(&[raw("COMPLETED", "SKIPPED", "")]),
            None,
            "skipped-only is neither passing nor failing upstream"
        );
        assert_eq!(checks_state(&[raw("IN_PROGRESS", "", "")]), Some("pending"));
        assert_eq!(
            checks_state(&[
                raw("COMPLETED", "SUCCESS", ""),
                raw("COMPLETED", "CANCELLED", "")
            ]),
            Some("failing")
        );
        assert_eq!(
            checks_state(&[raw("QUEUED", "", "")]),
            Some("pending"),
            "a non-completed status is pending regardless of conclusion"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pr_summary_and_stats_via_fake_gh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = write_fake_program(dir.path(), PR_VIEW_JSON, "", 0);
        let summary = pr_summary_with_program(dir.path(), &fake, 42)
            .await
            .expect("summary");
        assert_eq!(summary.number, 42);
        assert_eq!(summary.additions, 120);
        let args = read_recorded_args(dir.path());
        assert_eq!(
            args[..3],
            ["pr".to_string(), "view".to_string(), "42".to_string()]
        );
        assert!(
            args.iter()
                .any(|a| *a == format!("--json={PR_VIEW_FIELDS_WITH_REVIEWS}")),
            "{args:?}"
        );
        assert!(
            args.iter().all(|a| !a.starts_with("--repo")),
            "repo must come from cwd, not argv: {args:?}"
        );

        let fake_stats =
            write_fake_program(dir.path(), "{\"additions\": 7, \"deletions\": 2}", "", 0);
        let stats = pr_stats_with_program(dir.path(), &fake_stats, 42)
            .await
            .expect("stats");
        assert_eq!(stats.additions, 7);
        assert_eq!(stats.deletions, 2);
        let args = read_recorded_args(dir.path());
        assert_eq!(
            args[..3],
            ["pr".to_string(), "view".to_string(), "42".to_string()]
        );
        assert!(
            args.iter()
                .any(|a| *a == format!("--json={PR_STATS_FIELDS}")),
            "{args:?}"
        );

        // A gh failure (e.g. unknown number) surfaces, never a guessed row.
        let fake_missing = write_fake_program(dir.path(), "", "Pull request 999 not found\n", 1);
        assert!(
            pr_summary_with_program(dir.path(), &fake_missing, 999)
                .await
                .is_err()
        );
        assert!(
            pr_stats_with_program(dir.path(), &fake_missing, 999)
                .await
                .is_err()
        );
        // Non-positive numbers never reach gh.
        assert!(pr_summary_with_program(dir.path(), &fake, 0).await.is_err());
        assert!(pr_stats_with_program(dir.path(), &fake, -1).await.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pull_requests_via_fake_gh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = write_fake_program(dir.path(), PR_JSON, "", 0);

        let prs = pull_requests_with_program(dir.path(), &fake)
            .await
            .expect("list prs");
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 42);

        let args = read_recorded_args(dir.path());
        assert_eq!(args[..2], ["pr".to_string(), "list".to_string()]);
        assert!(args.iter().any(|a| a.starts_with("--json=")), "{args:?}");
        assert!(
            args.iter().any(|a| *a == format!("--limit={LIST_LIMIT}")),
            "{args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn issues_via_fake_gh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = write_fake_program(dir.path(), ISSUE_JSON, "", 0);

        let issues = issues_with_program(dir.path(), &fake)
            .await
            .expect("list issues");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 3);

        let args = read_recorded_args(dir.path());
        assert_eq!(args[..2], ["issue".to_string(), "list".to_string()]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn auth_failure_error_tells_user_to_log_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = write_fake_program(
            dir.path(),
            "",
            "You are not logged into any GitHub hosts. To log in, run: gh auth login\n",
            1,
        );

        let err = pull_requests_with_program(dir.path(), &fake)
            .await
            .expect_err("auth failure");
        let message = format!("{err:#}");
        assert!(
            message.contains("gh auth login"),
            "clear auth guidance: {message}"
        );
        assert!(message.contains("not authenticated"), "{message}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn malformed_gh_output_is_clear_error_not_panic() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake = write_fake_program(dir.path(), "this is not json", "", 0);

        let err = issues_with_program(dir.path(), &fake)
            .await
            .expect_err("malformed output");
        assert!(
            format!("{err:#}").contains("unexpected issue output"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn missing_gh_binary_error_is_clear() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("definitely-not-gh");
        let err = pull_requests_with_program(dir.path(), &missing)
            .await
            .expect_err("missing gh");
        let message = format!("{err:#}");
        assert!(message.contains("not found"), "{message}");
        assert!(message.contains("gh auth login"), "{message}");
    }

    #[cfg(unix)]
    fn run_setup_git(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("failed to run git for test setup");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Temp repo on branch `feature/test` with one commit. When
    /// `with_upstream` is set, the branch tracks `origin/feature/test` and
    /// the remote-tracking ref exists; otherwise only the ref exists.
    #[cfg(unix)]
    fn make_repo_with_remote_head(with_upstream: bool) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        run_setup_git(path, &["init", "-q", "-b", "main"]);
        run_setup_git(path, &["config", "user.email", "test@example.com"]);
        run_setup_git(path, &["config", "user.name", "Tester"]);
        run_setup_git(path, &["config", "commit.gpgsign", "false"]);
        run_setup_git(path, &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(path.join("tracked.txt"), "hello\n").unwrap();
        run_setup_git(path, &["add", "--", "tracked.txt"]);
        run_setup_git(path, &["commit", "-q", "-m", "initial commit"]);
        run_setup_git(path, &["checkout", "-q", "-b", "feature/test"]);
        run_setup_git(
            path,
            &["update-ref", "refs/remotes/origin/feature/test", "HEAD"],
        );
        if with_upstream {
            run_setup_git(
                path,
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/example/repo.git",
                ],
            );
            run_setup_git(path, &["config", "branch.feature/test.remote", "origin"]);
            run_setup_git(
                path,
                &[
                    "config",
                    "branch.feature/test.merge",
                    "refs/heads/feature/test",
                ],
            );
        }
        let branch = "feature/test".to_string();
        (dir, branch)
    }

    /// Bare-remote stack fixture: `main` at A, `layer-1` = A+B,
    /// `layer-2` = A+B+C, all pushed. With `conflict`, main then advances
    /// over the same line layer-1 changed; otherwise main advances on an
    /// unrelated file (a clean rebase onto the new base).
    fn make_stack_remote(conflict: bool) -> (tempfile::TempDir, PathBuf, Vec<CascadeLayer>, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = dir.path().join("remote.git");
        std::process::Command::new("git")
            .args(["init", "--quiet", "--bare", "-b", "main", bare.to_str().unwrap()])
            .output()
            .expect("bare init");
        let seed = dir.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        run_setup_git(&seed, &["init", "-q", "-b", "main"]);
        run_setup_git(&seed, &["config", "user.email", "test@example.com"]);
        run_setup_git(&seed, &["config", "user.name", "Tester"]);
        run_setup_git(&seed, &["config", "commit.gpgsign", "false"]);
        run_setup_git(&seed, &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(seed.join("shared.txt"), "base\n").unwrap();
        run_setup_git(&seed, &["add", "--", "."]);
        run_setup_git(&seed, &["commit", "-q", "-m", "A"]);
        run_setup_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run_setup_git(&seed, &["push", "-q", "origin", "main"]);
        run_setup_git(&seed, &["checkout", "-q", "-b", "layer-1"]);
        std::fs::write(seed.join("shared.txt"), "layer one\n").unwrap();
        std::fs::write(seed.join("l1.txt"), "one\n").unwrap();
        run_setup_git(&seed, &["add", "--", "."]);
        run_setup_git(&seed, &["commit", "-q", "-m", "B"]);
        let sha_b = rev_parse(&seed, "HEAD");
        run_setup_git(&seed, &["checkout", "-q", "-b", "layer-2"]);
        std::fs::write(seed.join("l2.txt"), "two\n").unwrap();
        run_setup_git(&seed, &["add", "--", "."]);
        run_setup_git(&seed, &["commit", "-q", "-m", "C"]);
        let sha_c = rev_parse(&seed, "HEAD");
        run_setup_git(&seed, &["push", "-q", "origin", "layer-1", "layer-2"]);
        run_setup_git(&seed, &["checkout", "-q", "main"]);
        if conflict {
            std::fs::write(seed.join("shared.txt"), "main two\n").unwrap();
        } else {
            std::fs::write(seed.join("main2.txt"), "main advance\n").unwrap();
        }
        run_setup_git(&seed, &["add", "--", "."]);
        run_setup_git(&seed, &["commit", "-q", "-m", "D"]);
        let sha_d = rev_parse(&seed, "HEAD");
        run_setup_git(&seed, &["push", "-q", "origin", "main"]);
        (
            dir,
            bare,
            vec![
                CascadeLayer {
                    number: 41,
                    head_branch: "layer-1".to_string(),
                    head_sha: sha_b,
                },
                CascadeLayer {
                    number: 42,
                    head_branch: "layer-2".to_string(),
                    head_sha: sha_c,
                },
            ],
            sha_d,
        )
    }

    fn rev_parse(dir: &Path, rev: &str) -> String {
        let output = std::process::Command::new("git")
            .args(["rev-parse", rev])
            .current_dir(dir)
            .output()
            .expect("rev-parse");
        assert!(output.status.success(), "rev-parse {rev} failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn remote_ref(bare: &Path, branch: &str) -> String {
        rev_parse(bare, &format!("refs/heads/{branch}"))
    }

    fn is_ancestor(bare: &Path, ancestor: &str, descendant: &str) -> bool {
        std::process::Command::new("git")
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .current_dir(bare)
            .status()
            .expect("merge-base")
            .success()
    }

    #[tokio::test]
    async fn cascade_rebase_replays_layers_onto_new_base_and_pushes_with_lease() {
        let (_dir, bare, layers, main_sha) = make_stack_remote(false);
        let remote = bare.to_str().unwrap().to_string();
        let done = cascade_rebase_stack(&remote, None, "main", &layers, None)
            .await
            .expect("cascade rebase");
        assert_eq!(done, 2);
        let new_l1 = remote_ref(&bare, "layer-1");
        let new_l2 = remote_ref(&bare, "layer-2");
        assert_ne!(new_l1, layers[0].head_sha, "layer-1 was rebased");
        assert_ne!(new_l2, layers[1].head_sha, "layer-2 was rebased");
        assert!(is_ancestor(&bare, &main_sha, &new_l1), "layer-1 sits on the new base");
        assert!(is_ancestor(&bare, &new_l1, &new_l2), "layer-2 sits on the rebased layer-1");
    }

    #[tokio::test]
    async fn cascade_rebase_conflict_aborts_without_pushing() {
        let (_dir, bare, layers, _main_sha) = make_stack_remote(true);
        let remote = bare.to_str().unwrap().to_string();
        let error = cascade_rebase_stack(&remote, None, "main", &layers, None)
            .await
            .expect_err("conflicting layer must refuse");
        assert!(
            format!("{error:#}").contains("conflicts with the layer below it"),
            "{error:#}"
        );
        assert_eq!(remote_ref(&bare, "layer-1"), layers[0].head_sha);
        assert_eq!(remote_ref(&bare, "layer-2"), layers[1].head_sha);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_passes_known_remote_head_and_never_pushes() {
        for with_upstream in [true, false] {
            let (dir, _branch) = make_repo_with_remote_head(with_upstream);
            let fake = write_fake_program(
                dir.path(),
                "https://github.com/example/repo/pull/123\n",
                "",
                0,
            );

            let url = create_pull_request_with_programs(
                dir.path(),
                &fake,
                Path::new("git"),
                "My PR title",
                "My PR body",
                Some("main"),
                true,
            )
            .await
            .expect("create pr");

            assert_eq!(url, "https://github.com/example/repo/pull/123");
            let args = read_recorded_args(dir.path());
            assert_eq!(
                args[..2],
                ["pr".to_string(), "create".to_string()],
                "{args:?}"
            );
            assert!(
                args.iter().any(|a| a == "--head=feature/test"),
                "explicit remote head: {args:?}"
            );
            assert!(args.iter().any(|a| a == "--base=main"), "{args:?}");
            assert!(args.iter().any(|a| a == "--draft"), "{args:?}");
            assert!(args.iter().any(|a| a == "--title=My PR title"), "{args:?}");
            assert!(args.iter().any(|a| a == "--body=My PR body"), "{args:?}");
            assert!(
                !args.iter().any(|a| a.contains("push")),
                "must never push: {args:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_without_remote_head_fails_before_gh_runs() {
        // Repo with a commit on `main` but no remote / upstream / tracking ref.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        run_setup_git(path, &["init", "-q", "-b", "main"]);
        run_setup_git(path, &["config", "user.email", "test@example.com"]);
        run_setup_git(path, &["config", "user.name", "Tester"]);
        run_setup_git(path, &["config", "commit.gpgsign", "false"]);
        run_setup_git(path, &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(path.join("tracked.txt"), "hello\n").unwrap();
        run_setup_git(path, &["add", "--", "tracked.txt"]);
        run_setup_git(path, &["commit", "-q", "-m", "initial commit"]);

        let fake = write_fake_program(dir.path(), "https://unused.example/pull/1\n", "", 0);
        let err = create_pull_request_with_programs(
            path,
            &fake,
            Path::new("git"),
            "Title",
            "Body",
            None,
            false,
        )
        .await
        .expect_err("no remote head");
        let message = format!("{err:#}");
        assert!(message.contains("not known on any remote"), "{message}");
        assert!(message.contains("does not push"), "{message}");
        assert!(
            !dir.path().join("gh-args.txt").exists(),
            "gh must not be invoked when the remote head is unknown"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_validates_inputs_before_any_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Even with a nonexistent gh binary and a non-repo directory, the
        // validation error must win: nothing is spawned for bad input.
        let missing = dir.path().join("not-gh");
        let err = create_pull_request_with_programs(
            dir.path(),
            &missing,
            &missing,
            "   ",
            "body",
            None,
            false,
        )
        .await
        .expect_err("empty title");
        assert!(
            format!("{err:#}").contains("title must not be empty"),
            "{err:#}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_runner_enforces_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sleeper = write_script(dir.path(), "sleeper", "#!/bin/sh\nsleep 5\n");
        let mut cmd = Command::new(&sleeper);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let err = run_bounded(
            cmd,
            "sleeper",
            "sleeper not found",
            Duration::from_millis(250),
            1024,
        )
        .await
        .expect_err("must time out");
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bounded_runner_caps_output_and_marks_truncation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let noisy = write_fake_program(dir.path(), &"x".repeat(10_000), "", 0);
        let mut cmd = Command::new(&noisy);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        let raw = run_bounded(
            cmd,
            "noisy",
            "noisy not found",
            Duration::from_secs(5),
            1024,
        )
        .await
        .expect("run");
        assert!(raw.status.success());
        assert!(raw.truncated);
        assert_eq!(raw.stdout.len(), 1024);
    }
}
