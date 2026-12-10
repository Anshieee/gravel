//! Explicit GitCafe operations over its REST API (`https://{host}/api`),
//! modelled on the pinned upstream `source-control-gitcafe` package.
//!
//! GitCafe has no self-hosted installs: only `git.cafe` (and its staging
//! host) exist, so detection is by exact hostname. Safety model mirrors
//! `extra_forges`: host-bound tokens (`WORKBENCH_GITCAFE_TOKEN__<HOST>`
//! first, then the conventional `CAFE_TOKEN`), redirects never followed,
//! bounded reads, tokens scrubbed from errors, and PR creation refuses
//! unless the current branch is already known on the matching remote.
//!
//! Upstream's issue tracker capability is `create: false`, so issue
//! creation is refused here too; listings and PR creation are real.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail};
use reqwest::{
    Client, Url,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use serde_json::{Value, json};

use crate::forge::{Author, Issue, PullRequest};

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESPONSE_BYTES: usize = 1_048_576;
const LIST_LIMIT: usize = 50;

pub(crate) const GITCAFE_HOSTS: &[&str] = &["git.cafe", "staging.git.cafe"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repo {
    pub host: String,
    pub repository: String,
    pub owner: String,
    pub name: String,
}

impl Repo {
    fn base_url(&self) -> String {
        format!("https://{}/api", self.host)
    }
}

fn is_gitcafe_host(host: &str) -> bool {
    GITCAFE_HOSTS.contains(&host.trim().to_ascii_lowercase().as_str())
}

fn repository_path_valid(path: &str) -> bool {
    let mut segments = path.split('/');
    let (Some(owner), Some(name), None) = (segments.next(), segments.next(), segments.next())
    else {
        return false;
    };
    let segment_ok = |segment: &str| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    segment_ok(owner) && segment_ok(name)
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            let value = u8::from_str_radix(hex, 16).ok()?;
            out.push(value);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let decoded = String::from_utf8(out).ok()?;
    // Upstream decodeGitCafePath: a decoded segment may not contain
    // whitespace or a slash (which would smuggle extra path levels).
    if decoded.chars().any(|c| c.is_whitespace() || c == '/') {
        return None;
    }
    Some(decoded)
}

fn normalized_repository(path: &str) -> Option<String> {
    let path = path.trim().trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let segments: Vec<String> = path.split('/').map(|s| percent_decode(s)).collect::<Option<Vec<_>>>()?;
    let joined = segments.join("/");
    repository_path_valid(&joined).then_some(joined)
}

/// Parse a GitCafe remote (https, ssh://, or scp-like) into a Repo,
/// mirroring upstream `parseGitCafeRemote`.
pub(crate) fn parse_gitcafe_remote(url: &str) -> Option<Repo> {
    let url = url.trim();
    let (host, raw_path) = if let Some(rest) = url.split_once("://") {
        let parsed = Url::parse(url).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let path = parsed.path().trim_start_matches('/').to_string();
        let _ = rest;
        (host, path)
    } else {
        let (authority, path) = url.split_once(':')?;
        let host = authority
            .rsplit('@')
            .next()
            .unwrap_or(authority)
            .trim()
            .trim_start_matches('/')
            .to_ascii_lowercase();
        (host, path.trim_start_matches('/').to_string())
    };
    if !is_gitcafe_host(&host) {
        return None;
    }
    let repository = normalized_repository(&raw_path)?;
    let (owner, name) = repository.split_once('/').expect("validated two segments");
    Some(Repo {
        host,
        repository: repository.clone(),
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

/// Detect the GitCafe repository the checkout at `cwd` belongs to, from
/// its origin remote alone (no network).
pub(crate) async fn detect(cwd: &Path) -> Result<Option<Repo>> {
    let origin = match crate::workspace::remote_origin(cwd).await {
        Ok(origin) if !origin.is_empty() => origin,
        _ => return Ok(None),
    };
    Ok(parse_gitcafe_remote(&origin))
}

fn trimmed_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && !value.chars().any(|c| c.is_control() || c.is_whitespace())
        })
}

fn token_env_name(authority: &str) -> String {
    let mut name = String::from("WORKBENCH_GITCAFE_TOKEN__");
    for ch in authority.chars() {
        if ch.is_ascii_alphanumeric() {
            name.push(ch.to_ascii_uppercase());
        } else {
            name.push('_');
        }
    }
    name
}

fn resolve_token(repo: &Repo) -> Option<String> {
    trimmed_env(&token_env_name(&repo.host)).or_else(|| trimmed_env("CAFE_TOKEN"))
}

fn validate_repo(repo: &Repo) -> Result<Repo> {
    let host = repo.host.trim().to_ascii_lowercase();
    anyhow::ensure!(is_gitcafe_host(&host), "not a GitCafe host: {}", repo.host);
    anyhow::ensure!(
        repository_path_valid(&repo.repository),
        "invalid GitCafe repository path: {}",
        repo.repository
    );
    let (owner, name) = repo
        .repository
        .split_once('/')
        .expect("validated two segments");
    Ok(Repo {
        host,
        repository: repo.repository.clone(),
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

fn missing_token_error(repo: &Repo) -> anyhow::Error {
    anyhow::anyhow!(
        "No GitCafe credential for {}: set {} or CAFE_TOKEN on the host, or run `cafe auth login --host https://{}/api`",
        repo.host,
        token_env_name(&repo.host),
        repo.host
    )
}

fn http_client() -> Result<Client> {
    Client::builder()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("workbench-gitcafe/0.1")
        .build()
        .context("failed to build HTTP client")
}

fn scrub_token(text: &str, token: Option<&str>) -> String {
    match token {
        Some(token) if !token.is_empty() => text.replace(token, "[redacted]"),
        _ => text.to_string(),
    }
}

async fn send_bounded(
    client: &Client,
    repo: &Repo,
    method: reqwest::Method,
    path_and_query: &str,
    body: Option<&Value>,
    token: Option<&str>,
    op: &str,
) -> Result<Vec<u8>> {
    let url = Url::parse(&format!("{}/{path_and_query}", repo.base_url()))
        .context("invalid API URL constructed from repository base URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("refusing to send a request to a URL containing credentials");
    }
    if url.host_str() != Some(repo.host.as_str()) {
        bail!("refusing to send a request for {op} to a different origin");
    }
    let mut request = client
        .request(method, url)
        .header(ACCEPT, "application/json");
    if let Some(token) = token {
        let header_value = HeaderValue::from_str(token)
            .map_err(|_| anyhow::anyhow!("{op} token configured for {} is not a valid header value", repo.host))?;
        request = request.header(AUTHORIZATION, format!("Bearer {}", header_value.to_str().unwrap_or_default()));
    }
    if let Some(body) = body {
        request = request.json(body);
    }
    let mut response = request.send().await.map_err(|err| {
        let detail = scrub_token(&format!("{err}"), token);
        anyhow::anyhow!("{op} could not reach the GitCafe server at {}: {detail}", repo.base_url())
    })?;
    let status = response.status();
    if status.is_redirection() {
        bail!("{op} on {} returned {status}; redirects are not followed, so no credential was sent to any redirect target", repo.host);
    }
    if let Some(length) = response.content_length()
        && length > MAX_RESPONSE_BYTES as u64
    {
        bail!("{op} response from {} exceeded the {MAX_RESPONSE_BYTES}-byte limit ({length} bytes); refusing to read it", repo.host);
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("failed reading GitCafe API response body")?
    {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            bail!("{op} response from {} exceeded the {MAX_RESPONSE_BYTES}-byte limit; refusing to parse partial output", repo.host);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let detail = scrub_token(&String::from_utf8_lossy(&bytes), token);
        let snippet: String = detail.trim().chars().take(300).collect();
        let hint = match status.as_u16() {
            401 => "; authentication failed or missing — set CAFE_TOKEN or a host-scoped token env var",
            403 => "; the server refused the request — the token may lack permission for this repository",
            404 => "; the repository or resource was not found — check the host and repository path",
            429 => "; the server rate-limited the request — retry later",
            _ => "",
        };
        bail!("{op} failed ({status}) on {}: {}{hint}", repo.host, snippet.trim());
    }
    Ok(bytes)
}

async fn request_json(
    client: &Client,
    repo: &Repo,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
    op: &str,
) -> Result<Value> {
    let token = resolve_token(repo).ok_or_else(|| missing_token_error(repo))?;
    let bytes = send_bounded(client, repo, method, path, body, Some(&token), op).await?;
    serde_json::from_slice(&bytes).context("GitCafe returned a non-JSON response")
}

fn actor_login(actor: &Value) -> Option<Author> {
    let login = actor
        .get("handle")
        .and_then(Value::as_str)
        .or_else(|| actor.get("login").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())?;
    Some(Author {
        login: login.to_string(),
        name: actor
            .get("displayName")
            .and_then(Value::as_str)
            .or_else(|| actor.get("name").and_then(Value::as_str))
            .map(str::to_string),
    })
}

fn parse_pulls(bytes: &[u8], repo: &Repo) -> Result<Vec<PullRequest>> {
    let page: Value = serde_json::from_slice(bytes).context("GitCafe returned a non-JSON pulls page")?;
    let Some(items) = page.get("items").and_then(Value::as_array) else {
        bail!("GitCafe pulls response has no items array");
    };
    let mut pulls = Vec::new();
    for item in items {
        let Some(number) = item.get("number").and_then(Value::as_i64) else {
            continue;
        };
        pulls.push(PullRequest {
            number,
            title: item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            url: format!("https://{}/{}/pulls/{number}", repo.host, repo.repository),
            state: item
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("open")
                .trim()
                .to_ascii_uppercase(),
            is_draft: item.get("draft").and_then(Value::as_bool).unwrap_or(false),
            author: item.get("author").and_then(actor_login),
            created_at: item.get("createdAt").and_then(Value::as_str).map(str::to_string),
            updated_at: item.get("updatedAt").and_then(Value::as_str).map(str::to_string),
            head_ref_name: item.get("sourceBranch").and_then(Value::as_str).map(str::to_string),
            base_ref_name: item.get("targetBranch").and_then(Value::as_str).map(str::to_string),
            labels: item
                .get("labels")
                .and_then(Value::as_array)
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|label| label.get("name").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            mergeable: None,
            review_decision: None,
            check_summary: None,
            body: None,
            review_request_logins: Vec::new(),
            latest_review_logins: Vec::new(),
        });
        if pulls.len() >= LIST_LIMIT {
            break;
        }
    }
    Ok(pulls)
}

fn parse_issues(bytes: &[u8], repo: &Repo) -> Result<Vec<Issue>> {
    let page: Value = serde_json::from_slice(bytes).context("GitCafe returned a non-JSON issues page")?;
    let Some(items) = page.get("items").and_then(Value::as_array) else {
        bail!("GitCafe issues response has no items array");
    };
    let mut issues = Vec::new();
    for item in items {
        let Some(number) = item.get("number").and_then(Value::as_i64) else {
            continue;
        };
        let closed = item.get("closedAt").is_some_and(|v| !v.is_null());
        issues.push(Issue {
            number,
            title: item
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            url: format!("https://{}/{}/issues/{number}", repo.host, repo.repository),
            state: if closed { "CLOSED".to_string() } else { "OPEN".to_string() },
            author: item.get("author").and_then(actor_login),
            created_at: item.get("createdAt").and_then(Value::as_str).map(str::to_string),
            updated_at: item.get("updatedAt").and_then(Value::as_str).map(str::to_string),
            labels: item
                .get("labels")
                .and_then(Value::as_array)
                .map(|labels| {
                    labels
                        .iter()
                        .filter_map(|label| label.get("name").and_then(Value::as_str).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default(),
            assignees: item
                .get("assignees")
                .and_then(Value::as_array)
                .map(|assignees| {
                    assignees
                        .iter()
                        .filter_map(|entry| {
                            entry
                                .get("actor")
                                .and_then(actor_login)
                                .map(|actor| actor.login)
                        })
                        .collect()
                })
                .unwrap_or_default(),
            body: item.get("description").and_then(Value::as_str).map(str::to_string),
        });
        if issues.len() >= LIST_LIMIT {
            break;
        }
    }
    Ok(issues)
}

pub(crate) async fn reviews(repo: &Repo) -> Result<Vec<PullRequest>> {
    let repo = validate_repo(repo)?;
    let client = http_client()?;
    let bytes = {
        let token = resolve_token(&repo).ok_or_else(|| missing_token_error(&repo))?;
        send_bounded(
            &client,
            &repo,
            reqwest::Method::GET,
            &format!(
                "repos/{}/pulls?limit={LIST_LIMIT}&sort=newest&state=open",
                repo.repository
            ),
            None,
            Some(&token),
            "list pull requests",
        )
        .await?
    };
    parse_pulls(&bytes, &repo)
}

pub(crate) async fn issues(repo: &Repo) -> Result<Vec<Issue>> {
    let repo = validate_repo(repo)?;
    let client = http_client()?;
    let bytes = {
        let token = resolve_token(&repo).ok_or_else(|| missing_token_error(&repo))?;
        send_bounded(
            &client,
            &repo,
            reqwest::Method::GET,
            &format!(
                "repos/{}/issues/?limit={LIST_LIMIT}&sort=newest&direction=desc&statuses=open",
                repo.repository
            ),
            None,
            Some(&token),
            "list issues",
        )
        .await?
    };
    parse_issues(&bytes, &repo)
}

fn validate_create_inputs(
    title: &str,
    body: &str,
    base: Option<&str>,
) -> Result<(String, String, Option<String>)> {
    let title = title.trim().to_string();
    anyhow::ensure!(!title.is_empty(), "pull request title must not be empty");
    anyhow::ensure!(title.chars().count() <= 1000, "pull request title is too long");
    anyhow::ensure!(!title.contains('\0'), "pull request title contains a NUL byte");
    anyhow::ensure!(body.len() <= 100_000, "pull request body is too large");
    anyhow::ensure!(!body.contains('\0'), "pull request body contains a NUL byte");
    let base = base
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    Ok((title, body.to_string(), base))
}

pub(crate) async fn create_review(
    cwd: &Path,
    repo: &Repo,
    title: &str,
    body: &str,
    base: Option<&str>,
    draft: bool,
) -> Result<String> {
    let (title, body, base) = validate_create_inputs(title, body, base)?;
    if draft {
        bail!("draft pull requests are not supported by this GitCafe driver");
    }
    let repo = validate_repo(repo)?;
    // The head branch must already be known on the matching remote.
    let branch = crate::workspace::current_branch(cwd).await?;
    let origin = crate::workspace::remote_origin(cwd)
        .await
        .unwrap_or_default();
    let origin_repo = parse_gitcafe_remote(&origin);
    anyhow::ensure!(
        origin_repo.as_ref().is_some_and(|parsed| parsed.host == repo.host
            && parsed.repository.eq_ignore_ascii_case(&repo.repository)),
        "current branch {branch} is not known on the GitCafe remote {} (push it first); this tool does not push",
        repo.repository
    );
    let upstream = crate::workspace::branch_upstream(cwd, &branch).await?;
    anyhow::ensure!(
        upstream.is_some(),
        "branch {branch} has no upstream on the GitCafe remote; push it first with `git push -u origin {branch}`, then try again"
    );
    let client = http_client()?;
    // Head repository id lookup (upstream createChangeRequest does the same).
    let head_info = request_json(
        &client,
        &repo,
        reqwest::Method::GET,
        &format!("repos/{}", repo.repository),
        None,
        "look up head repository",
    )
    .await?;
    let head_id = head_info
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("GitCafe did not return a repository id"))?
        .to_string();
    let target_branch = match base {
        Some(base) => base,
        None => head_info
            .get("defaultBranch")
            .or_else(|| head_info.get("default_branch"))
            .or_else(|| head_info.get("defaultRefName"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "could not determine the repository default branch; set the base branch explicitly"
                )
            })?,
    };
    let mut payload = serde_json::json!({
        "repo": head_id,
        "source": branch,
        "target": target_branch,
        "title": title,
    });
    if !body.trim().is_empty() {
        payload["description"] = json!(body);
    }
    let created = request_json(
        &client,
        &repo,
        reqwest::Method::POST,
        &format!("repos/{}/pulls", repo.repository),
        Some(&payload),
        "create pull request",
    )
    .await?;
    let number = created
        .get("number")
        .and_then(Value::as_i64)
        .ok_or_else(|| anyhow::anyhow!("GitCafe did not return a pull request number"))?;
    Ok(format!(
        "https://{}/{}/pulls/{number}",
        repo.host, repo.repository
    ))
}

pub(crate) async fn create_issue(_repo: &Repo, _title: &str, _body: &str) -> Result<String> {
    // Upstream's GitCafe tracker capability is create: false.
    bail!("GitCafe issue creation is not supported by this driver")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_ssh_and_scp_remotes() {
        let https = parse_gitcafe_remote("https://git.cafe/example/repo.git").unwrap();
        assert_eq!(https.host, "git.cafe");
        assert_eq!(https.repository, "example/repo");
        assert_eq!(https.owner, "example");
        let staging =
            parse_gitcafe_remote("ssh://git@staging.git.cafe/example/repo").unwrap();
        assert_eq!(staging.host, "staging.git.cafe");
        let scp = parse_gitcafe_remote("git@git.cafe:example/repo.git").unwrap();
        assert_eq!(scp.repository, "example/repo");
        // Trailing slash + userinfo forms.
        assert!(parse_gitcafe_remote("https://user@git.cafe/example/repo/").is_some());
        // Foreign hosts and nested paths are not GitCafe repositories.
        assert!(parse_gitcafe_remote("https://github.com/example/repo").is_none());
        assert!(parse_gitcafe_remote("https://git.cafe/example/sub/repo").is_none());
        assert!(parse_gitcafe_remote("https://git.cafe/example").is_none());
        // Encoded whitespace in a segment is rejected (decodeGitCafePath).
        assert!(parse_gitcafe_remote("https://git.cafe/exam%20ple/repo").is_none());
        assert!(parse_gitcafe_remote("not a url").is_none());
    }

    #[test]
    fn token_env_name_upper_cases_authority() {
        assert_eq!(
            token_env_name("git.cafe"),
            "WORKBENCH_GITCAFE_TOKEN__GIT_CAFE"
        );
        assert_eq!(
            token_env_name("staging.git.cafe:8443"),
            "WORKBENCH_GITCAFE_TOKEN__STAGING_GIT_CAFE_8443"
        );
    }

    #[test]
    fn parses_pulls_and_issues_pages() {
        let repo = Repo {
            host: "git.cafe".into(),
            repository: "example/repo".into(),
            owner: "example".into(),
            name: "repo".into(),
        };
        let pulls = parse_pulls(
            br#"{"items":[{"id":"p1","number":7,"title":"Fix","state":"open","draft":true,"sourceBranch":"fix","targetBranch":"main","headOid":null,"author":{"kind":"local","actorId":"u1","handle":"ada","displayName":"Ada L","avatarUrl":null},"createdAt":"2026-12-01T00:00:00Z","updatedAt":"2026-12-02T00:00:00Z","version":1,"labels":[{"name":"bug","color":"red"}]}],"next":null}"#,
            &repo,
        )
        .unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].number, 7);
        assert_eq!(pulls[0].state, "OPEN");
        assert!(pulls[0].is_draft);
        assert_eq!(pulls[0].author.as_ref().unwrap().login, "ada");
        assert_eq!(pulls[0].url, "https://git.cafe/example/repo/pulls/7");
        assert_eq!(pulls[0].labels, vec!["bug".to_string()]);

        let issues = parse_issues(
            br#"{"items":[{"number":3,"title":"Bug","description":"It broke","stateType":"open","author":{"kind":"local","actorId":"u2","handle":"grace","displayName":null,"avatarUrl":null},"createdAt":"2026-12-01T00:00:00Z","updatedAt":"2026-12-02T00:00:00Z","closedAt":null,"labels":[],"assignees":[{"actor":{"kind":"local","actorId":"u1","handle":"ada","displayName":null,"avatarUrl":null}}]}],"next":null}"#,
            &repo,
        )
        .unwrap();
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].state, "OPEN");
        assert_eq!(issues[0].assignees, vec!["ada".to_string()]);
        assert_eq!(issues[0].body.as_deref(), Some("It broke"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detects_gitcafe_origin_from_a_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?} failed"
            );
        };
        git(&["init", "--quiet"]);
        git(&["remote", "add", "origin", "git@git.cafe:example/repo.git"]);
        let repo = detect(dir.path()).await.unwrap().expect("gitcafe repo");
        assert_eq!(repo.host, "git.cafe");
        assert_eq!(repo.repository, "example/repo");

        git(&["remote", "set-url", "origin", "https://github.com/example/repo.git"]);
        assert!(detect(dir.path()).await.unwrap().is_none());
    }

    #[test]
    fn validate_repo_rejects_foreign_hosts() {
        let repo = Repo {
            host: "github.com".into(),
            repository: "example/repo".into(),
            owner: "example".into(),
            name: "repo".into(),
        };
        assert!(validate_repo(&repo).is_err());
    }
}
