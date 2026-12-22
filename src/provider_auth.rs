//! Provider sign-in flows run by this server.
//!
//! T3's `provider.auth.*` surface (`packages/contracts/src/providerSetup.ts`)
//! is one small state machine per provider instance: a flow id, a phase, the
//! interaction the person has to act on - a browser link, a device code, or a
//! credential form - and a cancel path. The credential itself stays the
//! provider CLI's. This module only runs the CLI's own login command under
//! that instance's environment, so a second account signs in under its own
//! `CODEX_HOME` and the first account's files are never touched.
//!
//! What this build can drive is Codex's CLI, for both `codex` and `codex-app`:
//! `codex login` for the ChatGPT method and `codex login --with-api-key` for a
//! key. The methods are T3's own (`apps/server/src/provider/CodexCliAuth.ts`):
//! `chatgpt` (type `agent`) and `apiKey` (type `credentials`), with the
//! interaction chosen by `callbackMode` - `server` gives the browser link the
//! CLI's own localhost listener serves, `client` gives a device code. Every
//! other driver keeps its credential in a CLI this build cannot drive, so its
//! method list is empty and its state says so, rather than offering a button
//! that could not work.
//!
//! Nothing here reads or stores a credential: the key a person types goes
//! straight into the CLI's stdin and no CLI output line carrying a URL or a
//! one-time code is ever copied into a state message.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::server::App;

/// How long a flow may sit before this server kills it. Codex's device code
/// expires in fifteen minutes, the longest window either method names.
const FLOW_TTL: Duration = Duration::from_secs(15 * 60);
/// A key longer than this is not a key.
const KEY_MAX_CHARS: usize = 16_384;
/// The drivers whose sign-in this build runs itself.
const DRIVEN: [&str; 2] = ["codex", "codex-app"];
/// How long a finished flow's verdict is worth showing. A flow that has ended
/// is not a flow: after this the account's own status line is the answer, so a
/// stale message can never sit in front of the person when they open the
/// dialog again.
const SETTLED_TTL: Duration = Duration::from_secs(120);

/// One flow, as the client sees it plus what this server needs to stop it.
struct Flow {
    flow_id: String,
    driver: String,
    method: String,
    phase: &'static str,
    authorization_url: Option<String>,
    user_code: Option<String>,
    message: Option<String>,
    expires_at: Option<String>,
    /// A signalled cancel reaches the runner, which kills its own child.
    cancel: Option<tokio::sync::mpsc::Sender<()>>,
    /// The pid this flow's child was given. The signal above is the polite
    /// path; the pid is the one that holds when a flow is replaced and its
    /// runner has already left its loop, so a replaced flow cannot outlive
    /// itself.
    pid: Option<u32>,
    /// When the flow reached an outcome rather than a step.
    settled: Option<std::time::Instant>,
}

impl Flow {
    /// Whether this flow is still something to report. A cancelled flow is
    /// gone; a finished one keeps its verdict only for a short while.
    fn is_live(&self) -> bool {
        if matches!(self.phase, "cancelled") {
            return false;
        }
        self.settled
            .map_or(true, |at| at.elapsed() < SETTLED_TTL)
    }
}

fn flows() -> &'static Mutex<HashMap<String, Flow>> {
    static FLOWS: OnceLock<Mutex<HashMap<String, Flow>>> = OnceLock::new();
    FLOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The sign-in methods one driver offers, in T3's shape. Empty means this
/// build does not run that driver's sign-in.
pub(crate) fn methods_for(driver: &str) -> Value {
    if !DRIVEN.contains(&driver) {
        return json!([]);
    }
    json!([
        {
            "id": "chatgpt",
            "name": "ChatGPT account",
            "description": Value::Null,
            "type": "agent",
        },
        {
            "id": "apiKey",
            "name": "API key",
            "description": Value::Null,
            "type": "credentials",
        },
    ])
}

fn has_method(methods: &Value, id: &str) -> bool {
    methods
        .as_array()
        .map(|list| {
            list.iter()
                .any(|method| method.get("id").and_then(Value::as_str) == Some(id))
        })
        .unwrap_or(false)
}

fn required_id(payload: &Value, field: &str) -> Result<String, String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{field} required"))
}

/// A stored account's driver and environment, or the driver a bare provider id
/// names. An id that is neither is a mistake worth saying out loud.
fn resolve(app: &App, instance_id: &str) -> Result<(String, Vec<(String, String)>), String> {
    let resolved = crate::provider_instances::resolve(app, instance_id);
    if !crate::provider::providers()
        .iter()
        .any(|info| info.id == resolved.driver)
    {
        return Err(format!(
            "`{instance_id}` is not a provider or stored account this build can run"
        ));
    }
    Ok((resolved.driver, resolved.env))
}

fn new_flow_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    format!("flow-{millis:x}-{count:x}")
}

fn expiry_iso(after: Duration) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64);
    crate::server::iso_utc(now + after.as_secs() as i64)
}

fn interaction_json(flow: &Flow) -> Value {
    if !matches!(flow.phase, "starting" | "waiting") {
        return Value::Null;
    }
    match flow.method.as_str() {
        "apiKey" => json!({
            "type": "credentials",
            "id": "apiKey",
            "fields": [{ "name": "apiKey", "label": "OpenAI API key", "secret": true }],
        }),
        _ => {
            let Some(url) = flow.authorization_url.clone() else {
                return Value::Null;
            };
            match &flow.user_code {
                Some(code) => json!({
                    "type": "deviceCode",
                    "id": "deviceCode",
                    "url": url,
                    "userCode": code,
                }),
                None => json!({
                    "type": "browser",
                    "id": "browser",
                    "url": url,
                    "requiresConsent": false,
                    "acceptsCallback": false,
                }),
            }
        }
    }
}

fn flow_json(instance_id: &str, flow: &Flow, methods: &Value) -> Value {
    json!({
        "instanceId": instance_id,
        "phase": flow.phase,
        "flowId": flow.flow_id,
        "authorizationUrl": flow.authorization_url,
        "expiresAt": flow.expires_at,
        "message": flow.message,
        "methods": methods,
        "interaction": interaction_json(flow),
        "credentialOwner": "provider",
    })
}

/// `provider.auth.state` / `GET`-shaped read: the live flow when one exists,
/// otherwise idle with the CLI's own answer about this account.
pub(crate) async fn state(app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_id(payload, "instanceId")?;
    let (driver, env) = resolve(app, &instance_id)?;
    let methods = methods_for(&driver);
    let snapshot = {
        let registry = flows()
            .lock()
            .map_err(|_| "provider sign-in registry is poisoned".to_string())?;
        registry.get(&instance_id).map(|flow| {
            (
                flow.is_live(),
                (
                    flow.flow_id.clone(),
                    flow.driver.clone(),
                    flow.method.clone(),
                    flow.phase,
                    flow.authorization_url.clone(),
                    flow.user_code.clone(),
                    flow.message.clone(),
                    flow.expires_at.clone(),
                ),
            )
        })
    };
    // A flow that has ended is not a flow: its last line is the past, and the
    // account's own status line below is the answer. Cancelling drops the entry
    // outright; a finished flow keeps its verdict for a short while and then
    // stops being served, so nothing stale is handed to a dialog that opens
    // later.
    let running = match snapshot {
        Some((true, fields)) => Some(fields),
        Some((false, _)) => {
            if let Ok(mut registry) = flows().lock() {
                registry.remove(&instance_id);
            }
            None
        }
        None => None,
    };
    if let Some((flow_id, driver, method, phase, url, code, message, expires_at)) = running {
        let flow = Flow {
            flow_id,
            driver,
            method,
            phase,
            authorization_url: url,
            user_code: code,
            message,
            expires_at,
            cancel: None,
            pid: None,
            settled: None,
        };
        return Ok(flow_json(&instance_id, &flow, &methods));
    }
    let (is_signed_in, detail) = match crate::provider::providers()
        .into_iter()
        .find(|info| info.id == driver)
    {
        Some(info) => {
            let auth = crate::provider::auth_with_env(&info, &env).await;
            (auth.state == "signed_in", auth.detail)
        }
        None => (false, String::new()),
    };
    let message = if !has_method(&methods, "chatgpt") {
        format!(
            "This build does not run sign-in for {driver}; its own CLI holds the credential on this host."
        )
    } else if detail.is_empty() {
        if is_signed_in {
            "Signed in.".to_string()
        } else {
            "Not signed in.".to_string()
        }
    } else {
        detail
    };
    Ok(json!({
        "instanceId": instance_id,
        "phase": "idle",
        "flowId": Value::Null,
        "authorizationUrl": Value::Null,
        "expiresAt": Value::Null,
        "message": message,
        "methods": methods,
        "interaction": Value::Null,
        "credentialOwner": "provider",
    }))
}

/// Start one flow for an instance, replacing whatever was running there.
pub(crate) async fn start(app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_id(payload, "instanceId")?;
    let (driver, env) = resolve(app, &instance_id)?;
    let methods = methods_for(&driver);
    if !has_method(&methods, "chatgpt") {
        return Err(format!(
            "This build does not run sign-in for {driver}; its own CLI holds the credential on this host."
        ));
    }
    let method_id = payload
        .get("methodId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("chatgpt")
        .to_string();
    if !has_method(&methods, &method_id) {
        return Err(format!(
            "`{method_id}` is not a sign-in method for {instance_id}"
        ));
    }
    let device_code = payload
        .get("callbackMode")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some("client");
    stop(&instance_id, None);
    let flow_id = new_flow_id();
    if method_id == "apiKey" {
        let flow = Flow {
            flow_id,
            driver,
            method: method_id,
            phase: "waiting",
            authorization_url: None,
            user_code: None,
            message: Some(
                "Paste an OpenAI API key. Codex stores it and checks it when a run needs it."
                    .to_string(),
            ),
            expires_at: Some(expiry_iso(FLOW_TTL)),
            cancel: None,
            pid: None,
            settled: None,
        };
        flows()
            .lock()
            .map_err(|_| "provider sign-in registry is poisoned".to_string())?
            .insert(instance_id.clone(), flow);
        return state(app, payload).await;
    }
    let (cancel_tx, cancel_rx) = tokio::sync::mpsc::channel(1);
    let flow = Flow {
        flow_id: flow_id.clone(),
        driver: driver.clone(),
        method: method_id.clone(),
        phase: "starting",
        authorization_url: None,
        user_code: None,
        message: Some(format!("Starting `{}` sign-in…", driver)),
        expires_at: Some(expiry_iso(FLOW_TTL)),
        cancel: Some(cancel_tx),
        pid: None,
        settled: None,
    };
    flows()
        .lock()
        .map_err(|_| "provider sign-in registry is poisoned".to_string())?
        .insert(instance_id.clone(), flow);
    tokio::spawn(run_login(
        instance_id.clone(),
        flow_id,
        driver,
        env,
        device_code,
        cancel_rx,
    ));
    state(app, payload).await
}

/// `provider.auth.respond`: the credential form, or the browser prompt's
/// accept/decline.
pub(crate) async fn respond(app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_id(payload, "instanceId")?;
    let flow_id = required_id(payload, "flowId")?;
    let interaction_id = required_id(payload, "interactionId")?;
    let response = payload
        .get("response")
        .ok_or_else(|| "`response` required".to_string())?;
    let kind = response
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let method = {
        let registry = flows()
            .lock()
            .map_err(|_| "provider sign-in registry is poisoned".to_string())?;
        let flow = registry
            .get(&instance_id)
            .filter(|flow| flow.flow_id == flow_id)
            .ok_or_else(|| {
                format!("No provider sign-in flow {flow_id} is in progress for {instance_id}")
            })?;
        flow.method.clone()
    };
    let (driver, env) = resolve(app, &instance_id)?;
    match kind.as_str() {
        "credentials" => {
            if method != "apiKey" || interaction_id != "apiKey" {
                return Err(format!(
                    "The {method} flow for {instance_id} does not take credentials"
                ));
            }
            let key = response
                .get("values")
                .and_then(|values| values.get("apiKey"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if key.is_empty() {
                return Err("Enter an OpenAI API key.".to_string());
            }
            if key.chars().count() > KEY_MAX_CHARS {
                return Err("That key is longer than an API key can be.".to_string());
            }
            set_phase(
                &instance_id,
                &flow_id,
                "verifying",
                Some("Codex is saving the key…".to_string()),
            );
            let Some(info) = crate::provider::providers()
                .into_iter()
                .find(|info| info.id == driver)
            else {
                return Err(format!("`{driver}` is not a provider this build can run"));
            };
            let saved = save_api_key(&info.command, &env, &key).await;
            match saved {
                Ok(()) => {
                    finish(&instance_id, &flow_id, &driver, &env, true, None).await;
                }
                Err(detail) => set_phase(&instance_id, &flow_id, "failed", Some(detail)),
            }
        }
        "browser" => {
            let action = response
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match action {
                "decline" => {
                    stop(&instance_id, Some(&flow_id));
                    return state(app, payload).await;
                }
                "accept" => set_phase(
                    &instance_id,
                    &flow_id,
                    "waiting",
                    Some("Finish signing in in the browser; this page follows along.".to_string()),
                ),
                other => {
                    return Err(format!("`{other}` is not a browser sign-in answer"));
                }
            }
        }
        other => {
            return Err(format!(
                "The {method} flow for {instance_id} does not take a `{other}` response"
            ));
        }
    }
    state(app, payload).await
}

/// `provider.auth.cancel`: kill the flow's child and forget the flow. What
/// comes back is the account's own state, not the cancelled flow's last line:
/// a dialog that cancels must land on "what this account is now", which is the
/// same answer an idle `state` gives. Cancelling nothing is a mistake worth
/// reporting, as T3 does.
pub(crate) async fn cancel(app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_id(payload, "instanceId")?;
    let flow_id = payload
        .get("flowId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    if !stop(&instance_id, flow_id.as_deref()) {
        return Err(format!(
            "No provider sign-in flow is in progress for {instance_id}"
        ));
    }
    let mut state = state(app, payload).await?;
    if let Value::Object(map) = &mut state {
        map.insert("cancelled".into(), Value::Bool(true));
    }
    Ok(state)
}

/// Stop one flow for good: signal its runner, kill the child it owns, and take
/// the entry out of the registry so nothing can serve its last line afterwards.
/// Returns whether there was a flow to stop.
fn stop(instance_id: &str, flow_id: Option<&str>) -> bool {
    let Ok(mut registry) = flows().lock() else {
        return false;
    };
    let Some(current) = registry.get(instance_id) else {
        return false;
    };
    if let Some(expected) = flow_id {
        if current.flow_id != expected {
            return false;
        }
    }
    let Some(flow) = registry.remove(instance_id) else {
        return false;
    };
    drop(registry);
    if let Some(cancel) = flow.cancel {
        let _ = cancel.try_send(());
    }
    // The runner kills its own child when the signal reaches it. This covers
    // the case the signal does not: a flow replaced while its runner is already
    // on its way out, which used to leave `codex login` alive as this server's
    // own child for minutes after two cancels had both answered `cancelled`.
    if let Some(pid) = flow.pid {
        kill_flow_child(pid);
    }
    true
}

/// Kill the child a flow owns, and the process group it leads, so nothing it
/// started survives it. The pid is only signalled while it is still this
/// server's own child, so a recycled pid is never a target.
fn kill_flow_child(pid: u32) {
    if pid == 0 || !is_our_child(pid) {
        return;
    }
    let pid = pid as i32;
    // The child is its own group leader (`process_group(0)` at spawn), so the
    // negative pid reaches everything `codex login` started as well.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

/// Whether `pid` is still a direct child of this process.
fn is_our_child(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // `pid (comm) state ppid ...`: the command name is parenthesised and may
    // hold spaces or parentheses of its own, so the fields start after the last
    // ')'.
    let Some((_, rest)) = stat.rsplit_once(')') else {
        return false;
    };
    rest.split_whitespace()
        .nth(1)
        .and_then(|ppid| ppid.parse::<u32>().ok())
        == Some(std::process::id())
}

/// Record the pid a flow's child was given, if that flow is still the one on
/// the instance.
fn set_pid(instance_id: &str, flow_id: &str, pid: Option<u32>) {
    let Ok(mut registry) = flows().lock() else {
        return;
    };
    let Some(flow) = registry.get_mut(instance_id) else {
        return;
    };
    if flow.flow_id == flow_id {
        flow.pid = pid;
    }
}

fn set_phase(instance_id: &str, flow_id: &str, phase: &'static str, message: Option<String>) {
    let Ok(mut registry) = flows().lock() else {
        return;
    };
    let Some(flow) = registry.get_mut(instance_id) else {
        return;
    };
    // A newer flow may have replaced this one while the child was exiting.
    if flow.flow_id != flow_id {
        return;
    }
    flow.phase = phase;
    if message.is_some() {
        flow.message = message;
    }
    if matches!(phase, "succeeded" | "failed" | "cancelled") {
        flow.settled = Some(std::time::Instant::now());
    }
}

fn absorb(instance_id: &str, flow_id: &str, line: &str, device_code: bool) {
    let text = strip_ansi_escapes::strip_str(line);
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let Ok(mut registry) = flows().lock() else {
        return;
    };
    let Some(flow) = registry.get_mut(instance_id) else {
        return;
    };
    if flow.flow_id != flow_id {
        return;
    }
    if text.starts_with("Starting local login server") && flow.phase == "starting" {
        flow.message = Some("Codex is listening for the browser's answer on this host.".to_string());
        return;
    }
    if let Some(url) = sign_in_url(text) {
        flow.authorization_url = Some(url);
        if flow.user_code.is_some() || !device_code {
            flow.phase = "waiting";
            flow.message = Some(if device_code {
                "Open the link and enter the code below.".to_string()
            } else {
                "Open the link to finish signing in; this page follows along.".to_string()
            });
        }
        return;
    }
    if device_code && flow.user_code.is_none() && is_device_code(text) {
        flow.user_code = Some(text.to_string());
        if flow.authorization_url.is_some() {
            flow.phase = "waiting";
            flow.message = Some("Open the link and enter the code below.".to_string());
        }
        return;
    }
}

/// A sign-in URL is the only line this server copies out of the CLI's output.
fn sign_in_url(text: &str) -> Option<String> {
    let lowered = text.to_ascii_lowercase();
    let start = lowered.find("http://").or_else(|| lowered.find("https://"))?;
    let candidate = text[start..].trim();
    if candidate.chars().count() > 16_384 {
        return None;
    }
    // A URL here is a link to open, so anything with a space or a quote in it
    // is prose that happened to contain one.
    if candidate
        .chars()
        .any(|c| c.is_whitespace() || c == '"' || c == '\'' || c == '<' || c == '>')
    {
        return None;
    }
    // The CLI also prints its own callback listener. That is a port on this
    // machine, not somewhere a person can go: handing it over would open a
    // page that cannot work on their own computer.
    let host = candidate
        .split("://")
        .nth(1)
        .unwrap_or_default()
        .split(['/', ':', '?'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(host.as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]") {
        return None;
    }
    Some(candidate.to_string())
}

/// Codex's device codes look like `GRF1-JDPMM`.
fn is_device_code(text: &str) -> bool {
    let mut parts = text.split('-');
    let (Some(first), Some(second), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let shape = |part: &str| {
        (4..=8).contains(&part.chars().count())
            && part
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    };
    shape(first) && shape(second)
}

/// One stderr line, fit to show: no URL, no one-time code, no key.
fn safe_detail(line: &str) -> String {
    let text = strip_ansi_escapes::strip_str(line);
    let text = text.trim();
    if text.is_empty() || sign_in_url(text).is_some() || is_device_code(text) {
        return String::new();
    }
    if text.to_ascii_lowercase().starts_with("warning:") {
        return String::new();
    }
    text.chars().take(300).collect()
}

async fn save_api_key(command: &str, env: &[(String, String)], key: &str) -> Result<(), String> {
    let mut child = tokio::process::Command::new(command)
        .args(["login", "--with-api-key"])
        .envs(env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("Codex did not start: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(key.as_bytes())
            .await
            .map_err(|_| "Codex closed its input before the key was read.".to_string())?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|_| "Codex closed its input before the key was read.".to_string())?;
        let _ = stdin.shutdown().await;
    }
    let waited = tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await;
    match waited {
        Ok(Ok(output)) if output.status.success() => Ok(()),
        Ok(Ok(_)) => Err("Codex did not accept the API key.".to_string()),
        Ok(Err(error)) => Err(format!("Codex stopped before saving the key: {error}")),
        Err(_) => Err("Codex did not finish saving the key in time.".to_string()),
    }
}

/// The CLI has exited: read the account it left behind and say what it is.
async fn finish(
    instance_id: &str,
    flow_id: &str,
    driver: &str,
    env: &[(String, String)],
    exited_clean: bool,
    last_error: Option<String>,
) {
    set_phase(
        instance_id,
        flow_id,
        "verifying",
        Some("Codex finished; checking the account…".to_string()),
    );
    let Some(info) = crate::provider::providers()
        .into_iter()
        .find(|info| info.id == driver)
    else {
        set_phase(
            instance_id,
            flow_id,
            "failed",
            Some(format!("`{driver}` is not a provider this build can run")),
        );
        return;
    };
    let auth = crate::provider::auth_with_env(&info, env).await;
    if auth.state == "signed_in" {
        let message = if auth.detail.is_empty() {
            "Signed in.".to_string()
        } else {
            auth.detail
        };
        set_phase(instance_id, flow_id, "succeeded", Some(message));
        return;
    }
    let detail = last_error.filter(|detail| !detail.is_empty()).unwrap_or_else(|| {
        if exited_clean {
            "Codex exited without a signed-in account. Start again.".to_string()
        } else {
            "Codex stopped before sign-in finished. Start again.".to_string()
        }
    });
    set_phase(instance_id, flow_id, "failed", Some(detail));
}

fn spawn_reader<R>(reader: R, tx: tokio::sync::mpsc::Sender<String>)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if tx.send(line).await.is_err() {
                break;
            }
        }
    });
}

/// One `codex login` child, read line by line: its own output is the only
/// account of what it is waiting for.
async fn run_login(
    instance_id: String,
    flow_id: String,
    driver: String,
    env: Vec<(String, String)>,
    device_code: bool,
    mut cancel: tokio::sync::mpsc::Receiver<()>,
) {
    let Some(info) = crate::provider::providers()
        .into_iter()
        .find(|info| info.id == driver)
    else {
        set_phase(
            &instance_id,
            &flow_id,
            "failed",
            Some(format!("`{driver}` is not a provider this build can run")),
        );
        return;
    };
    let mut command = tokio::process::Command::new(&info.command);
    command.arg("login");
    if device_code {
        command.arg("--device-auth");
    }
    // Its own group, so stopping the flow stops everything the CLI started
    // under it rather than only the process this server can see.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.as_std_mut().process_group(0);
    }
    let spawned = command
        .envs(env.iter().map(|(name, value)| (name.as_str(), value.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            set_phase(
                &instance_id,
                &flow_id,
                "failed",
                Some(format!("Codex did not start: {error}")),
            );
            return;
        }
    };
    set_pid(&instance_id, &flow_id, child.id());
    let (line_tx, mut line_rx) = tokio::sync::mpsc::channel::<String>(32);
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, line_tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, line_tx.clone());
    }
    drop(line_tx);
    let deadline = tokio::time::Instant::now() + FLOW_TTL;
    let mut last_error: Option<String> = None;
    loop {
        tokio::select! {
            line = line_rx.recv() => {
                let Some(line) = line else { break };
                absorb(&instance_id, &flow_id, &line, device_code);
                let detail = safe_detail(&line);
                if !detail.is_empty() {
                    last_error = Some(detail);
                }
            }
            status = child.wait() => {
                let clean = status.map(|status| status.success()).unwrap_or(false);
                finish(&instance_id, &flow_id, &driver, &env, clean, last_error).await;
                return;
            }
            _ = cancel.recv() => {
                if let Some(pid) = child.id() {
                    kill_flow_child(pid);
                }
                let _ = child.start_kill();
                set_phase(&instance_id, &flow_id, "cancelled", Some("Sign-in cancelled.".to_string()));
                return;
            }
            _ = tokio::time::sleep_until(deadline) => {
                if let Some(pid) = child.id() {
                    kill_flow_child(pid);
                }
                let _ = child.start_kill();
                set_phase(&instance_id, &flow_id, "failed", Some("Sign-in did not finish within fifteen minutes. Start again.".to_string()));
                return;
            }
        }
    }
    let clean = child
        .wait()
        .await
        .map(|status| status.success())
        .unwrap_or(false);
    finish(&instance_id, &flow_id, &driver, &env, clean, last_error).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_device_code_is_read_without_its_colour_codes() {
        let line = "\u{1b}[94mGRF1-JDPMM\u{1b}[0m";
        assert!(is_device_code(&strip_ansi_escapes::strip_str(line).trim()));
    }

    #[test]
    fn an_authorize_link_is_the_only_thing_read_out_of_a_line() {
        assert_eq!(
            sign_in_url("If your browser did not open, navigate to this URL to authenticate:"),
            None
        );
        assert_eq!(
            sign_in_url("https://auth.openai.com/oauth/authorize?response_type=code&state=abc")
                .as_deref(),
            Some("https://auth.openai.com/oauth/authorize?response_type=code&state=abc")
        );
        // The CLI's own listener is a port on this host, not a link to open.
        assert_eq!(
            sign_in_url("Starting local login server on http://localhost:1455."),
            None
        );
        assert_eq!(sign_in_url("http://127.0.0.1:1455/auth/callback"), None);
    }

    #[test]
    fn a_failure_line_carrying_a_code_or_a_link_is_dropped() {
        assert_eq!(safe_detail("https://auth.openai.com/codex/device"), "");
        assert_eq!(safe_detail("GRF1-JDPMM"), "");
        assert_eq!(safe_detail("WARNING: something about PATH"), "");
        assert_eq!(
            safe_detail("Codex could not reach the auth server."),
            "Codex could not reach the auth server."
        );
    }

    fn test_flow(flow_id: &str, phase: &'static str) -> Flow {
        Flow {
            flow_id: flow_id.to_string(),
            driver: "codex".to_string(),
            method: "chatgpt".to_string(),
            phase,
            authorization_url: None,
            user_code: None,
            message: Some("waiting".to_string()),
            expires_at: None,
            cancel: None,
            pid: None,
            settled: None,
        }
    }

    #[test]
    fn a_cancelled_flow_leaves_the_registry_instead_of_being_served() {
        let instance = "codex-cancel-unit";
        flows()
            .lock()
            .unwrap()
            .insert(instance.to_string(), test_flow("flow-cancel", "waiting"));
        assert!(stop(instance, Some("flow-cancel")));
        assert!(
            flows().lock().unwrap().get(instance).is_none(),
            "a cancelled flow must not stay in the registry for state() to serve"
        );
        // Nothing is left to stop, so a second cancel is the honest refusal.
        assert!(!stop(instance, None));
    }

    #[test]
    fn a_flow_for_another_id_is_left_alone() {
        let instance = "codex-other-unit";
        flows()
            .lock()
            .unwrap()
            .insert(instance.to_string(), test_flow("flow-live", "waiting"));
        assert!(!stop(instance, Some("flow-gone")));
        assert!(flows().lock().unwrap().get(instance).is_some());
        assert!(stop(instance, Some("flow-live")));
    }

    #[test]
    fn a_finished_flow_stops_being_served_once_its_verdict_is_old() {
        let mut flow = test_flow("flow-settled", "failed");
        assert!(flow.is_live(), "a fresh verdict is worth showing");
        flow.settled = Some(std::time::Instant::now() - SETTLED_TTL - Duration::from_secs(1));
        assert!(!flow.is_live(), "an old verdict must not be served");
        let mut cancelled = test_flow("flow-cancelled", "cancelled");
        cancelled.settled = Some(std::time::Instant::now());
        assert!(!cancelled.is_live(), "a cancelled flow is never served");
    }

    #[tokio::test]
    async fn a_replaced_flow_takes_its_child_with_it() {
        // The defect run 29 found: a child outlived the flow that owned it.
        let mut child = tokio::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("sleep starts");
        let pid = child.id().expect("a pid");
        let instance = "codex-child-unit";
        let mut flow = test_flow("flow-child", "waiting");
        flow.pid = Some(pid);
        flows()
            .lock()
            .unwrap()
            .insert(instance.to_string(), flow);
        assert!(stop(instance, None));
        let _ = child.wait().await;
        // The kernel has reaped it: no such process is left to answer.
        assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
    }

    #[test]
    fn only_the_drivers_this_build_can_sign_in_offer_methods() {
        assert!(has_method(&methods_for("codex"), "chatgpt"));
        assert!(has_method(&methods_for("codex-app"), "apiKey"));
        assert!(!has_method(&methods_for("claude"), "chatgpt"));
        assert_eq!(methods_for("opencode"), json!([]));
    }
}
