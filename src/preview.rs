mod chromium;
mod stream;

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex as SyncMutex, atomic::AtomicU64},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::header,
    routing::{get, post},
};
use reqwest::Url;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;

use crate::server::{ApiError, App, iso_utc};
use chromium::Chromium;

const MAX_TABS: usize = 6;
const DEFAULT_SIZE: (u32, u32) = (1280, 800);
const FRAME_INTERVAL: Duration = Duration::from_millis(180);
const ZOOM_LEVELS: &[f64] = &[
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];

type TabKey = (i64, String);

#[derive(Clone)]
pub(crate) struct Previews {
    state: Arc<SyncMutex<StateInner>>,
    slots: Arc<Semaphore>,
    events: broadcast::Sender<Value>,
    epoch: String,
    /// `<data-dir>/server-browser` when persistence is configured:
    /// persistent profile dirs live under `profiles/<encoded id>` and the
    /// reported catalog at `reported-profiles.json` (upstream layout).
    data_dir: Option<PathBuf>,
    catalog: Arc<SyncMutex<ProfileCatalog>>,
    /// Serializes profile browser acquisition so concurrent opens of the
    /// same persistent profile cannot race two processes onto one dir.
    profile_gate: Arc<Mutex<()>>,
}

#[derive(Default)]
struct ProfileCatalog {
    /// Reported non-builtin profiles (`{id, name, kind}` objects).
    profiles: Vec<Value>,
    default_profile_id: Option<String>,
}

struct ProfileBrowser {
    core: chromium::BrowserCoreHandle,
    refs: usize,
}

#[derive(Default)]
struct StateInner {
    tabs: BTreeMap<TabKey, (Arc<Tab>, Value)>,
    revision: u64,
    live_profiles: HashMap<String, ProfileBrowser>,
}

struct Tab {
    key: TabKey,
    page: Mutex<Page>,
    closed: CancellationToken,
    control: AtomicU64,
    next_viewer: AtomicU64,
    /// Persistent profile id when this tab owns a refcounted slot in a
    /// shared profile browser; `None` for ephemeral/desktop tabs.
    profile_id: Option<String>,
    _slot: OwnedSemaphorePermit,
}

struct Page {
    snapshot: Value,
    browser: Option<Chromium>,
    size: (u32, u32),
    /// Latest viewer-requested size from the stream (fill mode).
    viewer_size: Option<(u32, u32)>,
    last_frame: Option<(Instant, Bytes)>,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            slots: Arc::new(Semaphore::new(MAX_TABS)),
            events: broadcast::channel(64).0,
            epoch: crate::ws::server_epoch(),
            data_dir: None,
            catalog: Arc::default(),
            profile_gate: Arc::default(),
        }
    }
}

impl Previews {
    pub(crate) fn with_data_dir(data_dir: PathBuf) -> Self {
        let mut previews = Self::default();
        previews.data_dir = Some(data_dir);
        previews.load_catalog();
        previews
    }

    fn catalog_file(&self) -> Option<PathBuf> {
        self.data_dir.as_ref().map(|dir| dir.join("reported-profiles.json"))
    }

    fn load_catalog(&self) {
        let Some(path) = self.catalog_file() else {
            return;
        };
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        {
            let mut catalog = self.catalog.lock().unwrap();
            if let Some(profiles) = parsed.get("profiles").and_then(Value::as_array) {
                catalog.profiles = profiles.clone();
            }
            catalog.default_profile_id = parsed
                .get("defaultProfileId")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }

    fn save_catalog(&self) {
        let Some(path) = self.catalog_file() else {
            return;
        };
        let (profiles, default_profile_id) = {
            let catalog = self.catalog.lock().unwrap();
            (catalog.profiles.clone(), catalog.default_profile_id.clone())
        };
        let body = json!({ "profiles": profiles, "defaultProfileId": default_profile_id });
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, body.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    fn profile_dir(&self, profile_id: &str) -> Option<PathBuf> {
        let dir = self.data_dir.as_ref()?;
        let mut encoded = String::new();
        for byte in profile_id.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => {
                    encoded.push(byte as char)
                }
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        Some(dir.join("profiles").join(encoded))
    }

    /// Resolve a requested profile (id or case-insensitive name) against
    /// the built-ins and the reported catalog. Returns `(id, persistent)`;
    /// only the built-in `incognito` id is ephemeral.
    fn resolve_profile(&self, requested: Option<&str>) -> Result<(String, bool)> {
        let catalog = self.catalog.lock().unwrap();
        let wanted = requested
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| catalog.default_profile_id.clone())
            .unwrap_or_else(|| "default".to_string());
        if wanted == "default" || wanted == "incognito" {
            return Ok((wanted.clone(), wanted != "incognito"));
        }
        for profile in &catalog.profiles {
            let id = profile.get("id").and_then(Value::as_str).unwrap_or_default();
            let name = profile.get("name").and_then(Value::as_str).unwrap_or_default();
            if id == wanted || name.eq_ignore_ascii_case(&wanted) {
                return Ok((id.to_string(), true));
            }
        }
        let mut available = vec!["default".to_string(), "incognito".to_string()];
        for profile in &catalog.profiles {
            if let Some(id) = profile.get("id").and_then(Value::as_str) {
                available.push(id.to_string());
            }
        }
        bail!("Unknown browser profile '{wanted}'. Available profiles: {}", available.join(", "))
    }

    /// `preview.reportProfiles`: validate + union the reported catalog and
    /// persist non-builtin profiles (upstream reporter semantics).
    pub(crate) fn report_profiles(&self, payload: &Value) -> Result<()> {
        let rows = payload
            .get("profiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        ensure!(rows.len() <= 24, "profiles must contain at most 24 entries");
        let mut validated: Vec<Value> = Vec::new();
        for row in &rows {
            let obj = row
                .as_object()
                .context("each reported profile must be an object")?;
            let id = obj
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 64 && !s.chars().any(|c| c.is_control()))
                .context("profile id must be a non-empty string up to 64 characters")?;
            let name = obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && s.chars().count() <= 48)
                .context("profile name must be a non-empty string up to 48 characters")?;
            let kind_raw = obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("persistent");
            ensure!(
                matches!(kind_raw, "persistent" | "incognito"),
                "profile kind must be persistent or incognito"
            );
            // Only the built-in incognito id is ephemeral; user profiles
            // reporting an incognito kind are coerced persistent.
            let kind = if kind_raw == "incognito" && id == "incognito" {
                "incognito"
            } else {
                "persistent"
            };
            validated.push(json!({ "id": id, "name": name, "kind": kind }));
        }
        {
            let mut catalog = self.catalog.lock().unwrap();
            for entry in validated {
                let id = entry["id"].as_str().unwrap_or_default().to_string();
                if id == "default" || id == "incognito" {
                    continue;
                }
                if let Some(existing) = catalog
                    .profiles
                    .iter_mut()
                    .find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()))
                {
                    *existing = entry;
                } else {
                    catalog.profiles.push(entry);
                }
            }
            catalog.profiles.truncate(24);
            if let Some(default_id) = payload
                .get("defaultProfileId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                catalog.default_profile_id = Some(default_id.to_string());
            }
        }
        self.save_catalog();
        Ok(())
    }

    /// `preview.clearProfile`: close the profile's server tabs, shut its
    /// browser down, and delete its persisted directory. Incognito (and
    /// unknown-to-this-server ephemeral use) is a no-op.
    pub(crate) async fn clear_profile(&self, payload: &Value) -> Result<()> {
        let profile_id = payload["profileId"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("profileId required")?
            .to_string();
        if profile_id == "incognito" {
            return Ok(());
        }
        let keys: Vec<TabKey> = {
            let state = self.state.lock().unwrap();
            state
                .tabs
                .iter()
                .filter(|(_, (_, snapshot))| {
                    snapshot.get("profileId").and_then(Value::as_str) == Some(profile_id.as_str())
                })
                .map(|(key, _)| key.clone())
                .collect()
        };
        self.close_matching(|key| keys.contains(key)).await;
        let core = {
            let mut state = self.state.lock().unwrap();
            state.live_profiles.remove(&profile_id).map(|entry| entry.core)
        };
        if let Some(core) = core {
            chromium::shutdown_core(&core).await;
        }
        if let Some(dir) = self.profile_dir(&profile_id) {
            let _ = std::fs::remove_dir_all(&dir);
        }
        Ok(())
    }
}

fn timestamp() -> String {
    iso_utc(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64,
    )
}

fn tab_id(value: &Value) -> Result<&str> {
    value["tabId"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 128)
        .context("tabId required")
}

fn normalize_url(raw: &str) -> Result<String> {
    let raw = raw.trim();
    ensure!(
        !raw.is_empty() && raw.len() <= 2048,
        "Enter a URL up to 2048 characters"
    );
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else if raw.split('/').next().is_some_and(|host| {
        host == "localhost"
            || host.starts_with("localhost:")
            || host.starts_with("127.")
            || host.starts_with("[::1]")
    }) {
        format!("http://{raw}")
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&candidate).context("Enter a valid HTTP or HTTPS URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some(),
        "Open an HTTP or HTTPS URL"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Enter a URL without credentials"
    );
    ensure!(
        url.as_str().len() <= 2048,
        "Enter a URL up to 2048 characters"
    );
    Ok(url.into())
}

fn dimensions(value: &Value) -> Result<(u32, u32)> {
    let dimension = |name: &str| -> Result<u32> {
        value[name]
            .as_u64()
            .filter(|size| (240..=3840).contains(size))
            .map(|size| size as u32)
            .with_context(|| format!("viewport.{name} must be between 240 and 3840"))
    };
    let (width, height) = (dimension("width")?, dimension("height")?);
    ensure!(
        width * height <= 3840 * 2160,
        "Viewport area must not exceed {} pixels.",
        3840 * 2160
    );
    Ok((width, height))
}

/// Upstream preset ids (17 current + 8 legacy stored-setting ids).
const PRESET_IDS: &[&str] = &[
    "iphone-se", "iphone-xr", "iphone-12-pro", "iphone-14-pro-max", "pixel-7",
    "samsung-galaxy-s8-plus", "samsung-galaxy-s20-ultra", "ipad-mini", "ipad-air",
    "ipad-pro", "surface-pro-7", "surface-duo", "galaxy-z-fold-5", "asus-zenbook-fold",
    "samsung-galaxy-a51-71", "nest-hub", "nest-hub-max", "desktop-1920x1080",
    "desktop-1440x900", "laptop-1366x768", "laptop-1280x800", "ipad-pro-11",
    "iphone-15-pro", "pixel-8", "galaxy-s24",
];

fn viewport(value: &Value) -> Result<(u32, u32)> {
    match value["_tag"].as_str() {
        Some("fill") => Ok(DEFAULT_SIZE),
        Some("preset") => {
            let preset = value["presetId"]
                .as_str()
                .filter(|id| PRESET_IDS.contains(id))
                .context("presetId must be a known preview viewport preset")?;
            let _ = preset;
            dimensions(value)
        }
        Some("freeform") | None => dimensions(value),
        _ => bail!("Use a fill, freeform, or preset viewport"),
    }
}

fn viewport_is_fill(value: &Value) -> bool {
    value["_tag"].as_str() == Some("fill")
}

fn zoom(value: &Value) -> Result<f64> {
    value
        .as_f64()
        .filter(|zoom| ZOOM_LEVELS.contains(zoom))
        .context("zoomFactor must be positive and match a supported zoom level")
}

fn color_scheme(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|scheme| matches!(*scheme, "system" | "light" | "dark"))
        .context("colorScheme must be system, light, or dark")
}

impl Previews {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    pub(crate) fn list(&self, thread: i64) -> Value {
        let state = self.state.lock().unwrap();
        let sessions: Vec<_> = state
            .tabs
            .values()
            .filter(|(tab, _)| tab.key.0 == thread)
            .map(|(_, snapshot)| snapshot)
            .collect();
        json!({ "sessions": sessions, "serverEpoch": self.epoch, "revision": state.revision })
    }

    pub(crate) async fn open(&self, thread: i64, payload: &Value) -> Result<Value> {
        let runtime = payload["runtime"].as_str().unwrap_or("server");
        ensure!(
            matches!(runtime, "server" | "desktop"),
            "runtime must be server or desktop"
        );
        let url = payload
            .get("url")
            .map(|url| normalize_url(url.as_str().context("url must be a string")?))
            .transpose()?;
        let viewport = payload
            .get("viewport")
            .cloned()
            .unwrap_or_else(|| json!({"_tag":"fill"}));
        let size = self::viewport(&viewport)?;
        let zoom = payload
            .get("zoomFactor")
            .map(self::zoom)
            .transpose()?
            .unwrap_or(1.0);
        let scheme = payload
            .get("colorScheme")
            .map(color_scheme)
            .transpose()?
            .unwrap_or("system");
        let (profile, persistent) = self.resolve_profile(payload["profileId"].as_str())?;
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .context("Close a browser tab before opening another")?;
        let mut shared_profile: Option<String> = None;
        let browser = if runtime == "server" {
            let mut browser = if persistent && self.data_dir.is_some() {
                let _gate = self.profile_gate.lock().await;
                let existing = {
                    let mut state = self.state.lock().unwrap();
                    match state.live_profiles.get_mut(&profile) {
                        Some(entry) => {
                            entry.refs += 1;
                            Some(entry.core.clone())
                        }
                        None => None,
                    }
                };
                match existing {
                    Some(core) => Chromium::attach(core).await?,
                    None => {
                        let dir = self
                            .profile_dir(&profile)
                            .context("browser profile storage is not configured")?;
                        let handle = Chromium::launch_persistent(&dir).await?;
                        let core = handle.core_handle();
                        let mut state = self.state.lock().unwrap();
                        state.live_profiles.insert(
                            profile.clone(),
                            ProfileBrowser { core, refs: 1 },
                        );
                        handle
                    }
                }
            } else {
                Chromium::launch().await?
            };
            browser.resize(size.0, size.1, zoom).await?;
            if scheme != "system" {
                browser.color_scheme(scheme).await?;
            }
            if persistent && self.data_dir.is_some() {
                shared_profile = Some(profile.clone());
            }
            Some(browser)
        } else {
            None
        };
        let mut random = [0u8; 12];
        getrandom::fill(&mut random)
            .map_err(|err| anyhow!("Could not assign a browser tab ID: {err}"))?;
        let id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let key = (thread, id);
        let mut page = Page {
            snapshot: json!({
                "threadId":thread.to_string(), "tabId":key.1, "navStatus":{"_tag":"Idle"},
                "canGoBack":false, "canGoForward":false, "viewport":viewport,
                "runtime":runtime, "headless":runtime == "server", "profileId":profile,
                "colorScheme":scheme, "zoomFactor":zoom, "updatedAt":timestamp()
            }),
            size,
            browser,
            viewer_size: None,
            last_frame: None,
        };
        if let Some(reveal) = payload["reveal"].as_bool() {
            page.snapshot["reveal"] = json!(reveal);
        }
        if let Some(url) = url {
            if page.browser.is_some() {
                page.navigate(&url).await?;
            } else {
                page.snapshot["navStatus"] = json!({"_tag":"Loading", "url":url, "title":""});
            }
        }
        let snapshot = page.snapshot.clone();
        let tab = Arc::new(Tab {
            key: key.clone(),
            page: Mutex::new(page),
            closed: CancellationToken::new(),
            control: AtomicU64::new(0),
            next_viewer: AtomicU64::new(1),
            profile_id: shared_profile,
            _slot: slot,
        });
        let mut state = self.state.lock().unwrap();
        ensure!(
            !self.slots.is_closed(),
            "The browser service is shutting down"
        );
        state.tabs.insert(key.clone(), (tab, snapshot.clone()));
        self.emit(
            &mut state,
            &key,
            json!({"type":"opened","snapshot":snapshot}),
        );
        Ok(snapshot)
    }

    fn get(&self, thread: i64, id: &str) -> Result<Arc<Tab>> {
        self.state
            .lock()
            .unwrap()
            .tabs
            .get(&(thread, id.to_owned()))
            .map(|(tab, _)| tab.clone())
            .context("No interactive preview session is open for this tab on this server")
    }

    fn emit(&self, state: &mut StateInner, key: &TabKey, mut event: Value) {
        state.revision += 1;
        event["threadId"] = json!(key.0.to_string());
        event["tabId"] = json!(key.1);
        event["serverEpoch"] = json!(self.epoch);
        event["revision"] = json!(state.revision);
        event["createdAt"] = json!(timestamp());
        let _ = self.events.send(event);
    }

    fn update(&self, tab: &Tab, page: &mut Page, kind: &str, request: Option<Value>) {
        let mut state = self.state.lock().unwrap();
        let Some((_, stored)) = state.tabs.get_mut(&tab.key) else {
            return;
        };
        page.snapshot["updatedAt"] = json!(timestamp());
        *stored = page.snapshot.clone();
        let status = &page.snapshot["navStatus"];
        let mut event = if kind == "navigated" && status["_tag"] == "LoadFailed" {
            json!({
                "type":"failed", "url":status["url"], "title":status["title"],
                "code":status["code"], "description":status["description"],
                "canGoBack":page.snapshot["canGoBack"], "canGoForward":page.snapshot["canGoForward"]
            })
        } else {
            json!({"type":kind, "snapshot":page.snapshot})
        };
        if let Some(request) = request {
            event["request"] = request;
        }
        self.emit(&mut state, &tab.key, event);
    }

    pub(crate) async fn resize(&self, thread: i64, payload: &Value) -> Result<Value> {
        let setting = payload.get("viewport").context("viewport required")?;
        // Validate concrete viewports before tab lookup (upstream order);
        // fill resolves against the tab's latest viewer size below.
        let parsed_size = if viewport_is_fill(setting) {
            None
        } else {
            Some(viewport(setting)?)
        };
        let tab = self.get(thread, tab_id(payload)?)?;
        let mut page = tab.page.lock().await;
        let size = parsed_size.unwrap_or_else(|| page.viewer_size.unwrap_or(DEFAULT_SIZE));
        let zoom = page_zoom(&page);
        page.resize(size, zoom).await?;
        page.snapshot["viewport"] = setting.clone();
        self.update(&tab, &mut page, "resized", None);
        Ok(page.snapshot.clone())
    }

    pub(crate) async fn adjust(&self, thread: i64, payload: &Value) -> Result<Value> {
        let zoom = payload.get("zoomFactor").map(self::zoom).transpose()?;
        let scheme = payload.get("colorScheme").map(color_scheme).transpose()?;
        let clear = payload
            .get("clear")
            .map(|value| {
                value
                    .as_str()
                    .filter(|value| matches!(*value, "cookies" | "cache"))
                    .context("clear must be cookies or cache")
            })
            .transpose()?;
        let reload = payload["hardReload"].as_bool().unwrap_or(false);
        let tab = self.get(thread, tab_id(payload)?)?;
        let mut page = tab.page.lock().await;
        if let Some(zoom) = zoom {
            let size = page.size;
            page.resize(size, zoom).await?;
            page.snapshot["zoomFactor"] = json!(zoom);
        }
        if let Some(scheme) = scheme {
            if let Some(browser) = &mut page.browser {
                browser.color_scheme(scheme).await?;
            }
            page.snapshot["colorScheme"] = json!(scheme);
        }
        if let Some(browser) = &mut page.browser {
            if let Some(clear) = clear {
                let command = if clear == "cookies" {
                    "Network.clearBrowserCookies"
                } else {
                    "Network.clearBrowserCache"
                };
                browser.call(command, json!({})).await?;
            }
            if reload {
                browser
                    .call("Page.reload", json!({"ignoreCache":true}))
                    .await?;
            }
        }
        page.last_frame = None;
        let mut request = json!({});
        if reload {
            request["hardReload"] = json!(true);
        }
        if let Some(clear) = clear {
            request["clear"] = json!(clear);
        }
        self.update(
            &tab,
            &mut page,
            "resized",
            (reload || clear.is_some()).then_some(request),
        );
        Ok(page.snapshot.clone())
    }

    pub(crate) async fn report_status(&self, thread: i64, payload: &Value) -> Result<()> {
        let status = payload.get("navStatus").context("navStatus required")?;
        match status["_tag"].as_str() {
            Some("Idle") => {}
            Some("Loading" | "Success" | "LoadFailed") => {
                normalize_url(status["url"].as_str().context("navStatus.url required")?)?;
                ensure!(
                    status["title"]
                        .as_str()
                        .is_some_and(|title| title.encode_utf16().count() <= 512),
                    "navStatus.title must be a string up to 512 characters"
                );
                if status["_tag"] == "LoadFailed" {
                    ensure!(
                        status["code"].is_i64() && status["description"].is_string(),
                        "LoadFailed needs a code and description"
                    );
                }
            }
            _ => bail!("navStatus must be Idle, Loading, Success, or LoadFailed"),
        }
        for field in ["canGoBack", "canGoForward"] {
            ensure!(payload[field].is_boolean(), "{field} required");
        }
        let tab = self.get(thread, tab_id(payload)?)?;
        let mut page = tab.page.lock().await;
        ensure!(
            page.browser.is_none(),
            "The server controls navigation status for this tab"
        );
        for field in ["navStatus", "canGoBack", "canGoForward"] {
            page.snapshot[field] = payload[field].clone();
        }
        self.update(&tab, &mut page, "navigated", None);
        Ok(())
    }

    pub(crate) async fn close(&self, thread: i64, payload: &Value) -> Result<()> {
        let id = payload.get("tabId").map(|_| tab_id(payload)).transpose()?;
        self.close_matching(|key| key.0 == thread && id.is_none_or(|id| key.1 == id))
            .await;
        Ok(())
    }

    async fn close_matching(&self, matches: impl Fn(&TabKey) -> bool) {
        let tabs = {
            let mut state = self.state.lock().unwrap();
            let keys: Vec<_> = state
                .tabs
                .keys()
                .filter(|key| matches(key))
                .cloned()
                .collect();
            let mut tabs = Vec::new();
            for key in keys {
                if let Some((tab, _)) = state.tabs.remove(&key) {
                    tab.closed.cancel();
                    self.emit(&mut state, &key, json!({"type":"closed"}));
                    tabs.push(tab);
                }
            }
            tabs
        };
        for tab in tabs {
            if let Some(browser) = &mut tab.page.lock().await.browser.take() {
                browser.shutdown().await;
            }
            if let Some(profile_id) = &tab.profile_id {
                let core = {
                    let mut state = self.state.lock().unwrap();
                    match state.live_profiles.get_mut(profile_id) {
                        Some(entry) => {
                            entry.refs = entry.refs.saturating_sub(1);
                            if entry.refs == 0 {
                                state.live_profiles.remove(profile_id).map(|e| e.core)
                            } else {
                                None
                            }
                        }
                        None => None,
                    }
                };
                if let Some(core) = core {
                    chromium::shutdown_core(&core).await;
                }
            }
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.slots.close();
        self.close_matching(|_| true).await;
    }
}

fn page_zoom(page: &Page) -> f64 {
    page.snapshot["zoomFactor"].as_f64().unwrap_or(1.0)
}

impl Page {
    async fn resize(&mut self, size: (u32, u32), zoom: f64) -> Result<()> {
        if let Some(browser) = &mut self.browser {
            browser.resize(size.0, size.1, zoom).await?;
        }
        self.size = size;
        self.last_frame = None;
        Ok(())
    }

    async fn navigate(&mut self, url: &str) -> Result<()> {
        let browser = self
            .browser
            .as_mut()
            .context("This browser runs in the desktop client")?;
        let result = browser.call("Page.navigate", json!({"url":url})).await?;
        self.snapshot["navStatus"] = if let Some(error) = result["errorText"].as_str() {
            json!({"_tag":"LoadFailed", "url":url, "title":"", "description":error, "code":-2})
        } else {
            json!({"_tag":"Loading", "url":url, "title":""})
        };
        self.last_frame = None;
        Ok(())
    }

    async fn refresh_navigation(&mut self) -> Result<bool> {
        let browser = self
            .browser
            .as_mut()
            .context("This browser runs in the desktop client")?;
        let history = browser.call("Page.getNavigationHistory", json!({})).await?;
        let entries = history["entries"]
            .as_array()
            .context("Chromium history is unavailable")?;
        let index = history["currentIndex"]
            .as_u64()
            .context("Chromium history index is unavailable")? as usize;
        let entry = entries
            .get(index)
            .context("Chromium history entry is unavailable")?;
        let url = entry["url"].as_str().unwrap_or("about:blank");
        let old_status = &self.snapshot["navStatus"];
        let status = if old_status["_tag"] == "LoadFailed"
            && (old_status["url"] == url || url.starts_with("chrome-error:"))
        {
            old_status.clone()
        } else if url == "about:blank" || url.starts_with("chrome-error:") {
            json!({"_tag":"Idle"})
        } else {
            let title: String = entry["title"]
                .as_str()
                .unwrap_or("")
                .chars()
                .take(256)
                .collect();
            json!({"_tag":"Success", "url":url, "title":title})
        };
        let back = json!(index > 0);
        let forward = json!(index + 1 < entries.len());
        let changed = status != *old_status
            || back != self.snapshot["canGoBack"]
            || forward != self.snapshot["canGoForward"];
        if changed {
            self.snapshot["navStatus"] = status;
            self.snapshot["canGoBack"] = back;
            self.snapshot["canGoForward"] = forward;
        }
        Ok(changed)
    }
}

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/preview-stream/ws", get(stream::upgrade))
        .route(
            "/api/v1/threads/{id}/browser",
            get(list_http).post(open_http),
        )
        .route("/api/v1/threads/{id}/browser/{tab}/close", post(close_http))
        .route(
            "/workbench-browser.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/workbench-browser.js"),
                )
            }),
        )
}

async fn list_http(State(app): State<App>, Path(id): Path<i64>) -> Result<Json<Value>, ApiError> {
    app.thread(id)?;
    Ok(Json(app.previews.list(id)))
}

async fn open_http(
    State(app): State<App>,
    Path(id): Path<i64>,
    Json(mut payload): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    app.thread(id)?;
    if !payload.is_object() {
        return Err(ApiError::bad("Browser options must be an object"));
    }
    payload["runtime"] = json!("server");
    app.previews
        .open(id, &payload)
        .await
        .map(Json)
        .map_err(|error| ApiError::bad(format!("{error:#}")))
}

async fn close_http(
    State(app): State<App>,
    Path((id, tab)): Path<(i64, String)>,
) -> Result<Json<Value>, ApiError> {
    app.thread(id)?;
    app.previews
        .close(id, &json!({"tabId":tab}))
        .await
        .map_err(ApiError::operation)?;
    Ok(Json(Value::Null))
}
