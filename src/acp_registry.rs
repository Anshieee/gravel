//! Search the public ACP Registry for agents compatible with this host.
//!
//! The index URL defaults to the official CDN; `WORKBENCH_ACP_REGISTRY_URL`
//! overrides it (self-hosted mirrors and fixture tests, like the
//! `WORKBENCH_GH_BIN` forge override). Agent rows are validated the way
//! upstream's registry schema decodes them: a row with an invalid URL,
//! checksum, or non-exact package spec is dropped whole.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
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

    /// Prepare (install) one registry agent under `tools_root`,
    /// upstream `prepareAcpRegistryAgent` at catalog level: binary
    /// archives are downloaded, SHA-256-verified, safely extracted;
    /// npx/uvx packages are installed into a managed prefix.
    pub(crate) async fn prepare(
        &self,
        tools_root: &Path,
        agent_id: &str,
    ) -> Result<PrepareResult, String> {
        if !agent_id_valid(agent_id) {
            return Err(format!("invalid agent id: {agent_id}"));
        }
        let agents = self.index().await?;
        let agent = agents
            .iter()
            .find(|candidate| candidate.id == agent_id)
            .cloned()
            .ok_or_else(|| {
                format!("agent_not_found: ACP Registry does not contain agent '{agent_id}'")
            })?;
        let targets = platform_targets();
        let available = crate::provider::command_available;
        let npm = available("npm") || (cfg!(windows) && available("npm.cmd"));
        let uv = available(if cfg!(windows) { "uv.exe" } else { "uv" });
        let Some(compatible) = agent.distribution.compatible(&targets, npm, uv) else {
            return Err(if targets.is_empty() {
                "unsupported_platform: no compatible distribution for this platform".to_string()
            } else {
                format!(
                    "unsupported_distribution: ACP Registry agent {} has no compatible distribution",
                    agent.id
                )
            });
        };
        let distribution = compatible.kind();
        match &compatible {
            Compatible::Binary {
                target,
                archive,
                cmd,
                sha256,
            } => {
                install_binary(tools_root, &agent, target, archive, cmd, sha256.as_deref())
                    .await?;
            }
            Compatible::Npx(spec) => {
                ensure_package(tools_root, &agent, true, spec).await?;
            }
            Compatible::Uvx(spec) => {
                ensure_package(tools_root, &agent, false, spec).await?;
            }
        }
        Ok(PrepareResult {
            agent_id: agent.id,
            version: agent.version,
            distribution,
            prepared: true,
        })
    }

    /// Remove a prepared agent's managed install tree. Returns whether
    /// anything was removed.
    pub(crate) fn uninstall_agent(tools_root: &Path, agent_id: &str) -> Result<bool, String> {
        if !agent_id_valid(agent_id) {
            return Err(format!("invalid agent id: {agent_id}"));
        }
        let dir = tools_root.join(agent_id);
        if !dir.exists() {
            return Ok(false);
        }
        std::fs::remove_dir_all(&dir).map_err(|e| format!("could not remove {agent_id}: {e}"))?;
        Ok(true)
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

fn normalize_command_path(cmd: &str) -> Result<PathBuf, String> {
    let mut out = PathBuf::new();
    for segment in cmd.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." || segment.contains('\\') {
            return Err(format!("invalid agent command path: {cmd}"));
        }
        out.push(segment);
    }
    if out.as_os_str().is_empty() {
        return Err(format!("invalid agent command path: {cmd}"));
    }
    Ok(out)
}

fn agent_install_root(tools_root: &Path, agent: &Agent) -> PathBuf {
    tools_root
        .join(&agent.id)
        .join(encode_version_segment(&agent.version))
}

async fn download_archive(url: &str, dest: &Path) -> Result<String, String> {
    use tokio::io::AsyncWriteExt as _;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("could not initialize download client: {error}"))?;
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("download_failed: could not download {url}: {error}"))?;
    let final_url = response.url().clone();
    let scheme_ok = final_url.scheme() == "https"
        || (registry_overridden()
            && final_url.scheme() == "http"
            && final_url
                .host_str()
                .is_some_and(|host| host == "127.0.0.1" || host == "localhost"));
    if !scheme_ok {
        return Err("download_failed: archive URL must use HTTPS".to_string());
    }
    if !response.status().is_success() {
        return Err(format!(
            "download_failed: archive returned HTTP {}",
            response.status().as_u16()
        ));
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|error| format!("could not save archive: {error}"))?;
    let mut hasher = ring::digest::Context::new(&ring::digest::SHA256);
    let mut total: usize = 0;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("download_failed: {error}"))?
    {
        if chunk.len() > MAX_ARCHIVE_BYTES - total {
            return Err(format!(
                "archive_invalid: archive exceeds {MAX_ARCHIVE_BYTES} bytes"
            ));
        }
        total += chunk.len();
        hasher.update(&chunk);
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("could not save archive: {error}"))?;
    }
    file.flush()
        .await
        .map_err(|error| format!("could not save archive: {error}"))?;
    Ok(hex(&hasher.finish().as_ref()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveKind {
    TarGz,
    TarBz2,
    Zip,
    Raw,
}

fn archive_kind(archive_url: &str, cmd: &str) -> ArchiveKind {
    let path = Url::parse(archive_url)
        .map(|url| url.path().to_string())
        .unwrap_or_else(|_| archive_url.to_string())
        .to_ascii_lowercase();
    if path.ends_with(".tar.gz") || path.ends_with(".tgz") {
        ArchiveKind::TarGz
    } else if path.ends_with(".tar.bz2") || path.ends_with(".tbz2") {
        ArchiveKind::TarBz2
    } else if path.ends_with(".zip") {
        ArchiveKind::Zip
    } else if path.ends_with(".tar") {
        ArchiveKind::TarGz
    } else {
        let _ = cmd;
        ArchiveKind::Raw
    }
}

fn run_tool(program: &str, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("archive_invalid: could not run {program}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "archive_invalid: {program} failed ({})",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn validate_archive_entries(listing: &str) -> Result<(), String> {
    for entry in listing.lines() {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let unsafe_entry = entry.starts_with('/')
            || entry.split('/').any(|segment| segment == "..");
        if unsafe_entry {
            return Err(format!(
                "archive_invalid: archive contains an unsafe path: {entry}"
            ));
        }
    }
    Ok(())
}

/// Extract `archive` into `staging` and return the executable path for
/// `cmd` inside it. Synchronous (short-lived local tools).
fn extract_archive(archive: &Path, kind: ArchiveKind, staging: &Path, cmd: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(staging).map_err(|e| format!("could not create staging dir: {e}"))?;
    let archive_text = archive.to_string_lossy().into_owned();
    let staging_text = staging.to_string_lossy().into_owned();
    match kind {
        ArchiveKind::TarGz | ArchiveKind::TarBz2 => {
            let list_flag = if kind == ArchiveKind::TarGz { "-tzf" } else { "-tjf" };
            let listing = run_tool("tar", &[list_flag, &archive_text])?;
            validate_archive_entries(&listing)?;
            let extract_flag = if kind == ArchiveKind::TarGz { "-xzf" } else { "-xjf" };
            run_tool("tar", &[extract_flag, &archive_text, "-C", &staging_text])?;
        }
        ArchiveKind::Zip => {
            match run_tool("unzip", &["-Z1", &archive_text]) {
                Ok(listing) => {
                    validate_archive_entries(&listing)?;
                    run_tool("unzip", &["-q", &archive_text, "-d", &staging_text])?;
                }
                Err(_) => {
                    let listing = run_tool("tar", &["-tf", &archive_text])?;
                    validate_archive_entries(&listing)?;
                    run_tool("tar", &["-xf", &archive_text, "-C", &staging_text])?;
                }
            }
        }
        ArchiveKind::Raw => {
            let target = staging.join(normalize_command_path(cmd)?);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create staging dir: {e}"))?;
            }
            std::fs::copy(archive, &target)
                .map_err(|e| format!("could not stage executable: {e}"))?;
        }
    }
    let executable = staging.join(normalize_command_path(cmd)?);
    if !executable.is_file() {
        return Err(format!(
            "archive_invalid: archive did not contain '{cmd}'"
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("could not mark executable: {e}"))?;
    }
    Ok(executable)
}

async fn install_binary(
    tools_root: &Path,
    agent: &Agent,
    target: &str,
    archive: &str,
    cmd: &str,
    sha256: Option<&str>,
) -> Result<(), String> {
    let install_root = agent_install_root(tools_root, agent).join(target);
    let command_path = normalize_command_path(cmd)?;
    let executable = install_root.join(&command_path);
    if executable.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(tools_root)
        .map_err(|e| format!("could not create tools directory: {e}"))?;
    let staging = tools_root.join(format!(".staging-{}-{}", agent.id, random_suffix()));
    let archive_path = tools_root.join(format!(".download-{agent_id}", agent_id = agent.id));
    let digest = download_archive(archive, &archive_path).await?;
    if let Some(expected) = sha256.filter(|text| !text.trim().is_empty())
        && !digest.eq_ignore_ascii_case(expected.trim())
    {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!(
            "checksum_mismatch: ACP Registry agent {} download did not match its declared SHA-256",
            agent.id
        ));
    }
    let kind = archive_kind(archive, cmd);
    let staging_for_extract = staging.clone();
    let archive_for_extract = archive_path.clone();
    let cmd_owned = cmd.to_string();
    let extracted = tokio::task::spawn_blocking(move || {
        extract_archive(&archive_for_extract, kind, &staging_for_extract, &cmd_owned)
    })
    .await
    .map_err(|_| "extract task failed".to_string())??;
    let _ = std::fs::remove_file(&archive_path);
    let _ = extracted;
    if install_root.exists() {
        std::fs::remove_dir_all(&install_root)
            .map_err(|e| format!("could not replace install: {e}"))?;
    }
    if let Some(parent) = install_root.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create install directory: {e}"))?;
    }
    std::fs::rename(&staging, &install_root)
        .map_err(|e| format!("could not install agent {}: {e}", agent.id))?;
    Ok(())
}

fn random_suffix() -> String {
    let mut buf = [0u8; 6];
    getrandom::fill(&mut buf).expect("getrandom must succeed");
    hex(&buf)
}

async fn ensure_package(
    tools_root: &Path,
    agent: &Agent,
    is_npx: bool,
    spec: &str,
) -> Result<(), String> {
    let root = agent_install_root(tools_root, agent).join(if is_npx { "npm" } else { "python" });
    let receipt_path = root.join(".workbench-receipt.json");
    if receipt_path.is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(&root)
        .map_err(|e| format!("could not create the managed install directory for {}: {e}", agent.id))?;
    let mut command = if is_npx {
        let mut cmd = tokio::process::Command::new("npm");
        cmd.args(["install", "--global", spec, "--prefix"])
            .arg(&root)
            .env("npm_config_prefix", &root);
        cmd
    } else {
        let mut cmd = tokio::process::Command::new("uv");
        cmd.args(["tool", "install", "--force", spec])
            .env("UV_TOOL_DIR", &root)
            .env("UV_TOOL_BIN_DIR", root.join("bin"));
        cmd
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(300), command.output())
        .await
        .map_err(|_| format!("install_failed: installing {} timed out", agent.id))?
        .map_err(|error| format!("install_failed: could not run package manager: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let snippet: String = stderr.trim().chars().take(400).collect();
        return Err(format!(
            "install_failed: installing {} failed: {}",
            agent.id,
            snippet.trim()
        ));
    }
    let candidates = package_command_candidates(&agent.id, spec, !is_npx);
    let bin_dirs: Vec<PathBuf> = if is_npx {
        vec![root.join("node_modules").join(".bin")]
    } else {
        vec![root.join("bin")]
    };
    let executable = candidates.iter().find_map(|candidate| {
        bin_dirs
            .iter()
            .map(|dir| dir.join(candidate))
            .find(|path| path.is_file())
    });
    let Some(executable) = executable else {
        return Err(format!(
            "install_failed: installed package for {} produced no known executable ({})",
            agent.id,
            candidates.join(", ")
        ));
    };
    let receipt = serde_json::json!({
        "agentId": agent.id,
        "agentVersion": agent.version,
        "distribution": if is_npx { "npx" } else { "uvx" },
        "packageSpec": spec,
        "executablePath": executable.to_string_lossy(),
    });
    std::fs::write(&receipt_path, receipt.to_string())
        .map_err(|e| format!("could not write install receipt: {e}"))?;
    Ok(())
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
            !archive_url_ok(&binary.archive)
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum Compatible {
    Binary {
        target: String,
        archive: String,
        cmd: String,
        sha256: Option<String>,
    },
    Npx(String),
    Uvx(String),
}

impl Compatible {
    fn kind(&self) -> &'static str {
        match self {
            Compatible::Binary { .. } => "binary",
            Compatible::Npx(_) => "npx",
            Compatible::Uvx(_) => "uvx",
        }
    }

    fn integrity(&self) -> &'static str {
        match self {
            Compatible::Binary { sha256, .. } if sha256.is_some() => "sha256",
            _ => "registry",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PrepareResult {
    pub agent_id: String,
    pub version: String,
    pub distribution: &'static str,
    pub prepared: bool,
}

const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;

fn agent_id_valid(id: &str) -> bool {
    id.len() <= 128
        && id
            .as_bytes()
            .first()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
}

fn encode_version_segment(version: &str) -> String {
    let mut out = String::new();
    for byte in version.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn registry_overridden() -> bool {
    std::env::var("WORKBENCH_ACP_REGISTRY_URL")
        .is_ok_and(|value| !value.trim().is_empty())
}

/// Archive URLs must be public HTTPS, except on loopback when the
/// registry index itself is overridden (fixture/self-hosted mirrors).
fn archive_url_ok(value: &str) -> bool {
    if public_link(value) {
        return true;
    }
    if !registry_overridden() {
        return false;
    }
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "http"
            && url
                .host_str()
                .is_some_and(|host| host == "127.0.0.1" || host == "localhost")
            && url.username().is_empty()
    })
}

fn package_name_of(spec: &str, uv: bool) -> String {
    let name = if uv {
        spec.rsplit_once("==")
            .filter(|(name, _)| !name.contains('@'))
            .map(|(name, _)| name)
            .or_else(|| spec.rsplit_once('@').map(|(name, _)| name))
            .unwrap_or(spec)
    } else {
        spec.rsplit_once('@').map(|(name, _)| name).unwrap_or(spec)
    };
    match name.rsplit_once('/') {
        Some((_, leaf)) if name.starts_with('@') => leaf.to_string(),
        _ => name.to_string(),
    }
}

fn package_command_candidates(agent_id: &str, spec: &str, uv: bool) -> Vec<String> {
    let package_name = package_name_of(spec, uv);
    let stripped = package_name.strip_suffix("-acp").unwrap_or(&package_name).to_string();
    let mut candidates = vec![
        agent_id.to_string(),
        package_name,
        stripped,
    ];
    candidates.retain(|c| {
        c.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && c.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    });
    candidates.dedup();
    candidates
}

impl Distributions {
    fn compatible(&self, targets: &[String], npm: bool, uv: bool) -> Option<Compatible> {
        for target in targets {
            if let Some(binary) = self.binary.get(target)
                && archive_url_ok(&binary.archive)
                && bounded(&binary.cmd, 1_024)
                && !binary.cmd.trim().is_empty()
            {
                return Some(Compatible::Binary {
                    target: target.clone(),
                    archive: binary.archive.clone(),
                    cmd: binary.cmd.clone(),
                    sha256: binary.sha256.clone(),
                });
            }
        }
        if let Some(package) = &self.npx
            && exact_package_version(&package.package, false)
            && npm
        {
            return Some(Compatible::Npx(package.package.clone()));
        }
        if let Some(package) = &self.uvx
            && uv
            && exact_package_version(&package.package, true)
        {
            return Some(Compatible::Uvx(package.package.clone()));
        }
        None
    }

    fn for_host(
        &self,
        targets: &[String],
        npm: bool,
        uv: bool,
    ) -> Option<(&'static str, &'static str)> {
        self.compatible(targets, npm, uv)
            .map(|compatible| (compatible.kind(), compatible.integrity()))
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
    fn agent_ids_and_version_segments_are_path_safe() {
        assert!(agent_id_valid("codex-acp"));
        assert!(agent_id_valid("a1.b_c-d"));
        assert!(!agent_id_valid("../escape"));
        assert!(!agent_id_valid("a/b"));
        assert!(!agent_id_valid(""));
        assert!(!agent_id_valid("-leading-dash"));
        assert_eq!(encode_version_segment("1.2.3+build"), "1.2.3%2Bbuild");
        assert_eq!(package_name_of("@owner/agent@1.2.3", false), "agent");
        assert_eq!(package_name_of("agent==1.2.3", true), "agent");
        assert_eq!(
            package_command_candidates("codex-acp", "@owner/codex-acp@1.0.0", false),
            vec!["codex-acp".to_string(), "codex".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn extract_binary_archive_and_raw() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        // Raw archive: copy lands at the command path, executable bit set.
        let raw = dir.path().join("agent.bin");
        std::fs::write(&raw, b"#!/bin/sh\necho hi\n").unwrap();
        let staging = dir.path().join("staging-raw");
        let exe = extract_archive(&raw, ArchiveKind::Raw, &staging, "bin/agent").unwrap();
        assert!(exe.is_file());
        assert_eq!(std::fs::read(&exe).unwrap(), b"#!/bin/sh\necho hi\n");

        // tar.gz with a nested executable.
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("pkg")).unwrap();
        let mut f = std::fs::File::create(src.join("pkg/agent")).unwrap();
        f.write_all(b"#!/bin/sh\necho tar\n").unwrap();
        let archive = dir.path().join("agent.tar.gz");
        let packed = std::process::Command::new("tar")
            .args(["-czf", archive.to_str().unwrap(), "-C", src.to_str().unwrap(), "pkg"])
            .status()
            .unwrap();
        assert!(packed.success(), "tar fixture creation failed");
        let staging2 = dir.path().join("staging-tar");
        let exe2 = extract_archive(&archive, ArchiveKind::TarGz, &staging2, "pkg/agent").unwrap();
        assert!(exe2.is_file());
        assert_eq!(std::fs::read(&exe2).unwrap(), b"#!/bin/sh\necho tar\n");
        use std::os::unix::fs::PermissionsExt as _;
        assert_ne!(
            std::fs::metadata(&exe2).unwrap().permissions().mode() & 0o111,
            0,
            "executable bit must be set"
        );

        // Traversal command paths are refused.
        assert!(normalize_command_path("../evil").is_err());
        assert!(normalize_command_path("a/../../evil").is_err());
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
