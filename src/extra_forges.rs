//! Explicit, authenticated GitLab and Forgejo/Gitea issue and
//! merge/pull-request operations over their REST APIs (`reqwest`), modelled
//! on the pinned upstream `source-control-gitlab` / `source-control-forgejo`
//! packages (which shell out to `glab`/`fj`/`gt`; this module talks to the
//! same REST endpoints directly instead of spawning those CLIs).
//!
//! Safety model:
//! - This module is only ever invoked at a user's explicit request (for
//!   example from a UI action). Nothing here runs automatically, polls, or
//!   prompts: subprocesses get a closed stdin with `GIT_TERMINAL_PROMPT=0`,
//!   and HTTP never waits for credentials interactively.
//! - Listing is read-only. Merge/pull-request and issue creation are the
//!   only mutating operations, and `create_review` never pushes, commits,
//!   or merges: the current branch must already be known on the *matching*
//!   remote (configured upstream whose remote-tracking ref exists, or any
//!   remote-tracking ref for a remote that resolves to this repository),
//!   otherwise the call fails before any HTTP request is made.
//! - Credentials are host-bound. A host-specific token
//!   (`WORKBENCH_GITLAB_TOKEN__<HOST>` / `WORKBENCH_FORGEJO_TOKEN__<HOST>`,
//!   where `<HOST>` is the repository authority upper-cased with every
//!   non-alphanumeric character replaced by `_`) is only ever sent to that
//!   exact authority. The conventional global variables (`GITLAB_TOKEN`,
//!   `GITLAB_ACCESS_TOKEN`, `OAUTH_TOKEN`, `WORKBENCH_GITLAB_TOKEN` for
//!   GitLab; `FORGEJO_TOKEN`, `GITEA_TOKEN`, `WORKBENCH_FORGEJO_TOKEN` for
//!   Forgejo/Gitea, plus `CODEBERG_TOKEN` for codeberg.org only) are only
//!   honoured when the repository host *is* the configured default host
//!   (`GITLAB_HOST`, else `gitlab.com`; `WORKBENCH_FORGEJO_HOST`, else
//!   `codeberg.org`). An untrusted repository remote therefore cannot
//!   receive a token meant for another server: requests are additionally
//!   refused unless the request URL's authority exactly matches
//!   [`Repo::host`], and tokens are sent in headers only, never in URLs.
//! - Self-hosted servers whose hostname does not name the provider are
//!   recognised only through explicit local configuration:
//!   `WORKBENCH_GITLAB_HOSTS` / `WORKBENCH_FORGEJO_HOSTS` (comma-separated
//!   authorities/hostnames) or `WORKBENCH_GITLAB_BASE_URL` /
//!   `WORKBENCH_FORGEJO_BASE_URL` whose hostname matches the remote's
//!   hostname. A mismatched override is ignored rather than allowed to
//!   redirect traffic (and credentials) elsewhere.
//! - Redirects are never followed (`Policy::none`): a 3xx answer is an
//!   error, so credentials cannot be replayed to a cross-origin target.
//! - Every HTTP response is read with a hard byte cap and every local
//!   `git` invocation has a timeout and capped output. Truncated or
//!   oversized answers are refused, never parsed partially. Tokens are
//!   scrubbed from error messages.
//! - Plaintext HTTP is only used for loopback hosts (or is rejected);
//!   tokens are never sent over cleartext to a remote server.
//!
//! Limitations (deliberate):
//! - Authentication is by environment-variable personal access tokens
//!   only; `glab`/`fj`/`gt` login files are not read. Listings return a
//!   single bounded page (50 items, matching `forge::LIST_LIMIT`).
//! - Forgejo/Gitea servers mounted below a URL path are recognised by
//!   taking the last two path segments as `owner/repo` (Forgejo
//!   repositories are exactly two levels deep); GitLab projects keep
//!   their full nested path, with an explicit base-URL override available
//!   to strip a mount prefix. SSH remotes assume the web/API origin is
//!   `https://<ssh-host>` unless an explicit base-URL override says
//!   otherwise.
//! - Draft merge/pull requests use each forge's title convention
//!   (`Draft:` for GitLab, `[WIP]` for Forgejo), which are honoured on
//!   read-back by both servers and by this module.

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Method, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;

/// Maximum number of reviews / issues requested in one listing.
pub(crate) const LIST_LIMIT: u32 = 50;
/// Timeout for a single HTTP request.
pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for the local `git` queries.
pub(crate) const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum bytes read from any single HTTP response.
pub(crate) const MAX_RESPONSE_BYTES: usize = 4_194_304;
/// Maximum bytes captured per stream from local `git` queries.
pub(crate) const MAX_GIT_OUTPUT_BYTES: usize = 65_536;
/// Maximum accepted title/body sizes for created objects.
pub(crate) const MAX_BODY_BYTES: usize = 100_000;
pub(crate) const MAX_TITLE_CHARS: usize = 1_000;

/// A pull/merge request; the same shape the GitHub module returns.
pub type Review = crate::forge::PullRequest;
/// An issue; the same shape the GitHub module returns.
pub type Issue = crate::forge::Issue;

/// Which forge a repository lives on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeKind {
    Gitlab,
    Forgejo,
}

impl ForgeKind {
    fn as_str(self) -> &'static str {
        match self {
            ForgeKind::Gitlab => "gitlab",
            ForgeKind::Forgejo => "forgejo",
        }
    }
}

/// A detected GitLab or Forgejo/Gitea repository.
///
/// `host` is the web authority (`gitlab.example.com` or
/// `gitlab.example.com:8443`); `base_url` is the server origin plus any
/// mount path, with no trailing slash and no credentials. `repository` is
/// the full project path (`group/sub/project` for GitLab, `owner/repo`
/// for Forgejo), `owner` is everything before the last segment (the
/// GitLab namespace, or the Forgejo owner), and `name` is the last
/// segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repo {
    pub kind: ForgeKind,
    pub host: String,
    pub base_url: String,
    pub repository: String,
    pub owner: String,
    pub name: String,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Detect the GitLab/Forgejo repository the checkout at `cwd` belongs to,
/// from its git remotes alone (no network). Returns `Ok(None)` when `cwd`
/// is not a git repository or no remote names a recognised forge host --
/// including via the explicit `WORKBENCH_*_HOSTS` / `WORKBENCH_*_BASE_URL`
/// overrides.
pub(crate) async fn detect(cwd: &Path) -> Result<Option<Repo>> {
    let env_fn = |name: &str| std::env::var(name).ok();
    let git = git_program();
    detect_with(cwd, &git, &env_fn).await
}

/// List open merge/pull requests for `repo` (one bounded page).
pub(crate) async fn reviews(repo: &Repo) -> Result<Vec<Review>> {
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    reviews_with(&validated, &client, token.as_deref(), MAX_RESPONSE_BYTES).await
}

/// One check row derived from a GitLab head pipeline (upstream
/// `toChecks`: a single `Pipeline` row from the REST read).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlabCheck {
    pub name: String,
    pub status: String,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// Detail read for one GitLab merge request: the listed-row fields
/// plus body, diff stats, changed-file count, reviewers, merged/closed
/// timestamps, head SHA and the head-pipeline check. Additions/deletions
/// come from `diff_stats` when GitLab reports them (older payloads
/// leave them at zero, like upstream's list item).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlabMrDetail {
    pub review: Review,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub reviewers: Vec<crate::forge::Author>,
    pub checks: Vec<GitlabCheck>,
    pub merged_at: Option<String>,
    pub closed_at: Option<String>,
    pub head_sha: Option<String>,
    /// `user.can_merge` from the MR payload; absent means true
    /// (upstream `viewerCanMerge: raw.user?.can_merge !== false`).
    pub viewer_can_merge: bool,
}

/// Read one GitLab merge request by iid.
pub(crate) async fn mr_detail(repo: &Repo, number: i64) -> Result<GitlabMrDetail> {
    anyhow::ensure!(number > 0, "merge request number must be positive");
    let validated = validate_repo(repo)?;
    anyhow::ensure!(
        validated.kind == ForgeKind::Gitlab,
        "merge request detail is GitLab-only"
    );
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    let path = api_path(&validated, &format!("merge_requests/{number}"));
    let bytes = send_bounded(
        &client,
        &validated,
        (Method::GET, &path),
        None,
        token.as_deref(),
        MAX_RESPONSE_BYTES,
        "GitLab merge request detail",
    )
    .await?;
    parse_gitlab_mr_detail(&bytes)
}

fn parse_gitlab_mr_detail(bytes: &[u8]) -> Result<GitlabMrDetail> {
    let value: Value = serde_json::from_slice(bytes)
        .context("GitLab returned unexpected merge request output (expected a JSON object)")?;
    // Reuse the list mapper for the shared row fields.
    let text = std::str::from_utf8(bytes).unwrap_or("{}");
    let wrapped = format!("[{text}]");
    let review = parse_gitlab_reviews(wrapped.as_bytes())?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("GitLab merge request detail had no merge request"))?;
    let pipeline_status = |raw: Option<&str>| match raw.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "success" => "success",
        "failed" => "failure",
        "canceled" | "canceling" => "cancelled",
        "skipped" => "skipped",
        "manual" => "neutral",
        _ => "pending",
    };
    let checks = value
        .get("head_pipeline")
        .filter(|pipeline| !pipeline.is_null())
        .map(|pipeline| {
            GitlabCheck {
                name: "Pipeline".to_string(),
                status: pipeline_status(
                    pipeline.get("status").and_then(Value::as_str),
                )
                .to_string(),
                description: pipeline
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string),
                url: pipeline
                    .get("web_url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string),
            }
        })
        .into_iter()
        .collect();
    let reviewers = value
        .get("reviewers")
        .and_then(Value::as_array)
        .map(|users| {
            users
                .iter()
                .filter_map(|user| {
                    let login = user
                        .get("username")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let name = user
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_string);
                    (!login.is_empty()).then_some(crate::forge::Author { login, name })
                })
                .collect()
        })
        .unwrap_or_default();
    let changed_files_raw = value
        .get("changes_count")
        .and_then(Value::as_str)
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    Ok(GitlabMrDetail {
        review,
        additions: value
            .pointer("/diff_stats/additions")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        deletions: value
            .pointer("/diff_stats/deletions")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0),
        changed_files: changed_files_raw,
        reviewers,
        checks,
        merged_at: nonempty(
            value
                .get("merged_at")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        closed_at: nonempty(
            value
                .get("closed_at")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        head_sha: nonempty(
            value
                .get("sha")
                .and_then(Value::as_str)
                .map(str::to_string),
        ),
        viewer_can_merge: value
            .pointer("/user/can_merge")
            .and_then(Value::as_bool)
            != Some(false),
    })
}

/// One check row from a Forgejo combined-status read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgejoCheck {
    pub name: String,
    pub status: String,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// Detail read for one Forgejo pull request (upstream
/// `getChangeRequest` analogue): the PR row plus repo merge settings,
/// the viewer, and combined-status checks for the head SHA (deduped by
/// context keeping the latest row, like upstream `dedupeChecks`).
/// Required-check marking from branch protection is not ported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgejoDetail {
    pub review: Review,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub reviewers: Vec<crate::forge::Author>,
    pub checks: Vec<ForgejoCheck>,
    pub merged_at: Option<String>,
    pub merged_by: Option<String>,
    pub merge_commit_sha: Option<String>,
    pub head_sha: Option<String>,
    pub base_comparison: &'static str,
    pub is_locked: bool,
    pub archived: bool,
    pub viewer_login: Option<String>,
    pub viewer_can_write: bool,
    pub allow_rebase_update: bool,
    pub merge_methods: (bool, bool, bool, bool),
}

/// Read one Forgejo pull request by index, with repo/viewer/statuses.
pub(crate) async fn forgejo_detail(repo: &Repo, number: i64) -> Result<ForgejoDetail> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    anyhow::ensure!(
        validated.kind == ForgeKind::Forgejo,
        "pull request detail is Forgejo-only"
    );
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    let get = |path: String| {
        let client = client.clone();
        let validated = validated.clone();
        let token = token.clone();
        async move {
            send_bounded(
                &client,
                &validated,
                (Method::GET, &path),
                None,
                token.as_deref(),
                MAX_RESPONSE_BYTES,
                "Forgejo pull request detail",
            )
            .await
        }
    };
    let pr_bytes = get(api_path(&validated, &format!("pulls/{number}"))).await?;
    // The bare repo path has no trailing slash (Forgejo 404s it).
    let repo_bytes = get(api_path(&validated, "").trim_end_matches('/').to_string())
        .await
        .unwrap_or_default();
    let viewer_bytes = get("api/v1/user".to_string()).await.unwrap_or_default();
    let text = std::str::from_utf8(&pr_bytes)
        .context("Forgejo returned non-UTF-8 pull request output")?;
    let raw: RawForgejoPullRequest = serde_json::from_slice(&pr_bytes).context(
        "Forgejo returned unexpected pull request output (expected a JSON object)",
    )?;
    let review = parse_forgejo_reviews(format!("[{text}]").as_bytes())?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Forgejo pull request detail had no pull request"))?;
    let head_sha = raw.head.as_ref().and_then(|head| nonempty(head.sha.clone()));
    let mut checks = Vec::new();
    if let Some(sha) = &head_sha {
        let statuses_path = api_path(
            &validated,
            &format!("statuses/{}?sort=recentupdate", encode_segment(sha)),
        );
        if let Ok(bytes) = get(statuses_path).await {
            checks = parse_forgejo_statuses(&bytes);
        }
    }
    let repo_value: Value = serde_json::from_slice(&repo_bytes).unwrap_or(Value::Null);
    let viewer_login = serde_json::from_slice::<Value>(&viewer_bytes)
        .ok()
        .and_then(|user| {
            user.get("login")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        });
    let reviewers = raw
        .requested_reviewers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|user| {
            let login = nonempty(user.login.clone())?;
            Some(crate::forge::Author { login, name: None })
        })
        .collect();
    let base_sha = raw.base.as_ref().and_then(|base| base.sha.clone());
    let base_comparison = match (raw.merge_base.as_deref(), base_sha.as_deref()) {
        (Some(merge_base), Some(base_sha)) if !merge_base.is_empty() => {
            if merge_base == base_sha {
                "up-to-date"
            } else {
                "behind"
            }
        }
        _ => "unknown",
    };
    let flag = |key: &str, default: bool| {
        repo_value
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(default)
    };
    Ok(ForgejoDetail {
        review,
        additions: raw.additions.unwrap_or(0).max(0),
        deletions: raw.deletions.unwrap_or(0).max(0),
        changed_files: raw.changed_files.unwrap_or(0).max(0),
        reviewers,
        checks,
        merged_at: nonempty(raw.merged_at.clone()),
        merged_by: raw
            .merged_by
            .as_ref()
            .and_then(|user| nonempty(user.login.clone())),
        merge_commit_sha: nonempty(raw.merge_commit_sha.clone()),
        head_sha,
        base_comparison,
        is_locked: raw.is_locked,
        archived: repo_value
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        viewer_login,
        viewer_can_write: repo_value
            .pointer("/permissions/push")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        allow_rebase_update: flag("allow_rebase_update", false),
        merge_methods: (
            flag("allow_merge_commits", true),
            flag("allow_squash_merge", true),
            flag("allow_rebase", true),
            flag("allow_fast_forward_only_merge", false),
        ),
    })
}

fn parse_forgejo_statuses(bytes: &[u8]) -> Vec<ForgejoCheck> {
    #[derive(Debug, Deserialize)]
    struct RawStatus {
        #[serde(default)]
        id: Option<i64>,
        #[serde(default)]
        context: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        status: Option<String>,
        #[serde(default, rename = "target_url")]
        target_url: Option<String>,
        #[serde(default, rename = "updated_at")]
        updated_at: Option<String>,
    }
    let Ok(mut rows) = serde_json::from_slice::<Vec<RawStatus>>(bytes) else {
        return Vec::new();
    };
    // Dedupe by context keeping the latest row (updated_at, then id).
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    let mut seen: Vec<String> = Vec::new();
    let mut checks = Vec::new();
    for row in rows {
        let name = row
            .context
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or("check")
            .to_string();
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        let status = match row.status.as_deref().unwrap_or_default().trim() {
            "success" => "success",
            "failure" | "error" => "failure",
            "skipped" => "skipped",
            "warning" => "neutral",
            _ => "pending",
        };
        checks.push(ForgejoCheck {
            name,
            status: status.to_string(),
            description: row.description.filter(|text| !text.trim().is_empty()),
            url: row.target_url.filter(|text| !text.trim().is_empty()),
        });
    }
    checks
}

/// Edit a merge/pull request's title and/or body.
pub(crate) async fn update_review(
    repo: &Repo,
    number: i64,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    anyhow::ensure!(
        title.is_some() || body.is_some(),
        "nothing to update"
    );
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    let (path, method, payload) = match validated.kind {
        ForgeKind::Gitlab => {
            let mut payload = serde_json::Map::new();
            if let Some(title) = title {
                payload.insert("title".into(), Value::String(title.to_string()));
            }
            if let Some(body) = body {
                payload.insert("description".into(), Value::String(body.to_string()));
            }
            (
                api_path(&validated, &format!("merge_requests/{number}")),
                Method::PUT,
                Value::Object(payload),
            )
        }
        ForgeKind::Forgejo => {
            let mut payload = serde_json::Map::new();
            if let Some(title) = title {
                payload.insert("title".into(), Value::String(title.to_string()));
            }
            if let Some(body) = body {
                payload.insert("body".into(), Value::String(body.to_string()));
            }
            (
                api_path(&validated, &format!("pulls/{number}")),
                Method::PATCH,
                Value::Object(payload),
            )
        }
    };
    send_bounded(
        &client,
        &validated,
        (method, &path),
        Some(&payload),
        token.as_deref(),
        MAX_RESPONSE_BYTES,
        "update pull request",
    )
    .await?;
    Ok(())
}

/// Comment on a merge/pull request.
pub(crate) async fn comment_review(repo: &Repo, number: i64, body: &str) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    let (path, payload) = match validated.kind {
        ForgeKind::Gitlab => (
            api_path(&validated, &format!("merge_requests/{number}/notes")),
            serde_json::json!({ "body": body }),
        ),
        ForgeKind::Forgejo => (
            api_path(&validated, &format!("issues/{number}/comments")),
            serde_json::json!({ "body": body }),
        ),
    };
    send_bounded(
        &client,
        &validated,
        (Method::POST, &path),
        Some(&payload),
        token.as_deref(),
        MAX_RESPONSE_BYTES,
        "comment on pull request",
    )
    .await?;
    Ok(())
}

/// Run one upstream pull-request action on GitLab or Forgejo.
/// `title`/`head_branch` come from the caller's detail read (draft
/// toggles and branch deletion need them); `update_method` selects the
/// Forgejo update-branch style and `expected_head_sha` pins a Forgejo
/// merge to the observed head (`head_commit_id`). Actions a host cannot
/// perform refuse honestly instead of being faked.
pub(crate) async fn run_action(
    repo: &Repo,
    number: i64,
    action: &str,
    merge_method: Option<&str>,
    update_method: Option<&str>,
    expected_head_sha: Option<&str>,
    title: Option<&str>,
    head_branch: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;

async fn send_action(
    client: &Client,
    validated: &ValidatedRepo,
    token: Option<&str>,
    method: Method,
    path: String,
    payload: Option<Value>,
) -> Result<()> {
    send_bounded(
        client,
        validated,
        (method, &path),
        payload.as_ref(),
        token,
        MAX_RESPONSE_BYTES,
        "pull request action",
    )
    .await
    .map(|_| ())
}

    match (validated.kind, action) {
        (ForgeKind::Gitlab, "merge") => {
            let payload = serde_json::json!({
                "squash": merge_method == Some("squash"),
            });
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}/merge")),
                Some(payload),
            )
            .await
        }
        (ForgeKind::Gitlab, "close") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}")),
                Some(serde_json::json!({ "state_event": "close" })),
            )
            .await
        }
        (ForgeKind::Gitlab, "reopen") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}")),
                Some(serde_json::json!({ "state_event": "reopen" })),
            )
            .await
        }
        (ForgeKind::Gitlab, "ready" | "draft") => {
            let current = title.unwrap_or_default().trim();
            let stripped = current
                .strip_prefix("Draft:")
                .or_else(|| current.strip_prefix("WIP:"))
                .map(str::trim)
                .unwrap_or(current);
            let next = if action == "draft" {
                if current == stripped {
                    format!("Draft: {stripped}")
                } else {
                    current.to_string()
                }
            } else {
                stripped.to_string()
            };
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}")),
                Some(serde_json::json!({ "title": next })),
            )
            .await
        }
        (ForgeKind::Gitlab, "update-branch") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::POST,
                api_path(&validated, &format!("merge_requests/{number}/rebase")),
                Some(serde_json::json!({})),
            )
            .await
        }
        (ForgeKind::Gitlab, "enable-auto-merge") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}")),
                Some(serde_json::json!({ "merge_when_pipeline_succeeds": true })),
            )
            .await
        }
        (ForgeKind::Gitlab, "disable-auto-merge") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PUT,
                api_path(&validated, &format!("merge_requests/{number}")),
                Some(serde_json::json!({ "merge_when_pipeline_succeeds": false })),
            )
            .await
        }
        (ForgeKind::Gitlab, "delete-branch") => {
            let head = head_branch.unwrap_or_default().trim();
            anyhow::ensure!(!head.is_empty(), "pull request has no head branch to delete");
            let encoded = encode_segment(head);
            send_action(&client, &validated, token.as_deref(), 
                Method::DELETE,
                api_path(
                    &validated,
                    &format!("repository/branches/{encoded}"),
                ),
                None,
            )
            .await
        }
        (ForgeKind::Forgejo, "merge") | (ForgeKind::Forgejo, "enable-auto-merge") => {
            // Upstream merge(): the repository default decides whether the
            // head branch is deleted after merging, and the expected head
            // rides along as `head_commit_id`. Forgejo merges before it
            // deletes the branch, so a refused deletion still merged.
            let delete_branch = {
                let repo_bytes = send_bounded(
                    &client,
                    &validated,
                    (Method::GET, &api_path(&validated, "")),
                    None,
                    token.as_deref(),
                    MAX_RESPONSE_BYTES,
                    "read repository for pull request merge",
                )
                .await?;
                let repo_json: Value = serde_json::from_slice(&repo_bytes)
                    .context("Forgejo returned unexpected repository output")?;
                repo_json
                    .get("default_delete_branch_after_merge")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            };
            let do_method = match merge_method {
                Some("squash") => "squash",
                Some("rebase") => "rebase",
                Some("fast-forward") => "fast-forward-only",
                _ => "merge",
            };
            let mut payload = serde_json::json!({
                "Do": do_method,
                "delete_branch_after_merge": delete_branch,
            });
            if let Some(expected) = expected_head_sha.filter(|text| !text.trim().is_empty()) {
                payload["head_commit_id"] = Value::String(expected.to_string());
            }
            if action == "enable-auto-merge" {
                payload["merge_when_checks_succeed"] = Value::Bool(true);
            }
            match send_action(&client, &validated, token.as_deref(),
                Method::POST,
                api_path(&validated, &format!("pulls/{number}/merge")),
                Some(payload),
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(error) if delete_branch => {
                    let pr_bytes = send_bounded(
                        &client,
                        &validated,
                        (
                            Method::GET,
                            &api_path(&validated, &format!("pulls/{number}")),
                        ),
                        None,
                        token.as_deref(),
                        MAX_RESPONSE_BYTES,
                        "re-read pull request after merge refusal",
                    )
                    .await?;
                    let pr_json: Value = serde_json::from_slice(&pr_bytes)
                        .context("Forgejo returned unexpected pull request output")?;
                    if pr_json.get("merged").and_then(Value::as_bool).unwrap_or(false) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                }
                Err(error) => Err(error),
            }
        }
        (ForgeKind::Forgejo, "disable-auto-merge") => {
            send_action(&client, &validated, token.as_deref(),
                Method::DELETE,
                api_path(&validated, &format!("pulls/{number}/merge")),
                None,
            )
            .await
        }
        (ForgeKind::Forgejo, "update-branch") => {
            let style = update_method.unwrap_or("merge");
            anyhow::ensure!(
                matches!(style, "merge" | "rebase"),
                "invalid update method: {style}"
            );
            send_action(&client, &validated, token.as_deref(),
                Method::POST,
                api_path(&validated, &format!("pulls/{number}/update?style={style}")),
                Some(serde_json::json!({})),
            )
            .await
        }
        // Forgejo's public API has no draft conversion endpoint and no
        // branch deletion in its action set (upstream refuses these too).
        (ForgeKind::Forgejo, "ready" | "draft" | "delete-branch") => {
            bail!("Forgejo does not expose {action} through its API.")
        }
        (ForgeKind::Forgejo, "close") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PATCH,
                api_path(&validated, &format!("pulls/{number}")),
                Some(serde_json::json!({ "state": "closed" })),
            )
            .await
        }
        (ForgeKind::Forgejo, "reopen") => {
            send_action(&client, &validated, token.as_deref(), 
                Method::PATCH,
                api_path(&validated, &format!("pulls/{number}")),
                Some(serde_json::json!({ "state": "open" })),
            )
            .await
        }
        (_, "revert") => bail!("reverting pull requests is not supported from this server"),
        (_, "approve-workflows") => {
            bail!("approving workflow runs is not supported from this server")
        }
        (_, other) => bail!("action {other} is not supported for this provider"),
    }
}

/// List open issues for `repo` (one bounded page).
pub(crate) async fn issues(repo: &Repo) -> Result<Vec<Issue>> {
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    issues_with(&validated, &client, token.as_deref(), MAX_RESPONSE_BYTES).await
}

/// Create a merge/pull request from the branch currently checked out at
/// `cwd`. The branch must already be known on the remote that resolves to
/// `repo`; this never pushes. `base`, when given, names the base branch,
/// otherwise the repository default branch is read from the server.
/// Returns the created request's URL.
pub(crate) async fn create_review(
    cwd: &Path,
    repo: &Repo,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> Result<String> {
    // Validate caller-controlled input before touching git or the network.
    let (title, body, base) = validate_create_inputs(title, body, base)?;
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    let git = git_program();
    create_review_with(
        cwd,
        &validated,
        ReviewInput {
            title: &title,
            body: &body,
            base: base.as_deref(),
            draft,
        },
        &git,
        &client,
        token.as_deref(),
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Create an issue in `repo`. Returns the created issue's URL.
pub(crate) async fn create_issue(repo: &Repo, title: &str, body: &str) -> Result<String> {
    let (title, body) = validate_title_body(title, body)?;
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let token = resolve_token(repo, &env_fn);
    let client = http_client()?;
    create_issue_with(
        &validated,
        &title,
        &body,
        &client,
        token.as_deref(),
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Environment access used for override/credential resolution, so tests
/// can supply a fixed table instead of mutating process environment.
type EnvFn<'a> = &'a (dyn Fn(&str) -> Option<String> + Send + Sync);

fn git_program() -> PathBuf {
    match std::env::var_os("WORKBENCH_GIT_BIN") {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => PathBuf::from("git"),
    }
}

fn http_client() -> Result<Client> {
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-extra-forges/0.1")
        .build()
        .context("failed to build HTTP client")
}

// ---------------------------------------------------------------------------
// Repository detection
// ---------------------------------------------------------------------------

async fn detect_with(cwd: &Path, git: &Path, env: EnvFn<'_>) -> Result<Option<Repo>> {
    ensure_dir(cwd).await?;
    let overrides = Overrides::from_env(env);
    let remotes = remotes(cwd, git).await?;
    let mut candidates: Vec<(String, ParsedRemote)> = remotes
        .into_iter()
        .filter_map(|(name, url)| parse_remote_url(&name, &url).map(|p| (name, p)))
        .collect();
    // Prefer the conventional remotes; fall back to alphabetical order.
    candidates.sort_by(|a, b| {
        let rank = |name: &str| match name {
            "origin" => 0,
            "upstream" => 1,
            _ => 2,
        };
        rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.0.cmp(&b.0))
    });
    for (_name, remote) in &candidates {
        if let Some(repo) = classify_remote(remote, &overrides) {
            tracing::debug!(kind = repo.kind.as_str(), host = %repo.host, "detected repository");
            return Ok(Some(repo));
        }
    }
    Ok(None)
}

/// Explicit self-host configuration from the environment. Anything
/// malformed is ignored here and simply fails to recognise a host.
#[derive(Debug, Default)]
struct Overrides {
    gitlab_hosts: Vec<String>,
    forgejo_hosts: Vec<String>,
    gitlab_base_url: Option<OverrideBase>,
    forgejo_base_url: Option<OverrideBase>,
}

#[derive(Debug, Clone)]
struct OverrideBase {
    authority: String,
    hostname: String,
    /// Mount-path segments (percent-decoded) of the override URL.
    path_segments: Vec<String>,
    /// `scheme://authority[/mount]`, no trailing slash.
    normalized: String,
}

impl Overrides {
    fn from_env(env: EnvFn<'_>) -> Overrides {
        let parse_hosts = |name: &str| -> Vec<String> {
            env(name)
                .unwrap_or_default()
                .split(',')
                .filter_map(normalize_host_entry)
                .collect()
        };
        Overrides {
            gitlab_hosts: parse_hosts("WORKBENCH_GITLAB_HOSTS"),
            forgejo_hosts: parse_hosts("WORKBENCH_FORGEJO_HOSTS"),
            gitlab_base_url: env("WORKBENCH_GITLAB_BASE_URL")
                .as_deref()
                .and_then(parse_override_base),
            forgejo_base_url: env("WORKBENCH_FORGEJO_BASE_URL")
                .as_deref()
                .and_then(parse_override_base),
        }
    }
}

fn normalize_host_entry(raw: &str) -> Option<String> {
    let raw = raw.trim().to_ascii_lowercase();
    let raw = raw.rsplit("://").next().unwrap_or(&raw);
    let authority = raw.split('/').next().unwrap_or("");
    is_valid_authority(authority).then_some(authority.to_string())
}

fn parse_override_base(raw: &str) -> Option<OverrideBase> {
    let url = Url::parse(raw.trim()).ok()?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let hostname = url.host_str()?.to_ascii_lowercase();
    let hostname = hostname.trim_end_matches('.').to_string();
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_hostname(&hostname) => {}
        _ => return None,
    }
    if !is_valid_hostname(&hostname) {
        return None;
    }
    let mut segments = Vec::new();
    for part in url.path().split('/').filter(|s| !s.is_empty()) {
        let decoded = percent_decode(part)?;
        if !is_valid_segment(&decoded) {
            return None;
        }
        segments.push(decoded);
    }
    let authority = authority_of_url(&url);
    let mut normalized = format!("{}://{authority}", url.scheme());
    for segment in &segments {
        normalized.push('/');
        normalized.push_str(&encode_segment(segment));
    }
    Some(OverrideBase {
        authority,
        hostname,
        path_segments: segments,
        normalized,
    })
}

/// A parsed git remote URL, with credentials already discarded.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRemote {
    hostname: String,
    /// Authority to try for the web origin: the URL authority for
    /// http(s) remotes, the bare hostname for SSH remotes (the SSH port
    /// says nothing about the HTTPS port).
    web_candidate_authority: String,
    is_ssh: bool,
    is_plain_http: bool,
    /// Percent-decoded path segments, `.git` stripped from the last one.
    segments: Vec<String>,
}

fn classify_remote(remote: &ParsedRemote, overrides: &Overrides) -> Option<Repo> {
    let hostname = remote.hostname.as_str();
    let alt_ssh = hostname == "altssh.gitlab.com";
    // The hostname an override is matched against; altssh names gitlab.com.
    let match_hostname = if alt_ssh { "gitlab.com" } else { hostname };

    let name_kind =
        if alt_ssh || hostname == "gitlab.com" || hostname_labels_contain(hostname, "gitlab") {
            Some(ForgeKind::Gitlab)
        } else if hostname == "codeberg.org"
            || hostname_labels_contain(hostname, "forgejo")
            || hostname_labels_contain(hostname, "gitea")
        {
            Some(ForgeKind::Forgejo)
        } else {
            None
        };

    let host_matches = |list: &[String]| {
        list.iter().any(|entry| {
            entry == &remote.web_candidate_authority
                || entry == match_hostname
                || hostname_of_authority(entry) == match_hostname
        })
    };
    let gitlab_explicit = host_matches(&overrides.gitlab_hosts)
        || overrides
            .gitlab_base_url
            .as_ref()
            .is_some_and(|b| b.hostname == match_hostname);
    let forgejo_explicit = host_matches(&overrides.forgejo_hosts)
        || overrides
            .forgejo_base_url
            .as_ref()
            .is_some_and(|b| b.hostname == match_hostname);
    // Two contradictory explicit claims: refuse to guess.
    if gitlab_explicit && forgejo_explicit {
        return None;
    }
    let kind = if gitlab_explicit {
        Some(ForgeKind::Gitlab)
    } else if forgejo_explicit {
        Some(ForgeKind::Forgejo)
    } else {
        name_kind
    }?;
    // SSH on altssh.gitlab.com is GitLab's alternate endpoint for gitlab.com.
    let kind = if alt_ssh { ForgeKind::Gitlab } else { kind };

    let override_base = match kind {
        ForgeKind::Gitlab => overrides.gitlab_base_url.as_ref(),
        ForgeKind::Forgejo => overrides.forgejo_base_url.as_ref(),
    }
    .filter(|b| b.hostname == match_hostname);

    let (host, scheme, override_mount): (String, &str, Vec<String>) =
        if let Some(base) = override_base {
            (
                base.authority.clone(),
                base_url_scheme(&base.normalized),
                base.path_segments.clone(),
            )
        } else if remote.is_plain_http {
            // Plaintext remotes are only usable on loopback; anything else
            // would put tokens on the wire in the clear.
            if !is_loopback_hostname(hostname) {
                return None;
            }
            (remote.web_candidate_authority.clone(), "http", Vec::new())
        } else if remote.is_ssh {
            let authority = if alt_ssh {
                "gitlab.com".to_string()
            } else {
                wrap_ipv6(hostname)
            };
            (authority, "https", Vec::new())
        } else {
            (remote.web_candidate_authority.clone(), "https", Vec::new())
        };
    let used_override = override_base.is_some();

    let segments = &remote.segments;
    let (repo_segments, base_url): (Vec<String>, String) = match kind {
        ForgeKind::Forgejo => {
            // Forgejo/Gitea repositories are exactly owner/repo; any
            // leading segments are the server's mount path.
            if segments.len() < 2 {
                return None;
            }
            let repo_segments = segments[segments.len() - 2..].to_vec();
            let base_url = if used_override {
                override_base
                    .expect("override base present")
                    .normalized
                    .clone()
            } else {
                let mut url = format!("{scheme}://{host}");
                for segment in &segments[..segments.len() - 2] {
                    url.push('/');
                    url.push_str(&encode_segment(segment));
                }
                url
            };
            (repo_segments, base_url)
        }
        ForgeKind::Gitlab => {
            let repo_segments: Vec<String> = if used_override
                && !override_mount.is_empty()
                && segments_start_with(segments, &override_mount)
            {
                segments[override_mount.len()..].to_vec()
            } else {
                segments.clone()
            };
            if repo_segments.len() < 2 {
                return None;
            }
            let base_url = if used_override {
                override_base
                    .expect("override base present")
                    .normalized
                    .clone()
            } else {
                format!("{scheme}://{host}")
            };
            (repo_segments, base_url)
        }
    };

    let owner = repo_segments[..repo_segments.len() - 1].join("/");
    let name = repo_segments[repo_segments.len() - 1].clone();
    Some(Repo {
        kind,
        host,
        base_url,
        repository: repo_segments.join("/"),
        owner,
        name,
    })
}

fn base_url_scheme(base_url: &str) -> &'static str {
    if base_url.starts_with("http://") {
        "http"
    } else {
        "https"
    }
}

fn hostname_labels_contain(hostname: &str, label: &str) -> bool {
    hostname.split('.').any(|part| part == label)
}

fn segments_start_with(segments: &[String], prefix: &[String]) -> bool {
    segments.len() >= prefix.len()
        && segments[..prefix.len()]
            .iter()
            .zip(prefix.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn parse_remote_url(name: &str, raw: &str) -> Option<ParsedRemote> {
    let _ = name;
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    if let Some((scheme, _rest)) = raw.split_once("://") {
        let url = Url::parse(raw).ok()?;
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ssh" | "git"
        ) {
            return None;
        }
        // Any embedded userinfo is discarded here and never stored.
        let hostname = url.host_str()?.to_ascii_lowercase();
        let hostname = hostname.trim_end_matches('.').to_string();
        if !is_valid_hostname(&hostname) {
            return None;
        }
        let is_ssh = matches!(scheme.to_ascii_lowercase().as_str(), "ssh" | "git");
        let segments = path_segments(url.path())?;
        Some(ParsedRemote {
            hostname: hostname.clone(),
            web_candidate_authority: if is_ssh {
                wrap_ipv6(&hostname)
            } else {
                authority_of_url(&url)
            },
            is_ssh,
            is_plain_http: scheme.eq_ignore_ascii_case("http"),
            segments,
        })
    } else {
        // SCP-like syntax: [user@]host:path
        let (host_part, path_part) = raw.split_once(':')?;
        if path_part.is_empty() || path_part.starts_with("//") {
            return None;
        }
        let host = host_part.rsplit('@').next().unwrap_or(host_part);
        let hostname = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host)
            .to_ascii_lowercase();
        let hostname = hostname.trim_end_matches('.').to_string();
        if !is_valid_hostname(&hostname) {
            return None;
        }
        let decoded_path = percent_decode(path_part).unwrap_or_else(|| path_part.to_string());
        let mut segments: Vec<String> = decoded_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if !strip_git_suffix(&mut segments) {
            return None;
        }
        Some(ParsedRemote {
            hostname: hostname.clone(),
            web_candidate_authority: wrap_ipv6(&hostname),
            is_ssh: true,
            is_plain_http: false,
            segments,
        })
    }
}

fn path_segments(path: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        segments.push(percent_decode(part)?);
    }
    strip_git_suffix(&mut segments).then_some(segments)
}

/// Strip a trailing `.git` from the last segment; report whether every
/// segment is a usable repository path segment.
fn strip_git_suffix(segments: &mut [String]) -> bool {
    let Some(last) = segments.last_mut() else {
        return false;
    };
    if last.len() > 4 && last.ends_with(".git") {
        last.truncate(last.len() - 4);
    }
    segments.iter().all(|s| is_valid_segment(s))
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-encode one URL path segment (everything except unreserved
/// characters), so a repository path containing `/` encodes as `%2F`.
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

fn is_valid_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('.')
        && !segment.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | ':')
        })
}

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

fn is_valid_authority(authority: &str) -> bool {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return false;
        };
        if host.parse::<IpAddr>().is_err() {
            return false;
        }
        return tail.is_empty() || valid_port_suffix(tail);
    }
    if authority.matches(':').count() > 1 {
        return false;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    is_valid_hostname(host)
        && port.is_none_or(|p| {
            !p.is_empty()
                && p.bytes().all(|b| b.is_ascii_digit())
                && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n))
        })
}

fn valid_port_suffix(tail: &str) -> bool {
    tail.strip_prefix(':').is_some_and(|p| {
        !p.is_empty()
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n))
    })
}

fn hostname_of_authority(authority: &str) -> String {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host.to_ascii_lowercase();
        }
        return authority.to_ascii_lowercase();
    }
    match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && !host.contains(':') =>
        {
            host.to_ascii_lowercase()
        }
        _ => authority.to_ascii_lowercase(),
    }
}

fn wrap_ipv6(hostname: &str) -> String {
    if hostname.contains(':') {
        format!("[{hostname}]")
    } else {
        hostname.to_string()
    }
}

fn authority_of_url(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host = wrap_ipv6(host.trim_end_matches('.'));
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    }
}

fn is_loopback_hostname(hostname: &str) -> bool {
    hostname == "localhost"
        || hostname.ends_with(".localhost")
        || hostname.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

// ---------------------------------------------------------------------------
// Credential resolution (host-bound)
// ---------------------------------------------------------------------------

fn trimmed_env(env: EnvFn<'_>, name: &str) -> Option<String> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        })
}

/// `WORKBENCH_GITLAB_TOKEN__` + authority upper-cased, `_` for every
/// non-alphanumeric character (including a port separator).
fn token_env_name(prefix: &str, authority: &str) -> String {
    let mut name = String::from(prefix);
    for ch in authority.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name
}

fn host_token_env_name(kind: ForgeKind, authority: &str) -> String {
    match kind {
        ForgeKind::Gitlab => token_env_name("WORKBENCH_GITLAB_TOKEN__", authority),
        ForgeKind::Forgejo => token_env_name("WORKBENCH_FORGEJO_TOKEN__", authority),
    }
}

fn authority_from_host_like(raw: &str) -> Option<String> {
    let raw = raw.trim().to_ascii_lowercase();
    let raw = raw.rsplit("://").next().unwrap_or(&raw);
    let authority = raw.split('/').next().unwrap_or("");
    // Rebuild bracketed IPv6 / host:port spellings and drop a trailing
    // dot on the hostname so comparisons are spelling-insensitive.
    let candidate = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if tail.is_empty() {
            format!("[{host}]")
        } else {
            format!("[{host}]{tail}")
        }
    } else {
        let authority = authority.trim_end_matches('.');
        let hostname = hostname_of_authority(authority)
            .trim_end_matches('.')
            .to_string();
        match authority.rsplit_once(':') {
            Some((_, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                format!("{}:{port}", wrap_ipv6(&hostname))
            }
            _ => wrap_ipv6(&hostname),
        }
    };
    is_valid_authority(&candidate).then_some(candidate)
}

/// Authority equality ignoring case and a spelled-out default port
/// (`gitlab.com:443` is the same authority as `gitlab.com` over HTTPS).
fn same_authority(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
    a == b
        || canonical_authority(&a, "https") == canonical_authority(&b, "https")
        || canonical_authority(&a, "http") == canonical_authority(&b, "http")
}

fn gitlab_default_authority(env: EnvFn<'_>) -> String {
    trimmed_env(env, "GITLAB_HOST")
        .and_then(|v| authority_from_host_like(&v))
        .unwrap_or_else(|| "gitlab.com".to_string())
}

fn forgejo_default_authority(env: EnvFn<'_>) -> String {
    trimmed_env(env, "WORKBENCH_FORGEJO_HOST")
        .and_then(|v| authority_from_host_like(&v))
        .unwrap_or_else(|| "codeberg.org".to_string())
}

/// Resolve the token for `repo`, or `None` to send no credential at all.
///
/// The host-specific variable for the repository's exact authority wins.
/// Global variables are honoured only on the configured default host, so
/// a token intended for `gitlab.com` can never be sent to a repository
/// whose remote names some other (self-hosted or hostile) server.
fn resolve_token(repo: &Repo, env: EnvFn<'_>) -> Option<String> {
    let host = repo.host.trim().to_ascii_lowercase();
    if let Some(token) = trimmed_env(env, &host_token_env_name(repo.kind, &host)) {
        return Some(token);
    }
    match repo.kind {
        ForgeKind::Gitlab => {
            if !same_authority(&host, &gitlab_default_authority(env)) {
                return None;
            }
            [
                "WORKBENCH_GITLAB_TOKEN",
                "GITLAB_TOKEN",
                "GITLAB_ACCESS_TOKEN",
                "OAUTH_TOKEN",
            ]
            .into_iter()
            .find_map(|name| trimmed_env(env, name))
        }
        ForgeKind::Forgejo => {
            if host == "codeberg.org"
                && let Some(token) = trimmed_env(env, "CODEBERG_TOKEN")
            {
                return Some(token);
            }
            if !same_authority(&host, &forgejo_default_authority(env)) {
                return None;
            }
            ["WORKBENCH_FORGEJO_TOKEN", "FORGEJO_TOKEN", "GITEA_TOKEN"]
                .into_iter()
                .find_map(|name| trimmed_env(env, name))
        }
    }
}

// ---------------------------------------------------------------------------
// Repository validation (before any credential is used or byte sent)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ValidatedRepo {
    kind: ForgeKind,
    host: String,
    base_url: String,
    base: Url,
    base_path_segments: Vec<String>,
    repository_segments: Vec<String>,
}

impl ValidatedRepo {
    fn repository(&self) -> String {
        self.repository_segments.join("/")
    }
    fn repository_url_path(&self) -> String {
        self.repository_segments
            .iter()
            .map(|s| encode_segment(s))
            .collect::<Vec<_>>()
            .join("/")
    }
}

fn validate_repo(repo: &Repo) -> Result<ValidatedRepo> {
    let host_input = repo.host.trim().to_ascii_lowercase();
    if !is_valid_authority(&host_input) {
        bail!("invalid repository host {:?}", repo.host);
    }
    let base = Url::parse(repo.base_url.trim())
        .with_context(|| format!("invalid repository base URL {:?}", repo.base_url))?;
    if !base.username().is_empty() || base.password().is_some() {
        bail!("repository base URL must not contain credentials");
    }
    if base.query().is_some() || base.fragment().is_some() {
        bail!("repository base URL must not contain a query or fragment");
    }
    let hostname = base
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match base.scheme() {
        "https" => {}
        "http" if is_loopback_hostname(&hostname) => {}
        "http" => bail!(
            "refusing to use plaintext HTTP repository base URL {} for {} (tokens must not travel in the clear; use HTTPS or loopback)",
            base.origin().ascii_serialization(),
            repo.host
        ),
        scheme => bail!("repository base URL scheme {scheme:?} is not supported (expected https)"),
    }
    // Canonicalise away a default port spelled out in `host`.
    let base_authority = authority_of_url(&base);
    let host_canonical = canonical_authority(&host_input, base.scheme());
    if host_canonical != base_authority {
        bail!(
            "repository host {host_canonical:?} does not match the authority of its base URL ({base_authority:?}); refusing to send credentials to a different origin"
        );
    }
    let mut base_path_segments = Vec::new();
    for part in base.path().split('/').filter(|s| !s.is_empty()) {
        let decoded = percent_decode(part)
            .with_context(|| "repository base URL path is not valid percent-encoding")?;
        if !is_valid_segment(&decoded) {
            bail!("repository base URL path contains an invalid segment {decoded:?}");
        }
        base_path_segments.push(decoded);
    }
    let repository_segments: Vec<String> = repo.repository.split('/').map(str::to_string).collect();
    if repository_segments.len() < 2 || !repository_segments.iter().all(|s| is_valid_segment(s)) {
        bail!(
            "invalid repository path {:?} (expected group/project or owner/repo)",
            repo.repository
        );
    }
    if repo.kind == ForgeKind::Forgejo && repository_segments.len() != 2 {
        bail!(
            "invalid Forgejo repository path {:?} (expected exactly owner/repo)",
            repo.repository
        );
    }
    // Rebuild the base without a trailing slash or default-port spelling.
    let mut base_url = format!("{}://{base_authority}", base.scheme());
    for segment in &base_path_segments {
        base_url.push('/');
        base_url.push_str(&encode_segment(segment));
    }
    Ok(ValidatedRepo {
        kind: repo.kind,
        host: base_authority,
        base_url,
        base,
        base_path_segments,
        repository_segments,
    })
}

fn canonical_authority(authority: &str, scheme: &str) -> String {
    let default_port = match scheme {
        "https" => Some("443"),
        "http" => Some("80"),
        _ => None,
    };
    if let Some(port) = authority.rsplit_once(':').map(|(_, p)| p) {
        if default_port == Some(port) && !authority.starts_with('[') {
            return hostname_of_authority(authority);
        }
        if default_port == Some(port)
            && authority.starts_with('[')
            && let Some((host, _)) = authority[1..].split_once(']')
        {
            return wrap_ipv6(host);
        }
    }
    authority.to_string()
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn gitlab_project_path(repo: &ValidatedRepo) -> String {
    // GitLab addresses a project by its URL-encoded full path.
    encode_segment(&repo.repository())
}

fn forgejo_repo_path(repo: &ValidatedRepo) -> String {
    repo.repository_url_path()
}

fn api_path(repo: &ValidatedRepo, tail: &str) -> String {
    match repo.kind {
        ForgeKind::Gitlab => format!("api/v4/projects/{}/{tail}", gitlab_project_path(repo)),
        ForgeKind::Forgejo => {
            if tail.is_empty() {
                format!("api/v1/repos/{}", forgejo_repo_path(repo))
            } else {
                format!("api/v1/repos/{}/{tail}", forgejo_repo_path(repo))
            }
        }
    }
}

fn query_string(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut out = String::from("?");
    for (i, (key, value)) in params.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&encode_segment(key));
        out.push('=');
        out.push_str(&encode_segment(value));
    }
    out
}

/// Send one API request and return the (capped) response body. The
/// authority check runs again here, after the URL is built, so a token
/// header can never be attached to a request for another origin.
async fn send_bounded(
    client: &Client,
    repo: &ValidatedRepo,
    (method, path_and_query): (Method, &str),
    body: Option<&Value>,
    token: Option<&str>,
    max_bytes: usize,
    op: &str,
) -> Result<Vec<u8>> {
    let url = Url::parse(&format!("{}/{path_and_query}", repo.base_url))
        .context("invalid API URL constructed from repository base URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("refusing to send a request to a URL containing credentials");
    }
    if authority_of_url(&url) != repo.host {
        bail!(
            "refusing to send a request for {} to a different origin ({})",
            op,
            authority_of_url(&url)
        );
    }
    let mut request = client
        .request(method, url)
        .header(ACCEPT, "application/json");
    if let Some(token) = token {
        let header_value = HeaderValue::from_str(token).map_err(|_| {
            anyhow::anyhow!(
                "{op} token configured for {} is not a valid header value; check {}",
                repo.host,
                host_token_env_name(repo.kind, &repo.host)
            )
        })?;
        request = match repo.kind {
            ForgeKind::Gitlab => request.header("PRIVATE-TOKEN", header_value),
            ForgeKind::Forgejo => {
                let mut value = String::from("token ");
                value.push_str(token);
                request.header(
                    AUTHORIZATION,
                    HeaderValue::from_str(&value).map_err(|_| {
                        anyhow::anyhow!("{op} token configured for {} is invalid", repo.host)
                    })?,
                )
            }
        };
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let mut response = request.send().await.map_err(|err| {
        let detail = scrub_token(&format!("{err}"), token);
        anyhow::anyhow!(
            "{op} could not reach the {} server at {}: {detail}",
            repo.kind.as_str(),
            repo.base_url
        )
    })?;
    let status = response.status();
    if status.is_redirection() {
        bail!(
            "{op} on {} returned {status}; redirects are not followed, so no credential was sent to any redirect target",
            repo.host
        );
    }
    if let Some(length) = response.content_length()
        && length > max_bytes as u64
    {
        bail!(
            "{op} response from {} exceeded the {max_bytes}-byte limit ({length} bytes); refusing to read it",
            repo.host
        );
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed reading forge API response body")?
    {
        if bytes.len() + chunk.len() > max_bytes {
            bail!(
                "{op} response from {} exceeded the {max_bytes}-byte limit; refusing to parse partial output",
                repo.host
            );
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let detail = scrub_token(&extract_api_message(&bytes), token);
        let env_name = host_token_env_name(repo.kind, &repo.host);
        let hint = match status.as_u16() {
            401 => format!(
                "; authentication failed or missing — set a token for this host only via {env_name} (tokens are host-bound and are never reused across hosts)"
            ),
            403 => "; the server refused the request — the token may lack permission for this repository".to_string(),
            404 => "; the repository or resource was not found — check the host and repository path".to_string(),
            429 => "; the server rate-limited the request — retry later".to_string(),
            _ => String::new(),
        };
        bail!("{op} failed ({status}) on {}: {detail}{hint}", repo.host);
    }
    Ok(bytes)
}

fn extract_api_message(bytes: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        for key in ["message", "error"] {
            if let Some(found) = value.get(key) {
                let mut parts = Vec::new();
                flatten_message(found, &mut parts);
                let joined = parts.join("; ");
                if !joined.trim().is_empty() {
                    return joined.trim().chars().take(500).collect();
                }
            }
        }
    }
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "empty response body".to_string()
    } else {
        trimmed.chars().take(500).collect()
    }
}

fn flatten_message(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                flatten_message(item, out);
            }
        }
        Value::Object(map) => {
            for (_, item) in map {
                flatten_message(item, out);
            }
        }
        _ => {}
    }
}

fn scrub_token(text: &str, token: Option<&str>) -> String {
    match token {
        Some(token) if !token.is_empty() => text.replace(token, "[redacted]"),
        _ => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

async fn reviews_with(
    repo: &ValidatedRepo,
    client: &Client,
    token: Option<&str>,
    max_bytes: usize,
) -> Result<Vec<Review>> {
    let op = match repo.kind {
        ForgeKind::Gitlab => "GitLab merge request list",
        ForgeKind::Forgejo => "Forgejo pull request list",
    };
    let limit = LIST_LIMIT.to_string();
    let (path, query) = match repo.kind {
        ForgeKind::Gitlab => (
            api_path(repo, "merge_requests"),
            vec![
                ("state", "opened"),
                ("order_by", "updated_at"),
                ("sort", "desc"),
                ("with_labels_details", "true"),
                ("per_page", limit.as_str()),
                ("page", "1"),
            ],
        ),
        ForgeKind::Forgejo => (
            api_path(repo, "pulls"),
            vec![
                ("state", "open"),
                ("sort", "recentupdate"),
                ("limit", limit.as_str()),
                ("page", "1"),
            ],
        ),
    };
    let params: Vec<(&str, &str)> = query.clone();
    let target = format!("{}{}", path, query_string(&params));
    let bytes = send_bounded(
        client,
        repo,
        (Method::GET, &target),
        None,
        token,
        max_bytes,
        op,
    )
    .await?;
    let items = match repo.kind {
        ForgeKind::Gitlab => parse_gitlab_reviews(&bytes)?,
        ForgeKind::Forgejo => parse_forgejo_reviews(&bytes)?,
    };
    tracing::debug!(count = items.len(), host = %repo.host, "parsed review list");
    Ok(items)
}

async fn issues_with(
    repo: &ValidatedRepo,
    client: &Client,
    token: Option<&str>,
    max_bytes: usize,
) -> Result<Vec<Issue>> {
    let op = match repo.kind {
        ForgeKind::Gitlab => "GitLab issue list",
        ForgeKind::Forgejo => "Forgejo issue list",
    };
    let limit = LIST_LIMIT.to_string();
    let (path, query) = match repo.kind {
        ForgeKind::Gitlab => (
            api_path(repo, "issues"),
            vec![
                ("state", "opened"),
                ("order_by", "updated_at"),
                ("sort", "desc"),
                ("with_labels_details", "true"),
                ("per_page", limit.as_str()),
                ("page", "1"),
            ],
        ),
        ForgeKind::Forgejo => (
            api_path(repo, "issues"),
            vec![
                ("state", "open"),
                ("type", "issues"),
                ("sort", "recentupdate"),
                ("limit", limit.as_str()),
                ("page", "1"),
            ],
        ),
    };
    let params: Vec<(&str, &str)> = query.clone();
    let target = format!("{}{}", path, query_string(&params));
    let bytes = send_bounded(
        client,
        repo,
        (Method::GET, &target),
        None,
        token,
        max_bytes,
        op,
    )
    .await?;
    let items = match repo.kind {
        ForgeKind::Gitlab => parse_gitlab_issues(&bytes)?,
        ForgeKind::Forgejo => parse_forgejo_issues(&bytes)?,
    };
    tracing::debug!(count = items.len(), host = %repo.host, "parsed issue list");
    Ok(items)
}

// ---------------------------------------------------------------------------
// Raw API shapes and normalisation
// ---------------------------------------------------------------------------

fn has_ci_prefix(value: &str, prefix: &str) -> bool {
    value.len() >= prefix.len() && value[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn is_draft_title_gitlab(title: &str) -> bool {
    let title = title.trim();
    ["[draft]", "(draft)", "draft:", "[wip]", "wip:"]
        .iter()
        .any(|p| has_ci_prefix(title, p))
}

fn is_wip_title_forgejo(title: &str) -> bool {
    let title = title.trim();
    has_ci_prefix(title, "[wip]") || has_ci_prefix(title, "wip:")
}

fn draft_title_gitlab(title: &str) -> String {
    if is_draft_title_gitlab(title) {
        title.to_string()
    } else {
        format!("Draft: {title}")
    }
}

fn wip_title_forgejo(title: &str) -> String {
    if is_wip_title_forgejo(title) {
        title.to_string()
    } else {
        format!("[WIP] {title}")
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

// -- GitLab --

#[derive(Debug, Deserialize)]
struct RawGitlabUser {
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawGitlabLabel {
    Name(String),
    Detailed { name: Option<String> },
}

impl RawGitlabLabel {
    fn name(self) -> Option<String> {
        match self {
            RawGitlabLabel::Name(name) => nonempty(Some(name)),
            RawGitlabLabel::Detailed { name } => nonempty(name),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawGitlabMergeRequest {
    iid: i64,
    title: String,
    web_url: String,
    #[serde(default)]
    source_branch: Option<String>,
    #[serde(default)]
    target_branch: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    work_in_progress: Option<bool>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    author: Option<RawGitlabUser>,
    #[serde(default)]
    labels: Option<Vec<RawGitlabLabel>>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    merge_status: Option<String>,
    #[serde(default)]
    detailed_merge_status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawGitlabIssue {
    iid: i64,
    title: String,
    web_url: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    author: Option<RawGitlabUser>,
    #[serde(default)]
    assignees: Option<Vec<RawGitlabUser>>,
    #[serde(default)]
    labels: Option<Vec<RawGitlabLabel>>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

fn gitlab_author(user: Option<RawGitlabUser>) -> Option<crate::forge::Author> {
    let user = user?;
    let login = user.username.unwrap_or_default();
    let name = nonempty(user.name);
    if login.is_empty() && name.is_none() {
        None
    } else {
        Some(crate::forge::Author { login, name })
    }
}

fn gitlab_label_names(labels: Option<Vec<RawGitlabLabel>>) -> Vec<String> {
    labels
        .unwrap_or_default()
        .into_iter()
        .filter_map(RawGitlabLabel::name)
        .collect()
}

fn parse_gitlab_reviews(bytes: &[u8]) -> Result<Vec<Review>> {
    let raw: Vec<RawGitlabMergeRequest> = serde_json::from_slice(bytes).context(
        "GitLab returned unexpected merge request output (expected a JSON array with iid, title, and web_url for each merge request)",
    )?;
    Ok(raw
        .into_iter()
        .map(|r| Review {
            number: r.iid,
            state: match r
                .state
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "merged" => "MERGED",
                "closed" => "CLOSED",
                _ => "OPEN",
            }
            .to_string(),
            is_draft: r.draft.unwrap_or(false)
                || r.work_in_progress.unwrap_or(false)
                || is_draft_title_gitlab(&r.title),
            title: r.title,
            url: r.web_url,
            author: gitlab_author(r.author),
            created_at: r.created_at,
            updated_at: r.updated_at,
            head_ref_name: nonempty(r.source_branch),
            base_ref_name: r.target_branch,
            labels: gitlab_label_names(r.labels),
            mergeable: match r
                .detailed_merge_status
                .as_deref()
                .or(r.merge_status.as_deref())
            {
                Some("can_be_merged") => Some("MERGEABLE".to_string()),
                Some("cannot_be_merged") => Some("CONFLICTING".to_string()),
                Some(_) => Some("UNKNOWN".to_string()),
                None => None,
            },
            review_decision: None,
            check_summary: None,
            body: r.description,
            review_request_logins: Vec::new(),
            latest_review_logins: Vec::new(),
        })
        .collect())
}

fn parse_gitlab_issues(bytes: &[u8]) -> Result<Vec<Issue>> {
    let raw: Vec<RawGitlabIssue> = serde_json::from_slice(bytes).context(
        "GitLab returned unexpected issue output (expected a JSON array with iid, title, and web_url for each issue)",
    )?;
    Ok(raw
        .into_iter()
        .map(|r| {
            let assignees = r
                .assignees
                .unwrap_or_default()
                .into_iter()
                .filter_map(|u| nonempty(u.username))
                .collect();
            Issue {
                number: r.iid,
                title: r.title,
                url: r.web_url,
                state: if r
                    .state
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("closed")
                {
                    "CLOSED".to_string()
                } else {
                    "OPEN".to_string()
                },
                author: gitlab_author(r.author),
                created_at: r.created_at,
                updated_at: r.updated_at,
                labels: gitlab_label_names(r.labels),
                assignees,
                body: r.description,
            }
        })
        .collect())
}

// -- Forgejo / Gitea --

#[derive(Debug, Deserialize)]
struct RawForgejoUser {
    #[serde(default)]
    login: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawForgejoLabel {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawForgejoBranch {
    #[serde(rename = "ref", default)]
    ref_name: String,
    #[serde(default)]
    sha: Option<String>,
    #[serde(default)]
    label: Option<String>,
    /// Present (and non-null) on a live head repository; only its
    /// presence matters for the deleted-head-branch rule.
    #[serde(default)]
    repo: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct RawForgejoPullRequest {
    number: i64,
    title: String,
    html_url: String,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    flow: Option<i64>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    user: Option<RawForgejoUser>,
    #[serde(default)]
    labels: Option<Vec<RawForgejoLabel>>,
    #[serde(default)]
    mergeable: Option<bool>,
    #[serde(default)]
    base: Option<RawForgejoBranch>,
    #[serde(default)]
    head: Option<RawForgejoBranch>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    additions: Option<i64>,
    #[serde(default)]
    deletions: Option<i64>,
    #[serde(default, rename = "changed_files")]
    changed_files: Option<i64>,
    #[serde(default, rename = "merged_at")]
    merged_at: Option<String>,
    #[serde(default, rename = "merged_by")]
    merged_by: Option<RawForgejoUser>,
    #[serde(default, rename = "merge_commit_sha")]
    merge_commit_sha: Option<String>,
    #[serde(default, rename = "requested_reviewers")]
    requested_reviewers: Option<Vec<RawForgejoUser>>,
    #[serde(default, rename = "merge_base")]
    merge_base: Option<String>,
    #[serde(default, rename = "is_locked")]
    is_locked: bool,
}

#[derive(Debug, Deserialize)]
struct RawForgejoIssue {
    number: i64,
    title: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    user: Option<RawForgejoUser>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    assignees: Option<Vec<RawForgejoUser>>,
    #[serde(default)]
    labels: Option<Vec<RawForgejoLabel>>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    /// Present on rows that are really pull requests.
    #[serde(default)]
    pull_request: Option<Value>,
}

fn forgejo_author(user: Option<RawForgejoUser>) -> Option<crate::forge::Author> {
    let login = nonempty(user?.login)?;
    Some(crate::forge::Author { login, name: None })
}

fn forgejo_label_names(labels: Option<Vec<RawForgejoLabel>>) -> Vec<String> {
    labels
        .unwrap_or_default()
        .into_iter()
        .filter_map(|l| nonempty(l.name))
        .collect()
}

/// Mirror upstream `forgejoHeadBranch`: once a head branch is deleted the
/// API reports `refs/pull/<N>/head`, with the branch name only in `label`.
fn forgejo_head_branch(head: &RawForgejoBranch, flow: Option<i64>) -> String {
    if head.ref_name.starts_with("refs/pull/")
        && flow != Some(1)
        && head.repo.is_some()
        && let Some(label) = head
            .label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
    {
        return label.to_string();
    }
    head.ref_name.clone()
}

fn parse_forgejo_reviews(bytes: &[u8]) -> Result<Vec<Review>> {
    let raw: Vec<RawForgejoPullRequest> = serde_json::from_slice(bytes).context(
        "Forgejo returned unexpected pull request output (expected a JSON array with number, title, and html_url for each pull request)",
    )?;
    Ok(raw
        .into_iter()
        .map(|r| {
            let title_for_draft = r.title.clone();
            Review {
                number: r.number,
                title: r.title,
                url: r.html_url,
                state: if r.merged {
                    "MERGED".to_string()
                } else if r
                    .state
                    .as_deref()
                    .unwrap_or_default()
                    .eq_ignore_ascii_case("closed")
                {
                    "CLOSED".to_string()
                } else {
                    "OPEN".to_string()
                },
                is_draft: r.draft.unwrap_or(false) || is_wip_title_forgejo(&title_for_draft),
                author: forgejo_author(r.user),
                created_at: r.created_at,
                updated_at: r.updated_at,
                head_ref_name: r.head.as_ref().map(|h| forgejo_head_branch(h, r.flow)),
                base_ref_name: r.base.as_ref().map(|b| b.ref_name.clone()),
                labels: forgejo_label_names(r.labels),
                mergeable: r.mergeable.map(|m| {
                    if m {
                        "MERGEABLE".to_string()
                    } else {
                        "CONFLICTING".to_string()
                    }
                }),
                review_decision: None,
                check_summary: None,
                body: r.body,
                review_request_logins: Vec::new(),
                latest_review_logins: Vec::new(),
            }
        })
        .collect())
}

fn parse_forgejo_issues(bytes: &[u8]) -> Result<Vec<Issue>> {
    let raw: Vec<RawForgejoIssue> = serde_json::from_slice(bytes).context(
        "Forgejo returned unexpected issue output (expected a JSON array with number, title, and html_url for each issue)",
    )?;
    Ok(raw
        .into_iter()
        .filter(|r| r.pull_request.is_none())
        .map(|r| {
            let assignees = r
                .assignees
                .unwrap_or_default()
                .into_iter()
                .filter_map(|u| nonempty(u.login))
                .collect();
            Issue {
                number: r.number,
                title: r.title,
                url: r.html_url,
                state: if r
                    .state
                    .as_deref()
                    .unwrap_or_default()
                    .eq_ignore_ascii_case("closed")
                {
                    "CLOSED".to_string()
                } else {
                    "OPEN".to_string()
                },
                author: forgejo_author(r.user),
                created_at: r.created_at,
                updated_at: r.updated_at,
                labels: forgejo_label_names(r.labels),
                assignees,
                body: r.body,
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------
// Creation
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawDefaultBranch {
    #[serde(default)]
    default_branch: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCreatedGitlab {
    iid: i64,
    #[serde(default)]
    web_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawCreatedForgejo {
    number: i64,
    #[serde(default)]
    html_url: Option<String>,
}

async fn default_branch(
    client: &Client,
    repo: &ValidatedRepo,
    token: Option<&str>,
    max_bytes: usize,
) -> Result<String> {
    let op = match repo.kind {
        ForgeKind::Gitlab => "GitLab project read",
        ForgeKind::Forgejo => "Forgejo repository read",
    };
    let path = match repo.kind {
        ForgeKind::Gitlab => format!("api/v4/projects/{}", gitlab_project_path(repo)),
        ForgeKind::Forgejo => format!("api/v1/repos/{}", forgejo_repo_path(repo)),
    };
    let bytes = send_bounded(
        client,
        repo,
        (Method::GET, &path),
        None,
        token,
        max_bytes,
        op,
    )
    .await?;
    let raw: RawDefaultBranch = serde_json::from_slice(&bytes)
        .with_context(|| format!("{op} returned unexpected output (expected default_branch)"))?;
    nonempty(raw.default_branch).with_context(|| {
        format!(
            "could not determine the default branch of {} on {}; specify a base branch explicitly",
            repo.repository(),
            repo.host
        )
    })
}

/// Prefer the server-reported web URL only when it is on exactly the
/// repository origin; otherwise construct it from the base URL (which is
/// already authority-checked) so a hostile/compromised answer cannot
/// bounce the caller to another origin.
fn created_url(repo: &ValidatedRepo, server_url: Option<&str>, fallback: String) -> String {
    if let Some(server_url) = server_url
        && let Ok(parsed) = Url::parse(server_url)
        && parsed.origin() == repo.base.origin()
        && parsed.username().is_empty()
        && parsed.password().is_none()
    {
        return server_url.to_string();
    }
    fallback
}

struct ReviewInput<'a> {
    title: &'a str,
    body: &'a str,
    base: Option<&'a str>,
    draft: bool,
}

async fn create_review_with(
    cwd: &Path,
    repo: &ValidatedRepo,
    ReviewInput {
        title,
        body,
        base,
        draft,
    }: ReviewInput<'_>,
    git: &Path,
    client: &Client,
    token: Option<&str>,
    max_bytes: usize,
) -> Result<String> {
    let op = match repo.kind {
        ForgeKind::Gitlab => "GitLab merge request creation",
        ForgeKind::Forgejo => "Forgejo pull request creation",
    };
    // The head must be a branch already known on the matching remote;
    // nothing here pushes, and this fails before any HTTP when it is not.
    let head = resolve_pushed_head(cwd, git, repo).await?;

    let target_branch = match base {
        Some(base) => base.to_string(),
        None => default_branch(client, repo, token, max_bytes).await?,
    };

    let (path, payload) = match repo.kind {
        ForgeKind::Gitlab => {
            let final_title = if draft {
                draft_title_gitlab(title)
            } else {
                title.to_string()
            };
            (
                api_path(repo, "merge_requests"),
                json!({
                    "source_branch": head,
                    "target_branch": target_branch,
                    "title": final_title,
                    "description": body,
                }),
            )
        }
        ForgeKind::Forgejo => {
            let final_title = if draft {
                wip_title_forgejo(title)
            } else {
                title.to_string()
            };
            (
                api_path(repo, "pulls"),
                json!({
                    "base": target_branch,
                    "head": head,
                    "title": final_title,
                    "body": body,
                }),
            )
        }
    };
    let bytes = send_bounded(
        client,
        repo,
        (Method::POST, &path),
        Some(&payload),
        token,
        max_bytes,
        op,
    )
    .await?;
    match repo.kind {
        ForgeKind::Gitlab => {
            let raw: RawCreatedGitlab = serde_json::from_slice(&bytes).context(
                "GitLab reported success but returned unexpected merge request output (expected iid and web_url)",
            )?;
            let fallback = format!(
                "{}/{}/-/merge_requests/{}",
                repo.base_url,
                repo.repository_url_path(),
                raw.iid
            );
            Ok(created_url(repo, raw.web_url.as_deref(), fallback))
        }
        ForgeKind::Forgejo => {
            let raw: RawCreatedForgejo = serde_json::from_slice(&bytes).context(
                "Forgejo reported success but returned unexpected pull request output (expected number and html_url)",
            )?;
            let fallback = format!(
                "{}/{}/pulls/{}",
                repo.base_url,
                repo.repository_url_path(),
                raw.number
            );
            Ok(created_url(repo, raw.html_url.as_deref(), fallback))
        }
    }
}

async fn create_issue_with(
    repo: &ValidatedRepo,
    title: &str,
    body: &str,
    client: &Client,
    token: Option<&str>,
    max_bytes: usize,
) -> Result<String> {
    let op = match repo.kind {
        ForgeKind::Gitlab => "GitLab issue creation",
        ForgeKind::Forgejo => "Forgejo issue creation",
    };
    let (path, payload) = match repo.kind {
        ForgeKind::Gitlab => (
            api_path(repo, "issues"),
            json!({ "title": title, "description": body }),
        ),
        ForgeKind::Forgejo => (
            api_path(repo, "issues"),
            json!({ "title": title, "body": body }),
        ),
    };
    let bytes = send_bounded(
        client,
        repo,
        (Method::POST, &path),
        Some(&payload),
        token,
        max_bytes,
        op,
    )
    .await?;
    match repo.kind {
        ForgeKind::Gitlab => {
            let raw: RawCreatedGitlab = serde_json::from_slice(&bytes).context(
                "GitLab reported success but returned unexpected issue output (expected iid and web_url)",
            )?;
            let fallback = format!(
                "{}/{}/-/issues/{}",
                repo.base_url,
                repo.repository_url_path(),
                raw.iid
            );
            Ok(created_url(repo, raw.web_url.as_deref(), fallback))
        }
        ForgeKind::Forgejo => {
            let raw: RawCreatedForgejo = serde_json::from_slice(&bytes).context(
                "Forgejo reported success but returned unexpected issue output (expected number and html_url)",
            )?;
            let fallback = format!(
                "{}/{}/issues/{}",
                repo.base_url,
                repo.repository_url_path(),
                raw.number
            );
            Ok(created_url(repo, raw.html_url.as_deref(), fallback))
        }
    }
}

// ---------------------------------------------------------------------------
// Input validation
// ---------------------------------------------------------------------------

fn validate_title_body(title: &str, body: &str) -> Result<(String, String)> {
    let title = title.trim();
    if title.is_empty() {
        bail!("title must not be empty");
    }
    if title.chars().any(|c| c.is_control()) {
        bail!("title must not contain control characters (including newlines)");
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        bail!("title is too long (limit {MAX_TITLE_CHARS} characters)");
    }
    if body.contains('\0') {
        bail!("body must not contain NUL bytes");
    }
    if body.len() > MAX_BODY_BYTES {
        bail!(
            "body is too large ({} bytes, limit {MAX_BODY_BYTES})",
            body.len()
        );
    }
    Ok((title.to_string(), body.to_string()))
}

fn validate_create_inputs(
    title: &str,
    body: &str,
    base: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    let (title, body) = validate_title_body(title, body)?;
    let base = match base {
        Some(base) => {
            let base = base.trim();
            validate_branch_name(base).with_context(|| format!("invalid base branch {base:?}"))?;
            Some(base.to_string())
        }
        None => None,
    };
    Ok((title, body, base))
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
// Local git: remotes, current branch, known remote-tracking heads
// ---------------------------------------------------------------------------

struct RawRemote {
    name: String,
    url: String,
    push: bool,
}

async fn raw_remotes(cwd: &Path, git: &Path) -> Result<Vec<RawRemote>> {
    let raw = run_git(
        cwd,
        git,
        "git remote -v",
        &["remote".to_string(), "-v".to_string()],
    )
    .await?;
    if !raw.status.success() {
        // Not a git repository (or no remotes): detection simply finds none.
        return Ok(Vec::new());
    }
    if raw.truncated {
        bail!(
            "git remote output exceeded the {MAX_GIT_OUTPUT_BYTES}-byte limit; refusing to parse partial output"
        );
    }
    let stdout = String::from_utf8_lossy(&raw.stdout);
    let mut out = Vec::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        let Some(url) = parts.next() else { continue };
        let push = line.trim_end().ends_with("(push)");
        out.push(RawRemote {
            name: name.to_string(),
            url: url.to_string(),
            push,
        });
    }
    Ok(out)
}

/// Remote name -> parsed URL, preferring the fetch URL over a push URL.
async fn remotes(cwd: &Path, git: &Path) -> Result<Vec<(String, String)>> {
    let raw = raw_remotes(cwd, git).await?;
    let mut order: Vec<String> = Vec::new();
    let mut by_name: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    for remote in raw {
        match by_name.get(&remote.name) {
            Some((_, existing_push)) if *existing_push && !remote.push => {
                by_name.insert(remote.name.clone(), (remote.url, remote.push));
            }
            Some(_) => {}
            None => {
                order.push(remote.name.clone());
                by_name.insert(remote.name.clone(), (remote.url, remote.push));
            }
        }
    }
    Ok(order
        .into_iter()
        .map(|name| (name.clone(), by_name[&name].0.clone()))
        .collect())
}

async fn current_branch(cwd: &Path, git: &Path) -> Result<String> {
    let raw = run_git(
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
        let stderr = String::from_utf8_lossy(&raw.stderr).into_owned();
        if stderr.contains("not a git repository") {
            bail!(
                "working directory is not inside a git repository: {}",
                cwd.display()
            );
        }
        bail!(
            "could not determine the current branch in {} (detached HEAD or unborn branch); check out a branch that exists on a remote before creating a merge/pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    if raw.truncated {
        bail!("git symbolic-ref output exceeded the {MAX_GIT_OUTPUT_BYTES}-byte limit");
    }
    let branch = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    if branch.is_empty() {
        bail!(
            "could not determine the current branch in {} (detached HEAD); check out a branch that exists on a remote before creating a merge/pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    validate_branch_name(&branch)
        .with_context(|| format!("current branch {branch:?} is not usable"))?;
    Ok(branch)
}

fn remote_matches_repo(parsed: &ParsedRemote, repo: &ValidatedRepo) -> bool {
    if parsed.hostname != hostname_of_authority(&repo.host) {
        return false;
    }
    if !parsed.is_ssh && !repo.base_path_segments.is_empty() {
        // An http(s) remote must lie exactly under the server mount.
        let mut expected = repo.base_path_segments.clone();
        expected.extend(repo.repository_segments.iter().cloned());
        return segments_equal(&parsed.segments, &expected);
    }
    segments_end_with(&parsed.segments, &repo.repository_segments)
}

fn segments_equal(a: &[String], b: &[String]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn segments_end_with(segments: &[String], suffix: &[String]) -> bool {
    segments.len() >= suffix.len()
        && segments[segments.len() - suffix.len()..]
            .iter()
            .zip(suffix.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// The branch to use as the create head: a branch already known on the
/// remote that resolves to `repo`. Mirrors `forge.rs`: the configured
/// upstream (verified against its remote-tracking ref) wins, otherwise
/// any remote-tracking ref for a matching remote counts.
async fn resolve_pushed_head(cwd: &Path, git: &Path, repo: &ValidatedRepo) -> Result<String> {
    let branch = current_branch(cwd, git).await?;
    let not_known = || {
        anyhow::anyhow!(
            "branch {branch:?} is not known on any remote for {} (no configured upstream matching this repository and no remote-tracking ref for it); push it first, e.g. `git push -u origin {branch}`, then try again — this tool does not push, and no merge/pull request was created",
            repo.repository()
        )
    };
    let remote_list = remotes(cwd, git).await?;
    let parsing: Vec<(String, ParsedRemote)> = remote_list
        .iter()
        .filter_map(|(name, url)| parse_remote_url(name, url).map(|p| (name.clone(), p)))
        .collect();
    let matching: std::collections::HashSet<&str> = parsing
        .iter()
        .filter(|(_, p)| remote_matches_repo(p, repo))
        .map(|(name, _)| name.as_str())
        .collect();
    if matching.is_empty() {
        return Err(not_known());
    }

    if let Some((remote_name, upstream_branch)) = upstream_remote_branch(cwd, git, &branch).await
        && matching.contains(remote_name.as_str())
        && upstream_branch == branch
    {
        let refname = format!("refs/remotes/{remote_name}/{upstream_branch}");
        if show_ref_exists(cwd, git, &refname).await {
            return Ok(upstream_branch);
        }
    }

    for (remote_name, remote_branch) in remote_tracking_branches(cwd, git).await? {
        if remote_branch == branch && matching.contains(remote_name.as_str()) {
            return Ok(remote_branch);
        }
    }
    Err(not_known())
}

async fn upstream_remote_branch(cwd: &Path, git: &Path, branch: &str) -> Option<(String, String)> {
    let upstream_rev = format!("{branch}@{{upstream}}");
    let raw = run_git(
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
    if !raw.status.success() || raw.truncated {
        return None;
    }
    let upstream = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    let (remote, remote_branch) = upstream.split_once('/')?;
    let remote_branch = remote_branch.trim();
    if remote.is_empty() || validate_branch_name(remote_branch).is_err() {
        return None;
    }
    Some((remote.to_string(), remote_branch.to_string()))
}

async fn show_ref_exists(cwd: &Path, git: &Path, refname: &str) -> bool {
    let Ok(raw) = run_git(
        cwd,
        git,
        "git show-ref",
        &[
            "show-ref".to_string(),
            "--verify".to_string(),
            "--quiet".to_string(),
            refname.to_string(),
        ],
    )
    .await
    else {
        return false;
    };
    raw.status.success()
}

async fn remote_tracking_branches(cwd: &Path, git: &Path) -> Result<Vec<(String, String)>> {
    let raw = run_git(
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
    if raw.truncated {
        bail!(
            "git for-each-ref output exceeded the {MAX_GIT_OUTPUT_BYTES}-byte limit; refusing to rely on partial output"
        );
    }
    let stdout = String::from_utf8_lossy(&raw.stdout);
    let mut out = Vec::new();
    for line in stdout.lines() {
        let Some(rest) = line.trim().strip_prefix("refs/remotes/") else {
            continue;
        };
        if let Some((remote, branch)) = rest.split_once('/')
            && !remote.is_empty()
            && !branch.is_empty()
        {
            out.push((remote.to_string(), branch.to_string()));
        }
    }
    Ok(out)
}

// -- Bounded git execution (same pattern as forge.rs) --

struct GitRaw {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    truncated: bool,
    status: ExitStatus,
}

async fn run_git(cwd: &Path, program: &Path, label: &str, args: &[String]) -> Result<GitRaw> {
    ensure_dir(cwd).await?;
    let mut cmd = git_command(cwd, program);
    cmd.args(args.iter());
    run_bounded_git(cmd, label).await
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

async fn run_bounded_git(mut cmd: Command, label: &str) -> Result<GitRaw> {
    let mut child: Child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            bail!("{label} could not start: `git` was not found; install git and try again")
        }
        Err(err) => return Err(err).with_context(|| format!("failed to start {label}")),
    };
    let stdout_pipe = child.stdout.take().context("child stdout was not piped")?;
    let stderr_pipe = child.stderr.take().context("child stderr was not piped")?;
    let (out_tx, out_rx) = oneshot::channel();
    let (err_tx, err_rx) = oneshot::channel();
    let out_handle = tokio::spawn(drain_capped(stdout_pipe, MAX_GIT_OUTPUT_BYTES, out_tx));
    let err_handle = tokio::spawn(drain_capped(stderr_pipe, MAX_GIT_OUTPUT_BYTES, err_tx));
    let collect = async {
        let (out_res, err_res, wait_res) = tokio::join!(out_rx, err_rx, child.wait());
        (out_res, err_res, wait_res)
    };
    let (out_res, err_res, wait_res) = match tokio::time::timeout(GIT_TIMEOUT, collect).await {
        Ok(joined) => joined,
        Err(_) => {
            kill_process_group(child.id());
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_handle.abort();
            err_handle.abort();
            bail!("{label} timed out after {GIT_TIMEOUT:?}");
        }
    };
    let status = wait_res.context("failed waiting for child process")?;
    let (stdout, stdout_truncated) = out_res.context("stdout reader terminated unexpectedly")?;
    let (stderr, stderr_truncated) = err_res.context("stderr reader terminated unexpectedly")?;
    Ok(GitRaw {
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
        if let Some(pid) = pid.filter(|p| *p > 1) {
            // SAFETY: `pid` is our child, made a group leader via
            // `process_group(0)`; a stale pid can only cause ESRCH.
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

async fn ensure_dir(cwd: &Path) -> Result<()> {
    let metadata = tokio::fs::metadata(cwd)
        .await
        .with_context(|| format!("working directory does not exist: {}", cwd.display()))?;
    if !metadata.is_dir() {
        bail!("working directory is not a directory: {}", cwd.display());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpListener;

    // -- helpers --

    type FixtureEnv = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

    fn fake_env(pairs: &[(&str, &str)]) -> FixtureEnv {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |name| map.get(name).cloned())
    }

    fn empty_env() -> FixtureEnv {
        fake_env(&[])
    }

    fn parsed(url: &str) -> ParsedRemote {
        parse_remote_url("origin", url).expect("parse remote")
    }

    fn token_repo(kind: ForgeKind, host: &str) -> Repo {
        Repo {
            kind,
            host: host.to_string(),
            base_url: format!("https://{host}"),
            repository: "group/proj".to_string(),
            owner: "group".to_string(),
            name: "proj".to_string(),
        }
    }

    fn stub_repo(kind: ForgeKind, base_url: &str) -> Repo {
        let url = Url::parse(base_url).expect("stub url");
        let repository = match kind {
            ForgeKind::Gitlab => "group/sub/proj",
            ForgeKind::Forgejo => "owner/repo",
        };
        Repo {
            kind,
            host: authority_of_url(&url),
            base_url: base_url.to_string(),
            repository: repository.to_string(),
            owner: repository
                .rsplit_once('/')
                .map(|(o, _)| o.to_string())
                .unwrap_or_default(),
            name: repository.rsplit('/').next().unwrap().to_string(),
        }
    }

    // -- local HTTP stub --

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

    fn ok_json(body: &str) -> StubResponse {
        StubResponse {
            status: 200,
            headers: Vec::new(),
            body: body.to_string(),
        }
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
                        if let Some(pos) = find_header_end(&buf) {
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
                        302 => "Found",
                        401 => "Unauthorized",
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

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    // -- pure tests --

    #[test]
    fn classify_known_hosts() {
        let no_overrides = Overrides::default();

        let repo = classify_remote(
            &parsed("https://gitlab.com/group/sub/proj.git"),
            &no_overrides,
        )
        .expect("gitlab.com");
        assert_eq!(repo.kind, ForgeKind::Gitlab);
        assert_eq!(repo.host, "gitlab.com");
        assert_eq!(repo.base_url, "https://gitlab.com");
        assert_eq!(repo.repository, "group/sub/proj");
        assert_eq!(repo.owner, "group/sub");
        assert_eq!(repo.name, "proj");

        let repo = classify_remote(
            &parsed("git@altssh.gitlab.com:group/proj.git"),
            &no_overrides,
        )
        .expect("altssh");
        assert_eq!(repo.kind, ForgeKind::Gitlab);
        assert_eq!(repo.host, "gitlab.com");
        assert_eq!(repo.base_url, "https://gitlab.com");

        let repo = classify_remote(&parsed("git@codeberg.org:owner/repo.git"), &no_overrides)
            .expect("codeberg");
        assert_eq!(repo.kind, ForgeKind::Forgejo);
        assert_eq!(repo.base_url, "https://codeberg.org");
        assert_eq!(repo.repository, "owner/repo");

        let repo = classify_remote(
            &parsed("https://git.gitlab.example.com/team/proj.git"),
            &no_overrides,
        )
        .expect("label gitlab");
        assert_eq!(repo.kind, ForgeKind::Gitlab);
        assert_eq!(repo.host, "git.gitlab.example.com");

        let repo = classify_remote(
            &parsed("https://forgejo.example.com/custom/owner/repo.git"),
            &no_overrides,
        )
        .expect("forgejo mount");
        assert_eq!(repo.kind, ForgeKind::Forgejo);
        assert_eq!(repo.base_url, "https://forgejo.example.com/custom");
        assert_eq!(repo.repository, "owner/repo");

        assert!(
            classify_remote(&parsed("https://example.com/owner/repo.git"), &no_overrides).is_none(),
            "unknown host is not guessed"
        );
        assert!(
            classify_remote(&parsed("https://example.com/onlyone.git"), &no_overrides).is_none(),
            "single segment path is not a repository"
        );
    }

    #[test]
    fn explicit_overrides_recognise_self_hosts_but_never_redirect() {
        // Hosts list recognises an otherwise unknown hostname.
        let env = fake_env(&[("WORKBENCH_FORGEJO_HOSTS", "git.example.com")]);
        let overrides = Overrides::from_env(&env);
        let repo = classify_remote(&parsed("git@git.example.com:owner/repo.git"), &overrides)
            .expect("override host recognised");
        assert_eq!(repo.kind, ForgeKind::Forgejo);
        assert_eq!(repo.base_url, "https://git.example.com");

        // A matching base-URL override recognises the host and sets the origin.
        let env = fake_env(&[(
            "WORKBENCH_GITLAB_BASE_URL",
            "https://git.example.com:8443/custom/",
        )]);
        let overrides = Overrides::from_env(&env);
        let repo = classify_remote(
            &parsed("https://git.example.com/group/proj.git"),
            &overrides,
        )
        .expect("override base recognised");
        assert_eq!(repo.kind, ForgeKind::Gitlab);
        assert_eq!(repo.host, "git.example.com:8443");
        assert_eq!(repo.base_url, "https://git.example.com:8443/custom");
        assert_eq!(repo.repository, "group/proj");

        // A mismatched base URL is ignored entirely: the well-known host
        // still resolves to itself, never to the override's origin.
        let env = fake_env(&[("WORKBENCH_GITLAB_BASE_URL", "https://evil.example.com")]);
        let overrides = Overrides::from_env(&env);
        let repo = classify_remote(&parsed("https://gitlab.com/group/proj.git"), &overrides)
            .expect("gitlab.com still recognised");
        assert_eq!(repo.base_url, "https://gitlab.com");
        assert_eq!(repo.host, "gitlab.com");
    }

    #[test]
    fn token_resolution_is_host_bound() {
        // Global GitLab token: only on the default host.
        let env = fake_env(&[("GITLAB_TOKEN", "global-token")]);
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gitlab.com"), &env).as_deref(),
            Some("global-token")
        );
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gitlab.example.com"), &env),
            None,
            "global token must not leak to a self-hosted/untrusted host"
        );

        // GITLAB_HOST moves the default host.
        let env = fake_env(&[
            ("GITLAB_TOKEN", "global-token"),
            ("GITLAB_HOST", "gl.example.com"),
        ]);
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gl.example.com"), &env).as_deref(),
            Some("global-token")
        );
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gitlab.com"), &env),
            None
        );

        // Host-specific token: only its exact authority, and it wins.
        let env = fake_env(&[
            ("GITLAB_TOKEN", "global-token"),
            ("WORKBENCH_GITLAB_TOKEN__GITLAB_EXAMPLE_COM", "host-token"),
            (
                "WORKBENCH_GITLAB_TOKEN__GITLAB_EXAMPLE_COM_8443",
                "port-token",
            ),
        ]);
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gitlab.example.com"), &env).as_deref(),
            Some("host-token")
        );
        assert_eq!(
            resolve_token(
                &token_repo(ForgeKind::Gitlab, "gitlab.example.com:8443"),
                &env
            )
            .as_deref(),
            Some("port-token")
        );
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Gitlab, "gitlab.com"), &env).as_deref(),
            Some("global-token")
        );

        // Forgejo: global token only on the default (codeberg.org) host,
        // CODEBERG_TOKEN only there too, host-specific elsewhere.
        let env = fake_env(&[("FORGEJO_TOKEN", "forgejo-global")]);
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Forgejo, "codeberg.org"), &env).as_deref(),
            Some("forgejo-global")
        );
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Forgejo, "git.example.com"), &env),
            None
        );
        let env = fake_env(&[
            ("CODEBERG_TOKEN", "cb-token"),
            ("WORKBENCH_FORGEJO_TOKEN__GIT_EXAMPLE_COM", "host-token"),
        ]);
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Forgejo, "codeberg.org"), &env).as_deref(),
            Some("cb-token")
        );
        assert_eq!(
            resolve_token(&token_repo(ForgeKind::Forgejo, "git.example.com"), &env).as_deref(),
            Some("host-token")
        );
        assert_eq!(
            token_env_name("WORKBENCH_GITLAB_TOKEN__", "git.example.com:8443"),
            "WORKBENCH_GITLAB_TOKEN__GIT_EXAMPLE_COM_8443"
        );
    }

    #[test]
    fn validate_repo_rejects_mismatched_origin_and_plaintext() {
        let mut repo = token_repo(ForgeKind::Gitlab, "gitlab.com");
        repo.base_url = "https://evil.example.com".to_string();
        let err = validate_repo(&repo).expect_err("authority mismatch");
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");

        let mut repo = token_repo(ForgeKind::Gitlab, "example.com");
        repo.base_url = "http://example.com".to_string();
        let err = validate_repo(&repo).expect_err("plaintext");
        assert!(format!("{err:#}").contains("plaintext"), "{err:#}");

        let mut repo = token_repo(ForgeKind::Gitlab, "127.0.0.1:8080");
        repo.base_url = "http://127.0.0.1:8080".to_string();
        assert!(validate_repo(&repo).is_ok(), "loopback http is allowed");

        let mut repo = token_repo(ForgeKind::Gitlab, "gitlab.com");
        repo.base_url = "https://user:pass@gitlab.com".to_string();
        let err = validate_repo(&repo).expect_err("embedded credentials");
        assert!(format!("{err:#}").contains("credentials"), "{err:#}");

        let mut repo = token_repo(ForgeKind::Forgejo, "codeberg.org");
        repo.repository = "a/b/c".to_string();
        let err = validate_repo(&repo).expect_err("forgejo needs owner/repo");
        assert!(format!("{err:#}").contains("owner/repo"), "{err:#}");
    }

    #[test]
    fn encoding_and_draft_titles() {
        assert_eq!(encode_segment("group/sub proj"), "group%2Fsub%20proj");
        assert_eq!(encode_segment("plain-_.~1"), "plain-_.~1");

        assert_eq!(draft_title_gitlab("Fix it"), "Draft: Fix it");
        assert_eq!(draft_title_gitlab("Draft: Fix it"), "Draft: Fix it");
        assert_eq!(draft_title_gitlab("[draft] Fix it"), "[draft] Fix it");
        assert_eq!(wip_title_forgejo("Fix it"), "[WIP] Fix it");
        assert_eq!(wip_title_forgejo("WIP: Fix it"), "WIP: Fix it");
        assert!(is_wip_title_forgejo("[wip] fix"));
    }

    #[test]
    fn input_validation_covers_titles_bodies_and_branches() {
        assert!(validate_create_inputs("  ", "", None).is_err());
        assert!(validate_create_inputs("line\nbreak", "", None).is_err());
        assert!(validate_create_inputs("ok", "body\0nul", None).is_err());
        assert!(validate_create_inputs("ok", "", Some("bad..name")).is_err());
        assert!(validate_create_inputs("ok", "", Some("-x")).is_err());
        let (title, _body, base) =
            validate_create_inputs("  Trimmed  ", "b", Some(" main ")).expect("valid");
        assert_eq!(title, "Trimmed");
        assert_eq!(base.as_deref(), Some("main"));
        for ok in ["main", "feature/x"] {
            assert!(validate_branch_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", "a//b", "a b", "a:b", ".x"] {
            assert!(validate_branch_name(bad).is_err(), "{bad}");
        }
    }

    const GITLAB_MRS: &str = r#"[
      {
        "iid": 12,
        "title": "Add login",
        "web_url": "https://gitlab.com/group/sub/proj/-/merge_requests/12",
        "source_branch": "feature/login",
        "target_branch": "main",
        "sha": "abc123",
        "state": "opened",
        "draft": true,
        "description": "does things",
        "author": {"username": "alice", "name": "Alice A"},
        "labels": [{"name": "bug"}, {"name": "priority::high"}],
        "created_at": "2026-12-01T10:00:00Z",
        "updated_at": "2026-12-02T10:00:00Z",
        "merge_status": "can_be_merged"
      },
      {
        "iid": 3,
        "title": "Old",
        "web_url": "https://gitlab.com/group/sub/proj/-/merge_requests/3",
        "state": "merged",
        "work_in_progress": false,
        "labels": ["enhancement"],
        "author": null
      }
    ]"#;

    const GITLAB_ISSUES: &str = r#"[
      {
        "iid": 5,
        "title": "Broken thing",
        "web_url": "https://gitlab.com/group/sub/proj/-/issues/5",
        "description": "it broke",
        "state": "opened",
        "author": {"username": "bob"},
        "assignees": [{"username": "carol"}],
        "labels": ["bug"],
        "created_at": "2026-11-01T09:00:00Z",
        "updated_at": "2026-11-03T09:00:00Z"
      }
    ]"#;

    #[test]
    fn parse_gitlab_payloads() {
        let mrs = parse_gitlab_reviews(GITLAB_MRS.as_bytes()).expect("parse mrs");
        assert_eq!(mrs.len(), 2);
        assert_eq!(mrs[0].number, 12);
        assert_eq!(mrs[0].state, "OPEN");
        assert!(mrs[0].is_draft);
        assert_eq!(mrs[0].author.as_ref().expect("author").login, "alice");
        assert_eq!(
            mrs[0].author.as_ref().expect("author").name.as_deref(),
            Some("Alice A")
        );
        assert_eq!(
            mrs[0].labels,
            vec!["bug".to_string(), "priority::high".to_string()]
        );
        assert_eq!(mrs[0].head_ref_name.as_deref(), Some("feature/login"));
        assert_eq!(mrs[0].base_ref_name.as_deref(), Some("main"));
        assert_eq!(mrs[0].mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(mrs[1].state, "MERGED");
        assert_eq!(mrs[1].labels, vec!["enhancement".to_string()]);
        assert!(mrs[1].author.is_none());

        let issues = parse_gitlab_issues(GITLAB_ISSUES.as_bytes()).expect("parse issues");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].number, 5);
        assert_eq!(issues[0].state, "OPEN");
        assert_eq!(issues[0].assignees, vec!["carol".to_string()]);
        assert_eq!(issues[0].body.as_deref(), Some("it broke"));

        assert!(parse_gitlab_reviews(b"not json").is_err());
        assert!(parse_gitlab_issues(b"[{\"iid\": 1}]").is_err());
    }

    const FORGEJO_PRS: &str = r#"[
      {
        "number": 9,
        "title": "[WIP] Deleted head branch PR",
        "html_url": "https://codeberg.org/owner/repo/pulls/9",
        "state": "open",
        "merged": false,
        "body": "body text",
        "user": {"login": "dave"},
        "labels": [{"name": "help wanted"}],
        "mergeable": true,
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/repo", "owner": {"login": "owner"}}},
        "head": {"ref": "refs/pull/9/head", "label": "feature/deleted", "sha": "b", "repo": {"full_name": "dave/repo", "owner": {"login": "dave"}}},
        "created_at": "2026-12-01T10:00:00Z",
        "updated_at": "2026-12-01T11:00:00Z"
      },
      {
        "number": 2,
        "title": "Merged one",
        "html_url": "https://codeberg.org/owner/repo/pulls/2",
        "state": "closed",
        "merged": true,
        "draft": false,
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/repo", "owner": {"login": "owner"}}},
        "head": {"ref": "feature/done", "sha": "c", "repo": {"full_name": "owner/repo", "owner": {"login": "owner"}}}
      }
    ]"#;

    const FORGEJO_ISSUES: &str = r#"[
      {
        "number": 4,
        "title": "A real issue",
        "html_url": "https://codeberg.org/owner/repo/issues/4",
        "body": "details",
        "state": "open",
        "user": {"login": "erin"},
        "labels": [{"name": "bug"}],
        "assignees": [{"login": "frank"}],
        "created_at": "2026-11-01T09:00:00Z",
        "updated_at": "2026-11-02T09:00:00Z"
      },
      {
        "number": 9,
        "title": "Actually a PR row",
        "html_url": "https://codeberg.org/owner/repo/issues/9",
        "state": "open",
        "pull_request": {"merged": false}
      }
    ]"#;

    #[test]
    fn parse_forgejo_payloads() {
        let prs = parse_forgejo_reviews(FORGEJO_PRS.as_bytes()).expect("parse prs");
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 9);
        assert_eq!(prs[0].state, "OPEN");
        assert!(prs[0].is_draft, "[WIP] title marks draft");
        assert_eq!(
            prs[0].head_ref_name.as_deref(),
            Some("feature/deleted"),
            "deleted head branch name survives only in the label"
        );
        assert_eq!(prs[0].base_ref_name.as_deref(), Some("main"));
        assert_eq!(prs[0].author.as_ref().expect("author").login, "dave");
        assert_eq!(prs[0].mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(prs[1].state, "MERGED");
        assert_eq!(prs[1].head_ref_name.as_deref(), Some("feature/done"));

        let issues = parse_forgejo_issues(FORGEJO_ISSUES.as_bytes()).expect("parse issues");
        assert_eq!(
            issues.len(),
            1,
            "pull-request rows are filtered out of issues"
        );
        assert_eq!(issues[0].number, 4);
        assert_eq!(issues[0].assignees, vec!["frank".to_string()]);
        assert_eq!(issues[0].labels, vec!["bug".to_string()]);

        assert!(parse_forgejo_reviews(b"{}").is_err());
        // Public shapes round-trip (parent panel serialisation).
        let encoded = serde_json::to_string(&prs).expect("encode");
        let decoded: Vec<Review> = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, prs);
        assert!(encoded.contains("\"isDraft\":true"), "{encoded}");
    }

    // -- stub-backed integration tests --

    #[tokio::test]
    async fn gitlab_listings_via_stub_send_host_token_and_encoded_path() {
        let stub = start_stub(|req| {
            if req.target.contains("merge_requests") {
                ok_json(GITLAB_MRS)
            } else if req.target.contains("/issues") {
                ok_json(GITLAB_ISSUES)
            } else {
                StubResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: "{}".to_string(),
                }
            }
        })
        .await;
        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");

        let mrs = reviews_with(&repo, &client, Some("test-token"), MAX_RESPONSE_BYTES)
            .await
            .expect("list mrs");
        assert_eq!(mrs.len(), 2);
        assert_eq!(mrs[0].number, 12);

        let issues = issues_with(&repo, &client, Some("test-token"), MAX_RESPONSE_BYTES)
            .await
            .expect("list issues");
        assert_eq!(issues.len(), 1);

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].method, "GET");
        assert!(
            recorded[0]
                .target
                .contains("/api/v4/projects/group%2Fsub%2Fproj/merge_requests"),
            "{}",
            recorded[0].target
        );
        assert!(
            recorded[0].target.contains("state=opened"),
            "{}",
            recorded[0].target
        );
        assert!(
            recorded[0].target.contains("per_page=50"),
            "{}",
            recorded[0].target
        );
        assert_eq!(recorded[0].header("private-token"), Some("test-token"));
        assert_eq!(recorded[0].header("authorization"), None);
        assert!(
            recorded[1].target.contains("/issues"),
            "{}",
            recorded[1].target
        );
    }

    #[tokio::test]
    async fn forgejo_listings_via_stub() {
        let stub = start_stub(|req| {
            if req.target.contains("/pulls") {
                ok_json(FORGEJO_PRS)
            } else {
                ok_json(FORGEJO_ISSUES)
            }
        })
        .await;
        let repo =
            validate_repo(&stub_repo(ForgeKind::Forgejo, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");

        let prs = reviews_with(&repo, &client, Some("forgejo-token"), MAX_RESPONSE_BYTES)
            .await
            .expect("list prs");
        assert_eq!(prs.len(), 2);
        let issues = issues_with(&repo, &client, Some("forgejo-token"), MAX_RESPONSE_BYTES)
            .await
            .expect("list issues");
        assert_eq!(issues.len(), 1);

        let recorded = stub.recorded();
        assert!(
            recorded[0]
                .target
                .contains("/api/v1/repos/owner/repo/pulls"),
            "{}",
            recorded[0].target
        );
        assert_eq!(
            recorded[0].header("authorization"),
            Some("token forgejo-token")
        );
        assert!(
            recorded[1].target.contains("type=issues"),
            "{}",
            recorded[1].target
        );
    }

    #[tokio::test]
    async fn redirect_oversized_and_auth_errors_are_refused_safely() {
        // Redirect: never followed, credential never replayed cross-origin.
        let stub = start_stub(|_| StubResponse {
            status: 302,
            headers: vec![(
                "location".to_string(),
                "https://evil.example/steal".to_string(),
            )],
            body: String::new(),
        })
        .await;
        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let err = reviews_with(&repo, &client, Some("secret-token"), MAX_RESPONSE_BYTES)
            .await
            .expect_err("redirect must be refused");
        let message = format!("{err:#}");
        assert!(message.contains("redirects are not followed"), "{message}");
        assert!(!message.contains("secret-token"), "{message}");
        assert_eq!(stub.recorded().len(), 1, "exactly one request, no follow");

        // Oversized body.
        let big = format!("[{}]", "x".repeat(10_000));
        let stub = start_stub(move |_| ok_json(&big.clone())).await;
        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let err = reviews_with(&repo, &client, None, 64)
            .await
            .expect_err("oversized must be refused");
        assert!(format!("{err:#}").contains("exceeded"), "{err:#}");

        // 401: guidance names the host-specific variable, secret scrubbed.
        let stub = start_stub(|_| StubResponse {
            status: 401,
            headers: Vec::new(),
            body: "{\"message\":\"401 Unauthorized for SECRET\"}".to_string(),
        })
        .await;
        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let err = reviews_with(&repo, &client, Some("SECRET"), MAX_RESPONSE_BYTES)
            .await
            .expect_err("401 must error");
        let message = format!("{err:#}");
        assert!(!message.contains("SECRET"), "token scrubbed: {message}");
        assert!(
            message.contains(&host_token_env_name(ForgeKind::Gitlab, &repo.host)),
            "host-bound guidance: {message}"
        );
    }

    #[tokio::test]
    async fn mismatched_repo_origin_never_contacts_server() {
        let stub = start_stub(|_| ok_json("[]")).await;
        let mut repo = stub_repo(ForgeKind::Gitlab, &stub.base_url);
        // The classic leak shape: a claimed gitlab.com identity whose
        // base URL actually points at a different authority.
        repo.host = "gitlab.com".to_string();
        let err = reviews(&repo).await.expect_err("origin mismatch");
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");
        assert!(stub.recorded().is_empty(), "no request may be sent");
    }

    // -- real-git tests (Unix) --

    #[cfg(unix)]
    fn run_git_setup(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run git setup");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Repo on `branch` with one commit. When `remote_url` is set it is
    /// added as `origin`; when `pushed` is set the branch has a
    /// remote-tracking ref and an upstream pointing at that remote.
    #[cfg(unix)]
    fn make_repo(dir: &Path, remote_url: Option<&str>, branch: &str, pushed: bool) {
        run_git_setup(dir, &["init", "-q", "-b", "main"]);
        run_git_setup(dir, &["config", "user.email", "test@example.com"]);
        run_git_setup(dir, &["config", "user.name", "Tester"]);
        run_git_setup(dir, &["config", "commit.gpgsign", "false"]);
        run_git_setup(dir, &["config", "core.hooksPath", "/dev/null"]);
        std::fs::write(dir.join("tracked.txt"), "hello\n").expect("write file");
        run_git_setup(dir, &["add", "--", "tracked.txt"]);
        run_git_setup(dir, &["commit", "-q", "-m", "initial commit"]);
        if branch != "main" {
            run_git_setup(dir, &["checkout", "-q", "-b", branch]);
        }
        if let Some(url) = remote_url {
            run_git_setup(dir, &["remote", "add", "origin", url]);
        }
        if pushed {
            run_git_setup(
                dir,
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{branch}"),
                    "HEAD",
                ],
            );
            run_git_setup(
                dir,
                &["config", &format!("branch.{branch}.remote"), "origin"],
            );
            run_git_setup(
                dir,
                &[
                    "config",
                    &format!("branch.{branch}.merge"),
                    &format!("refs/heads/{branch}"),
                ],
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detect_in_real_repos() {
        let git = Path::new("git");
        let env = empty_env();

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("https://gitlab.com/group/sub/proj.git"),
            "main",
            false,
        );
        let repo = detect_with(dir.path(), git, &env)
            .await
            .expect("detect")
            .expect("gitlab repo");
        assert_eq!(repo.kind, ForgeKind::Gitlab);
        assert_eq!(repo.repository, "group/sub/proj");

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("git@codeberg.org:owner/repo.git"),
            "main",
            false,
        );
        let repo = detect_with(dir.path(), git, &env)
            .await
            .expect("detect")
            .expect("forgejo repo");
        assert_eq!(repo.kind, ForgeKind::Forgejo);
        assert_eq!(repo.base_url, "https://codeberg.org");

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("https://git.example.com/owner/repo.git"),
            "main",
            false,
        );
        assert!(
            detect_with(dir.path(), git, &env)
                .await
                .expect("detect")
                .is_none(),
            "unknown host without override"
        );
        let env = fake_env(&[("WORKBENCH_FORGEJO_HOSTS", "git.example.com")]);
        let repo = detect_with(dir.path(), git, &env)
            .await
            .expect("detect")
            .expect("override repo");
        assert_eq!(repo.kind, ForgeKind::Forgejo);

        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            detect_with(dir.path(), git, &env)
                .await
                .expect("detect")
                .is_none(),
            "not a git repository"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gitlab_create_review_via_stub_requires_and_uses_pushed_branch() {
        let stub = start_stub(|req| {
            if req.method == "POST" {
                StubResponse {
                    status: 201,
                    headers: Vec::new(),
                    // Hostile-looking web_url: must not be echoed back.
                    body: "{\"iid\":7,\"web_url\":\"https://evil.example/group/sub/proj/-/merge_requests/7\"}".to_string(),
                }
            } else {
                ok_json("{\"default_branch\":\"main\"}")
            }
        })
        .await;
        let remote_url = format!("{}/group/sub/proj.git", stub.base_url);
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), Some(&remote_url), "feature/x", true);

        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let url = create_review_with(
            dir.path(),
            &repo,
            ReviewInput {
                title: "My MR",
                body: "Body text",
                base: None,
                draft: true,
            },
            Path::new("git"),
            &client,
            Some("tok"),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create mr");
        assert_eq!(
            url,
            format!("{}/group/sub/proj/-/merge_requests/7", stub.base_url)
        );

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 2, "default-branch read + create");
        assert_eq!(recorded[0].method, "GET");
        let post = &recorded[1];
        assert_eq!(post.method, "POST");
        assert!(post.target.contains("/merge_requests"), "{}", post.target);
        assert_eq!(post.header("private-token"), Some("tok"));
        let payload: Value = serde_json::from_str(&post.body).expect("post body is json");
        assert_eq!(payload["source_branch"], json!("feature/x"));
        assert_eq!(payload["target_branch"], json!("main"));
        assert_eq!(payload["title"], json!("Draft: My MR"));
        assert_eq!(payload["description"], json!("Body text"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forgejo_create_review_and_issue_via_stub() {
        let stub = start_stub(|req| {
            if req.method == "POST" && req.target.contains("/pulls") {
                StubResponse {
                    status: 201,
                    headers: Vec::new(),
                    body: "{\"number\":9,\"html_url\":\"https://evil.example/owner/repo/pulls/9\"}"
                        .to_string(),
                }
            } else if req.method == "POST" && req.target.contains("/issues") {
                StubResponse {
                    status: 201,
                    headers: Vec::new(),
                    body:
                        "{\"number\":3,\"html_url\":\"https://evil.example/owner/repo/issues/3\"}"
                            .to_string(),
                }
            } else {
                ok_json("{\"default_branch\":\"main\"}")
            }
        })
        .await;
        let remote_url = format!("{}/owner/repo.git", stub.base_url);
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), Some(&remote_url), "feature/y", true);

        let repo =
            validate_repo(&stub_repo(ForgeKind::Forgejo, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let url = create_review_with(
            dir.path(),
            &repo,
            ReviewInput {
                title: "My PR",
                body: "PR body",
                base: None,
                draft: true,
            },
            Path::new("git"),
            &client,
            Some("ftok"),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create pr");
        assert_eq!(url, format!("{}/owner/repo/pulls/9", stub.base_url));

        let issue_url = create_issue_with(
            &repo,
            "An issue",
            "issue body",
            &client,
            Some("ftok"),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create issue");
        assert_eq!(issue_url, format!("{}/owner/repo/issues/3", stub.base_url));

        let recorded = stub.recorded();
        let post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.target.contains("/pulls"))
            .expect("pr post");
        assert_eq!(post.header("authorization"), Some("token ftok"));
        let payload: Value = serde_json::from_str(&post.body).expect("post body");
        assert_eq!(payload["head"], json!("feature/y"));
        assert_eq!(payload["base"], json!("main"));
        assert_eq!(payload["title"], json!("[WIP] My PR"));
        assert_eq!(payload["body"], json!("PR body"));
        let issue_post = recorded
            .iter()
            .find(|r| r.method == "POST" && r.target.contains("/issues"))
            .expect("issue post");
        let issue_payload: Value = serde_json::from_str(&issue_post.body).expect("issue body");
        assert_eq!(issue_payload["title"], json!("An issue"));
        assert_eq!(issue_payload["body"], json!("issue body"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_review_without_pushed_branch_never_calls_the_forge() {
        let stub = start_stub(|_| ok_json("{}")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        // Committed on main, but no remote at all.
        make_repo(dir.path(), None, "main", false);

        let repo =
            validate_repo(&stub_repo(ForgeKind::Gitlab, &stub.base_url)).expect("valid repo");
        let client = http_client().expect("client");
        let err = create_review_with(
            dir.path(),
            &repo,
            ReviewInput {
                title: "Title",
                body: "Body",
                base: None,
                draft: false,
            },
            Path::new("git"),
            &client,
            Some("tok"),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect_err("no pushed branch");
        let message = format!("{err:#}");
        assert!(message.contains("is not known on any remote"), "{message}");
        assert!(message.contains("does not push"), "{message}");
        assert!(stub.recorded().is_empty(), "no HTTP request may be made");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_review_validates_before_git_or_http() {
        let stub = start_stub(|_| ok_json("{}")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), None, "main", false);
        // Public entry point validates title before resolving anything.
        let err = create_review(
            dir.path(),
            &stub_repo(ForgeKind::Gitlab, &stub.base_url),
            "  ",
            "b",
            None,
            false,
        )
        .await
        .expect_err("empty title");
        assert!(
            format!("{err:#}").contains("title must not be empty"),
            "{err:#}"
        );
        assert!(stub.recorded().is_empty());
    }
}
