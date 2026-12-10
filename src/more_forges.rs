//! Explicit, authenticated Bitbucket Cloud and Azure DevOps Services
//! issue / pull-request operations over their REST APIs (`reqwest`),
//! rebuilt from the pinned upstream `source-control-bitbucket` and
//! `source-control-azure-devops` packages.
//!
//! The upstream Bitbucket package talks to the Bitbucket Cloud REST API
//! (`https://api.bitbucket.org/2.0`, bearer access tokens or HTTP Basic
//! email/API-token pairs); this module keeps that contract. The upstream
//! Azure package shells out to the Azure CLI (`az repos …` / `az boards …`
//! with `az login` authentication); this module instead calls the
//! equivalent Azure DevOps Services REST endpoints directly
//! (`dev.azure.com/{organization}/{project}/_apis/git/…` for pull requests
//! and `…/_apis/wit/…` for work items) with a personal access token, so no
//! CLI process is spawned for Azure either. Response shapes are normalised
//! from the same fields upstream decodes.
//!
//! Safety model (mirrors `crate::extra_forges`):
//! - Only ever invoked at a user's explicit request. Nothing polls,
//!   prompts, merges, or pushes: listing is read-only, and review / issue
//!   creation are the only mutating operations.
//! - `create_review` never pushes: the current branch must already be
//!   known on the *matching* remote (configured upstream whose
//!   remote-tracking ref exists, or a remote-tracking ref for a remote
//!   that resolves to this repository), otherwise it fails before any
//!   HTTP request is made.
//! - Credentials are host-bound. A host-specific token
//!   (`WORKBENCH_BITBUCKET_TOKEN__<API_HOST>` /
//!   `WORKBENCH_AZURE_DEVOPS_TOKEN__<API_HOST>`, where `<API_HOST>` is the
//!   API authority upper-cased with every non-alphanumeric character
//!   replaced by `_`) is only ever sent to that exact authority.
//!   Conventional global variables are honoured only on the canonical
//!   API host (`api.bitbucket.org` for Bitbucket, `dev.azure.com` for
//!   Azure), so a token meant for one service can never leak to a
//!   repository naming another server. Bitbucket API tokens additionally
//!   need the account email (`WORKBENCH_BITBUCKET_EMAIL` and its
//!   host-specific twin) and are sent as HTTP Basic; Bitbucket access
//!   tokens are sent as Bearer; Azure PATs as Basic with an empty user
//!   name, which is how Azure DevOps Services expects them. Tokens are
//!   sent in headers only, never in URLs, and are scrubbed from errors.
//! - Requests are refused unless the request URL's authority exactly
//!   matches the repository's API authority, redirects are never
//!   followed (`Policy::none`), every response is read with a hard byte
//!   cap, and every local `git` invocation is timeout- and output-bounded
//!   with a closed stdin. Plaintext HTTP is only used for loopback.
//! - Server-supplied web URLs are only echoed back when their origin
//!   matches the repository origin; otherwise the URL is constructed
//!   from the (already authority-checked) base URLs.
//!
//! Capability contract (also exposed programmatically via
//! [`Repo::capabilities`]):
//! - Bitbucket Cloud: detect, list open pull requests, and create a pull
//!   request are supported. Draft creation is *not* offered (the upstream
//!   create contract sends no draft flag). Issues are *not* offered: the
//!   upstream Bitbucket driver registers no issue tracker, so
//!   [`issues`] / [`create_issue`] fail explicitly for this kind rather
//!   than pretending a repository issue API exists.
//! - Azure DevOps Services: detect, list open pull requests, create a
//!   pull request (including drafts via `isDraft`), list open work items
//!   as issues, and create a work item are supported, matching the
//!   upstream issue tracker's `create` capability.
//!
//! Detection is from the checkout's configured git remotes only (fetch
//! URL preferred, `origin` first): Bitbucket `bitbucket.org` /
//! `*.bitbucket.org` HTTPS and SSH (`bitbucket.org`, `ssh.bitbucket.org`,
//! `altssh.bitbucket.org`) forms canonicalise to `bitbucket.org` on the
//! web and `api.bitbucket.org` for the API; Azure `dev.azure.com` HTTPS
//! (`{org}/{project}/_git/{repo}` and the `{org}/_git/{repo}` shorthand),
//! legacy `{org}.visualstudio.com` HTTPS, SSH
//! `ssh.dev.azure.com:v3/{org}/{project}/{repo}`, and
//! `vs-ssh.visualstudio.com:v3/…` forms. Hosts that merely contain a
//! `bitbucket` label (Bitbucket Server/Data Center, a different API) and
//! on-premises Azure DevOps Server hosts are deliberately not recognised.
//!
//! Limitations (deliberate):
//! - Authentication is by environment-variable tokens only; `az login`
//!   sessions and resolver config files are not read.
//! - Listings return a single bounded page (50 items, like
//!   `crate::forge::LIST_LIMIT`); Bitbucket `next` cursors and Azure
//!   WIQL continuation are not walked.
//! - Azure work-item listing filters by the project's own closed-state
//!   categories (read from `workitemtypes`, falling back to Azure's stock
//!   closed states), and creation picks the first enabled type from
//!   upstream's preference list (`Issue`, `Bug`, `Task`, `User Story`,
//!   `Product Backlog Item`).

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use reqwest::{
    Client, Method, Url,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt;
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

const BITBUCKET_API_HOST: &str = "api.bitbucket.org";
const BITBUCKET_WEB_HOST: &str = "bitbucket.org";
const BITBUCKET_API_BASE_URL: &str = "https://api.bitbucket.org/2.0";
const AZURE_DEFAULT_API_HOST: &str = "dev.azure.com";
const AZURE_API_VERSION: &str = "7.1";

/// A pull request; the same shape the GitHub module returns.
pub type Review = crate::forge::PullRequest;
/// An issue (an Azure work item, for Azure DevOps Services); the same
/// shape the GitHub module returns.
pub type Issue = crate::forge::Issue;

/// Which forge a repository lives on. Serialized kinds match upstream
/// `SourceControlProviderKind` values (`bitbucket`, `azure-devops`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ForgeKind {
    #[serde(rename = "bitbucket", alias = "bitbucket-cloud")]
    BitbucketCloud,
    #[serde(rename = "azure-devops", alias = "azure-devops-services", alias = "azure-dev-ops-services")]
    AzureDevOpsServices,
}

impl ForgeKind {
    fn as_str(self) -> &'static str {
        match self {
            ForgeKind::BitbucketCloud => "bitbucket",
            ForgeKind::AzureDevOpsServices => "azure-devops",
        }
    }

    fn label(self) -> &'static str {
        match self {
            ForgeKind::BitbucketCloud => "Bitbucket Cloud",
            ForgeKind::AzureDevOpsServices => "Azure DevOps Services",
        }
    }
}

/// A detected Bitbucket Cloud or Azure DevOps Services repository.
///
/// `host` is the web authority (`bitbucket.org`, `dev.azure.com`, or
/// `{organization}.visualstudio.com`); `api_host` is the authority tokens
/// are bound to (`api.bitbucket.org`, `dev.azure.com`, or the legacy
/// host). `base_url` is the web origin plus repository path with no
/// trailing slash and no credentials; `api_base_url` is the REST base
/// (`https://api.bitbucket.org/2.0`, `https://dev.azure.com/{org}`, or
/// `https://{org}.visualstudio.com`). `repository` is `workspace/repo`
/// for Bitbucket and `project/repo` for Azure; `owner` is the segment
/// before the repository name (the Bitbucket workspace, the Azure
/// project), `name` is the last segment. `organization` and `project`
/// are Azure-only (`None` for Bitbucket).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Repo {
    pub kind: ForgeKind,
    pub host: String,
    pub api_host: String,
    pub base_url: String,
    pub api_base_url: String,
    pub repository: String,
    pub owner: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
}

impl Repo {
    /// Which operations this module offers for this repository's forge.
    /// Unavailable operations are named in [`Capabilities::unavailable`]
    /// instead of failing obscurely at call time.
    pub fn capabilities(&self) -> Capabilities {
        capabilities_for(self.kind)
    }
}

/// The operations available for one forge kind, with human-readable
/// reasons for everything that is not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub kind: ForgeKind,
    pub detect: bool,
    pub list_reviews: bool,
    pub create_review: bool,
    /// Whether `create_review(..., draft: true)` is accepted.
    pub create_draft_review: bool,
    pub list_issues: bool,
    pub create_issue: bool,
    /// Why each unavailable operation is unavailable (empty when all are).
    pub unavailable: Vec<String>,
}

/// The capability report for `kind`.
pub fn capabilities_for(kind: ForgeKind) -> Capabilities {
    match kind {
        ForgeKind::BitbucketCloud => Capabilities {
            kind,
            detect: true,
            list_reviews: true,
            create_review: true,
            create_draft_review: false,
            list_issues: false,
            create_issue: false,
            unavailable: vec![
                "Bitbucket Cloud draft pull-request creation is not offered: the create \
                 contract this module follows sends no draft flag"
                    .to_string(),
                "Bitbucket Cloud issues are not offered: the upstream Bitbucket driver \
                 registers no issue tracker (pull requests only)"
                    .to_string(),
            ],
        },
        ForgeKind::AzureDevOpsServices => Capabilities {
            kind,
            detect: true,
            list_reviews: true,
            create_review: true,
            create_draft_review: true,
            list_issues: true,
            create_issue: true,
            unavailable: Vec::new(),
        },
    }
}

const BITBUCKET_ISSUES_UNAVAILABLE: &str = "issues are not available for Bitbucket Cloud in \
    this module: the upstream Bitbucket driver registers no issue tracker (pull requests \
    only), and Bitbucket Cloud repositories do not expose the issue API this module would \
    need; no request was sent";

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Detect the Bitbucket Cloud / Azure DevOps Services repository the
/// checkout at `cwd` belongs to, from its git remotes alone (no network).
/// Returns `Ok(None)` when `cwd` is not a git repository or no remote
/// names a recognised host in a recognised form.
pub(crate) async fn detect(cwd: &Path) -> Result<Option<Repo>> {
    detect_with(cwd, &git_program()).await
}

/// List open pull requests for `repo` (one bounded page).
pub(crate) async fn reviews(repo: &Repo) -> Result<Vec<Review>> {
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    reviews_with(&validated, &client, credential.as_ref(), MAX_RESPONSE_BYTES).await
}

/// One check row from a Bitbucket commit-status read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoreCheck {
    pub name: String,
    pub status: String,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// Bitbucket pull-request detail: the listed row plus diffstat counts,
/// reviewers, head SHA and combined commit statuses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitbucketDetail {
    pub review: Review,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub reviewers: Vec<crate::forge::Author>,
    pub checks: Vec<MoreCheck>,
    pub head_sha: Option<String>,
    pub viewer_can_write: bool,
}

/// Azure DevOps pull-request detail: the listed row plus reviewers and
/// the last merge source commit. (Policy-evaluation checks are not
/// read here; see the checks row.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AzureDetail {
    pub review: Review,
    pub reviewers: Vec<crate::forge::Author>,
    pub head_sha: Option<String>,
}

/// Read one Bitbucket pull request with diffstat and commit statuses.
pub(crate) async fn bitbucket_detail(repo: &Repo, number: i64) -> Result<BitbucketDetail> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    anyhow::ensure!(
        validated.kind == ForgeKind::BitbucketCloud,
        "pull request detail is Bitbucket-only"
    );
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    let base = bitbucket_repo_path(&validated);
    let get = |path: String| {
        let client = client.clone();
        let validated = validated.clone();
        let credential = credential.clone();
        async move {
            send_bounded(
                &client,
                &validated,
                Method::GET,
                &path,
                None,
                "application/json",
                credential.as_ref(),
                MAX_RESPONSE_BYTES,
                "Bitbucket pull request detail",
            )
            .await
        }
    };
    let bytes = get(format!("{base}/pullrequests/{number}")).await?;
    let raw: RawBitbucketPullRequest = serde_json::from_slice(&bytes).context(
        "Bitbucket Cloud returned unexpected pull request output (expected a JSON object)",
    )?;
    let text = std::str::from_utf8(&bytes).unwrap_or("{}");
    let page = format!("{{\"values\":[{text}]}}");
    let review = parse_bitbucket_reviews(page.as_bytes(), &validated)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Bitbucket pull request detail had no pull request"))?;
    let head_sha = raw.source.commit.as_ref().and_then(|c| nonempty(c.hash.clone()));
    // Diffstat counts (best-effort: a failed read leaves zeroes).
    let (mut additions, mut deletions, mut changed_files) = (0i64, 0i64, 0i64);
    if let Ok(diff_bytes) = get(format!("{base}/pullrequests/{number}/diffstat")).await {
        if let Ok(page) = serde_json::from_slice::<Value>(&diff_bytes) {
            if let Some(values) = page.get("values").and_then(Value::as_array) {
                changed_files = values.len() as i64;
                for entry in values {
                    additions += entry
                        .get("lines_added")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0);
                    deletions += entry
                        .get("lines_removed")
                        .and_then(Value::as_i64)
                        .unwrap_or(0)
                        .max(0);
                }
            }
        }
    }
    // Combined commit statuses for the head commit (best-effort).
    let mut checks = Vec::new();
    if let Some(sha) = &head_sha {
        if let Ok(status_bytes) = get(format!("{base}/commit/{sha}/statuses")).await {
            if let Ok(page) = serde_json::from_slice::<Value>(&status_bytes) {
                if let Some(values) = page.get("values").and_then(Value::as_array) {
                    for entry in values {
                        let status = match entry
                            .get("state")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .trim()
                            .to_ascii_uppercase()
                            .as_str()
                        {
                            "SUCCESSFUL" => "success",
                            "FAILED" => "failure",
                            "STOPPED" => "cancelled",
                            _ => "pending",
                        };
                        checks.push(MoreCheck {
                            name: entry
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .unwrap_or("check")
                                .to_string(),
                            status: status.to_string(),
                            description: entry
                                .get("key")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .map(str::to_string),
                            url: entry
                                .get("url")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|text| !text.is_empty())
                                .map(str::to_string),
                        });
                    }
                }
            }
        }
    }
    // Repository write permission for the viewer (best-effort).
    let viewer_can_write = get(base.clone())
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|repo_json| {
            repo_json
                .pointer("/permissions/write")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    let reviewers = raw
        .reviewers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|user| {
            let login = nonempty(user.nickname.clone())
                .or_else(|| nonempty(user.display_name.clone()))?;
            Some(crate::forge::Author {
                login,
                name: None,
            })
        })
        .collect();
    Ok(BitbucketDetail {
        review,
        additions,
        deletions,
        changed_files,
        reviewers,
        checks,
        head_sha,
        viewer_can_write,
    })
}

/// Read one Azure DevOps pull request by id.
pub(crate) async fn azure_detail(repo: &Repo, number: i64) -> Result<AzureDetail> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    anyhow::ensure!(
        validated.kind == ForgeKind::AzureDevOpsServices,
        "pull request detail is Azure DevOps-only"
    );
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    let default_params = azure_default_query();
    let params: Vec<(&str, &str)> = default_params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let query = query_string(&params);
    let target = format!(
        "{}/_apis/git/repositories/{}/pullrequests/{number}{query}",
        azure_project_path(&validated),
        encode_segment(validated.name()),
    );
    let bytes = send_bounded(
        &client,
        &validated,
        Method::GET,
        &target,
        None,
        "application/json",
        credential.as_ref(),
        MAX_RESPONSE_BYTES,
        "Azure DevOps pull request detail",
    )
    .await?;
    let raw: RawAzurePullRequest = serde_json::from_slice(&bytes).context(
        "Azure DevOps returned unexpected pull request output (expected a JSON object)",
    )?;
    let text = std::str::from_utf8(&bytes).unwrap_or("{}");
    let wrapped = format!("{{\"value\":[{text}]}}");
    let review = parse_azure_reviews(wrapped.as_bytes(), &validated)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("Azure DevOps pull request detail had no pull request"))?;
    let reviewers = raw
        .reviewers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter_map(|reviewer| {
            let login = nonempty(reviewer.unique_name.clone())
                .or_else(|| nonempty(reviewer.display_name.clone()))?;
            Some(crate::forge::Author {
                login,
                name: None,
            })
        })
        .collect();
    Ok(AzureDetail {
        review,
        reviewers,
        head_sha: raw
            .last_merge_source_commit
            .as_ref()
            .and_then(|commit| nonempty(commit.commit_id.clone())),
    })
}

/// Run one pull-request lifecycle action (upstream `changeRequestActions`).
///
/// Bitbucket Cloud offers merge + close (decline) only, mirroring the
/// upstream driver's action set and merge-strategy mapping. Azure
/// DevOps is driven over REST (this module's documented deviation from
/// upstream's `az repos pr update`): status completions/abandons/
/// reactivations, draft flags, and auto-complete via the signed-in
/// profile id. Revert, workflow approval and branch deletion are
/// refused, as upstream refuses them for Azure.
pub(crate) async fn run_action(
    repo: &Repo,
    number: i64,
    action: &str,
    merge_method: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    match validated.kind {
        ForgeKind::BitbucketCloud => {
            let base = format!("{}/pullrequests/{number}", bitbucket_repo_path(&validated));
            let (path, body) = match action {
                "merge" => {
                    let strategy = match merge_method {
                        Some("squash") => "squash",
                        Some("rebase") => "rebase_fast_forward",
                        _ => "merge_commit",
                    };
                    (
                        format!("{base}/merge"),
                        Some(serde_json::json!({ "merge_strategy": strategy })),
                    )
                }
                "close" => (format!("{base}/decline"), None),
                other => bail!("Bitbucket pull request action {other} is unsupported"),
            };
            send_bounded(
                &client,
                &validated,
                Method::POST,
                &path,
                body.as_ref(),
                "application/json",
                credential.as_ref(),
                MAX_RESPONSE_BYTES,
                "Bitbucket pull request action",
            )
            .await?;
            Ok(())
        }
        ForgeKind::AzureDevOpsServices => {
            let default_params = azure_default_query();
            let params: Vec<(&str, &str)> = default_params
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect();
            let query = query_string(&params);
            let suffix = format!(
                "/_apis/git/repositories/{}/pullrequests/{number}{query}",
                encode_segment(validated.name()),
            );
            let patch = |client: &Client,
                         validated: &ValidatedRepo,
                         credential: Option<&Credential>,
                         value: Value| {
                let client = client.clone();
                let validated = validated.clone();
                let credential = credential.cloned();
                let suffix = suffix.clone();
                async move {
                    send_bounded(
                        &client,
                        &validated,
                        Method::PATCH,
                        &format!("{}{suffix}", azure_project_path(&validated)),
                        Some(&value),
                        "application/json",
                        credential.as_ref(),
                        MAX_RESPONSE_BYTES,
                        "Azure DevOps pull request action",
                    )
                    .await
                    .map(|_| ())
                }
            };
            match action {
                "merge" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({
                            "status": "completed",
                            "completionOptions": {
                                "squashMerge": merge_method == Some("squash"),
                            },
                        }),
                    )
                    .await
                }
                "close" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({ "status": "abandoned" }),
                    )
                    .await
                }
                "reopen" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({ "status": "active" }),
                    )
                    .await
                }
                "draft" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({ "isDraft": true }),
                    )
                    .await
                }
                "ready" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({ "isDraft": false }),
                    )
                    .await
                }
                "enable-auto-merge" => {
                    let profile_query = query_string(&params);
                    let profile_path = format!("_apis/profile/profiles/me{profile_query}");
                    let bytes = send_bounded(
                        &client,
                        &validated,
                        Method::GET,
                        &profile_path,
                        None,
                        "application/json",
                        credential.as_ref(),
                        MAX_RESPONSE_BYTES,
                        "Azure DevOps profile read",
                    )
                    .await?;
                    let profile: Value = serde_json::from_slice(&bytes)
                        .context("Azure DevOps returned unexpected profile output")?;
                    let user_id = profile
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .ok_or_else(|| anyhow::anyhow!("Azure DevOps profile has no id"))?
                        .to_string();
                    let mut completion = serde_json::Map::new();
                    if let Some(method) = merge_method {
                        completion.insert(
                            "squashMerge".to_string(),
                            Value::Bool(method == "squash"),
                        );
                    }
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({
                            "autoCompleteSetBy": { "id": user_id },
                            "completionOptions": Value::Object(completion),
                        }),
                    )
                    .await
                }
                "disable-auto-merge" => {
                    patch(
                        &client,
                        &validated,
                        credential.as_ref(),
                        serde_json::json!({ "autoCompleteSetBy": Value::Null }),
                    )
                    .await
                }
                // Upstream's actionArgs for update-branch are empty: the
                // `pr update` call carries no fields. Over REST there is
                // no field to send, so this is a truthful no-op.
                "update-branch" => Ok(()),
                other => bail!("Azure DevOps pull request action {other} is unsupported"),
            }
        }
    }
}

/// Edit a pull request's title/body (present fields only, as upstream).
/// Bitbucket is a partial PUT; Azure is a PATCH of the same fields.
pub(crate) async fn update_review(
    repo: &Repo,
    number: i64,
    title: Option<&str>,
    body: Option<&str>,
) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    match validated.kind {
        ForgeKind::BitbucketCloud => {
            let mut payload = serde_json::Map::new();
            if let Some(title) = title {
                payload.insert("title".to_string(), Value::String(title.to_string()));
            }
            if let Some(body) = body {
                payload.insert("description".to_string(), Value::String(body.to_string()));
            }
            let path = format!("{}/pullrequests/{number}", bitbucket_repo_path(&validated));
            send_bounded(
                &client,
                &validated,
                Method::PUT,
                &path,
                Some(&Value::Object(payload)),
                "application/json",
                credential.as_ref(),
                MAX_RESPONSE_BYTES,
                "Bitbucket pull request update",
            )
            .await?;
            Ok(())
        }
        ForgeKind::AzureDevOpsServices => {
            let mut payload = serde_json::Map::new();
            if let Some(title) = title {
                payload.insert("title".to_string(), Value::String(title.to_string()));
            }
            if let Some(body) = body {
                payload.insert("description".to_string(), Value::String(body.to_string()));
            }
            let default_params = azure_default_query();
            let params: Vec<(&str, &str)> = default_params
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect();
            let path = format!(
                "{}/_apis/git/repositories/{}/pullrequests/{number}{}",
                azure_project_path(&validated),
                encode_segment(validated.name()),
                query_string(&params),
            );
            send_bounded(
                &client,
                &validated,
                Method::PATCH,
                &path,
                Some(&Value::Object(payload)),
                "application/json",
                credential.as_ref(),
                MAX_RESPONSE_BYTES,
                "Azure DevOps pull request update",
            )
            .await?;
            Ok(())
        }
    }
}

/// Comment on a pull request. Bitbucket only: upstream's Azure driver
/// reports `comment: false` and refuses the comment operation by design,
/// so Azure refuses here too (verified against the pinned upstream
/// `AzureDevOpsPullRequestProvider`).
pub(crate) async fn comment_review(repo: &Repo, number: i64, comment: &str) -> Result<()> {
    anyhow::ensure!(number > 0, "pull request number must be positive");
    anyhow::ensure!(
        !comment.trim().is_empty(),
        "comment body must not be empty"
    );
    let validated = validate_repo(repo)?;
    anyhow::ensure!(
        validated.kind == ForgeKind::BitbucketCloud,
        "commenting is Bitbucket-only in this module"
    );
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    let path = format!(
        "{}/pullrequests/{number}/comments",
        bitbucket_repo_path(&validated)
    );
    send_bounded(
        &client,
        &validated,
        Method::POST,
        &path,
        Some(&serde_json::json!({ "content": { "raw": comment } })),
        "application/json",
        credential.as_ref(),
        MAX_RESPONSE_BYTES,
        "Bitbucket pull request comment",
    )
    .await?;
    Ok(())
}

/// List open issues for `repo` (one bounded page). For Azure DevOps
/// Services these are open work items; for Bitbucket Cloud this fails
/// explicitly (see [`Capabilities`]).
pub(crate) async fn issues(repo: &Repo) -> Result<Vec<Issue>> {
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    issues_with(&validated, &client, credential.as_ref(), MAX_RESPONSE_BYTES).await
}

/// Create a pull request from the branch currently checked out at
/// `cwd`. The branch must already be known on the remote that resolves
/// to `repo`; this never pushes. `base`, when given, names the base
/// branch, otherwise the repository default branch is read from the
/// server. `draft: true` is honoured for Azure DevOps Services and
/// refused (before any HTTP) for Bitbucket Cloud. Returns the created
/// pull request's URL.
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
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    let git = git_program();
    create_review_with(
        cwd,
        &validated,
        &title,
        &body,
        base.as_deref(),
        draft,
        &git,
        &client,
        credential.as_ref(),
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Create an issue in `repo` (an Azure work item for Azure DevOps
/// Services). Returns the created issue's URL. For Bitbucket Cloud this
/// fails explicitly (see [`Capabilities`]).
pub(crate) async fn create_issue(repo: &Repo, title: &str, body: &str) -> Result<String> {
    let (title, body) = validate_title_body(title, body)?;
    let validated = validate_repo(repo)?;
    let env_fn = |name: &str| std::env::var(name).ok();
    let credential = resolve_credential(repo, &env_fn);
    let client = http_client()?;
    create_issue_with(
        &validated,
        &title,
        &body,
        &client,
        credential.as_ref(),
        MAX_RESPONSE_BYTES,
    )
    .await
}

/// Environment access used for credential resolution, so tests can
/// supply a fixed table instead of mutating process environment.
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
        .user_agent("workbench-more-forges/0.1")
        .build()
        .context("failed to build HTTP client")
}

// ---------------------------------------------------------------------------
// Repository detection
// ---------------------------------------------------------------------------

async fn detect_with(cwd: &Path, git: &Path) -> Result<Option<Repo>> {
    ensure_dir(cwd).await?;
    let remotes = remotes(cwd, git).await?;
    let mut candidates: Vec<(String, ParsedRemote)> = remotes
        .into_iter()
        .filter_map(|(name, url)| parse_remote_url(&url).map(|p| (name, p)))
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
        if let Some(repo) = classify_remote(remote) {
            tracing::debug!(kind = repo.kind.as_str(), host = %repo.host, "detected repository");
            return Ok(Some(apply_api_base_override(repo)));
        }
    }
    Ok(None)
}

/// Test/self-host override for the REST base (`WORKBENCH_BITBUCKET_API_BASE_URL`
/// / `WORKBENCH_AZURE_DEVOPS_BASE_URL`), mirroring the GitLab/Forgejo
/// driver: an explicit loopback or HTTPS base replaces the canonical
/// API base (and its bound authority) so fixture servers can serve the
/// driver end to end. Malformed values are ignored.
fn apply_api_base_override(mut repo: Repo) -> Repo {
    let var = match repo.kind {
        ForgeKind::BitbucketCloud => "WORKBENCH_BITBUCKET_API_BASE_URL",
        ForgeKind::AzureDevOpsServices => "WORKBENCH_AZURE_DEVOPS_BASE_URL",
    };
    let Ok(raw) = std::env::var(var) else {
        return repo;
    };
    let Ok(url) = Url::parse(raw.trim()) else {
        return repo;
    };
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return repo;
    }
    let hostname = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let scheme_ok = url.scheme() == "https"
        || (url.scheme() == "http" && is_loopback_hostname(&hostname));
    if !scheme_ok {
        return repo;
    }
    repo.api_host = authority_of_url(&url);
    repo.api_base_url = raw.trim().trim_end_matches('/').to_string();
    repo
}

/// A parsed git remote URL, with credentials already discarded.
/// `segments` are percent-decoded path segments with no `.git`
/// stripping: Bitbucket strips it during classification, while Azure
/// treats a trailing `.git` as part of the repository name (its clone
/// URLs carry no suffix).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRemote {
    hostname: String,
    is_ssh: bool,
    is_plain_http: bool,
    segments: Vec<String>,
}

fn classify_remote(remote: &ParsedRemote) -> Option<Repo> {
    classify_bitbucket_remote(remote).or_else(|| classify_azure_remote(remote))
}

fn is_bitbucket_cloud_hostname(hostname: &str) -> bool {
    hostname == BITBUCKET_WEB_HOST || hostname.ends_with(".bitbucket.org")
}

fn classify_bitbucket_remote(remote: &ParsedRemote) -> Option<Repo> {
    if !is_bitbucket_cloud_hostname(&remote.hostname) {
        return None;
    }
    // Plaintext remotes would put tokens on the wire in the clear; the
    // Cloud hosts are never loopback, so this simply refuses http://.
    if remote.is_plain_http && !is_loopback_hostname(&remote.hostname) {
        return None;
    }
    let segments = strip_git_suffix_segments(&remote.segments)?;
    if segments.len() != 2 {
        return None;
    }
    let (workspace, slug) = (&segments[0], &segments[1]);
    Some(Repo {
        kind: ForgeKind::BitbucketCloud,
        host: BITBUCKET_WEB_HOST.to_string(),
        api_host: BITBUCKET_API_HOST.to_string(),
        base_url: format!("https://{BITBUCKET_WEB_HOST}"),
        api_base_url: BITBUCKET_API_BASE_URL.to_string(),
        repository: segments.join("/"),
        owner: workspace.clone(),
        name: slug.clone(),
        organization: None,
        project: None,
    })
}

fn classify_azure_remote(remote: &ParsedRemote) -> Option<Repo> {
    let hostname = remote.hostname.as_str();
    if remote.is_plain_http && !is_loopback_hostname(hostname) {
        return None;
    }
    let segments = &remote.segments;

    // SSH clone forms: ssh.dev.azure.com:v3/{org}/{project}/{repo} and
    // vs-ssh.visualstudio.com:v3/{org}/{project}/{repo}. The web/API
    // home of the first is dev.azure.com, of the second the legacy host.
    if remote.is_ssh {
        let is_dev_ssh = hostname == "ssh.dev.azure.com";
        let org_from_host = hostname == "vs-ssh.visualstudio.com";
        if !is_dev_ssh && !org_from_host {
            return None;
        }
        if segments.len() != 4 || !segments[0].eq_ignore_ascii_case("v3") {
            return None;
        }
        let (organization, project, repository) = (&segments[1], &segments[2], &segments[3]);
        let host = if is_dev_ssh {
            "dev.azure.com".to_string()
        } else {
            format!("{}.visualstudio.com", organization.to_ascii_lowercase())
        };
        return azure_repo(host, organization, project, repository);
    }

    // HTTPS forms.
    if hostname == "dev.azure.com" {
        // {org}/{project}/_git/{repo}, the {org}/_git/{repo} shorthand
        // (project named like its repository), and the shorthand with an
        // explicit DefaultCollection segment.
        let (organization, project, repository) = match segments.as_slice() {
            [organization, project, git_seg, repository]
                if git_seg.eq_ignore_ascii_case("_git") =>
            {
                if project.eq_ignore_ascii_case("defaultcollection") {
                    (organization, repository, repository)
                } else {
                    (organization, project, repository)
                }
            }
            [organization, git_seg, repository] if git_seg.eq_ignore_ascii_case("_git") => {
                (organization, repository, repository)
            }
            _ => return None,
        };
        return azure_repo(hostname.to_string(), organization, project, repository);
    }

    if let Some(organization) = hostname.strip_suffix(".visualstudio.com") {
        // Exactly one label before .visualstudio.com names the org.
        if organization.is_empty() || organization.contains('.') || !is_valid_hostname(organization)
        {
            return None;
        }
        let organization = organization.to_string();
        let (project, repository) = match segments.as_slice() {
            // DefaultCollection/_git/{repo} shorthand first: it would
            // otherwise read as a project literally named DefaultCollection.
            [collection, git_seg, repository]
                if collection.eq_ignore_ascii_case("defaultcollection")
                    && git_seg.eq_ignore_ascii_case("_git") =>
            {
                (repository, repository)
            }
            // {project}/_git/{repo}
            [project, git_seg, repository] if git_seg.eq_ignore_ascii_case("_git") => {
                (project, repository)
            }
            // DefaultCollection/{project}/_git/{repo}
            [collection, project, git_seg, repository]
                if collection.eq_ignore_ascii_case("defaultcollection")
                    && git_seg.eq_ignore_ascii_case("_git") =>
            {
                (project, repository)
            }
            // Bare _git/{repo}: a project named after its repository.
            [git_seg, repository] if git_seg.eq_ignore_ascii_case("_git") => {
                (repository, repository)
            }
            _ => return None,
        };
        return azure_repo(hostname.to_string(), &organization, project, repository);
    }

    None
}

fn azure_repo(host: String, organization: &str, project: &str, repository: &str) -> Option<Repo> {
    // `az` (and Azure itself) treat a leading `@` specially; refuse to
    // name a repository that way rather than guessing.
    for part in [organization, project, repository] {
        if !is_valid_segment(part) || part.starts_with('@') {
            return None;
        }
    }
    let api_base_url = if host == "dev.azure.com" {
        format!("https://dev.azure.com/{}", encode_segment(organization))
    } else {
        format!("https://{host}")
    };
    let base_url = if host == "dev.azure.com" {
        format!(
            "https://dev.azure.com/{}/{}/_git/{}",
            encode_segment(organization),
            encode_segment(project),
            encode_segment(repository)
        )
    } else {
        format!(
            "https://{host}/{}/_git/{}",
            encode_segment(project),
            encode_segment(repository)
        )
    };
    Some(Repo {
        kind: ForgeKind::AzureDevOpsServices,
        host: host.clone(),
        api_host: host,
        base_url,
        api_base_url,
        repository: format!("{project}/{repository}"),
        owner: project.to_string(),
        name: repository.to_string(),
        organization: Some(organization.to_string()),
        project: Some(project.to_string()),
    })
}

fn parse_remote_url(raw: &str) -> Option<ParsedRemote> {
    let raw = raw.trim();
    if raw.is_empty() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    if let Some((scheme, _rest)) = raw.split_once("://") {
        let url = Url::parse(raw).ok()?;
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https" | "ssh" | "git") {
            return None;
        }
        // Any embedded userinfo is discarded here and never stored.
        let hostname = url.host_str()?.to_ascii_lowercase();
        let hostname = hostname.trim_end_matches('.').to_string();
        if !is_valid_hostname(&hostname) {
            return None;
        }
        let segments = path_segments(&url.path())?;
        Some(ParsedRemote {
            hostname,
            is_ssh: matches!(scheme.as_str(), "ssh" | "git"),
            is_plain_http: scheme == "http",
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
        let segments: Vec<String> = decoded_path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        if segments.is_empty() || !segments.iter().all(|s| is_valid_segment(s)) {
            return None;
        }
        Some(ParsedRemote {
            hostname,
            is_ssh: true,
            is_plain_http: false,
            segments,
        })
    }
}

fn path_segments(path: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    for part in path.split('/').filter(|s| !s.is_empty()) {
        let decoded = percent_decode(part)?;
        if !is_valid_segment(&decoded) {
            return None;
        }
        segments.push(decoded);
    }
    Some(segments)
}

/// Bitbucket clone URLs carry a `.git` suffix; strip it from the last
/// segment (only when something precedes it, so a repository literally
/// named `.git` is not mangled into an empty name).
fn strip_git_suffix_segments(segments: &[String]) -> Option<Vec<String>> {
    let mut out = segments.to_vec();
    let last = out.last_mut()?;
    if last.len() > 4 && last.ends_with(".git") {
        last.truncate(last.len() - 4);
    }
    out.iter().all(|s| is_valid_segment(s)).then_some(out)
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
/// characters), so a repository path containing `/` encodes as `%2F`
/// and a name with spaces (common on Azure) as `%20`.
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
        && segment == segment.trim()
        && segment != "."
        && segment != ".."
        && !segment.starts_with('.')
        && !segment
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | ':'))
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

fn segments_equal_ci(a: &[String], b: &[String]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn segments_equal(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
}

// ---------------------------------------------------------------------------
// Credential resolution (host-bound)
// ---------------------------------------------------------------------------

/// A credential ready to send. The `Debug` impl never prints the secret.
#[derive(Clone, PartialEq, Eq)]
enum Credential {
    /// Bitbucket repository/workspace access token (Bearer).
    Bearer(String),
    /// Bitbucket account email + API token (HTTP Basic).
    Basic(String, String),
    /// Azure DevOps personal access token (Basic with an empty user).
    AzurePat(String),
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Credential::Bearer(_) => f.write_str("Bearer([redacted])"),
            Credential::Basic(email, _) => write!(f, "Basic({email}:[redacted])"),
            Credential::AzurePat(_) => f.write_str("AzurePat([redacted])"),
        }
    }
}

impl Credential {
    fn header_value(&self) -> String {
        match self {
            Credential::Bearer(token) => format!("Bearer {token}"),
            Credential::Basic(email, api_token) => {
                format!(
                    "Basic {}",
                    BASE64_STANDARD.encode(format!("{email}:{api_token}"))
                )
            }
            Credential::AzurePat(pat) => {
                format!("Basic {}", BASE64_STANDARD.encode(format!(":{pat}")))
            }
        }
    }

    /// Every string that must never appear in an error message.
    fn secrets(&self) -> Vec<String> {
        match self {
            Credential::Bearer(token) => vec![token.clone()],
            Credential::Basic(_, api_token) => vec![api_token.clone()],
            Credential::AzurePat(pat) => vec![pat.clone()],
        }
    }
}

/// Tokens and emails must be printable ASCII with no spaces, matching
/// the header-safe rule the upstream Bitbucket client applies.
fn trimmed_env(env: EnvFn<'_>, name: &str) -> Option<String> {
    env(name)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()))
}

/// `WORKBENCH_BITBUCKET_TOKEN__` + authority upper-cased, `_` for every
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
        ForgeKind::BitbucketCloud => token_env_name("WORKBENCH_BITBUCKET_TOKEN__", authority),
        ForgeKind::AzureDevOpsServices => {
            token_env_name("WORKBENCH_AZURE_DEVOPS_TOKEN__", authority)
        }
    }
}

/// Authority equality ignoring case and a spelled-out default port
/// (`api.bitbucket.org:443` is the same authority as `api.bitbucket.org`).
fn same_authority(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
    a == b
        || canonical_authority(&a, "https") == canonical_authority(&b, "https")
        || canonical_authority(&a, "http") == canonical_authority(&b, "http")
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
        if default_port == Some(port) && authority.starts_with('[') {
            if let Some((host, _)) = authority[1..].split_once(']') {
                return wrap_ipv6(host);
            }
        }
    }
    authority.to_string()
}

/// Resolve the credential for `repo`, or `None` to send no credential.
///
/// Host-specific variables for the repository's exact API authority win.
/// Global variables are honoured only on the canonical API host, so a
/// token intended for `api.bitbucket.org` / `dev.azure.com` can never be
/// sent to a repository whose remote names some other (custom or
/// hostile) server.
fn resolve_credential(repo: &Repo, env: EnvFn<'_>) -> Option<Credential> {
    let api_host = repo.api_host.trim().to_ascii_lowercase();
    match repo.kind {
        ForgeKind::BitbucketCloud => {
            let suffix = token_env_name("", &api_host);
            if let Some(token) = trimmed_env(env, &format!("WORKBENCH_BITBUCKET_TOKEN__{suffix}")) {
                return Some(Credential::Bearer(token));
            }
            let email = trimmed_env(env, &format!("WORKBENCH_BITBUCKET_EMAIL__{suffix}"));
            let api_token = trimmed_env(env, &format!("WORKBENCH_BITBUCKET_API_TOKEN__{suffix}"));
            if let (Some(email), Some(api_token)) = (email, api_token) {
                return Some(Credential::Basic(email, api_token));
            }
            if !same_authority(&api_host, BITBUCKET_API_HOST) {
                return None;
            }
            if let Some(token) = [
                "WORKBENCH_BITBUCKET_ACCESS_TOKEN",
                "T3CODE_BITBUCKET_ACCESS_TOKEN",
            ]
            .into_iter()
            .find_map(|name| trimmed_env(env, name))
            {
                return Some(Credential::Bearer(token));
            }
            for (email_name, token_name) in [
                ("WORKBENCH_BITBUCKET_EMAIL", "WORKBENCH_BITBUCKET_API_TOKEN"),
                ("T3CODE_BITBUCKET_EMAIL", "T3CODE_BITBUCKET_API_TOKEN"),
            ] {
                if let (Some(email), Some(api_token)) =
                    (trimmed_env(env, email_name), trimmed_env(env, token_name))
                {
                    return Some(Credential::Basic(email, api_token));
                }
            }
            None
        }
        ForgeKind::AzureDevOpsServices => {
            let name = host_token_env_name(repo.kind, &api_host);
            if let Some(token) = trimmed_env(env, &name) {
                return Some(Credential::AzurePat(token));
            }
            if !same_authority(&api_host, AZURE_DEFAULT_API_HOST) {
                return None;
            }
            ["WORKBENCH_AZURE_DEVOPS_TOKEN", "AZURE_DEVOPS_PAT"]
                .into_iter()
                .find_map(|name| trimmed_env(env, name))
                .map(Credential::AzurePat)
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
    api_host: String,
    base_url: String,
    api_base_url: String,
    base: Url,
    api_base: Url,
    /// Bitbucket `[workspace, slug]`; Azure `[project, repository]`.
    repository_segments: Vec<String>,
    organization: Option<String>,
    project: Option<String>,
}

impl ValidatedRepo {
    fn repository(&self) -> String {
        self.repository_segments.join("/")
    }

    fn name(&self) -> &str {
        self.repository_segments
            .last()
            .map(String::as_str)
            .unwrap_or_default()
    }

    fn project(&self) -> &str {
        self.project.as_deref().unwrap_or_else(|| {
            self.repository_segments
                .first()
                .map(String::as_str)
                .unwrap_or_default()
        })
    }

    fn organization(&self) -> &str {
        self.organization.as_deref().unwrap_or_default()
    }
}

struct NormalizedBase {
    url: Url,
    authority: String,
    normalized: String,
    segments: Vec<String>,
}

fn normalize_base_url(raw: &str, claimed_authority: &str, what: &str) -> Result<NormalizedBase> {
    let claimed = claimed_authority.trim().to_ascii_lowercase();
    if !is_valid_authority(&claimed) {
        bail!("invalid repository {what} authority {claimed_authority:?}");
    }
    let url =
        Url::parse(raw.trim()).with_context(|| format!("invalid repository {what} URL {raw:?}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("repository {what} URL must not contain credentials");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("repository {what} URL must not contain a query or fragment");
    }
    let hostname = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match url.scheme() {
        "https" => {}
        "http" if is_loopback_hostname(&hostname) => {}
        "http" => bail!(
            "refusing to use plaintext HTTP repository {what} URL {} (tokens must not travel in the clear; use HTTPS or loopback)",
            url.origin().ascii_serialization()
        ),
        scheme => {
            bail!("repository {what} URL scheme {scheme:?} is not supported (expected https)")
        }
    }
    let authority = authority_of_url(&url);
    if canonical_authority(&claimed, url.scheme()) != authority {
        bail!(
            "repository {what} authority {claimed:?} does not match the authority of its {what} URL ({authority:?}); refusing to send credentials to a different origin"
        );
    }
    let mut segments = Vec::new();
    for part in url.path().split('/').filter(|s| !s.is_empty()) {
        let decoded = percent_decode(part)
            .with_context(|| format!("repository {what} URL path is not valid percent-encoding"))?;
        if !is_valid_segment(&decoded) {
            bail!("repository {what} URL path contains an invalid segment {decoded:?}");
        }
        segments.push(decoded);
    }
    let mut normalized = format!("{}://{authority}", url.scheme());
    for segment in &segments {
        normalized.push('/');
        normalized.push_str(&encode_segment(segment));
    }
    Ok(NormalizedBase {
        url,
        authority,
        normalized,
        segments,
    })
}

fn validate_repo(repo: &Repo) -> Result<ValidatedRepo> {
    let base = normalize_base_url(&repo.base_url, &repo.host, "host")?;
    let api_base = normalize_base_url(&repo.api_base_url, &repo.api_host, "API host")?;

    let repository_segments: Vec<String> = repo.repository.split('/').map(str::to_string).collect();
    if repository_segments.len() != 2 || !repository_segments.iter().all(|s| is_valid_segment(s)) {
        bail!(
            "invalid repository path {:?} (expected exactly two segments: {})",
            repo.repository,
            match repo.kind {
                ForgeKind::BitbucketCloud => "workspace/repository",
                ForgeKind::AzureDevOpsServices => "project/repository",
            }
        );
    }
    if repo.name != repository_segments[1] {
        bail!(
            "repository name {:?} does not match the last segment of repository path {:?}",
            repo.name,
            repo.repository
        );
    }

    let (organization, project) = match repo.kind {
        ForgeKind::BitbucketCloud => {
            if repo.organization.is_some() || repo.project.is_some() {
                bail!(
                    "Bitbucket repository must not carry Azure organization/project fields (organization: {:?}, project: {:?})",
                    repo.organization,
                    repo.project
                );
            }
            if repo.owner != repository_segments[0] {
                bail!(
                    "Bitbucket workspace {:?} does not match repository path {:?}",
                    repo.owner,
                    repo.repository
                );
            }
            // The Cloud API base ends in /2.0 on the canonical host; a
            // custom (e.g. loopback test) base is accepted as supplied,
            // still host-bound by the authority check above.
            if api_base.authority == BITBUCKET_API_HOST
                && !segments_equal(&api_base.segments, &["2.0".to_string()])
            {
                bail!(
                    "Bitbucket Cloud API base URL {:?} must end in /2.0 (got path {:?})",
                    repo.api_base_url,
                    api_base.segments
                );
            }
            (None, None)
        }
        ForgeKind::AzureDevOpsServices => {
            let organization = repo
                .organization
                .as_deref()
                .filter(|org| is_valid_segment(org) && !org.starts_with('@'))
                .with_context(|| {
                    format!(
                        "Azure repository organization {:?} is missing or invalid",
                        repo.organization
                    )
                })?
                .to_string();
            let project = repo
                .project
                .as_deref()
                .filter(|p| is_valid_segment(p) && !p.starts_with('@'))
                .with_context(|| {
                    format!(
                        "Azure repository project {:?} is missing or invalid",
                        repo.project
                    )
                })?
                .to_string();
            if project != repository_segments[0] {
                bail!(
                    "Azure project {project:?} does not match repository path {:?}",
                    repo.repository
                );
            }
            if repo.owner != project {
                bail!(
                    "Azure owner {:?} does not match project {project:?} from repository path {:?}",
                    repo.owner,
                    repo.repository
                );
            }
            if repository_segments.iter().any(|s| s.starts_with('@')) {
                bail!(
                    "Azure repository path {:?} must not start a segment with '@'",
                    repo.repository
                );
            }
            // Canonical Services shapes. Other authorities (loopback
            // test servers, explicit caller-supplied bases) keep the
            // authority checks above without a path-shape rule.
            let api_hostname = hostname_of_authority(&api_base.authority);
            if api_hostname == AZURE_DEFAULT_API_HOST {
                if !segments_equal_ci(&api_base.segments, &[organization.clone()]) {
                    bail!(
                        "Azure DevOps API base URL {:?} must be https://dev.azure.com/{{organization}} for organization {organization:?}",
                        repo.api_base_url
                    );
                }
                let expected_base = vec![
                    organization.clone(),
                    project.clone(),
                    "_git".to_string(),
                    repository_segments[1].clone(),
                ];
                if !segments_equal_ci(&base.segments, &expected_base) {
                    bail!(
                        "Azure DevOps base URL {:?} must be https://dev.azure.com/{{organization}}/{{project}}/_git/{{repository}}",
                        repo.base_url
                    );
                }
            } else if api_hostname.ends_with(".visualstudio.com") {
                let org_label = api_hostname
                    .strip_suffix(".visualstudio.com")
                    .unwrap_or_default();
                if !org_label.eq_ignore_ascii_case(&organization) {
                    bail!(
                        "Azure DevOps API host {:?} does not name organization {organization:?}; refusing to send credentials to a different organization",
                        api_base.authority
                    );
                }
                let api_ok = api_base.segments.is_empty()
                    || segments_equal_ci(&api_base.segments, &["defaultcollection".to_string()]);
                let expected_base = vec![
                    project.clone(),
                    "_git".to_string(),
                    repository_segments[1].clone(),
                ];
                let base_ok = segments_equal_ci(&base.segments, &expected_base)
                    || segments_equal_ci(
                        &base.segments,
                        &[
                            "defaultcollection".to_string(),
                            project.clone(),
                            "_git".to_string(),
                            repository_segments[1].clone(),
                        ],
                    );
                if !api_ok || !base_ok {
                    bail!(
                        "Azure DevOps legacy base URLs must be https://{{organization}}.visualstudio.com/[DefaultCollection/]{{project}}/_git/{{repository}} (got base {:?}, API {:?})",
                        repo.base_url,
                        repo.api_base_url
                    );
                }
            }
            (Some(organization), Some(project))
        }
    };

    Ok(ValidatedRepo {
        kind: repo.kind,
        host: base.authority.clone(),
        api_host: api_base.authority.clone(),
        base_url: base.normalized.clone(),
        api_base_url: api_base.normalized.clone(),
        base: base.url.clone(),
        api_base: api_base.url.clone(),
        repository_segments,
        organization,
        project,
    })
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn bitbucket_repo_path(repo: &ValidatedRepo) -> String {
    format!(
        "repositories/{}/{}",
        encode_segment(&repo.repository_segments[0]),
        encode_segment(&repo.repository_segments[1])
    )
}

fn azure_project_path(repo: &ValidatedRepo) -> String {
    encode_segment(repo.project())
}

fn azure_default_query() -> Vec<(&'static str, String)> {
    vec![("api-version", AZURE_API_VERSION.to_string())]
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
/// authority check runs again here, after the URL is built, so a
/// credential header can never be attached to a request for another
/// origin.
async fn send_bounded(
    client: &Client,
    repo: &ValidatedRepo,
    method: Method,
    path_and_query: &str,
    body: Option<&Value>,
    content_type: &str,
    credential: Option<&Credential>,
    max_bytes: usize,
    op: &str,
) -> Result<Vec<u8>> {
    let url = Url::parse(&format!("{}/{path_and_query}", repo.api_base_url))
        .context("invalid API URL constructed from repository API base URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("refusing to send a request to a URL containing credentials");
    }
    if authority_of_url(&url) != repo.api_host {
        bail!(
            "refusing to send a request for {} to a different origin ({})",
            op,
            authority_of_url(&url)
        );
    }
    let mut request = client
        .request(method, url)
        .header(ACCEPT, "application/json");
    if let Some(credential) = credential {
        let header_value = HeaderValue::from_str(&credential.header_value()).map_err(|_| {
            anyhow::anyhow!(
                "{op} credential configured for {} is not a valid header value; check {}",
                repo.api_host,
                host_token_env_name(repo.kind, &repo.api_host)
            )
        })?;
        request = request.header(AUTHORIZATION, header_value);
    }
    if let Some(body) = body {
        let bytes = serde_json::to_vec(body).context("failed to serialise request body")?;
        request = request.header(CONTENT_TYPE, content_type).body(bytes);
    }
    let mut response = request.send().await.map_err(|err| {
        let detail = scrub_secrets(&format!("{err}"), credential);
        anyhow::anyhow!(
            "{op} could not reach the {} server at {}: {detail}",
            repo.kind.label(),
            repo.api_base_url
        )
    })?;
    let status = response.status();
    if status.is_redirection() {
        bail!(
            "{op} on {} returned {status}; redirects are not followed, so no credential was sent to any redirect target",
            repo.api_host
        );
    }
    if let Some(length) = response.content_length() {
        if length > max_bytes as u64 {
            bail!(
                "{op} response from {} exceeded the {max_bytes}-byte limit ({length} bytes); refusing to read it",
                repo.api_host
            );
        }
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
                repo.api_host
            );
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let detail = scrub_secrets(&extract_api_message(&bytes), credential);
        let env_name = host_token_env_name(repo.kind, &repo.api_host);
        let hint = match status.as_u16() {
            401 => format!(
                "; authentication failed or missing — set a token for this host only via {env_name} (tokens are host-bound and are never reused across hosts)"
            ),
            403 => "; the server refused the request — the token may lack permission for this repository".to_string(),
            404 => "; the repository or resource was not found — check the host and repository path".to_string(),
            429 => "; the server rate-limited the request — retry later".to_string(),
            _ => String::new(),
        };
        bail!(
            "{op} failed ({status}) on {}: {detail}{hint}",
            repo.api_host
        );
    }
    Ok(bytes)
}

fn extract_api_message(bytes: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        // Bitbucket: {"error": {"message": ...}}; Azure: {"message": ...}.
        if let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
        {
            return message.trim().chars().take(500).collect();
        }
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

fn scrub_secrets(text: &str, credential: Option<&Credential>) -> String {
    let mut out = text.to_string();
    if let Some(credential) = credential {
        for secret in credential.secrets() {
            if !secret.is_empty() {
                out = out.replace(&secret, "[redacted]");
            }
        }
        // Also scrub the encoded Authorization value a server might echo.
        let encoded = BASE64_STANDARD.encode(credential.header_value());
        out = out.replace(&encoded, "[redacted]");
    }
    out
}

// ---------------------------------------------------------------------------
// Listing reviews
// ---------------------------------------------------------------------------

async fn reviews_with(
    repo: &ValidatedRepo,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<Vec<Review>> {
    match repo.kind {
        ForgeKind::BitbucketCloud => {
            let op = "Bitbucket Cloud pull request list";
            let limit = LIST_LIMIT.to_string();
            let params: Vec<(&str, &str)> = vec![
                ("state", "OPEN"),
                ("pagelen", limit.as_str()),
                ("sort", "-updated_on"),
            ];
            let target = format!(
                "{}/pullrequests{}",
                bitbucket_repo_path(repo),
                query_string(&params)
            );
            let bytes = send_bounded(
                client,
                repo,
                Method::GET,
                &target,
                None,
                "application/json",
                credential,
                max_bytes,
                op,
            )
            .await?;
            let items = parse_bitbucket_reviews(&bytes, repo)?;
            tracing::debug!(count = items.len(), host = %repo.api_host, "parsed review list");
            Ok(items)
        }
        ForgeKind::AzureDevOpsServices => {
            let op = "Azure DevOps pull request list";
            let limit = LIST_LIMIT.to_string();
            let mut params = azure_default_query();
            params.push(("searchCriteria.status", "active".to_string()));
            params.push(("searchCriteria.top", limit));
            let params: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let target = format!(
                "{}/_apis/git/repositories/{}/pullrequests{}",
                azure_project_path(repo),
                encode_segment(repo.name()),
                query_string(&params)
            );
            let bytes = send_bounded(
                client,
                repo,
                Method::GET,
                &target,
                None,
                "application/json",
                credential,
                max_bytes,
                op,
            )
            .await?;
            let items = parse_azure_reviews(&bytes, repo)?;
            tracing::debug!(count = items.len(), host = %repo.api_host, "parsed review list");
            Ok(items)
        }
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.is_empty())
}

/// Prefer a server-supplied web URL only when it is on exactly the
/// repository origin; otherwise construct it from the base URL (which is
/// already authority-checked) so a hostile/compromised answer cannot
/// bounce the caller to another origin.
fn origin_checked_url(repo: &ValidatedRepo, server_url: Option<&str>, fallback: String) -> String {
    if let Some(server_url) = server_url.map(str::trim).filter(|u| !u.is_empty()) {
        if let Ok(parsed) = Url::parse(server_url) {
            if parsed.origin() == repo.base.origin()
                && parsed.username().is_empty()
                && parsed.password().is_none()
            {
                return server_url.to_string();
            }
        }
    }
    fallback
}

fn bitbucket_pr_fallback_url(repo: &ValidatedRepo, id: i64) -> String {
    format!(
        "{}/{}/{}/pull-requests/{id}",
        repo.base_url.trim_end_matches('/'),
        encode_segment(&repo.repository_segments[0]),
        encode_segment(&repo.repository_segments[1])
    )
}

// -- Bitbucket Cloud shapes --

#[derive(Debug, Deserialize)]
struct RawBitbucketUser {
    #[serde(default)]
    nickname: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketBranchName {
    name: String,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketBranch {
    branch: RawBitbucketBranchName,
    #[serde(default)]
    commit: Option<RawBitbucketCommit>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketCommit {
    #[serde(default)]
    hash: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketLink {
    #[serde(default)]
    href: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketLinks {
    #[serde(default)]
    html: Option<RawBitbucketLink>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketPullRequest {
    id: i64,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    draft: Option<bool>,
    #[serde(default)]
    author: Option<RawBitbucketUser>,
    #[serde(default)]
    created_on: Option<String>,
    #[serde(default)]
    updated_on: Option<String>,
    source: RawBitbucketBranch,
    destination: RawBitbucketBranch,
    #[serde(default)]
    links: Option<RawBitbucketLinks>,
    #[serde(default)]
    reviewers: Option<Vec<RawBitbucketUser>>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketPullRequestPage {
    values: Vec<RawBitbucketPullRequest>,
}

fn bitbucket_author(user: Option<RawBitbucketUser>) -> Option<crate::forge::Author> {
    let user = user?;
    let display_name = nonempty(user.display_name);
    let login = nonempty(user.nickname)
        .or_else(|| display_name.clone())
        .unwrap_or_default();
    let name = display_name.filter(|name| name != &login);
    if login.is_empty() && name.is_none() {
        None
    } else {
        Some(crate::forge::Author { login, name })
    }
}

fn parse_bitbucket_reviews(bytes: &[u8], repo: &ValidatedRepo) -> Result<Vec<Review>> {
    let page: RawBitbucketPullRequestPage = serde_json::from_slice(bytes).context(
        "Bitbucket Cloud returned unexpected pull request output (expected a JSON object with a values array of pull requests)",
    )?;
    Ok(page
        .values
        .into_iter()
        .map(|r| {
            let fallback = bitbucket_pr_fallback_url(repo, r.id);
            let server_url = r
                .links
                .as_ref()
                .and_then(|links| links.html.as_ref())
                .and_then(|html| html.href.as_deref());
            Review {
                number: r.id,
                title: r.title,
                url: origin_checked_url(repo, server_url, fallback),
                state: match r
                    .state
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_uppercase()
                    .as_str()
                {
                    "MERGED" => "MERGED",
                    "DECLINED" | "SUPERSEDED" => "CLOSED",
                    // Upstream treats an absent/unknown state as open.
                    _ => "OPEN",
                }
                .to_string(),
                is_draft: r.draft.unwrap_or(false),
                author: bitbucket_author(r.author),
                created_at: r.created_on,
                updated_at: r.updated_on,
                head_ref_name: nonempty(Some(r.source.branch.name)),
                base_ref_name: nonempty(Some(r.destination.branch.name)),
                labels: Vec::new(),
                mergeable: None,
                review_decision: None,
                check_summary: None,
                body: r.description,
                review_request_logins: Vec::new(),
                latest_review_logins: Vec::new(),
            }
        })
        .collect())
}

// -- Azure DevOps Services shapes --

#[derive(Debug, Deserialize)]
struct RawAzureIdentity {
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
    #[serde(rename = "uniqueName", default)]
    unique_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAzureLabel {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAzureProjectRef {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAzureRepositoryRef {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "webUrl", default)]
    web_url: Option<String>,
    #[serde(default)]
    project: Option<RawAzureProjectRef>,
}

#[derive(Debug, Deserialize)]
struct RawAzureWebLink {
    #[serde(default)]
    href: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawAzureLinks {
    #[serde(default)]
    web: Option<RawAzureWebLink>,
}

#[derive(Debug, Deserialize)]
struct RawAzureCommitRef {
    #[serde(rename = "commitId", default)]
    commit_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAzurePullRequest {
    pull_request_id: i64,
    title: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    is_draft: Option<bool>,
    #[serde(default)]
    merge_status: Option<String>,
    #[serde(default)]
    created_by: Option<RawAzureIdentity>,
    source_ref_name: String,
    target_ref_name: String,
    #[serde(default)]
    reviewers: Option<Vec<RawAzureIdentity>>,
    #[serde(default, rename = "lastMergeSourceCommit")]
    last_merge_source_commit: Option<RawAzureCommitRef>,
    #[serde(default)]
    creation_date: Option<String>,
    #[serde(default)]
    closed_date: Option<String>,
    #[serde(default)]
    labels: Option<Vec<RawAzureLabel>>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    repository: Option<RawAzureRepositoryRef>,
    #[serde(default, rename = "_links")]
    links: Option<RawAzureLinks>,
}

fn azure_author(identity: Option<RawAzureIdentity>) -> Option<crate::forge::Author> {
    let identity = identity?;
    let display_name = nonempty(identity.display_name);
    let login = nonempty(identity.unique_name)
        .or_else(|| display_name.clone())
        .unwrap_or_default();
    let name = display_name.filter(|name| name != &login);
    if login.is_empty() && name.is_none() {
        None
    } else {
        Some(crate::forge::Author { login, name })
    }
}

fn trimmed_str(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Azure reports full ref names (`refs/heads/feature/x`); the forge
/// shape carries the branch name.
fn normalize_ref_name(value: &str) -> String {
    let trimmed = value.trim();
    trimmed
        .strip_prefix("refs/heads/")
        .unwrap_or(trimmed)
        .to_string()
}

/// The `{organization}`-scoped web origin Azure REST URLs imply, for
/// the `_apis` URLs it returns (`…/{org}/_apis/git/…` on dev.azure.com,
/// the bare origin on legacy hosts). `None` for anything else.
fn organization_base_from_rest_url(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    let segments: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    if !segments.iter().any(|s| s.eq_ignore_ascii_case("_apis")) {
        return None;
    }
    let hostname = url.host_str()?.to_ascii_lowercase();
    if hostname == "dev.azure.com" {
        let organization = segments.first()?;
        Some(format!(
            "{}/{}",
            url.origin().ascii_serialization(),
            organization
        ))
    } else if hostname.ends_with(".visualstudio.com") {
        Some(url.origin().ascii_serialization())
    } else {
        None
    }
}

fn azure_pr_url(repo: &ValidatedRepo, raw: &RawAzurePullRequest, id: i64) -> String {
    let fallback = format!("{}/pullrequest/{id}", repo.base_url.trim_end_matches('/'));
    let web_link = raw
        .links
        .as_ref()
        .and_then(|links| links.web.as_ref())
        .and_then(|web| web.href.as_deref());
    if let Some(url) = nonempty(web_link.map(str::to_string)) {
        let checked = origin_checked_url(repo, Some(&url), fallback.clone());
        if checked != fallback {
            return checked;
        }
    }
    if let Some(web_url) = raw
        .repository
        .as_ref()
        .and_then(|repository| repository.web_url.as_deref())
    {
        let candidate = format!("{}/pullrequest/{id}", web_url.trim_end_matches('/'));
        let checked = origin_checked_url(repo, Some(&candidate), fallback.clone());
        if checked != fallback {
            return checked;
        }
    }
    // Payload-derived construction (upstream's behaviour when Azure
    // reports no web link), still pinned to the repository origin.
    if let Some(org_base) = organization_base_from_rest_url(raw.url.as_deref()) {
        let project_name = raw
            .repository
            .as_ref()
            .and_then(|repository| repository.project.as_ref())
            .and_then(|project| project.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let repository_name = raw
            .repository
            .as_ref()
            .and_then(|repository| repository.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let (Some(project_name), Some(repository_name)) = (project_name, repository_name) {
            let candidate = format!(
                "{}/{}/_git/{}/pullrequest/{id}",
                org_base.trim_end_matches('/'),
                encode_segment(project_name),
                encode_segment(repository_name)
            );
            let checked = origin_checked_url(repo, Some(&candidate), fallback.clone());
            if checked != fallback {
                return checked;
            }
        }
    }
    fallback
}

fn azure_pull_request_to_review(repo: &ValidatedRepo, raw: RawAzurePullRequest) -> Option<Review> {
    let head = normalize_ref_name(&raw.source_ref_name);
    let base = normalize_ref_name(&raw.target_ref_name);
    if head.is_empty() || base.is_empty() {
        return None;
    }
    let state = match raw
        .status
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "completed" => "MERGED",
        "abandoned" => "CLOSED",
        // Upstream treats an absent/unknown status as open (active).
        _ => "OPEN",
    }
    .to_string();
    let url = azure_pr_url(repo, &raw, raw.pull_request_id);
    let labels = raw
        .labels
        .unwrap_or_default()
        .into_iter()
        .filter_map(|label| trimmed_str(label.name))
        .collect();
    let mergeable = match raw.merge_status.as_deref().map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("succeeded") => Some("MERGEABLE".to_string()),
        Some(value)
            if value.eq_ignore_ascii_case("conflicts")
                || value.eq_ignore_ascii_case("failure")
                || value.eq_ignore_ascii_case("rejectedbypolicy") =>
        {
            Some("CONFLICTING".to_string())
        }
        Some(_) => Some("UNKNOWN".to_string()),
        None => None,
    };
    Some(Review {
        number: raw.pull_request_id,
        title: raw.title,
        url,
        state,
        is_draft: raw.is_draft.unwrap_or(false),
        author: azure_author(raw.created_by),
        created_at: raw.creation_date.clone(),
        updated_at: raw.closed_date.clone().or(raw.creation_date),
        head_ref_name: Some(head),
        base_ref_name: Some(base),
        labels,
        mergeable,
        review_decision: None,
        check_summary: None,
        body: raw.description,
        review_request_logins: Vec::new(),
        latest_review_logins: Vec::new(),
    })
}

/// Azure REST answers `{count, value: [...]}`; `az` answers a bare
/// array. Accept both (upstream decodes the array form).
fn azure_value_entries(bytes: &[u8], context: &str) -> Result<Vec<Value>> {
    let value: Value = serde_json::from_slice(bytes)
        .with_context(|| format!("Azure DevOps returned unexpected {context} output (expected a JSON array or an object with a value array)"))?;
    match value {
        Value::Array(items) => Ok(items),
        Value::Object(mut map) => match map.remove("value") {
            Some(Value::Array(items)) => Ok(items),
            _ => bail!(
                "Azure DevOps returned unexpected {context} output (expected a JSON array or an object with a value array)"
            ),
        },
        _ => bail!(
            "Azure DevOps returned unexpected {context} output (expected a JSON array or an object with a value array)"
        ),
    }
}

fn parse_azure_reviews(bytes: &[u8], repo: &ValidatedRepo) -> Result<Vec<Review>> {
    let entries = azure_value_entries(bytes, "pull request")?;
    // Upstream skips rows it cannot decode rather than failing the list.
    Ok(entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<RawAzurePullRequest>(entry).ok())
        .filter_map(|raw| azure_pull_request_to_review(repo, raw))
        .collect())
}

// ---------------------------------------------------------------------------
// Listing issues (Azure work items; Bitbucket unavailable)
// ---------------------------------------------------------------------------

async fn issues_with(
    repo: &ValidatedRepo,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<Vec<Issue>> {
    match repo.kind {
        ForgeKind::BitbucketCloud => bail!("{BITBUCKET_ISSUES_UNAVAILABLE}"),
        ForgeKind::AzureDevOpsServices => {
            azure_issues_with(repo, client, credential, max_bytes).await
        }
    }
}

/// Azure's stock finished states, used when a project's work item types
/// report none (mirrors upstream `STOCK_CLOSED_STATES`).
const STOCK_CLOSED_STATES: &[&str] = &["closed", "done", "removed", "resolved", "completed"];

/// Fields read for a work item row (upstream's list fields).
const WORK_ITEM_FIELDS: &[&str] = &[
    "System.Id",
    "System.Title",
    "System.State",
    "System.CreatedDate",
    "System.ChangedDate",
    "System.CreatedBy",
    "System.AssignedTo",
    "System.Tags",
    "System.TeamProject",
    "System.WorkItemType",
    "System.Description",
    "Microsoft.VSTS.Common.ClosedDate",
];

#[derive(Debug, Deserialize)]
struct RawWorkItemTypeState {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    category: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawWorkItemType {
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "isDisabled", default)]
    is_disabled: Option<bool>,
    #[serde(default)]
    states: Option<Vec<RawWorkItemTypeState>>,
}

async fn fetch_work_item_types(
    repo: &ValidatedRepo,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
    op: &str,
) -> Result<Vec<RawWorkItemType>> {
    let query = azure_default_query();
    let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let target = format!(
        "{}/_apis/wit/workitemtypes{}",
        azure_project_path(repo),
        query_string(&params)
    );
    let bytes = send_bounded(
        client,
        repo,
        Method::GET,
        &target,
        None,
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await?;
    let entries = azure_value_entries(&bytes, "work item type")?;
    let mut types = Vec::new();
    for entry in entries {
        if let Ok(found) = serde_json::from_value::<RawWorkItemType>(entry) {
            types.push(found);
        }
    }
    Ok(types)
}

/// Finished state names (lower-cased) from the types' state categories;
/// the stock set when a project reports none.
fn closed_state_names(types: &[RawWorkItemType]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for work_item_type in types {
        for state in work_item_type.states.as_deref().unwrap_or(&[]) {
            let finished = state
                .category
                .as_deref()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("Resolved")
                || state
                    .category
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("Completed")
                || state
                    .category
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("Removed");
            if finished {
                if let Some(name) = trimmed_str(state.name.clone()) {
                    let lower = name.to_ascii_lowercase();
                    if !names.contains(&lower) {
                        names.push(lower);
                    }
                }
            }
        }
    }
    if names.is_empty() {
        names = STOCK_CLOSED_STATES.iter().map(|s| s.to_string()).collect();
    }
    names
}

/// WIQL string literals are single-quoted and escape a quote by doubling it.
fn wiql_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn wiql_open_query(project: &str, closed_states: &[String]) -> String {
    let mut query = format!(
        "SELECT [System.Id] FROM WorkItems WHERE [System.TeamProject] = {}",
        wiql_quoted(project)
    );
    if !closed_states.is_empty() {
        let closed = closed_states
            .iter()
            .map(|state| wiql_quoted(state))
            .collect::<Vec<_>>()
            .join(", ");
        query.push_str(&format!(" AND [System.State] NOT IN ({closed})"));
    }
    query.push_str(" ORDER BY [System.ChangedDate] DESC");
    query
}

#[derive(Debug, Deserialize)]
struct RawWiql {
    #[serde(rename = "workItems", default)]
    work_items: Option<Vec<RawWiqlItem>>,
}

#[derive(Debug, Deserialize)]
struct RawWiqlItem {
    id: i64,
}

#[derive(Debug, Deserialize)]
struct RawWorkItemFields {
    #[serde(rename = "System.Title", default)]
    title: Option<String>,
    #[serde(rename = "System.State", default)]
    state: Option<String>,
    #[serde(rename = "System.CreatedDate", default)]
    created_date: Option<String>,
    #[serde(rename = "System.ChangedDate", default)]
    changed_date: Option<String>,
    #[serde(rename = "System.Description", default)]
    description: Option<String>,
    #[serde(rename = "Microsoft.VSTS.TCM.ReproSteps", default)]
    repro_steps: Option<String>,
    #[serde(rename = "System.Tags", default)]
    tags: Option<String>,
    #[serde(rename = "System.TeamProject", default)]
    team_project: Option<String>,
    #[serde(rename = "System.WorkItemType", default)]
    work_item_type: Option<String>,
    #[serde(rename = "System.CreatedBy", default)]
    created_by: Option<Value>,
    #[serde(rename = "System.AssignedTo", default)]
    assigned_to: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct RawWorkItem {
    id: i64,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    fields: Option<RawWorkItemFields>,
}

/// A work-item identity, as an object (`uniqueName`/`displayName`) or a
/// plain string a project rule left behind.
fn work_item_actor(value: Option<Value>) -> Option<crate::forge::Author> {
    let value = value?;
    let (login, name) = match &value {
        Value::String(text) => (trimmed_str(Some(text.clone())), None),
        Value::Object(map) => {
            let display = map
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::to_string);
            let unique = map
                .get("uniqueName")
                .and_then(Value::as_str)
                .map(str::to_string);
            let display = trimmed_str(display);
            let login = trimmed_str(unique).or_else(|| display.clone());
            (login, display)
        }
        _ => (None, None),
    };
    let login = login.unwrap_or_default();
    let name = name.filter(|name| name != &login);
    if login.is_empty() && name.is_none() {
        None
    } else {
        Some(crate::forge::Author { login, name })
    }
}

fn azure_tags(tags: Option<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in tags.unwrap_or_default().split(';') {
        let tag = part.trim().to_string();
        if !tag.is_empty() && !out.contains(&tag) {
            out.push(tag);
        }
    }
    out
}

/// The browser URL for a work item: Azure's REST `url` rewritten to the
/// board page upstream builds, or the same shape built from the API
/// base when the reported URL is not on this origin.
fn azure_work_item_url(
    repo: &ValidatedRepo,
    api_url: Option<&str>,
    id: i64,
    project: Option<&str>,
) -> String {
    let project = project
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| repo.project());
    let fallback = format!(
        "{}/{}/_workitems/edit/{id}",
        repo.api_base_url.trim_end_matches('/'),
        encode_segment(project)
    );
    if let Some(raw) = api_url.map(str::trim).filter(|u| !u.is_empty()) {
        if let Ok(url) = Url::parse(raw) {
            if url.origin() == repo.api_base.origin()
                && url
                    .path()
                    .to_ascii_lowercase()
                    .contains("/_apis/wit/workitems/")
            {
                let hostname = hostname_of_authority(&repo.api_host);
                return if hostname.ends_with(".visualstudio.com") {
                    format!(
                        "{}/{}/_workitems/edit/{id}",
                        url.origin().ascii_serialization(),
                        encode_segment(project)
                    )
                } else {
                    format!(
                        "{}/{}/{}/_workitems/edit/{id}",
                        url.origin().ascii_serialization(),
                        encode_segment(repo.organization()),
                        encode_segment(project)
                    )
                };
            }
        }
    }
    fallback
}

fn work_item_to_issue(
    repo: &ValidatedRepo,
    raw: RawWorkItem,
    closed_states: &HashSet<String>,
) -> Option<Issue> {
    let fields = raw.fields?;
    let title = trimmed_str(fields.title)?;
    let created_at = trimmed_str(fields.created_date)?;
    if raw.id <= 0 {
        return None;
    }
    let updated_at = trimmed_str(fields.changed_date.clone()).unwrap_or_else(|| created_at.clone());
    let project = trimmed_str(fields.team_project.clone());
    let url = azure_work_item_url(repo, raw.url.as_deref(), raw.id, project.as_deref());
    // A Bug keeps its text in Repro Steps where other types use
    // Description; mirror upstream's field choice.
    let description = trimmed_str(fields.description.clone());
    let repro_steps = trimmed_str(fields.repro_steps.clone());
    let is_bug = fields
        .work_item_type
        .as_deref()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("bug");
    let body = if description.is_none() && (is_bug || repro_steps.is_some()) {
        repro_steps.unwrap_or_default()
    } else {
        fields.description.unwrap_or_default()
    };
    let state_name = fields
        .state
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let author = work_item_actor(fields.created_by);
    let assignees = work_item_actor(fields.assigned_to)
        .map(|actor| actor.login)
        .filter(|login| !login.is_empty())
        .into_iter()
        .collect();
    Some(Issue {
        number: raw.id,
        title,
        url,
        state: if closed_states.contains(&state_name) {
            "CLOSED".to_string()
        } else {
            "OPEN".to_string()
        },
        author,
        created_at: Some(created_at),
        updated_at: Some(updated_at),
        labels: azure_tags(fields.tags),
        assignees,
        body: Some(body),
    })
}

fn parse_work_items(
    bytes: &[u8],
    repo: &ValidatedRepo,
    closed_states: &HashSet<String>,
) -> Result<Vec<Issue>> {
    let entries = azure_value_entries(bytes, "work item")?;
    // Upstream skips rows it cannot place (no title, dates, or link).
    Ok(entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<RawWorkItem>(entry).ok())
        .filter_map(|raw| work_item_to_issue(repo, raw, closed_states))
        .collect())
}

async fn azure_issues_with(
    repo: &ValidatedRepo,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<Vec<Issue>> {
    let op = "Azure DevOps work item list";
    let types = fetch_work_item_types(repo, client, credential, max_bytes, op).await?;
    let closed = closed_state_names(&types);
    let closed_set: HashSet<String> = closed.iter().cloned().collect();

    let query = azure_default_query();
    let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let wiql_target = format!(
        "{}/_apis/wit/wiql{}",
        azure_project_path(repo),
        query_string(&params)
    );
    let wiql_body = json!({ "query": wiql_open_query(repo.project(), &closed) });
    let wiql_bytes = send_bounded(
        client,
        repo,
        Method::POST,
        &wiql_target,
        Some(&wiql_body),
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await?;
    let wiql: RawWiql = serde_json::from_slice(&wiql_bytes)
        .context("Azure DevOps work item list returned unexpected WIQL output (expected workItems with id for each work item)")?;
    let ids: Vec<i64> = wiql
        .work_items
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.id)
        .filter(|id| *id > 0)
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let batch_target = format!(
        "{}/_apis/wit/workitemsbatch{}",
        azure_project_path(repo),
        query_string(&params)
    );
    let batch_body = json!({ "ids": ids, "fields": WORK_ITEM_FIELDS });
    let batch_bytes = send_bounded(
        client,
        repo,
        Method::POST,
        &batch_target,
        Some(&batch_body),
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await?;
    let items = parse_work_items(&batch_bytes, repo, &closed_set)?;
    tracing::debug!(count = items.len(), host = %repo.api_host, "parsed work item list");
    Ok(items)
}

// ---------------------------------------------------------------------------
// Creation
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RawBitbucketMainBranch {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketRepository {
    #[serde(default)]
    mainbranch: Option<Option<RawBitbucketMainBranch>>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketDevelopment {
    #[serde(default)]
    branch: Option<Option<RawBitbucketMainBranch>>,
    #[serde(default)]
    is_valid: Option<bool>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    use_mainbranch: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketBranchingModel {
    #[serde(default)]
    development: Option<RawBitbucketDevelopment>,
}

#[derive(Debug, Deserialize)]
struct RawBitbucketCreated {
    id: i64,
    #[serde(default)]
    links: Option<RawBitbucketLinks>,
}

#[derive(Debug, Deserialize)]
struct RawAzureRepository {
    #[serde(rename = "defaultBranch", default)]
    default_branch: Option<String>,
}

async fn bitbucket_default_branch(
    client: &Client,
    repo: &ValidatedRepo,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<String> {
    let op = "Bitbucket Cloud repository read";
    let bytes = send_bounded(
        client,
        repo,
        Method::GET,
        &bitbucket_repo_path(repo),
        None,
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await?;
    let raw: RawBitbucketRepository = serde_json::from_slice(&bytes)
        .with_context(|| format!("{op} returned unexpected output (expected mainbranch)"))?;
    let main_branch = raw
        .mainbranch
        .flatten()
        .and_then(|branch| trimmed_str(branch.name));

    // Upstream falls back to the branching model's development branch
    // when it is valid and does not defer to the main branch.
    let branching_bytes = send_bounded(
        client,
        repo,
        Method::GET,
        &format!("{}/branching-model", bitbucket_repo_path(repo)),
        None,
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await;
    let development_branch = match branching_bytes {
        Ok(bytes) => {
            let model: RawBitbucketBranchingModel = serde_json::from_slice(&bytes)
                .with_context(|| format!("{op} returned unexpected branching-model output"))?;
            let development = model.development;
            match development {
                None => None,
                Some(development)
                    if development.use_mainbranch == Some(true)
                        || development.is_valid == Some(false) =>
                {
                    None
                }
                Some(development) => {
                    let nested = development
                        .branch
                        .flatten()
                        .and_then(|branch| trimmed_str(branch.name));
                    let named = trimmed_str(development.name);
                    nested.or(named).filter(|name| name != "null")
                }
            }
        }
        // The branching model is advisory; the main branch above stands.
        Err(_) => None,
    };

    let branch = development_branch.or(main_branch).with_context(|| {
        format!(
            "could not determine the default branch of {} on {}; specify a base branch explicitly",
            repo.repository(),
            repo.api_host
        )
    })?;
    validate_branch_name(&branch)
        .with_context(|| format!("server-reported default branch {branch:?} is not usable"))?;
    Ok(branch)
}

async fn azure_default_branch(
    client: &Client,
    repo: &ValidatedRepo,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<String> {
    let op = "Azure DevOps repository read";
    let query = azure_default_query();
    let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let target = format!(
        "{}/_apis/git/repositories/{}{}",
        azure_project_path(repo),
        encode_segment(repo.name()),
        query_string(&params)
    );
    let bytes = send_bounded(
        client,
        repo,
        Method::GET,
        &target,
        None,
        "application/json",
        credential,
        max_bytes,
        op,
    )
    .await?;
    let raw: RawAzureRepository = serde_json::from_slice(&bytes)
        .with_context(|| format!("{op} returned unexpected output (expected defaultBranch)"))?;
    let branch = trimmed_str(raw.default_branch)
        .map(|branch| normalize_ref_name(&branch))
        .filter(|branch| !branch.is_empty())
        .with_context(|| {
            format!(
                "could not determine the default branch of {} on {}; specify a base branch explicitly",
                repo.repository(),
                repo.api_host
            )
        })?;
    validate_branch_name(&branch)
        .with_context(|| format!("server-reported default branch {branch:?} is not usable"))?;
    Ok(branch)
}

async fn create_review_with(
    cwd: &Path,
    repo: &ValidatedRepo,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
    git: &Path,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<String> {
    // Draft creation is not part of the Bitbucket contract followed
    // here; refuse before touching git or the network.
    if repo.kind == ForgeKind::BitbucketCloud && draft {
        bail!(
            "draft pull-request creation is not available for Bitbucket Cloud in this module \
             (the create contract sends no draft flag); create it as a regular pull request \
             and mark it draft on Bitbucket if needed — no pull request was created"
        );
    }
    if let Some(base) = base {
        validate_branch_name(base).with_context(|| format!("invalid base branch {base:?}"))?;
    }

    // The head must be a branch already known on the matching remote;
    // nothing here pushes, and this fails before any HTTP when it is not.
    let head = resolve_pushed_head(cwd, git, repo).await?;

    let target_branch = match base {
        Some(base) => base.to_string(),
        None => match repo.kind {
            ForgeKind::BitbucketCloud => {
                bitbucket_default_branch(client, repo, credential, max_bytes).await?
            }
            ForgeKind::AzureDevOpsServices => {
                azure_default_branch(client, repo, credential, max_bytes).await?
            }
        },
    };

    match repo.kind {
        ForgeKind::BitbucketCloud => {
            let op = "Bitbucket Cloud pull request creation";
            let payload = json!({
                "title": title,
                "description": body,
                "source": { "branch": { "name": head } },
                "destination": { "branch": { "name": target_branch } },
            });
            let target = format!("{}/pullrequests", bitbucket_repo_path(repo));
            let bytes = send_bounded(
                client,
                repo,
                Method::POST,
                &target,
                Some(&payload),
                "application/json",
                credential,
                max_bytes,
                op,
            )
            .await?;
            let raw: RawBitbucketCreated = serde_json::from_slice(&bytes).context(
                "Bitbucket Cloud reported success but returned unexpected pull request output (expected id)",
            )?;
            let fallback = bitbucket_pr_fallback_url(repo, raw.id);
            let server_url = raw
                .links
                .as_ref()
                .and_then(|links| links.html.as_ref())
                .and_then(|html| html.href.as_deref());
            Ok(origin_checked_url(repo, server_url, fallback))
        }
        ForgeKind::AzureDevOpsServices => {
            let op = "Azure DevOps pull request creation";
            let query = azure_default_query();
            let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let payload = json!({
                "sourceRefName": format!("refs/heads/{head}"),
                "targetRefName": format!("refs/heads/{target_branch}"),
                "title": title,
                "description": body,
                "isDraft": draft,
            });
            let target = format!(
                "{}/_apis/git/repositories/{}/pullrequests{}",
                azure_project_path(repo),
                encode_segment(repo.name()),
                query_string(&params)
            );
            let bytes = send_bounded(
                client,
                repo,
                Method::POST,
                &target,
                Some(&payload),
                "application/json",
                credential,
                max_bytes,
                op,
            )
            .await?;
            let raw: RawAzurePullRequest = serde_json::from_slice(&bytes).context(
                "Azure DevOps reported success but returned unexpected pull request output (expected pullRequestId)",
            )?;
            Ok(azure_pr_url(repo, &raw, raw.pull_request_id))
        }
    }
}

/// Work item types in upstream's creation preference order.
const CREATE_WORK_ITEM_TYPES: &[&str] =
    &["Issue", "Bug", "Task", "User Story", "Product Backlog Item"];

fn pick_create_work_item_type(types: &[RawWorkItemType]) -> Result<String> {
    for preferred in CREATE_WORK_ITEM_TYPES {
        if let Some(found) = types.iter().find(|candidate| {
            candidate.is_disabled != Some(true)
                && candidate
                    .name
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case(preferred)
        }) {
            return Ok(found.name.clone().unwrap_or_default().trim().to_string());
        }
    }
    bail!(
        "no enabled work item type to create (expected one of {})",
        CREATE_WORK_ITEM_TYPES.join(", ")
    )
}

/// `$Issue`, `$User%20Story`, … — the `$` stays literal, the rest is
/// segment-encoded.
fn encode_work_item_type_segment(work_item_type: &str) -> String {
    let mut out = String::from("$");
    for ch in work_item_type.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(ch),
            _ => {
                for byte in ch.to_string().bytes() {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
        }
    }
    out
}

async fn create_issue_with(
    repo: &ValidatedRepo,
    title: &str,
    body: &str,
    client: &Client,
    credential: Option<&Credential>,
    max_bytes: usize,
) -> Result<String> {
    match repo.kind {
        ForgeKind::BitbucketCloud => bail!("{BITBUCKET_ISSUES_UNAVAILABLE}"),
        ForgeKind::AzureDevOpsServices => {
            let op = "Azure DevOps work item creation";
            let types = fetch_work_item_types(repo, client, credential, max_bytes, op).await?;
            let work_item_type = pick_create_work_item_type(&types)?;

            let mut patch = vec![json!({
                "op": "add",
                "path": "/fields/System.Title",
                "value": title,
            })];
            if !body.is_empty() {
                patch.push(json!({
                    "op": "add",
                    "path": "/fields/System.Description",
                    "value": body,
                }));
            }
            let payload = Value::Array(patch);
            let query = azure_default_query();
            let params: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let target = format!(
                "{}/_apis/wit/workitems/{}{}",
                azure_project_path(repo),
                encode_work_item_type_segment(&work_item_type),
                query_string(&params)
            );
            let bytes = send_bounded(
                client,
                repo,
                Method::POST,
                &target,
                Some(&payload),
                "application/json-patch+json",
                credential,
                max_bytes,
                op,
            )
            .await?;
            let raw: RawWorkItem = serde_json::from_slice(&bytes).context(
                "Azure DevOps reported success but returned unexpected work item output (expected id)",
            )?;
            if raw.id <= 0 {
                bail!(
                    "Azure DevOps reported success but returned a work item without a valid id; refusing to guess the created URL"
                );
            }
            let project = raw
                .fields
                .as_ref()
                .and_then(|fields| fields.team_project.as_deref());
            Ok(azure_work_item_url(
                repo,
                raw.url.as_deref(),
                raw.id,
                project,
            ))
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

/// Remote name -> URL, preferring the fetch URL over a push URL.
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
            "could not determine the current branch in {} (detached HEAD or unborn branch); check out a branch that exists on a remote before creating a pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    if raw.truncated {
        bail!("git symbolic-ref output exceeded the {MAX_GIT_OUTPUT_BYTES}-byte limit");
    }
    let branch = String::from_utf8_lossy(&raw.stdout).trim().to_string();
    if branch.is_empty() {
        bail!(
            "could not determine the current branch in {} (detached HEAD); check out a branch that exists on a remote before creating a pull request — nothing was created or pushed",
            cwd.display()
        );
    }
    validate_branch_name(&branch)
        .with_context(|| format!("current branch {branch:?} is not usable"))?;
    Ok(branch)
}

fn same_repository(classified: &Repo, repo: &ValidatedRepo) -> bool {
    if classified.kind != repo.kind {
        return false;
    }
    match repo.kind {
        ForgeKind::BitbucketCloud => {
            let classified_segments: Vec<String> = classified
                .repository
                .split('/')
                .map(str::to_string)
                .collect();
            segments_equal_ci(&classified_segments, &repo.repository_segments)
        }
        // dev.azure.com and {org}.visualstudio.com are two spellings of
        // the same Services repository; the organization, project, and
        // repository names say whether it matches.
        ForgeKind::AzureDevOpsServices => {
            classified
                .organization
                .as_deref()
                .is_some_and(|org| org.eq_ignore_ascii_case(repo.organization()))
                && classified
                    .project
                    .as_deref()
                    .is_some_and(|project| project.eq_ignore_ascii_case(repo.project()))
                && classified.name.eq_ignore_ascii_case(repo.name())
        }
    }
}

fn remote_matches_repo(parsed: &ParsedRemote, repo: &ValidatedRepo) -> bool {
    if let Some(classified) = classify_remote(parsed) {
        return same_repository(&classified, repo);
    }
    // Fallback for caller-supplied repositories on non-canonical hosts
    // (loopback test servers): the remote must name this authority and
    // carry this repository's path.
    let parsed_host = parsed.hostname.as_str();
    let target_hosts = [
        hostname_of_authority(&repo.host),
        hostname_of_authority(&repo.api_host),
    ];
    if !target_hosts.iter().any(|host| host == parsed_host) {
        return false;
    }
    match repo.kind {
        ForgeKind::BitbucketCloud => strip_git_suffix_segments(&parsed.segments)
            .is_some_and(|segments| segments_equal_ci(&segments, &repo.repository_segments)),
        ForgeKind::AzureDevOpsServices => {
            let expected_https = vec![
                repo.organization().to_string(),
                repo.project().to_string(),
                "_git".to_string(),
                repo.name().to_string(),
            ];
            if segments_equal_ci(&parsed.segments, &expected_https) {
                return true;
            }
            let expected_legacy = vec![
                repo.project().to_string(),
                "_git".to_string(),
                repo.name().to_string(),
            ];
            segments_equal_ci(&parsed.segments, &expected_legacy)
        }
    }
}

/// The branch to use as the create head: a branch already known on the
/// remote that resolves to `repo`. Mirrors `crate::forge` /
/// `crate::extra_forges`: the configured upstream (verified against its
/// remote-tracking ref) wins, otherwise any remote-tracking ref for a
/// matching remote counts.
async fn resolve_pushed_head(cwd: &Path, git: &Path, repo: &ValidatedRepo) -> Result<String> {
    let branch = current_branch(cwd, git).await?;
    let not_known = || {
        anyhow::anyhow!(
            "branch {branch:?} is not known on any remote for {} (no configured upstream matching this repository and no remote-tracking ref for it); push it first, e.g. `git push -u origin {branch}`, then try again — this tool does not push, and no pull request was created",
            repo.repository()
        )
    };
    let remote_list = remotes(cwd, git).await?;
    let parsing: Vec<(String, ParsedRemote)> = remote_list
        .iter()
        .filter_map(|(name, url)| parse_remote_url(url).map(|p| (name.clone(), p)))
        .collect();
    let matching: HashSet<&str> = parsing
        .iter()
        .filter(|(_, p)| remote_matches_repo(p, repo))
        .map(|(name, _)| name.as_str())
        .collect();
    if matching.is_empty() {
        return Err(not_known());
    }

    if let Some((remote_name, upstream_branch)) = upstream_remote_branch(cwd, git, &branch).await {
        if matching.contains(remote_name.as_str()) && upstream_branch == branch {
            let refname = format!("refs/remotes/{remote_name}/{upstream_branch}");
            if show_ref_exists(cwd, git, &refname).await {
                return Ok(upstream_branch);
            }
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
        if let Some((remote, branch)) = rest.split_once('/') {
            if !remote.is_empty() && !branch.is_empty() {
                out.push((remote.to_string(), branch.to_string()));
            }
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

    fn fake_env(pairs: &[(&str, &str)]) -> Box<dyn Fn(&str) -> Option<String> + Send + Sync> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Box::new(move |name| map.get(name).cloned())
    }

    fn empty_env() -> Box<dyn Fn(&str) -> Option<String> + Send + Sync> {
        fake_env(&[])
    }

    fn parsed(url: &str) -> ParsedRemote {
        parse_remote_url(url).expect("parse remote")
    }

    fn bitbucket_real_repo() -> Repo {
        Repo {
            kind: ForgeKind::BitbucketCloud,
            host: BITBUCKET_WEB_HOST.to_string(),
            api_host: BITBUCKET_API_HOST.to_string(),
            base_url: format!("https://{BITBUCKET_WEB_HOST}"),
            api_base_url: BITBUCKET_API_BASE_URL.to_string(),
            repository: "acme/web".to_string(),
            owner: "acme".to_string(),
            name: "web".to_string(),
            organization: None,
            project: None,
        }
    }

    fn azure_real_repo() -> Repo {
        Repo {
            kind: ForgeKind::AzureDevOpsServices,
            host: "dev.azure.com".to_string(),
            api_host: "dev.azure.com".to_string(),
            base_url: "https://dev.azure.com/acme/platform/_git/web".to_string(),
            api_base_url: "https://dev.azure.com/acme".to_string(),
            repository: "platform/web".to_string(),
            owner: "platform".to_string(),
            name: "web".to_string(),
            organization: Some("acme".to_string()),
            project: Some("platform".to_string()),
        }
    }

    fn azure_legacy_repo() -> Repo {
        Repo {
            kind: ForgeKind::AzureDevOpsServices,
            host: "acme.visualstudio.com".to_string(),
            api_host: "acme.visualstudio.com".to_string(),
            base_url: "https://acme.visualstudio.com/platform/_git/web".to_string(),
            api_base_url: "https://acme.visualstudio.com".to_string(),
            repository: "platform/web".to_string(),
            owner: "platform".to_string(),
            name: "web".to_string(),
            organization: Some("acme".to_string()),
            project: Some("platform".to_string()),
        }
    }

    fn stub_repo_for(kind: ForgeKind, base_url: &str) -> Repo {
        let url = Url::parse(base_url).expect("stub url");
        let authority = authority_of_url(&url);
        match kind {
            ForgeKind::BitbucketCloud => Repo {
                kind,
                host: authority.clone(),
                api_host: authority,
                base_url: base_url.trim_end_matches('/').to_string(),
                api_base_url: format!("{}/2.0", base_url.trim_end_matches('/')),
                repository: "acme/web".to_string(),
                owner: "acme".to_string(),
                name: "web".to_string(),
                organization: None,
                project: None,
            },
            ForgeKind::AzureDevOpsServices => Repo {
                kind,
                host: authority.clone(),
                api_host: authority,
                base_url: format!("{}/acme/platform/_git/web", base_url.trim_end_matches('/')),
                api_base_url: format!("{}/acme", base_url.trim_end_matches('/')),
                repository: "platform/web".to_string(),
                owner: "platform".to_string(),
                name: "web".to_string(),
                organization: Some("acme".to_string()),
                project: Some("platform".to_string()),
            },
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

    fn created_json(body: &str) -> StubResponse {
        StubResponse {
            status: 201,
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

    // -- fixtures (offline, modelled on upstream payloads) --

    const BITBUCKET_PRS: &str = r#"{
      "pagelen": 50,
      "size": 3,
      "values": [
        {
          "id": 7,
          "title": "Add the login page",
          "description": "Ships the page.",
          "state": "OPEN",
          "draft": true,
          "author": {"uuid": "{bilal}", "nickname": "bilal", "display_name": "Bilal Hassan"},
          "created_on": "2026-06-16T05:04:32+00:00",
          "updated_on": "2026-06-16T05:04:33+00:00",
          "source": {"branch": {"name": "feat/login"}, "repository": {"full_name": "acme/web"}},
          "destination": {"branch": {"name": "main"}, "repository": {"full_name": "acme/web"}},
          "links": {"html": {"href": "https://bitbucket.org/acme/web/pull-requests/7"}}
        },
        {
          "id": 3,
          "title": "Old merged work",
          "state": "MERGED",
          "author": {"nickname": "ana"},
          "created_on": "2026-05-01T09:00:00+00:00",
          "updated_on": "2026-05-02T09:00:00+00:00",
          "source": {"branch": {"name": "feat/old"}},
          "destination": {"branch": {"name": "main"}},
          "links": {"html": {"href": "https://bitbucket.org/acme/web/pull-requests/3"}}
        },
        {
          "id": 1,
          "title": "Declined experiment",
          "state": "DECLINED",
          "source": {"branch": {"name": "feat/exp"}},
          "destination": {"branch": {"name": "main"}},
          "links": {"html": {"href": "https://evil.example/acme/web/pull-requests/1"}}
        }
      ]
    }"#;

    const AZURE_PRS: &str = r#"{
      "count": 2,
      "value": [
        {
          "pullRequestId": 42,
          "title": "Add the change requests page",
          "description": "Ships the page.",
          "status": "active",
          "isDraft": false,
          "mergeStatus": "succeeded",
          "createdBy": {"displayName": "Bilal Hassan", "uniqueName": "bilal@acme.dev"},
          "sourceRefName": "refs/heads/feat/page",
          "targetRefName": "refs/heads/main",
          "creationDate": "2026-07-01T00:00:00Z",
          "closedDate": null,
          "url": "https://dev.azure.com/acme/_apis/git/repositories/6f9c9b7f-0000-0000-0000-000000000000/pullRequests/42",
          "repository": {"name": "web", "project": {"name": "platform"}},
          "labels": [{"id": "4f1c", "name": "release-1.0", "active": true, "url": null}]
        },
        {
          "pullRequestId": 9,
          "title": "Finished work",
          "status": "completed",
          "isDraft": false,
          "sourceRefName": "refs/heads/feat/done",
          "targetRefName": "refs/heads/main",
          "creationDate": "2026-06-01T00:00:00Z",
          "closedDate": "2026-06-02T00:00:00Z",
          "repository": {"name": "web", "webUrl": "https://dev.azure.com/acme/platform/_git/web", "project": {"name": "platform"}}
        },
        {}
      ]
    }"#;

    const WORK_ITEM_TYPES: &str = r#"{
      "count": 2,
      "value": [
        {"name": "Issue", "isDisabled": false, "states": [
          {"name": "New", "category": "Proposed"},
          {"name": "Active", "category": "InProgress"},
          {"name": "Closed", "category": "Completed"}
        ]},
        {"name": "Bug", "isDisabled": false, "states": [
          {"name": "Done", "category": "Resolved"}
        ]}
      ]
    }"#;

    const WIQL_IDS: &str = r#"{"workItems": [{"id": 101}, {"id": 102}]}"#;

    const WORK_ITEMS_BATCH: &str = r#"{
      "count": 2,
      "value": [
        {
          "id": 101,
          "url": "https://dev.azure.com/acme/_apis/wit/workItems/101",
          "fields": {
            "System.Title": "Login broken",
            "System.State": "Active",
            "System.CreatedDate": "2026-07-01T10:00:00Z",
            "System.ChangedDate": "2026-07-02T10:00:00Z",
            "Microsoft.VSTS.Common.ClosedDate": null,
            "System.Description": "500 on login",
            "System.Tags": "bug; website; bug",
            "System.TeamProject": "platform",
            "System.WorkItemType": "Issue",
            "System.CreatedBy": {"displayName": "Bilal Hassan", "uniqueName": "bilal@acme.dev"},
            "System.AssignedTo": {"displayName": "Ana A", "uniqueName": "ana@acme.dev"}
          }
        },
        {
          "id": 102,
          "url": "https://dev.azure.com/acme/_apis/wit/workItems/102",
          "fields": {
            "System.Title": "Crash on save",
            "System.State": "Done",
            "System.CreatedDate": "2026-07-01T11:00:00Z",
            "System.ChangedDate": "2026-07-03T10:00:00Z",
            "Microsoft.VSTS.Common.ClosedDate": "2026-07-03T10:00:00Z",
            "System.Tags": "",
            "System.TeamProject": "platform",
            "System.WorkItemType": "Bug",
            "Microsoft.VSTS.TCM.ReproSteps": "1. Open. 2. Save.",
            "System.CreatedBy": "carol@acme.dev"
          }
        }
      ]
    }"#;

    // -- pure tests --

    #[test]
    fn classify_known_hosts() {
        // Bitbucket Cloud: HTTPS, userinfo HTTPS, scp SSH on all three
        // Cloud SSH hosts, and ssh:// form.
        for url in [
            "https://bitbucket.org/acme/web.git",
            "https://user@bitbucket.org/acme/web",
            "git@bitbucket.org:acme/web.git",
            "git@ssh.bitbucket.org:acme/web.git",
            "git@altssh.bitbucket.org:acme/web",
            "ssh://git@ssh.bitbucket.org/acme/web.git",
        ] {
            let repo = classify_remote(&parsed(url)).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(repo.kind, ForgeKind::BitbucketCloud, "{url}");
            assert_eq!(repo.host, "bitbucket.org", "{url}");
            assert_eq!(repo.api_host, "api.bitbucket.org", "{url}");
            assert_eq!(repo.base_url, "https://bitbucket.org", "{url}");
            assert_eq!(repo.api_base_url, "https://api.bitbucket.org/2.0", "{url}");
            assert_eq!(repo.repository, "acme/web", "{url}");
            assert_eq!(repo.owner, "acme", "{url}");
            assert_eq!(repo.name, "web", "{url}");
        }

        // Azure HTTPS: full and shorthand dev.azure.com forms, legacy
        // host with and without DefaultCollection.
        for (url, host, project, repo_name) in [
            (
                "https://dev.azure.com/acme/platform/_git/web",
                "dev.azure.com",
                "platform",
                "web",
            ),
            (
                "https://dev.azure.com/acme/_git/web",
                "dev.azure.com",
                "web",
                "web",
            ),
            (
                "https://acme@dev.azure.com/acme/my%20project/_git/web",
                "dev.azure.com",
                "my project",
                "web",
            ),
            (
                "https://acme.visualstudio.com/platform/_git/web",
                "acme.visualstudio.com",
                "platform",
                "web",
            ),
            (
                "https://acme.visualstudio.com/DefaultCollection/platform/_git/web",
                "acme.visualstudio.com",
                "platform",
                "web",
            ),
        ] {
            let repo = classify_remote(&parsed(url)).unwrap_or_else(|| panic!("{url}"));
            assert_eq!(repo.kind, ForgeKind::AzureDevOpsServices, "{url}");
            assert_eq!(repo.host, host, "{url}");
            assert_eq!(repo.api_host, host, "{url}");
            assert_eq!(repo.organization.as_deref(), Some("acme"), "{url}");
            assert_eq!(repo.project.as_deref(), Some(project), "{url}");
            assert_eq!(repo.name, repo_name, "{url}");
            assert_eq!(repo.repository, format!("{project}/{repo_name}"), "{url}");
        }

        // Azure SSH: both v3 endpoints canonicalise to their web homes.
        let repo = classify_remote(&parsed("git@ssh.dev.azure.com:v3/acme/platform/web"))
            .expect("ssh.dev.azure.com v3");
        assert_eq!(repo.host, "dev.azure.com");
        assert_eq!(repo.api_base_url, "https://dev.azure.com/acme");
        assert_eq!(
            repo.base_url,
            "https://dev.azure.com/acme/platform/_git/web"
        );
        let repo = classify_remote(&parsed("git@vs-ssh.visualstudio.com:v3/acme/platform/web"))
            .expect("vs-ssh v3");
        assert_eq!(repo.host, "acme.visualstudio.com");
        assert_eq!(repo.api_base_url, "https://acme.visualstudio.com");
        assert_eq!(
            repo.base_url,
            "https://acme.visualstudio.com/platform/_git/web"
        );
        let repo = classify_remote(&parsed("ssh://git@ssh.dev.azure.com/v3/acme/platform/web"))
            .expect("ssh:// v3");
        assert_eq!(repo.repository, "platform/web");

        // Not recognised: Bitbucket Server-style label hosts, GitHub,
        // a dev.azure.com path without _git, a truncated v3 path, a
        // `@`-led Azure name, and a single-segment Bitbucket path.
        for url in [
            "https://bitbucket.example.com/acme/web.git",
            "https://notbitbucket.example.com/acme/web.git",
            "https://github.com/acme/web.git",
            "https://dev.azure.com/acme/platform/web",
            "git@ssh.dev.azure.com:v3/acme/platform",
            "https://dev.azure.com/acme/platform/_git/%40.env",
            "https://bitbucket.org/onlyone.git",
            "http://bitbucket.org/acme/web.git",
            "http://dev.azure.com/acme/platform/_git/web",
        ] {
            assert!(
                classify_remote(&parsed(url)).is_none(),
                "{url} must not classify"
            );
        }
    }

    #[test]
    fn token_resolution_is_host_bound() {
        // Bitbucket global bearer: canonical API host only.
        let env = fake_env(&[("T3CODE_BITBUCKET_ACCESS_TOKEN", "global-bearer")]);
        assert_eq!(
            resolve_credential(&bitbucket_real_repo(), &env),
            Some(Credential::Bearer("global-bearer".to_string()))
        );
        let mut custom = bitbucket_real_repo();
        custom.api_host = "api.example.com".to_string();
        custom.api_base_url = "https://api.example.com/2.0".to_string();
        assert_eq!(
            resolve_credential(&custom, &env),
            None,
            "global Bitbucket token must not leak to a custom API host"
        );
        let env = fake_env(&[
            ("T3CODE_BITBUCKET_ACCESS_TOKEN", "global-bearer"),
            ("WORKBENCH_BITBUCKET_TOKEN__API_EXAMPLE_COM", "host-bearer"),
        ]);
        assert_eq!(
            resolve_credential(&custom, &env),
            Some(Credential::Bearer("host-bearer".to_string()))
        );

        // Bitbucket Basic pair (email + API token), host-specific wins.
        let env = fake_env(&[
            ("WORKBENCH_BITBUCKET_EMAIL", "you@example.com"),
            ("WORKBENCH_BITBUCKET_API_TOKEN", "api-token"),
        ]);
        assert_eq!(
            resolve_credential(&bitbucket_real_repo(), &env),
            Some(Credential::Basic(
                "you@example.com".to_string(),
                "api-token".to_string()
            ))
        );
        assert_eq!(resolve_credential(&custom, &env), None);
        let env = fake_env(&[
            (
                "WORKBENCH_BITBUCKET_EMAIL__API_EXAMPLE_COM",
                "you@example.com",
            ),
            (
                "WORKBENCH_BITBUCKET_API_TOKEN__API_EXAMPLE_COM",
                "host-api-token",
            ),
        ]);
        assert_eq!(
            resolve_credential(&custom, &env),
            Some(Credential::Basic(
                "you@example.com".to_string(),
                "host-api-token".to_string()
            ))
        );

        // Azure PAT: global on dev.azure.com only, host-specific on the
        // legacy host.
        let env = fake_env(&[("AZURE_DEVOPS_PAT", "global-pat")]);
        assert_eq!(
            resolve_credential(&azure_real_repo(), &env),
            Some(Credential::AzurePat("global-pat".to_string()))
        );
        assert_eq!(
            resolve_credential(&azure_legacy_repo(), &env),
            None,
            "global Azure PAT must not leak to a legacy org host"
        );
        let env = fake_env(&[
            ("AZURE_DEVOPS_PAT", "global-pat"),
            (
                "WORKBENCH_AZURE_DEVOPS_TOKEN__ACME_VISUALSTUDIO_COM",
                "org-pat",
            ),
        ]);
        assert_eq!(
            resolve_credential(&azure_legacy_repo(), &env),
            Some(Credential::AzurePat("org-pat".to_string()))
        );
        let env = fake_env(&[
            ("AZURE_DEVOPS_PAT", "global-pat"),
            ("WORKBENCH_AZURE_DEVOPS_TOKEN__DEV_AZURE_COM", "host-pat"),
        ]);
        assert_eq!(
            resolve_credential(&azure_real_repo(), &env),
            Some(Credential::AzurePat("host-pat".to_string()))
        );
        let env = empty_env();
        assert_eq!(resolve_credential(&azure_real_repo(), &env), None);
        assert_eq!(
            host_token_env_name(ForgeKind::BitbucketCloud, "api.bitbucket.org"),
            "WORKBENCH_BITBUCKET_TOKEN__API_BITBUCKET_ORG"
        );
    }

    #[test]
    fn validate_repo_rejects_mismatched_origin_and_plaintext() {
        assert!(validate_repo(&bitbucket_real_repo()).is_ok());
        assert!(validate_repo(&azure_real_repo()).is_ok());
        assert!(validate_repo(&azure_legacy_repo()).is_ok());

        let mut repo = bitbucket_real_repo();
        repo.api_base_url = "https://api.evil.example/2.0".to_string();
        let err = validate_repo(&repo).expect_err("api authority mismatch");
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");

        let mut repo = azure_real_repo();
        repo.host = "dev.azure.com".to_string();
        repo.base_url = "https://evil.example/acme/platform/_git/web".to_string();
        let err = validate_repo(&repo).expect_err("web authority mismatch");
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");

        let mut repo = bitbucket_real_repo();
        repo.base_url = "http://bitbucket.org".to_string();
        let err = validate_repo(&repo).expect_err("plaintext");
        assert!(format!("{err:#}").contains("plaintext"), "{err:#}");

        let mut repo = azure_real_repo();
        repo.api_base_url = "https://user:pass@dev.azure.com/acme".to_string();
        let err = validate_repo(&repo).expect_err("embedded credentials");
        assert!(format!("{err:#}").contains("credentials"), "{err:#}");

        let mut repo = azure_real_repo();
        repo.project = Some("other".to_string());
        let err = validate_repo(&repo).expect_err("project mismatch");
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");

        let mut repo = azure_legacy_repo();
        repo.api_base_url = "https://other.visualstudio.com".to_string();
        let err = validate_repo(&repo).expect_err("legacy org mismatch");
        assert!(
            format!("{err:#}").contains("does not match")
                || format!("{err:#}").contains("organization"),
            "{err:#}"
        );

        let mut repo = bitbucket_real_repo();
        repo.repository = "acme".to_string();
        assert!(validate_repo(&repo).is_err(), "single segment rejected");
    }

    #[test]
    fn capability_report_matches_upstream_contract() {
        let bitbucket = bitbucket_real_repo().capabilities();
        assert!(bitbucket.detect && bitbucket.list_reviews && bitbucket.create_review);
        assert!(!bitbucket.create_draft_review);
        assert!(!bitbucket.list_issues && !bitbucket.create_issue);
        assert_eq!(bitbucket.unavailable.len(), 2);
        assert!(
            bitbucket
                .unavailable
                .iter()
                .any(|m| m.contains("no issue tracker"))
        );

        let azure = azure_real_repo().capabilities();
        assert!(azure.detect && azure.list_reviews && azure.create_review);
        assert!(azure.create_draft_review && azure.list_issues && azure.create_issue);
        assert!(azure.unavailable.is_empty());

        let encoded = serde_json::to_string(&azure).expect("encode");
        assert!(encoded.contains("\"azure-devops\""), "{encoded}");
        assert!(encoded.contains("\"kind\":\"azure-devops\""), "{encoded}");
        let decoded: Capabilities = serde_json::from_str(&encoded).expect("decode");
        assert_eq!(decoded, azure);
    }

    #[test]
    fn parse_bitbucket_payloads() {
        let repo = validate_repo(&bitbucket_real_repo()).expect("valid");
        let prs = parse_bitbucket_reviews(BITBUCKET_PRS.as_bytes(), &repo).expect("parse");
        assert_eq!(prs.len(), 3);
        let first = &prs[0];
        assert_eq!(first.number, 7);
        assert_eq!(first.state, "OPEN");
        assert!(first.is_draft);
        assert_eq!(first.url, "https://bitbucket.org/acme/web/pull-requests/7");
        assert_eq!(first.author.as_ref().expect("author").login, "bilal");
        assert_eq!(
            first.author.as_ref().expect("author").name.as_deref(),
            Some("Bilal Hassan")
        );
        assert_eq!(first.head_ref_name.as_deref(), Some("feat/login"));
        assert_eq!(first.base_ref_name.as_deref(), Some("main"));
        assert_eq!(first.body.as_deref(), Some("Ships the page."));
        assert_eq!(
            first.created_at.as_deref(),
            Some("2026-06-16T05:04:32+00:00")
        );
        assert_eq!(prs[1].state, "MERGED");
        assert_eq!(prs[2].state, "CLOSED", "DECLINED maps to closed");
        assert_eq!(
            prs[2].url, "https://bitbucket.org/acme/web/pull-requests/1",
            "off-origin server URL is replaced by the constructed one"
        );
        assert!(prs[2].author.is_none());

        assert!(parse_bitbucket_reviews(b"not json", &repo).is_err());
        assert!(parse_bitbucket_reviews(br#"{"values":[{"id":1}]}"#, &repo).is_err());
    }

    #[test]
    fn parse_azure_payloads() {
        let repo = validate_repo(&azure_real_repo()).expect("valid");
        let prs = parse_azure_reviews(AZURE_PRS.as_bytes(), &repo).expect("parse");
        assert_eq!(prs.len(), 2, "undecodable rows are skipped upstream-style");
        let first = &prs[0];
        assert_eq!(first.number, 42);
        assert_eq!(first.title, "Add the change requests page");
        assert_eq!(first.state, "OPEN");
        assert!(!first.is_draft);
        assert_eq!(
            first.url, "https://dev.azure.com/acme/platform/_git/web/pullrequest/42",
            "no web link: built from the REST URL's organization plus payload project/repo"
        );
        let author = first.author.as_ref().expect("author");
        assert_eq!(author.login, "bilal@acme.dev");
        assert_eq!(author.name.as_deref(), Some("Bilal Hassan"));
        assert_eq!(first.head_ref_name.as_deref(), Some("feat/page"));
        assert_eq!(first.base_ref_name.as_deref(), Some("main"));
        assert_eq!(first.labels, vec!["release-1.0".to_string()]);
        assert_eq!(first.mergeable.as_deref(), Some("MERGEABLE"));
        assert_eq!(first.body.as_deref(), Some("Ships the page."));
        assert_eq!(prs[1].state, "MERGED", "completed maps to merged");
        assert_eq!(
            prs[1].url, "https://dev.azure.com/acme/platform/_git/web/pullrequest/9",
            "repository webUrl plus the pull request ID"
        );

        // The bare-array (`az`) form decodes too.
        let bare = r#"[{"pullRequestId": 5, "title": "Bare", "status": "active", "sourceRefName": "refs/heads/x", "targetRefName": "refs/heads/main"}]"#;
        let prs = parse_azure_reviews(bare.as_bytes(), &repo).expect("parse bare");
        assert_eq!(prs.len(), 1);
        assert_eq!(
            prs[0].url,
            "https://dev.azure.com/acme/platform/_git/web/pullrequest/5"
        );

        assert!(parse_azure_reviews(b"not json", &repo).is_err());
        assert!(parse_azure_reviews(br#"{"nope": []}"#, &repo).is_err());
    }

    #[test]
    fn parse_work_item_payloads_and_closed_states() {
        let types: Vec<RawWorkItemType> =
            azure_value_entries(WORK_ITEM_TYPES.as_bytes(), "work item type")
                .expect("entries")
                .into_iter()
                .filter_map(|entry| serde_json::from_value(entry).ok())
                .collect();
        let closed = closed_state_names(&types);
        assert_eq!(closed, vec!["closed".to_string(), "done".to_string()]);

        let stock = closed_state_names(&[]);
        assert!(stock.contains(&"resolved".to_string()));

        let query = wiql_open_query("my proj'ect", &closed);
        assert!(
            query.contains("[System.TeamProject] = 'my proj''ect'"),
            "{query}"
        );
        assert!(
            query.contains("[System.State] NOT IN ('closed', 'done')"),
            "{query}"
        );

        let repo = validate_repo(&azure_real_repo()).expect("valid");
        let closed_set: HashSet<String> = closed.iter().cloned().collect();
        let issues =
            parse_work_items(WORK_ITEMS_BATCH.as_bytes(), &repo, &closed_set).expect("parse");
        assert_eq!(issues.len(), 2);
        let first = &issues[0];
        assert_eq!(first.number, 101);
        assert_eq!(first.title, "Login broken");
        assert_eq!(first.state, "OPEN");
        assert_eq!(
            first.url,
            "https://dev.azure.com/acme/platform/_workitems/edit/101"
        );
        assert_eq!(first.labels, vec!["bug".to_string(), "website".to_string()]);
        assert_eq!(first.assignees, vec!["ana@acme.dev".to_string()]);
        assert_eq!(
            first.author.as_ref().expect("author").login,
            "bilal@acme.dev"
        );
        assert_eq!(first.body.as_deref(), Some("500 on login"));
        let second = &issues[1];
        assert_eq!(second.state, "CLOSED", "Done is a finished category state");
        assert_eq!(
            second.body.as_deref(),
            Some("1. Open. 2. Save."),
            "Bug body falls back to Repro Steps"
        );
        assert_eq!(
            second.author.as_ref().expect("author").login,
            "carol@acme.dev"
        );
        assert!(second.labels.is_empty());

        assert!(parse_work_items(b"[]", &repo, &closed_set).is_ok());
        assert!(parse_work_items(b"not json", &repo, &closed_set).is_err());
    }

    #[test]
    fn encoding_and_type_selection() {
        assert_eq!(encode_segment("my project"), "my%20project");
        assert_eq!(encode_segment("group/sub"), "group%2Fsub");
        assert_eq!(encode_segment("plain-_.~1"), "plain-_.~1");
        assert_eq!(encode_work_item_type_segment("Issue"), "$Issue");
        assert_eq!(encode_work_item_type_segment("User Story"), "$User%20Story");

        let types: Vec<RawWorkItemType> =
            azure_value_entries(WORK_ITEM_TYPES.as_bytes(), "work item type")
                .expect("entries")
                .into_iter()
                .filter_map(|entry| serde_json::from_value(entry).ok())
                .collect();
        assert_eq!(pick_create_work_item_type(&types).expect("pick"), "Issue");
        let disabled_issue = azure_value_entries(
            br#"{"value": [{"name": "Issue", "isDisabled": true}, {"name": "Task"}]}"#,
            "work item type",
        )
        .expect("entries")
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<RawWorkItemType>(entry).ok())
        .collect::<Vec<_>>();
        assert_eq!(
            pick_create_work_item_type(&disabled_issue).expect("pick"),
            "Task"
        );
        assert!(pick_create_work_item_type(&[]).is_err());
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
        for bad in ["", "-x", "a//b", "a b", "a:b", ".x"] {
            assert!(validate_branch_name(bad).is_err(), "{bad}");
        }
    }

    // -- stub-backed integration tests --

    #[tokio::test]
    async fn bitbucket_listing_via_stub_sends_bearer_and_queries_open() {
        let stub = start_stub(|_| ok_json(BITBUCKET_PRS)).await;
        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::Bearer("test-token".to_string());

        let prs = reviews_with(&repo, &client, Some(&credential), MAX_RESPONSE_BYTES)
            .await
            .expect("list prs");
        assert_eq!(prs.len(), 3);
        // The stub origin is not bitbucket.org, so off-origin fixture
        // hrefs are replaced with stub-origin constructions.
        assert_eq!(
            prs[0].url,
            format!("{}/acme/web/pull-requests/7", stub.base_url)
        );
        assert_eq!(
            prs[2].url,
            format!("{}/acme/web/pull-requests/1", stub.base_url)
        );

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 1);
        let req = &recorded[0];
        assert_eq!(req.method, "GET");
        assert!(
            req.target
                .contains("/2.0/repositories/acme/web/pullrequests"),
            "{}",
            req.target
        );
        assert!(req.target.contains("state=OPEN"), "{}", req.target);
        assert!(req.target.contains("pagelen=50"), "{}", req.target);
        assert!(req.target.contains("sort=-updated_on"), "{}", req.target);
        assert_eq!(req.header("authorization"), Some("Bearer test-token"));
    }

    #[tokio::test]
    async fn azure_listing_via_stub_sends_pat_basic_and_queries_active() {
        let stub = start_stub(|_| ok_json(AZURE_PRS)).await;
        let repo = validate_repo(&stub_repo_for(
            ForgeKind::AzureDevOpsServices,
            &stub.base_url,
        ))
        .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::AzurePat("test-pat".to_string());

        let prs = reviews_with(&repo, &client, Some(&credential), MAX_RESPONSE_BYTES)
            .await
            .expect("list prs");
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].number, 42);

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 1);
        let req = &recorded[0];
        assert_eq!(req.method, "GET");
        assert!(
            req.target
                .contains("/acme/platform/_apis/git/repositories/web/pullrequests"),
            "{}",
            req.target
        );
        assert!(
            req.target.contains("searchCriteria.status=active"),
            "{}",
            req.target
        );
        assert!(
            req.target.contains("searchCriteria.top=50"),
            "{}",
            req.target
        );
        assert!(req.target.contains("api-version=7.1"), "{}", req.target);
        let expected = format!("Basic {}", BASE64_STANDARD.encode(":test-pat"));
        assert_eq!(req.header("authorization"), Some(expected.as_str()));
    }

    #[tokio::test]
    async fn bitbucket_issues_are_explicitly_unavailable_without_http() {
        let stub = start_stub(|_| ok_json("{}")).await;
        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let client = http_client().expect("client");

        let err = issues_with(&repo, &client, None, MAX_RESPONSE_BYTES)
            .await
            .expect_err("bitbucket issues unavailable");
        let message = format!("{err:#}");
        assert!(
            message.contains("not available for Bitbucket Cloud"),
            "{message}"
        );
        assert!(message.contains("no issue tracker"), "{message}");

        let err = create_issue_with(&repo, "Title", "Body", &client, None, MAX_RESPONSE_BYTES)
            .await
            .expect_err("bitbucket issue create unavailable");
        assert!(format!("{err:#}").contains("not available for Bitbucket Cloud"));

        let err = create_review_with(
            Path::new("."),
            &repo,
            "Title",
            "Body",
            None,
            true,
            Path::new("git"),
            &client,
            None,
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect_err("bitbucket draft unavailable");
        let message = format!("{err:#}");
        assert!(
            message.contains("draft pull-request creation is not available"),
            "{message}"
        );
        assert!(stub.recorded().is_empty(), "no HTTP request may be made");
    }

    #[tokio::test]
    async fn azure_issues_and_create_via_stub() {
        let stub = start_stub(|req| {
            if req.target.contains("workitemtypes") {
                ok_json(WORK_ITEM_TYPES)
            } else if req.target.contains("/wiql") {
                ok_json(WIQL_IDS)
            } else if req.target.contains("workitemsbatch") {
                ok_json(WORK_ITEMS_BATCH)
            } else if req.method == "POST" && req.target.contains("/workitems/") {
                created_json(
                    r#"{"id": 555, "url": "https://dev.azure.com/acme/_apis/wit/workItems/555", "fields": {"System.Title": "New bug", "System.TeamProject": "platform"}}"#,
                )
            } else {
                StubResponse {
                    status: 404,
                    headers: Vec::new(),
                    body: "{}".to_string(),
                }
            }
        })
        .await;
        let repo = validate_repo(&stub_repo_for(
            ForgeKind::AzureDevOpsServices,
            &stub.base_url,
        ))
        .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::AzurePat("test-pat".to_string());

        let issues = issues_with(&repo, &client, Some(&credential), MAX_RESPONSE_BYTES)
            .await
            .expect("list work items");
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[0].number, 101);

        let url = create_issue_with(
            &repo,
            "New bug",
            "It broke",
            &client,
            Some(&credential),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create work item");
        assert_eq!(
            url,
            format!("{}/acme/platform/_workitems/edit/555", stub.base_url)
        );

        let recorded = stub.recorded();
        // types, wiql, batch, types again, create.
        assert_eq!(recorded.len(), 5);
        let wiql = &recorded[1];
        assert_eq!(wiql.method, "POST");
        assert!(
            wiql.target.contains("/acme/platform/_apis/wit/wiql"),
            "{}",
            wiql.target
        );
        let wiql_body: Value = serde_json::from_str(&wiql.body).expect("wiql body");
        let query = wiql_body["query"].as_str().expect("query");
        assert!(query.contains("NOT IN ('closed', 'done')"), "{query}");
        let batch = &recorded[2];
        assert!(batch.target.contains("workitemsbatch"), "{}", batch.target);
        let batch_body: Value = serde_json::from_str(&batch.body).expect("batch body");
        assert_eq!(batch_body["ids"], json!([101, 102]));

        let create = &recorded[4];
        assert_eq!(create.method, "POST");
        assert!(
            create.target.contains("/wit/workitems/$Issue"),
            "{}",
            create.target
        );
        assert_eq!(
            create.header("content-type"),
            Some("application/json-patch+json")
        );
        let patch: Value = serde_json::from_str(&create.body).expect("patch body");
        assert_eq!(patch[0]["value"], json!("New bug"));
        assert_eq!(patch[0]["path"], json!("/fields/System.Title"));
        assert_eq!(patch[1]["value"], json!("It broke"));
        assert_eq!(patch[1]["path"], json!("/fields/System.Description"));
    }

    #[tokio::test]
    async fn redirect_oversized_and_auth_errors_are_refused_safely() {
        let stub = start_stub(|_| StubResponse {
            status: 302,
            headers: vec![(
                "location".to_string(),
                "https://evil.example/steal".to_string(),
            )],
            body: String::new(),
        })
        .await;
        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::Bearer("secret-token".to_string());
        let err = reviews_with(&repo, &client, Some(&credential), MAX_RESPONSE_BYTES)
            .await
            .expect_err("redirect must be refused");
        let message = format!("{err:#}");
        assert!(message.contains("redirects are not followed"), "{message}");
        assert!(!message.contains("secret-token"), "{message}");
        assert_eq!(stub.recorded().len(), 1, "exactly one request, no follow");

        let big = format!("[{}]", "x".repeat(10_000));
        let stub = start_stub(move |_| ok_json(&big.clone())).await;
        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let err = reviews_with(&repo, &client, None, 64)
            .await
            .expect_err("oversized");
        assert!(format!("{err:#}").contains("exceeded"), "{err:#}");

        let stub = start_stub(|_| StubResponse {
            status: 401,
            headers: Vec::new(),
            body: "{\"error\":{\"message\":\"401 for SECRET\"}}".to_string(),
        })
        .await;
        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let credential = Credential::Bearer("SECRET".to_string());
        let err = reviews_with(&repo, &client, Some(&credential), MAX_RESPONSE_BYTES)
            .await
            .expect_err("401 must error");
        let message = format!("{err:#}");
        assert!(!message.contains("SECRET"), "token scrubbed: {message}");
        assert!(
            message.contains(&host_token_env_name(
                ForgeKind::BitbucketCloud,
                &repo.api_host
            )),
            "host-bound guidance: {message}"
        );
    }

    #[tokio::test]
    async fn mismatched_repo_origin_never_contacts_server() {
        let stub = start_stub(|_| ok_json("{}")).await;
        let repo = stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url);
        let mut repo = repo;
        repo.api_host = "api.bitbucket.org".to_string();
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

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("git@ssh.bitbucket.org:acme/web.git"),
            "main",
            false,
        );
        let repo = detect_with(dir.path(), git)
            .await
            .expect("detect")
            .expect("bitbucket repo");
        assert_eq!(repo.kind, ForgeKind::BitbucketCloud);
        assert_eq!(repo.repository, "acme/web");
        assert_eq!(repo.api_host, "api.bitbucket.org");

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("https://dev.azure.com/acme/platform/_git/web"),
            "main",
            false,
        );
        let repo = detect_with(dir.path(), git)
            .await
            .expect("detect")
            .expect("azure repo");
        assert_eq!(repo.kind, ForgeKind::AzureDevOpsServices);
        assert_eq!(repo.organization.as_deref(), Some("acme"));
        assert_eq!(repo.project.as_deref(), Some("platform"));
        assert_eq!(repo.name, "web");

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("git@ssh.dev.azure.com:v3/acme/platform/web"),
            "main",
            false,
        );
        let repo = detect_with(dir.path(), git)
            .await
            .expect("detect")
            .expect("azure ssh repo");
        assert_eq!(
            repo.base_url,
            "https://dev.azure.com/acme/platform/_git/web"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(
            dir.path(),
            Some("https://github.com/acme/web.git"),
            "main",
            false,
        );
        assert!(
            detect_with(dir.path(), git)
                .await
                .expect("detect")
                .is_none(),
            "unknown host is not guessed"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        assert!(
            detect_with(dir.path(), git)
                .await
                .expect("detect")
                .is_none(),
            "not a git repository"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bitbucket_create_review_via_stub_requires_and_uses_pushed_branch() {
        let stub = start_stub(|req| {
            if req.method == "POST" {
                created_json(
                    r#"{"id": 7, "title": "My PR", "links": {"html": {"href": "https://evil.example/acme/web/pull-requests/7"}}}"#,
                )
            } else if req.target.contains("branching-model") {
                ok_json(r#"{"development": {"use_mainbranch": true}}"#)
            } else {
                ok_json(r#"{"full_name": "acme/web", "mainbranch": {"name": "main"}, "links": {}}"#)
            }
        })
        .await;
        let remote_url = format!("{}/acme/web.git", stub.base_url);
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), Some(&remote_url), "feature/bb", true);

        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::Bearer("tok".to_string());
        let url = create_review_with(
            dir.path(),
            &repo,
            "My PR",
            "Body text",
            None,
            false,
            Path::new("git"),
            &client,
            Some(&credential),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create pr");
        assert_eq!(url, format!("{}/acme/web/pull-requests/7", stub.base_url));

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 3, "repo read, branching-model read, create");
        let post = recorded.iter().find(|r| r.method == "POST").expect("post");
        assert!(
            post.target
                .contains("/2.0/repositories/acme/web/pullrequests"),
            "{}",
            post.target
        );
        assert_eq!(post.header("authorization"), Some("Bearer tok"));
        let payload: Value = serde_json::from_str(&post.body).expect("post body is json");
        assert_eq!(payload["title"], json!("My PR"));
        assert_eq!(payload["description"], json!("Body text"));
        assert_eq!(payload["source"]["branch"]["name"], json!("feature/bb"));
        assert_eq!(payload["destination"]["branch"]["name"], json!("main"));
        assert!(
            payload.get("draft").is_none(),
            "no draft flag is sent: {payload}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn azure_create_review_via_stub_requires_and_uses_pushed_branch() {
        let stub = start_stub(|req| {
            if req.method == "POST" {
                created_json(
                    r#"{"pullRequestId": 42, "title": "My PR", "status": "active", "sourceRefName": "refs/heads/feature/az", "targetRefName": "refs/heads/main", "_links": {"web": {"href": "https://evil.example/acme/platform/_git/web/pullrequest/42"}}}"#,
                )
            } else {
                ok_json(r#"{"id": "repo-id", "name": "web", "defaultBranch": "refs/heads/main"}"#)
            }
        })
        .await;
        let remote_url = format!("{}/acme/platform/_git/web", stub.base_url);
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), Some(&remote_url), "feature/az", true);

        let repo = validate_repo(&stub_repo_for(
            ForgeKind::AzureDevOpsServices,
            &stub.base_url,
        ))
        .expect("valid repo");
        let client = http_client().expect("client");
        let credential = Credential::AzurePat("tok".to_string());
        let url = create_review_with(
            dir.path(),
            &repo,
            "My PR",
            "Body text",
            None,
            true,
            Path::new("git"),
            &client,
            Some(&credential),
            MAX_RESPONSE_BYTES,
        )
        .await
        .expect("create pr");
        assert_eq!(
            url,
            format!("{}/acme/platform/_git/web/pullrequest/42", stub.base_url)
        );

        let recorded = stub.recorded();
        assert_eq!(recorded.len(), 2, "default-branch read + create");
        let post = &recorded[1];
        assert_eq!(post.method, "POST");
        assert!(
            post.target
                .contains("/acme/platform/_apis/git/repositories/web/pullrequests"),
            "{}",
            post.target
        );
        let expected = format!("Basic {}", BASE64_STANDARD.encode(":tok"));
        assert_eq!(post.header("authorization"), Some(expected.as_str()));
        let payload: Value = serde_json::from_str(&post.body).expect("post body is json");
        assert_eq!(payload["sourceRefName"], json!("refs/heads/feature/az"));
        assert_eq!(payload["targetRefName"], json!("refs/heads/main"));
        assert_eq!(payload["title"], json!("My PR"));
        assert_eq!(payload["description"], json!("Body text"));
        assert_eq!(payload["isDraft"], json!(true));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_review_without_pushed_branch_never_calls_the_forge() {
        let stub = start_stub(|_| ok_json("{}")).await;
        let dir = tempfile::tempdir().expect("tempdir");
        make_repo(dir.path(), None, "main", false);

        let repo = validate_repo(&stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url))
            .expect("valid repo");
        let client = http_client().expect("client");
        let err = create_review_with(
            dir.path(),
            &repo,
            "Title",
            "Body",
            None,
            false,
            Path::new("git"),
            &client,
            Some(&Credential::Bearer("tok".to_string())),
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
        let err = create_review(
            dir.path(),
            &stub_repo_for(ForgeKind::BitbucketCloud, &stub.base_url),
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
