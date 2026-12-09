//! TanStack Source operations available behind the upstream beta flag.

use std::{collections::HashSet, env, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, Method, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    forge::{Author, Issue, PullRequest},
    server::iso_utc,
    workspace,
};

pub(crate) const KIND: &str = "tanstack-source";
pub(crate) const HOST: &str = "source.tanstack.com";
pub(crate) const INSTALL_HINT: &str = "Set SRC_TOKEN or run src auth login --web on the host.";
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

pub(crate) fn enabled() -> bool {
    env::var("T3CODE_FEATURE_FLAGS").ok().is_some_and(|flags| {
        flags
            .split(',')
            .filter_map(|flag| {
                let (key, value) = flag.trim().split_once('=').unwrap_or((flag.trim(), "true"));
                (key.trim() == "tanstack_source").then_some(value.trim())
            })
            .next_back()
            == Some("true")
    })
}

pub(crate) fn repository_path(input: &str) -> Option<&str> {
    let path = input.trim().trim_matches('/');
    let path = path
        .strip_prefix('@')
        .or_else(|| path.strip_prefix("%40"))
        .unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    (valid(owner) && valid(repo)).then_some(path)
}

pub(crate) fn parse_remote(remote: &str) -> Option<String> {
    let url = Url::parse(remote.trim()).ok()?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str() != Some(HOST)
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    repository_path(url.path()).map(ToOwned::to_owned)
}

pub(crate) async fn detect(cwd: &Path) -> Option<String> {
    if !enabled() {
        return None;
    }
    let remote = workspace::primary_remote_name(cwd).await.ok()?;
    let url = workspace::remote_url(cwd, &remote).await.ok()?;
    parse_remote(&url)
}

fn environment_token() -> Option<String> {
    if env::var("SRC_HOST").is_ok_and(|host| !host.trim().eq_ignore_ascii_case(HOST)) {
        return None;
    }
    env::var("SRC_TOKEN")
        .ok()
        .and_then(|token| clean_token(&token))
}

pub(crate) fn has_token() -> bool {
    environment_token().is_some()
}

struct Api {
    client: Client,
    base: Url,
    token: Option<String>,
}

impl Api {
    async fn new() -> Result<Self> {
        ensure!(
            enabled(),
            "TanStack Source requires the tanstack_source feature flag"
        );
        let base = if let Ok(override_url) = env::var("WORKBENCH_TANSTACK_SOURCE_API_ORIGIN") {
            let url =
                Url::parse(&override_url).context("Invalid TanStack Source API fixture origin")?;
            ensure!(
                matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                    && matches!(url.scheme(), "https" | "http")
                    && url.path() == "/"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none(),
                "TanStack Source API override must be a loopback origin"
            );
            url
        } else {
            Url::parse(&format!("https://{HOST}"))?
        };
        let token = match environment_token() {
            Some(token) => Some(token),
            None => cli_token().await,
        };
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base,
            token,
        })
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let bytes = self.send(method, path, body).await?;
        serde_json::from_slice(&bytes).context("TanStack Source returned an invalid response")
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> Result<Vec<u8>> {
        ensure!(
            method == Method::GET || self.token.is_some(),
            "{INSTALL_HINT}"
        );
        let target = self.base.join(&format!("api/v1/{path}"))?;
        let mut request = self
            .client
            .request(method, target)
            .header("Accept", "application/json");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut reply = request
            .send()
            .await
            .context("Could not reach TanStack Source")?;
        match reply.status().as_u16() {
            200..=299 => {}
            401 | 403 => bail!("TanStack Source refused this request. {INSTALL_HINT}"),
            404 => bail!("TanStack Source could not find that repository or item"),
            429 => bail!("TanStack Source rate limited the request"),
            status => bail!("TanStack Source returned HTTP {status}"),
        }
        let mut body = Vec::new();
        while let Some(chunk) = reply.chunk().await? {
            ensure!(
                body.len() + chunk.len() <= MAX_RESPONSE,
                "TanStack Source response exceeded the size limit"
            );
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    async fn list<T: DeserializeOwned>(
        &self,
        path: &str,
        state: &str,
        limit: usize,
    ) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..5 {
            let mut target = self.base.join(path)?;
            target.query_pairs_mut().append_pair("state", state);
            if let Some(cursor) = cursor.as_deref() {
                target.query_pairs_mut().append_pair("cursor", cursor);
            }
            let request = format!(
                "{path}?{}",
                target.query().expect("listing query has state")
            );
            let Page { items, next } = self.request(Method::GET, &request, None).await?;
            let done = next.is_none() || next == cursor || items.is_empty();
            rows.extend(items);
            if done || rows.len() >= limit {
                break;
            }
            cursor = next;
        }
        rows.truncate(limit);
        Ok(rows)
    }
}

fn clean_token(raw: &str) -> Option<String> {
    let token = raw.trim();
    (!token.is_empty() && token.len() <= 4096 && token.bytes().all(|byte| byte.is_ascii_graphic()))
        .then(|| token.to_owned())
}

async fn cli_token() -> Option<String> {
    let mut child = Command::new("src")
        .args(["auth", "token", "--hostname", HOST])
        .env_remove("SRC_TOKEN")
        .env("SRC_NO_TELEMETRY", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let output = child.stdout.take()?;
    let read = async {
        let mut bytes = Vec::new();
        output.take(4097).read_to_end(&mut bytes).await.ok()?;
        if !child.wait().await.ok()?.success() {
            return None;
        }
        clean_token(std::str::from_utf8(&bytes).ok()?)
    };
    tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .ok()
        .flatten()
}

#[derive(Deserialize)]
struct Page<T> {
    items: Vec<T>,
    next: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Repository {
    owner: String,
    name: String,
    clone_url: String,
    default_branch: Option<String>,
}

impl Repository {
    pub(crate) fn name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub(crate) fn clone_url(&self) -> Result<&str> {
        ensure!(
            parse_remote(&self.clone_url).is_some() && self.clone_url.starts_with("https://"),
            "TanStack Source returned a clone URL outside its HTTPS repository host"
        );
        let url = Url::parse(&self.clone_url)?;
        ensure!(
            url.username().is_empty() && url.password().is_none(),
            "TanStack Source returned credentials in a clone URL"
        );
        Ok(&self.clone_url)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    number: i64,
    title: String,
    state: String,
    author: Option<String>,
    created_at: f64,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    #[serde(flatten)]
    row: Row,
    draft: bool,
    head: String,
    base: String,
    head_sha: Option<String>,
    merged_at: Option<f64>,
    mergeable: Option<bool>,
}

impl Pull {
    fn summary(self, repository: &str) -> PullRequest {
        let created_at = stamp(self.row.created_at);
        PullRequest {
            number: self.row.number,
            title: self.row.title,
            url: web_item(repository, "pull", self.row.number),
            state: self.row.state.to_uppercase(),
            is_draft: self.draft,
            author: author(self.row.author),
            created_at: Some(created_at.clone()),
            updated_at: Some(self.merged_at.map_or(created_at, stamp)),
            head_ref_name: Some(self.head),
            base_ref_name: Some(self.base),
            labels: self.row.labels,
            mergeable: self
                .mergeable
                .map(|value| if value { "MERGEABLE" } else { "CONFLICTING" }.into()),
            body: self.row.body,
            ..Default::default()
        }
    }
}

fn stamp(epoch_ms: f64) -> String {
    iso_utc((epoch_ms / 1000.0) as i64)
}

fn author(login: Option<String>) -> Option<Author> {
    login.map(|login| Author { login, name: None })
}

fn web_item(repository: &str, kind: &str, number: i64) -> String {
    format!("https://{HOST}/@{repository}/{kind}/{number}")
}

fn repo_api(repository: &str) -> Result<String> {
    let canonical =
        repository_path(repository).context("Specify a TanStack Source owner/name repository")?;
    Ok(format!("repos/{canonical}"))
}

pub(crate) async fn repository(path: &str) -> Result<Repository> {
    Api::new()
        .await?
        .request(Method::GET, &repo_api(path)?, None)
        .await
}

async fn read_pull(api: &Api, path: &str, number: i64) -> Result<Pull> {
    ensure!(number > 0, "Specify a positive pull request number");
    api.request(Method::GET, &format!("{path}/pulls/{number}"), None)
        .await
}

pub(crate) async fn summary(repository: &str, number: i64) -> Result<PullRequest> {
    let repository = repository.strip_suffix(".private").unwrap_or(repository);
    let api = Api::new().await?;
    Ok(read_pull(&api, &repo_api(repository)?, number)
        .await?
        .summary(repository))
}

pub(crate) async fn reviews(repository: &str) -> Result<Vec<PullRequest>> {
    let repository = repository.strip_suffix(".private").unwrap_or(repository);
    let path = repo_api(repository)?;
    let api = Api::new().await?;
    let pulls = format!("{path}/pulls");
    let (mut open, closed) = tokio::try_join!(
        api.list::<Row>(&pulls, "open", 50),
        api.list::<Row>(&pulls, "closed", 50),
    )?;
    open.extend(closed);
    open.sort_by(|a, b| {
        b.created_at
            .total_cmp(&a.created_at)
            .then(b.number.cmp(&a.number))
    });
    let mut seen = HashSet::new();
    open.retain(|row| seen.insert(row.number));
    open.truncate(50);
    use futures_util::{StreamExt, TryStreamExt, stream};
    let pulls: Vec<Pull> = stream::iter(
        open.into_iter()
            .map(|row| read_pull(&api, &path, row.number)),
    )
    .buffered(8)
    .try_collect()
    .await?;
    Ok(pulls
        .into_iter()
        .map(|pull| pull.summary(repository))
        .collect())
}

pub(crate) async fn issues(repository: &str) -> Result<Vec<Issue>> {
    let path = format!("{}/issues", repo_api(repository)?);
    let rows = Api::new().await?.list::<Row>(&path, "open", 50).await?;
    Ok(rows
        .into_iter()
        .map(|row| Issue {
            number: row.number,
            title: row.title,
            url: web_item(repository, "issues", row.number),
            state: row.state.to_uppercase(),
            author: author(row.author),
            created_at: Some(stamp(row.created_at)),
            labels: row.labels,
            body: row.body,
            ..Default::default()
        })
        .collect())
}

#[derive(Deserialize)]
struct Created {
    number: i64,
}

pub(crate) async fn create_issue(
    repository: &str,
    title: &str,
    body: Option<&str>,
) -> Result<String> {
    let (title, body, _) = crate::forge::validate_create_inputs(title, body.unwrap_or(""), None)?;
    let path = format!("{}/issues", repo_api(repository)?);
    let created: Created = Api::new()
        .await?
        .request(
            Method::POST,
            &path,
            Some(json!({"title":title,"body":body})),
        )
        .await?;
    Ok(web_item(repository, "issues", created.number))
}

pub(crate) async fn create_review(
    cwd: &Path,
    repository: &str,
    title: &str,
    body: Option<&str>,
    base: Option<&str>,
    draft: bool,
) -> Result<String> {
    let (title, body, base) =
        crate::forge::validate_create_inputs(title, body.unwrap_or(""), base)?;
    let branch = workspace::current_branch(cwd).await?;
    let remote = workspace::primary_remote_name(cwd).await?;
    let upstream = workspace::branch_upstream(cwd, &branch).await?;
    let prefix = format!("refs/remotes/{remote}/");
    let head = upstream
        .as_deref()
        .and_then(|reference| reference.strip_prefix(&prefix))
        .context("Push the head branch to this TanStack Source repository first")?;
    let path = repo_api(repository)?;
    let api = Api::new().await?;
    let base = match base {
        Some(base) => base,
        None => api
            .request::<Repository>(Method::GET, &path, None)
            .await?
            .default_branch
            .context("TanStack Source has not reported a default branch")?,
    };
    let created: Created = api
        .request(
            Method::POST,
            &format!("{path}/pulls"),
            Some(json!({"title":title,"body":body,"head":head,"base":base,"draft":draft})),
        )
        .await?;
    Ok(web_item(repository, "pull", created.number))
}

pub(crate) async fn run_action(
    repository: &str,
    number: i64,
    action: &str,
    payload: &Value,
) -> Result<()> {
    ensure!(number > 0, "Specify a positive pull request number");
    let repository = repository.strip_suffix(".private").unwrap_or(repository);
    let base = repo_api(repository)?;
    let path = format!("{base}/pulls/{number}");
    let api = Api::new().await?;
    let (method, path, body) = match action {
        "ready" => (Method::PUT, format!("{path}/ready"), None),
        "draft" => (Method::DELETE, format!("{path}/ready"), None),
        "close" | "reopen" => {
            let state = if action == "close" { "closed" } else { "open" };
            (Method::PATCH, path, Some(json!({ "state": state })))
        }
        "update-branch" => {
            let mut body = json!({"rebase": payload["updateMethod"] == "rebase"});
            if let Some(sha) = payload["expectedHeadSha"].as_str() {
                body["sha"] = json!(sha);
            } else if let Some(sha) = read_pull(&api, &base, number).await?.head_sha {
                body["sha"] = json!(sha);
            }
            (Method::POST, format!("{path}/update-branch"), Some(body))
        }
        "enable-auto-merge" | "disable-auto-merge" => {
            let path = format!("{path}/auto-merge");
            if action == "enable-auto-merge" {
                (
                    Method::PUT,
                    path,
                    Some(json!({"merge_method": merge_method(payload)?})),
                )
            } else {
                (Method::DELETE, path, None)
            }
        }
        "merge" => {
            let pull = read_pull(&api, &base, number).await?;
            if pull.row.state == "merged" {
                return Ok(());
            }
            let sha = payload["expectedHeadSha"]
                .as_str()
                .or(pull.head_sha.as_deref())
                .context("TanStack Source has not reported the pull request's head yet")?;
            (
                Method::PUT,
                format!("{path}/merge"),
                Some(json!({"merge_method":merge_method(payload)?,"sha":sha})),
            )
        }
        _ => bail!("TanStack Source does not support this action in Workbench yet"),
    };
    api.send(method, &path, body).await?;
    Ok(())
}

fn merge_method(payload: &Value) -> Result<&str> {
    let method = payload["mergeMethod"].as_str().unwrap_or("merge").trim();
    ensure!(
        matches!(method, "merge" | "squash"),
        "TanStack Source supports merge commits and squash merges"
    );
    Ok(method)
}
