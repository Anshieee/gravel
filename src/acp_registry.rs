//! Search the public ACP Registry for agents compatible with this host.
//!
//! The index URL defaults to the official CDN; `WORKBENCH_ACP_REGISTRY_URL`
//! overrides it (self-hosted mirrors and fixture tests, like the
//! `WORKBENCH_GH_BIN` forge override). Agent rows are validated the way
//! upstream's registry schema decodes them: a row with an invalid URL,
//! checksum, or non-exact package spec is dropped whole.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const INDEX_URL: &str = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";
const MAX_BYTES: usize = 1024 * 1024;
const MAX_AGENTS: usize = 512;
const FRESH_FOR: Duration = Duration::from_secs(5 * 60);
const RETRY_AFTER: Duration = Duration::from_secs(20);

#[derive(Default)]
pub(crate) struct Catalog {
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    agents: Option<Arc<[Agent]>>,
    last_attempt: Option<(Instant, Option<String>)>,
}

#[derive(Default, Deserialize)]
pub(crate) struct Search {
    pub query: String,
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
struct Index {
    version: String,
    agents: Vec<serde_json::Value>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Agent {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    #[serde(default)]
    pub authors: Vec<String>,
    pub license: Option<String>,
    pub website: Option<String>,
    pub repository: Option<String>,
    pub icon: Option<String>,
    #[serde(skip_serializing)]
    distribution: Distributions,
}

#[derive(Clone, Deserialize)]
struct Distributions {
    #[serde(default)]
    binary: HashMap<String, Binary>,
    npx: Option<Package>,
    uvx: Option<Package>,
}

#[derive(Clone, Deserialize)]
struct Binary {
    archive: String,
    cmd: String,
    sha256: Option<String>,
}

#[derive(Clone, Deserialize)]
struct Package {
    package: String,
}

#[derive(Serialize)]
pub(crate) struct SearchResult {
    pub agents: Vec<SearchAgent>,
}

#[derive(Serialize)]
pub(crate) struct SearchAgent {
    #[serde(flatten)]
    pub agent: Agent,
    pub distribution: &'static str,
    pub integrity: &'static str,
}

impl Catalog {
    pub(crate) async fn search(&self, search: &Search) -> Result<SearchResult, String> {
        let query = search.query.trim();
        if query.encode_utf16().count() > 120 {
            return Err("ACP Registry search must be 120 characters or fewer.".into());
        }
        let limit = search.limit.unwrap_or(20);
        if !(1..=MAX_AGENTS).contains(&limit) {
            return Err("ACP Registry search limit must be between 1 and 512.".into());
        }

        let agents = self.index().await?;
        let query = query.to_lowercase();
        let targets = platform_targets();
        let available = crate::provider::command_available;
        let npm = available("npm") || (cfg!(windows) && available("npm.cmd"));
        let uv = available(if cfg!(windows) { "uv.exe" } else { "uv" });
        let mut matches = Vec::new();
        for agent in agents.iter() {
            let name = agent.name.to_lowercase();
            let Some(rank) = search_rank(agent, &name, &query) else {
                continue;
            };
            if let Some((distribution, integrity)) = agent.distribution.for_host(&targets, npm, uv)
            {
                matches.push((rank, name, agent, distribution, integrity));
            }
        }
        matches.sort_by(|a, b| (&a.0, &a.1, &a.2.id).cmp(&(&b.0, &b.1, &b.2.id)));
        Ok(SearchResult {
            agents: matches
                .into_iter()
                .take(limit)
                .map(|(_, _, agent, distribution, integrity)| SearchAgent {
                    agent: agent.clone(),
                    distribution,
                    integrity,
                })
                .collect(),
        })
    }

    async fn index(&self) -> Result<Arc<[Agent]>, String> {
        let mut cache = self.cache.lock().await;
        if let Some((instant, error)) = &cache.last_attempt {
            let ttl = if error.is_some() {
                RETRY_AFTER
            } else {
                FRESH_FOR
            };
            if instant.elapsed() < ttl {
                return cache.agents.clone().ok_or_else(|| {
                    error
                        .clone()
                        .unwrap_or_else(|| "ACP Registry is unavailable.".into())
                });
            }
        }
        match fetch_index().await {
            Ok(agents) => {
                let agents: Arc<[Agent]> = agents.into();
                cache.agents = Some(agents.clone());
                cache.last_attempt = Some((Instant::now(), None));
                Ok(agents)
            }
            Err(error) => {
                cache.last_attempt = Some((Instant::now(), Some(error.clone())));
                cache.agents.clone().ok_or(error)
            }
        }
    }
}

fn index_url() -> String {
    std::env::var("WORKBENCH_ACP_REGISTRY_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| INDEX_URL.to_string())
}

async fn fetch_index() -> Result<Vec<Agent>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| format!("Could not initialize ACP Registry client: {error}"))?;
    let mut response = client
        .get(index_url())
        .send()
        .await
        .map_err(|error| format!("Could not reach the ACP Registry: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "ACP Registry returned HTTP {}.",
            response.status().as_u16()
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err("ACP Registry response exceeds 1 MiB.".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_index(&bytes)
}

fn parse_index(bytes: &[u8]) -> Result<Vec<Agent>, String> {
    let index: Index = serde_json::from_slice(bytes)
        .map_err(|_| "ACP Registry returned an invalid index.".to_string())?;
    if !version_valid(&index.version) || index.agents.len() > MAX_AGENTS {
        return Err("ACP Registry returned an invalid index.".into());
    }
    Ok(index
        .agents
        .into_iter()
        .filter_map(|row| serde_json::from_value::<Agent>(row).ok())
        .filter_map(Agent::validated)
        .collect())
}

impl Agent {
    fn validated(mut self) -> Option<Self> {
        self.name = self.name.trim().to_owned();
        self.version = self.version.trim().to_owned();
        if !self
            .id
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
            || self.id.len() > 128
            || !self
                .id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
            || self.name.is_empty()
            || !bounded(&self.name, 160)
            || !version_valid(&self.version)
            || !bounded(&self.description, 1_024)
            || self.authors.len() > 16
            || self.authors.iter().any(|author| !bounded(author, 256))
            || self
                .license
                .as_ref()
                .is_some_and(|license| !bounded(license, 128))
        {
            return None;
        }
        // Upstream decodes each registry row against its schema and drops
        // rows that fail anywhere: a non-HTTPS link, a malformed binary
        // target, or a package spec without an exact version.
        if [&self.website, &self.repository, &self.icon]
            .into_iter()
            .flatten()
            .any(|value| !public_link(value))
        {
            return None;
        }
        if self.distribution.binary.values().any(|binary| {
            !public_link(&binary.archive)
                || !bounded(&binary.cmd, 1_024)
                || binary.cmd.trim().is_empty()
                || binary.sha256.as_ref().is_some_and(|checksum| {
                    !(checksum.len() == 64 && checksum.bytes().all(|c| c.is_ascii_hexdigit()))
                })
        }) {
            return None;
        }
        if self
            .distribution
            .npx
            .as_ref()
            .is_some_and(|package| !exact_package_version(&package.package, false))
            || self
                .distribution
                .uvx
                .as_ref()
                .is_some_and(|package| !exact_package_version(&package.package, true))
        {
            return None;
        }
        Some(self)
    }
}

impl Distributions {
    fn for_host(
        &self,
        targets: &[String],
        npm: bool,
        uv: bool,
    ) -> Option<(&'static str, &'static str)> {
        if let Some(binary) = targets.iter().find_map(|target| self.binary.get(target))
            && public_link(&binary.archive)
            && bounded(&binary.cmd, 1_024)
            && !binary.cmd.trim().is_empty()
        {
            let checksum = binary.sha256.as_ref().is_some_and(|checksum| {
                checksum.len() == 64 && checksum.bytes().all(|c| c.is_ascii_hexdigit())
            });
            return Some(("binary", if checksum { "sha256" } else { "registry" }));
        }
        if let Some(package) = &self.npx
            && exact_package_version(&package.package, false)
        {
            return npm.then_some(("npx", "registry"));
        }
        self.uvx
            .as_ref()
            .filter(|package| uv && exact_package_version(&package.package, true))
            .map(|_| ("uvx", "registry"))
    }
}

fn platform_targets() -> Vec<String> {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os @ ("linux" | "windows") => os,
        _ => return Vec::new(),
    };
    let arch = std::env::consts::ARCH;
    if !matches!(arch, "x86_64" | "aarch64") {
        return Vec::new();
    }
    let libc = if cfg!(all(target_os = "linux", target_env = "musl")) {
        "-musl"
    } else {
        ""
    };
    let mut targets = vec![format!("{os}-{arch}{libc}")];
    if os == "windows" && arch == "aarch64" {
        targets.push("windows-x86_64".into());
    }
    targets
}

fn public_link(value: &str) -> bool {
    bounded(value, 2_048)
        && Url::parse(value).is_ok_and(|url| {
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}

fn bounded(value: &str, max: usize) -> bool {
    value.encode_utf16().count() <= max
}

fn version_valid(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
}

fn exact_version(value: &str) -> bool {
    // Upstream: `v?[0-9]+\.[0-9]+\.[0-9]+(-prerelease)?(+build)?` with
    // non-empty dot-separated segments in the suffixes.
    let value = value.trim_start_matches(['v', 'V']);
    let (core, tail) = match value.split_once(['-', '+']) {
        Some((core, tail)) => (core, Some(tail)),
        None => (value, None),
    };
    let suffix_ok = tail.is_none_or(|tail| {
        !tail.is_empty()
            && tail.split('.').all(|part| {
                !part.is_empty() && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
    });
    suffix_ok
        && core.split('.').count() == 3
        && core
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

fn package_name_ok(name: &str, uv: bool) -> bool {
    let name_ok = |value: &str| {
        value
            .bytes()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
    };
    if uv {
        return name_ok(name);
    }
    // npm: either a scoped `@scope/name` or a bare package name.
    match name.strip_prefix('@') {
        Some(rest) => rest.split_once('/').is_some_and(|(scope, package)| {
            name_ok(scope) && name_ok(package) && !package.contains('/')
        }),
        None => name_ok(name),
    }
}

fn exact_package_version(spec: &str, uv: bool) -> bool {
    let parts = if uv {
        spec.rsplit_once("==")
            .filter(|(name, _)| !name.contains('@'))
            .or_else(|| spec.rsplit_once('@'))
    } else {
        spec.rsplit_once('@')
    };
    let Some((name, version)) = parts else {
        return false;
    };
    spec.len() <= 256 && package_name_ok(name, uv) && exact_version(version)
}

fn search_rank(agent: &Agent, name: &str, query: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(100);
    }
    let id = agent.id.as_str();
    if id == query || name == query {
        return Some(0);
    }
    if id.starts_with(query) || name.starts_with(query) {
        return Some(10);
    }
    let identity = format!("{id} {name}");
    let words = query.split_whitespace();
    if words.clone().all(|term| {
        identity
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|part| part.starts_with(term))
    }) {
        return Some(20);
    }
    if words
        .clone()
        .all(|term| id.contains(term) || name.contains(term))
    {
        return Some(30);
    }
    let authors = agent.authors.join(" ").to_lowercase();
    if words.clone().all(|term| authors.contains(term)) {
        return Some(40);
    }
    let description = agent.description.to_lowercase();
    let text = format!("{identity} {authors} {description}");
    words.clone().all(|term| text.contains(term)).then_some(50)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn selects_compatible_distributions_and_discards_invalid_rows() {
        let index = json!({
            "version": "1.0.0",
            "agents": [
                {"id":"../agent", "name":"Invalid"},
                {
                    // A non-HTTPS link fails upstream's row schema, so the
                    // whole agent is dropped, not just the link.
                    "id":"bad-link-acp", "name":"Bad Link", "version":"1.2.3",
                    "description":"Reads fixtures", "website":"javascript:alert(1)",
                    "distribution":{"npx":{"package":"@owner/agent@1.2.3"}}
                },
                {
                    "id":"test-acp", "name":"Test Agent", "version":"1.2.3",
                    "description":"Reads fixtures", "website":"https://example.invalid/test",
                    "distribution":{
                        "binary":{"linux-aarch64":{
                            "archive":"https://example.invalid/agent.tar.gz",
                            "cmd":"./agent",
                            "sha256":"ab".repeat(32)
                        }},
                        "npx":{"package":"@owner/agent@1.2.3"}
                    }
                }
            ]
        });
        let agents = parse_index(&serde_json::to_vec(&index).unwrap()).unwrap();
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert_eq!(agent.id, "test-acp");
        assert_eq!(
            agent.website.as_deref(),
            Some("https://example.invalid/test")
        );
        assert_eq!(
            agent
                .distribution
                .for_host(&["linux-aarch64".into()], false, false),
            Some(("binary", "sha256"))
        );
        assert_eq!(
            agent.distribution.for_host(&[], true, false),
            Some(("npx", "registry"))
        );
        assert_eq!(agent.distribution.for_host(&[], false, false), None);
        assert!(!exact_package_version("@owner/agent@latest", false));
        assert!(!exact_package_version("@owner/agent@1.2", false));
        assert!(!exact_package_version("owner/agent@1.2.3", false));
        assert!(exact_package_version("test-agent==1.2.3", true));
        assert!(exact_package_version("test-agent@v1.2.3-rc.1", true));
        assert!(!exact_package_version("test-agent==1.2.3-", true));
    }

    #[test]
    fn ranks_identity_before_authors_and_description() {
        let agent: Agent = serde_json::from_value(json!({
            "id": "test-agent", "name": "Test Agent", "version": "1.2.3",
            "description": "Reads fixtures", "authors": ["Example Team"],
            "distribution": {}
        }))
        .unwrap();
        assert_eq!(search_rank(&agent, "test agent", "test-agent"), Some(0));
        assert_eq!(search_rank(&agent, "test agent", "te ag"), Some(20));
        assert_eq!(search_rank(&agent, "test agent", "example team"), Some(40));
        assert_eq!(
            search_rank(&agent, "test agent", "reads fixtures"),
            Some(50)
        );
        assert_eq!(search_rank(&agent, "test agent", "missing"), None);
    }
}
