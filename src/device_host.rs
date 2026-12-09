//! Local device host: Android devices discovered and driven directly
//! through `adb` (plus the SDK `emulator` binary for AVDs), behind the
//! upstream `device.*` contracts (`packages/contracts/src/device.ts`).
//!
//! Upstream reaches devices through the npm `expo-device-hub` and the
//! `agent-device` daemon (`LocalDeviceHost.ts` / `DeviceHubOperations.ts`).
//! This host needs neither: discovery mirrors the hub's own adb fallback
//! (`adb devices -l` + `getprop`, then `emulator -list-avds`), screenshots
//! are `adb exec-out screencap -p`, and touch/key/text input is
//! `adb shell input`. iOS simulators cannot be listed or driven anywhere
//! except macOS with Xcode; see PARITY.md for the remaining gaps.
//!
//! Everything here is user-triggered: nothing boots, installs, or starts
//! a device at server startup or on a bare list. Targets are always
//! validated against a fresh discovery listing before an adb command
//! names a serial, so a crafted device id cannot smuggle adb arguments.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::watch;
use axum::{
    Form,
    extract::{Extension, Path as RoutePath, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
};
use crate::{auth::Principal, server::App, web::esc, ws};

pub(crate) const LOCAL_HOST_ID: &str = "local";
pub(crate) const LOCAL_HOST_LABEL: &str = "This machine";
/// Where this host's HTTP device routes live; reported as `hubBasePath`
/// so clients can derive screenshot/stream URLs from the state.
pub(crate) const DEVICE_HTTP_BASE: &str = "/api/v1/devices";

const ADB_TIMEOUT: Duration = Duration::from_secs(10);
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const MAX_SCREENSHOT_BYTES: usize = 32 * 1024 * 1024;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceSummary {
    pub host_id: &'static str,
    pub id: String,
    pub platform: &'static str,
    pub name: String,
    pub version: String,
    pub booted: bool,
    pub physical: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceSession {
    pub thread_id: String,
    pub host_id: &'static str,
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_as: Option<String>,
    pub platform: &'static str,
    pub opened_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlatformAvailability {
    pub platform: &'static str,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostSummary {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: &'static str,
    pub platforms: Vec<PlatformAvailability>,
    pub hub_installed: bool,
    pub agent_device_installed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Prefs {
    pub enabled: bool,
    pub agent_access_enabled: bool,
    pub onboarding_completed: bool,
}

impl Prefs {
    pub(crate) fn from_value(value: &Value) -> Self {
        Self {
            enabled: value.get("enabled").and_then(Value::as_bool).unwrap_or(false),
            agent_access_enabled: value
                .get("agentAccessEnabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            onboarding_completed: value
                .get("onboardingCompleted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// Resolved adb/emulator binaries for the local host.
#[derive(Debug, Clone, Default)]
pub(crate) struct Tools {
    pub adb: Option<PathBuf>,
    pub emulator: Option<PathBuf>,
    pub sdk_root: Option<PathBuf>,
}

fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

fn on_path(name: &str) -> Option<PathBuf> {
    let var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&var) {
        let candidate = dir.join(exe_name(name));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

impl Tools {
    pub(crate) fn resolve() -> Self {
        Self::resolve_with(|key| std::env::var_os(key))
    }

    fn resolve_with(mut get: impl FnMut(&str) -> Option<std::ffi::OsString>) -> Self {
        let adb_name = exe_name("adb");
        let emulator_name = exe_name("emulator");
        let mut sdk_root: Option<PathBuf> = None;
        let mut adb: Option<PathBuf> = None;
        let mut emulator: Option<PathBuf> = None;
        for root in sdk_candidates_from(&mut get) {
            let adb_candidate = root.join("platform-tools").join(&adb_name);
            let emulator_candidate = root.join("emulator").join(&emulator_name);
            if adb_candidate.is_file() || emulator_candidate.is_file() {
                sdk_root = Some(root.clone());
                if adb_candidate.is_file() {
                    adb = Some(adb_candidate);
                }
                if emulator_candidate.is_file() {
                    emulator = Some(emulator_candidate);
                }
                break;
            }
        }
        if adb.is_none() {
            if let Some(path) = get("WORKBENCH_ADB_BIN").filter(|v| !v.is_empty()) {
                adb = Some(PathBuf::from(path));
            } else if let Some(found) = on_path("adb") {
                adb = Some(found);
            }
        }
        if emulator.is_none() {
            if let Some(path) = get("WORKBENCH_EMULATOR_BIN").filter(|v| !v.is_empty()) {
                emulator = Some(PathBuf::from(path));
            } else if let Some(root) = &sdk_root {
                let candidate = root.join("emulator").join(&emulator_name);
                if candidate.is_file() {
                    emulator = Some(candidate);
                }
            }
        }
        if sdk_root.is_none() {
            if let Some(adb_path) = &adb {
                // <root>/platform-tools/adb
                if let Some(platform_tools) = adb_path.parent()
                    && platform_tools.file_name().is_some_and(|n| n == "platform-tools")
                    && let Some(root) = platform_tools.parent()
                {
                    sdk_root = Some(root.to_path_buf());
                }
            }
        }
        Self {
            adb,
            emulator,
            sdk_root,
        }
    }

    /// Why Android is unavailable, mirroring upstream `platformReason`.
    pub(crate) fn android_unavailable_reason(&self) -> Option<String> {
        if self.adb.is_some() {
            return None;
        }
        if let Some(root) = &self.sdk_root {
            return Some(format!(
                "Android SDK Platform-Tools are missing from {}. Install them in Android Studio's SDK Manager.",
                root.display()
            ));
        }
        Some(
            "Android SDK was not found. Install it with Android Studio or set ANDROID_HOME to your SDK directory."
                .to_string(),
        )
    }

    pub(crate) fn ios_unavailable_reason(&self) -> Option<String> {
        if !cfg!(target_os = "macos") {
            return Some("iOS Simulators need macOS with Xcode.".to_string());
        }
        if on_path("xcrun").is_none() {
            return Some("Xcode command line tools were not found.".to_string());
        }
        None
    }

    pub(crate) fn platform_availability(&self) -> Vec<PlatformAvailability> {
        vec![
            match self.android_unavailable_reason() {
                None => PlatformAvailability {
                    platform: "android",
                    available: true,
                    reason: None,
                },
                Some(reason) => PlatformAvailability {
                    platform: "android",
                    available: false,
                    reason: Some(reason),
                },
            },
            match self.ios_unavailable_reason() {
                None => PlatformAvailability {
                    platform: "ios",
                    available: true,
                    reason: None,
                },
                Some(reason) => PlatformAvailability {
                    platform: "ios",
                    available: false,
                    reason: Some(reason),
                },
            },
        ]
    }

    pub(crate) fn summary(&self) -> HostSummary {
        // The Rust host drives adb directly; there is no separate hub or
        // agent-device daemon to install, so "installed" tracks adb.
        let installed = self.adb.is_some();
        HostSummary {
            id: LOCAL_HOST_ID,
            label: LOCAL_HOST_LABEL,
            kind: "local",
            platforms: self.platform_availability(),
            hub_installed: installed,
            agent_device_installed: installed,
        }
    }
}

fn sdk_candidates_from(get: &mut impl FnMut(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Some(value) = get(key) {
            let value = value.to_string_lossy().trim().to_string();
            if !value.is_empty() {
                roots.push(PathBuf::from(value));
            }
        }
    }
    let home = get("HOME")
        .or_else(|| get("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    roots.push(home.join("Library/Android/sdk"));
    roots.push(home.join("Android/Sdk"));
    if let Some(local) = get("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Android/Sdk"));
    } else {
        roots.push(home.join("AppData/Local/Android/Sdk"));
    }
    roots
}

/// Only `local` exists on this server; anything else names an unknown host.
pub(crate) fn resolve_host_id(payload: &Value) -> std::result::Result<&'static str, String> {
    match payload.get("hostId") {
        None | Some(Value::Null) => Ok(LOCAL_HOST_ID),
        Some(Value::String(id)) if id.trim() == LOCAL_HOST_ID => Ok(LOCAL_HOST_ID),
        Some(Value::String(id)) => Err(format!(
            "host {id} is unavailable: Unknown host. Only the local device host is configured on this server."
        )),
        Some(_) => Err("hostId must be a string".to_string()),
    }
}

pub(crate) fn validate_device_id(value: &str) -> std::result::Result<String, String> {
    let id = value.trim();
    if id.is_empty() {
        return Err("deviceId required".to_string());
    }
    if id.chars().count() > 256 {
        return Err("deviceId exceeds 256 characters".to_string());
    }
    if id.chars().any(char::is_control) {
        return Err("deviceId contains control characters".to_string());
    }
    Ok(id.to_string())
}

pub(crate) fn target_device_id(payload: &Value) -> std::result::Result<String, String> {
    let raw = payload
        .get("deviceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "deviceId required".to_string())?;
    validate_device_id(raw)
}

fn not_found(id: &str) -> String {
    format!("Device {id} was not found on host {LOCAL_HOST_ID}.")
}

fn platform_unavailable(platform: &str, reason: &str) -> String {
    format!("{platform} devices are unavailable on host {LOCAL_HOST_ID}: {reason}")
}

// ---------------------------------------------------------------------------
// Command running
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct CmdOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl CmdOutput {
    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

async fn run_cmd(
    program: &Path,
    args: &[String],
    timeout: Duration,
) -> std::result::Result<CmdOutput, String> {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| format!("{} timed out after {:?}", program.display(), timeout))?
        .map_err(|e| format!("failed to run {}: {e}", program.display()))?;
    Ok(CmdOutput {
        code: output.status.code().unwrap_or(-1),
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Quote one word for the device shell, mirroring upstream
/// `androidShellWord`: adb joins argv before the device shell parses it.
pub(crate) fn shell_word(value: &str) -> String {
    let safe = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'));
    if safe {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn adb(
    tools: &Tools,
    args: &[String],
    timeout: Duration,
) -> std::result::Result<CmdOutput, String> {
    let program = tools
        .adb
        .as_ref()
        .ok_or_else(|| platform_unavailable("android", "adb was not found on this host"))?;
    run_cmd(program, args, timeout).await
}

fn adb_args(serial: &str, rest: &[&str]) -> Vec<String> {
    let mut args = vec!["-s".to_string(), serial.to_string()];
    args.extend(rest.iter().map(|s| s.to_string()));
    args
}

async fn adb_shell(
    tools: &Tools,
    serial: &str,
    args: &[&str],
    timeout: Duration,
) -> std::result::Result<CmdOutput, String> {
    let quoted: Vec<String> = args.iter().map(|a| shell_word(a)).collect();
    let mut full = vec!["-s".to_string(), serial.to_string(), "shell".to_string()];
    full.extend(quoted);
    adb(tools, &full, timeout).await
}

async fn adb_ok(
    tools: &Tools,
    serial: &str,
    args: &[&str],
    operation: &str,
) -> std::result::Result<String, String> {
    let out = adb_shell(tools, serial, args, ADB_TIMEOUT).await?;
    if out.code == 0 {
        Ok(out.stdout_text())
    } else {
        Err(format!(
            "Device {operation} failed: The device command failed (exit code {}). {}",
            out.code,
            out.stderr.trim()
        ))
    }
}

async fn adb_shell_quiet(tools: &Tools, serial: &str, args: &[&str]) -> Option<String> {
    let out = adb_shell(tools, serial, args, ADB_TIMEOUT).await.ok()?;
    (out.code == 0).then(|| out.stdout_text().trim().to_string())
}

// ---------------------------------------------------------------------------
// Discovery
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub(crate) struct Listing {
    pub devices: Vec<DeviceSummary>,
    pub detail: Option<String>,
    pub android_discovery_incomplete: bool,
}

pub(crate) fn parse_getprop(text: &str) -> HashMap<String, String> {
    let mut props = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix('[')
            && let Some((key, value)) = rest.split_once("]: [")
        {
            props.insert(key.to_string(), value.trim_end_matches(']').to_string());
        }
    }
    props
}

fn android_version(release: Option<&String>) -> String {
    match release {
        Some(release) if release.chars().all(|c| c.is_ascii_digit()) && !release.is_empty() => {
            format!("Android {release}.0")
        }
        Some(release) => format!("Android {release}"),
        None => "Android".to_string(),
    }
}

fn is_emulator_serial(serial: &str) -> bool {
    serial
        .strip_prefix("emulator-")
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

async fn describe_adb_device(
    tools: &Tools,
    serial: &str,
    link_fields: &HashMap<String, String>,
) -> DeviceSummary {
    let props = match adb_shell(tools, serial, &["getprop"], ADB_TIMEOUT).await {
        Ok(out) if out.code == 0 => parse_getprop(&out.stdout_text()),
        _ => HashMap::new(),
    };
    let emulator = props.get("ro.kernel.qemu").is_some_and(|v| v == "1")
        || props.get("ro.boot.qemu").is_some_and(|v| v == "1")
        || is_emulator_serial(serial);
    let model = props.get("ro.product.model").or_else(|| link_fields.get("model"));
    let manufacturer = props
        .get("ro.product.manufacturer")
        .or_else(|| link_fields.get("brand"));
    let name = if emulator {
        let avd = adb(
            tools,
            &adb_args(serial, &["emu", "avd", "name"]),
            ADB_TIMEOUT,
        )
        .await
        .ok()
        .filter(|out| out.code == 0)
        .and_then(|out| {
            out.stdout_text()
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && *line != "OK" && !line.starts_with("KO"))
                .map(str::to_string)
        });
        avd.unwrap_or_else(|| serial.to_string())
    } else {
        match (manufacturer, model) {
            (Some(m), Some(model)) => format!("{m} {model}"),
            (_, Some(model)) => model.clone(),
            _ => serial.to_string(),
        }
    };
    DeviceSummary {
        host_id: LOCAL_HOST_ID,
        id: serial.to_string(),
        platform: "android",
        name,
        version: android_version(props.get("ro.build.version.release")),
        booted: true,
        physical: !emulator,
    }
}

/// Discover local Android devices through adb, plus AVDs through the SDK
/// emulator binary when present. Mirrors the hub's adb fallback: phones
/// need only adb; AVD listing additionally needs `emulator`.
pub(crate) async fn discover(tools: &Tools) -> Listing {
    let mut listing = Listing::default();
    if tools.adb.is_none() {
        return listing;
    }
    let listed = match adb(tools, &["devices".to_string(), "-l".to_string()], ADB_TIMEOUT).await {
        Ok(out) if out.code == 0 => out.stdout_text(),
        _ => {
            listing.android_discovery_incomplete = true;
            listing.detail = Some("Could not list Android devices (adb devices -l).".to_string());
            return listing;
        }
    };
    let mut notes: Vec<String> = Vec::new();
    let mut available: Vec<(String, HashMap<String, String>)> = Vec::new();
    for line in listed.lines() {
        let line = line.trim();
        if line.is_empty() || line == "List of devices attached" {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(serial), Some(state)) = (fields.first(), fields.get(1)) else {
            continue;
        };
        if *state == "device" {
            let mut link = HashMap::new();
            for field in &fields[2..] {
                if let Some((key, value)) = field.split_once(':') {
                    link.insert(key.to_string(), value.to_string());
                }
            }
            available.push((serial.to_string(), link));
        } else {
            notes.push(format!("{serial} is {state}"));
        }
    }
    for (serial, link) in &available {
        listing
            .devices
            .push(describe_adb_device(tools, serial, link).await);
    }
    if let Some(emulator) = &tools.emulator {
        match run_cmd(emulator, &["-list-avds".to_string()], ADB_TIMEOUT).await {
            Ok(out) if out.code == 0 => {
                for name in out.stdout_text().lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if !listing
                        .devices
                        .iter()
                        .any(|d| d.platform == "android" && d.name == name)
                    {
                        listing.devices.push(DeviceSummary {
                            host_id: LOCAL_HOST_ID,
                            id: name.to_string(),
                            platform: "android",
                            name: name.to_string(),
                            version: "Android".to_string(),
                            booted: false,
                            physical: false,
                        });
                    }
                }
            }
            Ok(out) => {
                listing.android_discovery_incomplete = true;
                notes.push(format!(
                    "Could not list Android virtual devices (emulator -list-avds, exit code {}). Discovered devices remain available.",
                    out.code
                ));
            }
            Err(_) => {
                listing.android_discovery_incomplete = true;
                notes.push(
                    "Could not list Android virtual devices (emulator -list-avds). Discovered devices remain available."
                        .to_string(),
                );
            }
        }
    }
    if !notes.is_empty() {
        listing.detail = Some(notes.join("\n"));
    }
    listing
}

/// Find a device in a listing by exact id, or (upstream
/// `findDeviceOrBootedAvd`) by the name of the single booted emulator.
pub(crate) fn find_device<'a>(
    devices: &'a [DeviceSummary],
    device_id: &str,
) -> Option<&'a DeviceSummary> {
    devices
        .iter()
        .find(|d| d.id == device_id)
        .or_else(|| {
            let by_name: Vec<&DeviceSummary> = devices
                .iter()
                .filter(|d| {
                    d.platform == "android" && !d.physical && d.booted && d.name == device_id
                })
                .collect();
            if by_name.len() == 1 {
                by_name.first().copied()
            } else {
                None
            }
        })
}

/// Resolve a validated, currently-booted Android target for
/// screenshot/input commands. Unknown ids are rejected before any adb
/// command names them.
async fn resolve_booted_android(
    tools: &Tools,
    device_id: &str,
) -> std::result::Result<DeviceSummary, String> {
    let id = validate_device_id(device_id)?;
    if let Some(reason) = tools.android_unavailable_reason() {
        return Err(platform_unavailable("android", &reason));
    }
    let listing = discover(tools).await;
    let device = find_device(&listing.devices, &id).ok_or_else(|| not_found(&id))?;
    if !device.booted {
        return Err(format!(
            "Device {id} is not booted. Open it before sending input or capturing a screenshot."
        ));
    }
    Ok(device.clone())
}

// ---------------------------------------------------------------------------
// Screenshot and input
// ---------------------------------------------------------------------------

pub(crate) fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || !png.starts_with(PNG_SIGNATURE) {
        return None;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

/// Capture a PNG screenshot of a validated, booted Android device.
/// Returns (bytes, width, height).
pub(crate) async fn screenshot(
    tools: &Tools,
    device_id: &str,
) -> std::result::Result<(Vec<u8>, u32, u32), String> {
    let device = resolve_booted_android(tools, device_id).await?;
    screenshot_serial(tools, &device.id).await
}

pub(crate) async fn screenshot_serial(
    tools: &Tools,
    serial: &str,
) -> std::result::Result<(Vec<u8>, u32, u32), String> {
    let out = adb(
        tools,
        &adb_args(serial, &["exec-out", "screencap", "-p"]),
        SCREENSHOT_TIMEOUT,
    )
    .await?;
    if out.code != 0 {
        return Err(format!(
            "Device screenshot failed: The device command failed (exit code {}). {}",
            out.code,
            out.stderr.trim()
        ));
    }
    if out.stdout.len() > MAX_SCREENSHOT_BYTES {
        return Err(format!(
            "Device screenshot failed: The device hub could not complete the request (screenshot exceeds {} bytes).",
            MAX_SCREENSHOT_BYTES
        ));
    }
    let (width, height) = png_dimensions(&out.stdout).ok_or_else(|| {
        format!(
            "Device screenshot failed: The device hub could not complete the request (returned {} bytes without a complete PNG).",
            out.stdout.len()
        )
    })?;
    Ok((out.stdout, width, height))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InputCommand {
    Tap { x: u64, y: u64 },
    Swipe { x1: u64, y1: u64, x2: u64, y2: u64, duration_ms: u64 },
    Key { keycode: u32 },
    Text { text: String },
}

fn coord(value: &Value, field: &str) -> std::result::Result<u64, String> {
    let number = value
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{field} must be a non-negative integer"))?;
    u64::try_from(number).map_err(|_| format!("{field} must be a non-negative integer"))
}

pub(crate) fn keycode_for(name: &str) -> Option<u32> {
    let named: HashMap<&str, u32> = HashMap::from([
        ("home", 3),
        ("back", 4),
        ("dpad_up", 19),
        ("dpad_down", 20),
        ("dpad_left", 21),
        ("dpad_right", 22),
        ("dpad_center", 23),
        ("power", 26),
        ("tab", 61),
        ("space", 62),
        ("enter", 66),
        ("backspace", 67),
        ("escape", 111),
        ("delete", 112),
        ("recents", 187),
        ("app_switcher", 187),
        ("appSwitcher", 187),
        ("volume_up", 24),
        ("volume_down", 25),
        ("camera", 27),
    ]);
    if let Some(code) = named.get(name) {
        return Some(*code);
    }
    name.parse::<u32>().ok().filter(|code| *code <= 1000)
}

/// Parse and validate an HTTP/input JSON object into a typed command.
/// No adb argument is built from unvalidated input.
pub(crate) fn parse_input(payload: &Value) -> std::result::Result<InputCommand, String> {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "input type required".to_string())?;
    match kind {
        "tap" | "touch" => Ok(InputCommand::Tap {
            x: coord(payload, "x")?,
            y: coord(payload, "y")?,
        }),
        "swipe" => {
            let duration_ms = match payload.get("durationMs") {
                Some(value) => value
                    .as_i64()
                    .ok_or_else(|| "durationMs must be an integer".to_string())?,
                None => 300,
            };
            if !(1..=10_000).contains(&duration_ms) {
                return Err("durationMs must be between 1 and 10000".to_string());
            }
            Ok(InputCommand::Swipe {
                x1: coord(payload, "x1")?,
                y1: coord(payload, "y1")?,
                x2: coord(payload, "x2")?,
                y2: coord(payload, "y2")?,
                duration_ms: duration_ms as u64,
            })
        }
        "key" | "keyevent" | "button" => {
            let from_str = payload
                .get("key")
                .or_else(|| payload.get("button"))
                .and_then(Value::as_str)
                .and_then(keycode_for);
            let from_number = payload.get("keycode").and_then(Value::as_i64);
            let code = match (from_str, from_number) {
                (Some(code), _) => code,
                (None, Some(n)) if (0..=1000).contains(&n) => n as u32,
                _ => {
                    return Err(
                        "key must be a known key name (home, back, recents, power, enter, …) or a numeric keycode"
                            .to_string(),
                    );
                }
            };
            Ok(InputCommand::Key { keycode: code })
        }
        "text" => {
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| "text required".to_string())?;
            if text.is_empty() || text.len() > 1000 || text.contains('\0') {
                return Err("text must be 1..1000 bytes without NUL".to_string());
            }
            Ok(InputCommand::Text {
                text: text.to_string(),
            })
        }
        other => Err(format!("unsupported input type: {other}")),
    }
}

pub(crate) async fn run_input(
    tools: &Tools,
    device_id: &str,
    command: &InputCommand,
) -> std::result::Result<DeviceSummary, String> {
    let device = resolve_booted_android(tools, device_id).await?;
    let serial = device.id.clone();
    match command {
        InputCommand::Tap { x, y } => {
            adb_ok(
                tools,
                &serial,
                &["input", "tap", &x.to_string(), &y.to_string()],
                "input tap",
            )
            .await?;
        }
        InputCommand::Swipe {
            x1,
            y1,
            x2,
            y2,
            duration_ms,
        } => {
            adb_ok(
                tools,
                &serial,
                &[
                    "input",
                    "swipe",
                    &x1.to_string(),
                    &y1.to_string(),
                    &x2.to_string(),
                    &y2.to_string(),
                    &duration_ms.to_string(),
                ],
                "input swipe",
            )
            .await?;
        }
        InputCommand::Key { keycode } => {
            adb_ok(
                tools,
                &serial,
                &["input", "keyevent", &keycode.to_string()],
                "input keyevent",
            )
            .await?;
        }
        InputCommand::Text { text } => {
            adb_ok(tools, &serial, &["input", "text", text], "input text").await?;
        }
    }
    Ok(device)
}

// ---------------------------------------------------------------------------
// Device detail / actions (Android subset of upstream DeviceActions)
// ---------------------------------------------------------------------------

const ANDROID_TEXT_SIZES: &[(&str, &str)] = &[
    ("small", "0.85"),
    ("default", "1.0"),
    ("large", "1.15"),
    ("extra-large", "1.3"),
];

const ANDROID_PERMISSIONS: &[(&str, &[&str])] = &[
    ("camera", &["android.permission.CAMERA"]),
    ("microphone", &["android.permission.RECORD_AUDIO"]),
    (
        "photos",
        &[
            "android.permission.READ_MEDIA_IMAGES",
            "android.permission.READ_EXTERNAL_STORAGE",
        ],
    ),
    (
        "contacts",
        &["android.permission.READ_CONTACTS", "android.permission.WRITE_CONTACTS"],
    ),
    (
        "calendar",
        &["android.permission.READ_CALENDAR", "android.permission.WRITE_CALENDAR"],
    ),
    (
        "location",
        &[
            "android.permission.ACCESS_FINE_LOCATION",
            "android.permission.ACCESS_COARSE_LOCATION",
        ],
    ),
    ("notifications", &["android.permission.POST_NOTIFICATIONS"]),
    ("motion", &["android.permission.ACTIVITY_RECOGNITION"]),
];

fn text_size_from_android(scale: f64) -> &'static str {
    if scale <= 0.9 {
        "small"
    } else if scale >= 1.25 {
        "extra-large"
    } else if scale >= 1.1 {
        "large"
    } else {
        "default"
    }
}

pub(crate) async fn read_android_detail(
    tools: &Tools,
    serial: &str,
) -> (Value, Option<Value>) {
    let night = adb_shell_quiet(tools, serial, &["cmd", "uimode", "night"]).await;
    let font_scale = adb_shell_quiet(tools, serial, &["settings", "get", "system", "font_scale"]).await;
    let animator =
        adb_shell_quiet(tools, serial, &["settings", "get", "global", "animator_duration_scale"]).await;
    let wifi = adb_shell_quiet(tools, serial, &["settings", "get", "global", "wifi_on"]).await;
    let focus_dump = adb_shell_quiet(tools, serial, &["dumpsys", "window"]).await;
    let mut settings = serde_json::Map::new();
    if let Some(night) = &night {
        if night.contains("yes") {
            settings.insert("appearance".into(), json!("dark"));
        } else if night.contains("no") {
            settings.insert("appearance".into(), json!("light"));
        }
    }
    if let Some(scale) = font_scale
        .as_deref()
        .filter(|s| *s != "null")
        .and_then(|s| s.parse::<f64>().ok())
        && scale.is_finite()
    {
        settings.insert("textSize".into(), json!(text_size_from_android(scale)));
    }
    if let Some(animator) = animator.as_deref().filter(|s| *s != "null") {
        settings.insert(
            "reduceMotion".into(),
            json!(animator.parse::<f64>().ok().is_some_and(|n| n == 0.0)),
        );
    }
    if let Some(wifi) = wifi.as_deref() {
        if wifi == "1" || wifi == "0" {
            settings.insert("networkEnabled".into(), json!(wifi == "1"));
        }
    }
    let foreground = focus_dump.and_then(|dump| {
        let start = dump.find("mCurrentFocus=").or_else(|| dump.find("mFocusedApp="))?;
        let rest = &dump[start..];
        let marker = rest.find(" u0 ")?;
        let after = &rest[marker + 4..];
        let id = after.split('/').next()?;
        let package = id.split_whitespace().next()?;
        if package.is_empty() {
            None
        } else {
            Some(json!({ "id": package }))
        }
    });
    (Value::Object(settings), foreground)
}

fn valid_app_id(app_id: &str) -> bool {
    !app_id.is_empty()
        && app_id.len() <= 255
        && app_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_')
        && !app_id.starts_with('.')
        && !app_id.ends_with('.')
}

fn android_rotation(orientation: &str) -> &'static str {
    match orientation {
        "portrait" => "0",
        "landscape_left" => "1",
        "portrait_upside_down" => "2",
        "landscape_right" => "3",
        _ => "0",
    }
}

fn android_gravity(orientation: &str) -> &'static str {
    match orientation {
        "portrait" => "0:9.81:0",
        "landscape_left" => "9.81:0:0",
        "portrait_upside_down" => "0:-9.81:0",
        "landscape_right" => "-9.81:0:0",
        _ => "0:9.81:0",
    }
}

fn landscape_native_rotation(orientation: &str) -> &'static str {
    match orientation {
        "portrait" => "landscape_right",
        "landscape_left" => "portrait",
        "portrait_upside_down" => "landscape_left",
        "landscape_right" => "portrait_upside_down",
        _ => "portrait",
    }
}

fn is_landscape_native(wm_size: &str) -> bool {
    let mut last: Option<(i64, i64)> = None;
    let mut rest = wm_size;
    while let Some(pos) = rest.find("size: ") {
        rest = &rest[pos + 6..];
        let size: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == 'x').collect();
        if let Some((w, h)) = size.split_once('x')
            && let (Ok(w), Ok(h)) = (w.parse::<i64>(), h.parse::<i64>())
        {
            last = Some((w, h));
        }
    }
    last.is_some_and(|(w, h)| w > h)
}

/// Run one validated `device.action` payload against a booted Android
/// device. Unsupported actions fail with upstream's message shape.
pub(crate) async fn run_android_action(
    tools: &Tools,
    serial: &str,
    payload: &Value,
) -> std::result::Result<(), String> {
    let kind = payload
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "action type required".to_string())?;
    let unsupported = || format!("Device {kind} is not supported on android.");
    let string_field = |field: &str| -> std::result::Result<String, String> {
        payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("{field} required"))
    };
    match kind {
        "setAppearance" => {
            let value = string_field("value")?;
            if value != "light" && value != "dark" {
                return Err("value must be light or dark".to_string());
            }
            adb_ok(
                tools,
                serial,
                &["cmd", "uimode", "night", if value == "dark" { "yes" } else { "no" }],
                "appearance",
            )
            .await?;
        }
        "setTextSize" => {
            let value = string_field("value")?;
            let scale = ANDROID_TEXT_SIZES
                .iter()
                .find(|(name, _)| *name == value)
                .map(|(_, scale)| *scale)
                .ok_or_else(|| "value must be a text size".to_string())?;
            adb_ok(
                tools,
                serial,
                &["settings", "put", "system", "font_scale", scale],
                "text size",
            )
            .await?;
        }
        "setToggle" => {
            let setting = string_field("setting")?;
            let value = payload
                .get("value")
                .and_then(Value::as_bool)
                .ok_or_else(|| "value must be a boolean".to_string())?;
            match setting.as_str() {
                "networkEnabled" => {
                    let state = if value { "enable" } else { "disable" };
                    adb_ok(tools, serial, &["svc", "wifi", state], "network").await?;
                    adb_ok(tools, serial, &["svc", "data", state], "network").await?;
                }
                "reduceMotion" => {
                    let scale = if value { "0" } else { "1" };
                    for key in [
                        "animator_duration_scale",
                        "transition_animation_scale",
                        "window_animation_scale",
                    ] {
                        adb_ok(tools, serial, &["settings", "put", "global", key, scale], "reduce motion")
                            .await?;
                    }
                }
                _ => return Err(unsupported()),
            }
        }
        "setOrientation" => {
            let value = string_field("value")?;
            if !matches!(
                value.as_str(),
                "portrait" | "landscape_left" | "portrait_upside_down" | "landscape_right"
            ) {
                return Err("value must be an orientation".to_string());
            }
            let wm_size = adb_shell_quiet(tools, serial, &["wm", "size"]).await.unwrap_or_default();
            let rotation = if is_landscape_native(&wm_size) {
                landscape_native_rotation(&value)
            } else {
                value.as_str()
            };
            if is_emulator_serial(serial) {
                adb_ok(
                    tools,
                    serial,
                    &["settings", "put", "system", "accelerometer_rotation", "1"],
                    "orientation",
                )
                .await?;
                adb_ok(
                    tools,
                    serial,
                    &["cmd", "window", "user-rotation", "free"],
                    "orientation",
                )
                .await?;
                let out = adb(
                    tools,
                    &adb_args(
                        serial,
                        &["emu", "sensor", "set", "acceleration", android_gravity(rotation)],
                    ),
                    ADB_TIMEOUT,
                )
                .await?;
                if out.code != 0 {
                    return Err(format!(
                        "Device orientation failed: The device command failed (exit code {}). {}",
                        out.code,
                        out.stderr.trim()
                    ));
                }
            } else {
                adb_ok(
                    tools,
                    serial,
                    &["cmd", "window", "user-rotation", "lock", android_rotation(rotation)],
                    "orientation",
                )
                .await?;
            }
        }
        "setLocation" => {
            let latitude = payload
                .get("latitude")
                .and_then(Value::as_f64)
                .ok_or_else(|| "latitude required".to_string())?;
            let longitude = payload
                .get("longitude")
                .and_then(Value::as_f64)
                .ok_or_else(|| "longitude required".to_string())?;
            if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
                return Err("latitude/longitude out of range".to_string());
            }
            let out = adb(
                tools,
                &adb_args(
                    serial,
                    &[
                        "emu",
                        "geo",
                        "fix",
                        &longitude.to_string(),
                        &latitude.to_string(),
                    ],
                ),
                ADB_TIMEOUT,
            )
            .await?;
            if out.code != 0 {
                return Err(format!(
                    "Device location failed: The device command failed (exit code {}). {}",
                    out.code,
                    out.stderr.trim()
                ));
            }
        }
        "clearLocation" => {
            // The emulator cannot clear location; upstream keeps the fix.
        }
        "setPermission" => {
            let app_id = string_field("appId")?;
            if !valid_app_id(&app_id) {
                return Err("appId must be a package id".to_string());
            }
            let permission = string_field("permission")?;
            let decision = string_field("decision")?;
            if !matches!(decision.as_str(), "grant" | "revoke" | "reset") {
                return Err("decision must be grant, revoke, or reset".to_string());
            }
            let permissions = ANDROID_PERMISSIONS
                .iter()
                .find(|(name, _)| *name == permission)
                .map(|(_, perms)| *perms)
                .ok_or_else(unsupported)?;
            let verb = if decision == "grant" { "grant" } else { "revoke" };
            let mut failures = 0;
            for perm in permissions {
                match adb_shell(tools, serial, &["pm", verb, &app_id, perm], ADB_TIMEOUT).await {
                    Ok(out) if out.code == 0 => {}
                    _ => failures += 1,
                }
            }
            if failures == permissions.len() {
                return Err("Device permission failed: The device command failed.".to_string());
            }
        }
        "openUrl" => {
            let url = string_field("url")?;
            if url.is_empty()
                || url.chars().any(|c| c.is_whitespace() || c.is_control())
                || url.len() > 2048
            {
                return Err("url must be a non-empty URL without whitespace".to_string());
            }
            adb_ok(
                tools,
                serial,
                &["am", "start", "-a", "android.intent.action.VIEW", "-d", &url],
                "open url",
            )
            .await?;
        }
        "launchApp" => {
            let app_id = string_field("appId")?;
            if !valid_app_id(&app_id) {
                return Err("appId must be a package id".to_string());
            }
            adb_ok(
                tools,
                serial,
                &[
                    "monkey",
                    "-p",
                    &app_id,
                    "-c",
                    "android.intent.category.LAUNCHER",
                    "1",
                ],
                "launch",
            )
            .await?;
        }
        "terminateApp" => {
            let app_id = string_field("appId")?;
            if !valid_app_id(&app_id) {
                return Err("appId must be a package id".to_string());
            }
            adb_ok(tools, serial, &["am", "force-stop", &app_id], "terminate").await?;
        }
        "setLiquidGlass" | "setColorFilter" | "shake" | "sendPush" => {
            return Err(unsupported());
        }
        other => return Err(format!("unsupported device action: {other}")),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Host state: sessions, cached listing, revision
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BootingDevice {
    #[serde(flatten)]
    device: DeviceSummary,
    thread_id: String,
}

#[derive(Clone)]
pub(crate) struct HostState {
    sessions: Arc<Mutex<Vec<DeviceSession>>>,
    booting: Arc<Mutex<Vec<BootingDevice>>>,
    cached_devices: Arc<Mutex<Vec<DeviceSummary>>>,
    listing_detail: Arc<Mutex<Option<String>>>,
    discovery_incomplete: Arc<Mutex<bool>>,
    listed_once: Arc<Mutex<bool>>,
    revision: Arc<AtomicI64>,
    changed: watch::Sender<u64>,
}

impl Default for HostState {
    fn default() -> Self {
        Self::new()
    }
}

impl HostState {
    pub(crate) fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(Vec::new())),
            booting: Arc::new(Mutex::new(Vec::new())),
            cached_devices: Arc::new(Mutex::new(Vec::new())),
            listing_detail: Arc::new(Mutex::new(None)),
            discovery_incomplete: Arc::new(Mutex::new(false)),
            listed_once: Arc::new(Mutex::new(false)),
            revision: Arc::new(AtomicI64::new(0)),
            changed: watch::channel(0).0,
        }
    }

    pub(crate) fn bump(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(crate) fn subscribe_changed(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub(crate) fn sessions(&self) -> Vec<DeviceSession> {
        self.sessions.lock().expect("sessions lock").clone()
    }

    pub(crate) fn cached_devices(&self) -> Vec<DeviceSummary> {
        self.cached_devices.lock().expect("devices lock").clone()
    }

    pub(crate) fn store_listing(&self, listing: &Listing) {
        *self.cached_devices.lock().expect("devices lock") = listing.devices.clone();
        *self.listing_detail.lock().expect("detail lock") = listing.detail.clone();
        *self.discovery_incomplete.lock().expect("incomplete lock") =
            listing.android_discovery_incomplete;
        *self.listed_once.lock().expect("listed lock") = true;
    }

    pub(crate) fn clear(&self) {
        self.sessions.lock().expect("sessions lock").clear();
        self.booting.lock().expect("booting lock").clear();
        self.cached_devices.lock().expect("devices lock").clear();
        *self.listing_detail.lock().expect("detail lock") = None;
        *self.discovery_incomplete.lock().expect("incomplete lock") = false;
        *self.listed_once.lock().expect("listed lock") = false;
    }

    fn host_status(&self, prefs: Prefs, tools: &Tools) -> String {
        if !prefs.enabled {
            return "disabled".to_string();
        }
        if tools.adb.is_none() {
            return "failed".to_string();
        }
        if *self.listed_once.lock().expect("listed lock") {
            if self.cached_devices.lock().expect("devices lock").is_empty()
                && self.listing_detail.lock().expect("detail lock").is_some()
                && *self.discovery_incomplete.lock().expect("incomplete lock")
            {
                "failed".to_string()
            } else {
                "ready".to_string()
            }
        } else {
            "idle".to_string()
        }
    }

    /// The `DeviceServiceState` wire value (machine hosts in `hosts`;
    /// no Expo/Simlock hosts exist on this server).
    pub(crate) fn state_value(&self, prefs: Prefs, tools: &Tools) -> Value {
        let status = self.host_status(prefs, tools);
        let detail = if prefs.enabled {
            self.listing_detail.lock().expect("detail lock").clone().or_else(|| {
                tools
                    .android_unavailable_reason()
                    .filter(|_| tools.adb.is_none())
            })
        } else {
            None
        };
        let mut host_status = serde_json::Map::new();
        host_status.insert("status".into(), json!(status));
        if let Some(detail) = &detail {
            host_status.insert("detail".into(), json!(detail));
        }
        if *self.discovery_incomplete.lock().expect("incomplete lock") {
            host_status.insert("androidDiscoveryIncomplete".into(), json!(true));
        }
        let mut hosts_statuses = serde_json::Map::new();
        hosts_statuses.insert(LOCAL_HOST_ID.to_string(), Value::Object(host_status));
        let devices: Vec<Value> = if prefs.enabled {
            self.cached_devices()
                .iter()
                .map(|d| serde_json::to_value(d).unwrap_or(Value::Null))
                .collect()
        } else {
            Vec::new()
        };
        let sessions: Vec<Value> = if prefs.enabled {
            self.sessions()
                .iter()
                .map(|s| serde_json::to_value(s).unwrap_or(Value::Null))
                .collect()
        } else {
            Vec::new()
        };
        let mut state = json!({
            "supportsHostRetry": true,
            "supportsToolUpdate": false,
            "supportsToolInspection": true,
            "hosts": [serde_json::to_value(tools.summary()).unwrap_or(Value::Null)],
            "hostStatus": status,
            "hostStatuses": hosts_statuses,
            "devices": devices,
            "sessions": sessions,
            "onboardingCompleted": prefs.onboarding_completed,
            "agentAccessEnabled": prefs.agent_access_enabled,
            "hubBasePath": DEVICE_HTTP_BASE,
            "revision": self.revision.load(Ordering::SeqCst),
        });
        let booting = self.booting.lock().expect("booting lock").clone();
        if !booting.is_empty() {
            state["bootingDevices"] = serde_json::to_value(&booting).unwrap_or(Value::Null);
        }
        if let Some(detail) = &detail {
            state["hostStatusDetail"] = json!(detail);
        }
        state
    }

    pub(crate) fn open_session(
        &self,
        thread_id: &str,
        device: &DeviceSummary,
        requested_as: &str,
    ) -> DeviceSession {
        let mut sessions = self.sessions.lock().expect("sessions lock");
        let previous_opened_as = sessions
            .iter()
            .find(|s| {
                s.thread_id == thread_id && s.host_id == LOCAL_HOST_ID && s.device_id == device.id
            })
            .and_then(|s| s.opened_as.clone());
        sessions.retain(|s| {
            !(s.thread_id == thread_id && s.host_id == LOCAL_HOST_ID && s.device_id == device.id)
        });
        let opened_as = if device.id == requested_as {
            previous_opened_as
        } else {
            Some(requested_as.to_string())
        };
        let session = DeviceSession {
            thread_id: thread_id.to_string(),
            host_id: LOCAL_HOST_ID,
            device_id: device.id.clone(),
            opened_as,
            platform: device.platform,
            opened_at: crate::server::iso_utc(now_unix()),
        };
        sessions.push(session.clone());
        drop(sessions);
        self.bump();
        session
    }

    /// Remove sessions for a thread (optionally one device). Returns the
    /// removed sessions.
    pub(crate) fn close_sessions(
        &self,
        thread_id: &str,
        device_id: Option<&str>,
    ) -> Vec<DeviceSession> {
        let mut sessions = self.sessions.lock().expect("sessions lock");
        let mut removed = Vec::new();
        sessions.retain(|s| {
            let matches = s.thread_id == thread_id
                && device_id.is_none_or(|id| s.device_id == id || s.opened_as.as_deref() == Some(id));
            if matches {
                removed.push(s.clone());
            }
            !matches
        });
        drop(sessions);
        if !removed.is_empty() {
            self.bump();
        }
        removed
    }

    pub(crate) fn close_device_sessions(&self, device_id: &str) -> Vec<DeviceSession> {
        let mut sessions = self.sessions.lock().expect("sessions lock");
        let mut removed = Vec::new();
        sessions.retain(|s| {
            let matches = s.device_id == device_id || s.opened_as.as_deref() == Some(device_id);
            if matches {
                removed.push(s.clone());
            }
            !matches
        });
        drop(sessions);
        if !removed.is_empty() {
            self.bump();
        }
        removed
    }

    fn set_booting(&self, device: &DeviceSummary, thread_id: &str) {
        let mut booting = self.booting.lock().expect("booting lock");
        booting.retain(|b| !(b.device.id == device.id && b.thread_id == thread_id));
        booting.push(BootingDevice {
            device: device.clone(),
            thread_id: thread_id.to_string(),
        });
        drop(booting);
        self.bump();
    }

    fn clear_booting(&self, device_id: &str, thread_id: &str) {
        let mut booting = self.booting.lock().expect("booting lock");
        booting.retain(|b| !(b.device.id == device_id && b.thread_id == thread_id));
        drop(booting);
        self.bump();
    }
}

pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn boot_timeout() -> Duration {
    std::env::var("WORKBENCH_DEVICE_BOOT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_secs(180))
}

fn boot_poll() -> Duration {
    std::env::var("WORKBENCH_DEVICE_BOOT_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(Duration::from_millis(1500))
}

/// Boot an AVD by name through the SDK `emulator` binary and poll adb
/// until it appears. Detached: the emulator outlives the request.
pub(crate) async fn boot_avd(
    host: &HostState,
    tools: &Tools,
    device: &DeviceSummary,
    thread_id: &str,
) -> std::result::Result<DeviceSummary, String> {
    let Some(emulator) = &tools.emulator else {
        return Err(platform_unavailable(
            "android",
            "Android emulator tooling was not found. Install it in Android Studio's SDK Manager.",
        ));
    };
    host.set_booting(device, thread_id);
    let result = async {
        let mut command = tokio::process::Command::new(emulator);
        command
            .arg("-avd")
            .arg(&device.name)
            .arg("-no-snapshot-save")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Some(root) = &tools.sdk_root {
            command.env("ANDROID_HOME", root);
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("failed to start emulator {}: {e}", emulator.display()))?;
        let deadline = tokio::time::Instant::now() + boot_timeout();
        loop {
            let listing = discover(tools).await;
            if let Some(booted) = listing
                .devices
                .iter()
                .find(|d| d.booted && (d.name == device.name || d.id == device.id))
            {
                let booted = booted.clone();
                host.store_listing(&listing);
                return Ok(booted);
            }
            if tokio::time::Instant::now() >= deadline {
                let _ = child.try_wait();
                return Err(format!(
                    "Device {} failed to boot: The device did not become ready in time. {}",
                    device.id,
                    format!(
                        "The emulator process for \"{}\" did not appear in `adb devices` within {:?}.",
                        device.name,
                        boot_timeout()
                    )
                ));
            }
            tokio::time::sleep(boot_poll()).await;
        }
    }
    .await;
    host.clear_booting(&device.id, thread_id);
    result
}

/// Shut down an emulator serial (`adb emu kill`). AVDs that are not
/// booted are already off; physical devices cannot be shut down here.
pub(crate) async fn shutdown_device(
    tools: &Tools,
    device: &DeviceSummary,
) -> std::result::Result<(), String> {
    if !device.booted {
        return Ok(());
    }
    if is_emulator_serial(&device.id) {
        let out = adb(tools, &adb_args(&device.id, &["emu", "kill"]), ADB_TIMEOUT).await?;
        if out.code == 0 {
            return Ok(());
        }
        // The hub accepts the exit when adb no longer lists the serial.
        let listing = discover(tools).await;
        if !listing.devices.iter().any(|d| d.id == device.id && d.booted) {
            return Ok(());
        }
        return Err(format!(
            "Device shutdown failed: The device command failed (exit code {}). {}",
            out.code,
            out.stderr.trim()
        ));
    }
    Err(
        "Device shutdown is not supported for physical Android devices; turn the device off on the device itself."
            .to_string(),
    )
}

// ---------------------------------------------------------------------------
// HTTP routes (authenticated by the server guard; media tickets accepted
// for screenshot/stream so <img> clients without cookies can watch)
// ---------------------------------------------------------------------------

pub(crate) fn routes() -> axum::Router<App> {
    axum::Router::new()
        .route("/thread/{thread_id}/devices", axum::routing::get(thread_panel))
        .route("/thread/{thread_id}/devices/open", axum::routing::post(panel_open))
        .route("/thread/{thread_id}/devices/close", axum::routing::post(panel_close))
        .route("/api/v1/devices", axum::routing::get(list_devices))
        .route(
            "/api/v1/devices/{device_id}/screenshot",
            axum::routing::get(screenshot_png),
        )
        .route(
            "/api/v1/devices/{device_id}/stream.mjpeg",
            axum::routing::get(screenshot_stream),
        )
        .route(
            "/api/v1/devices/{device_id}/input",
            axum::routing::post(device_input),
        )
}

#[derive(Default, serde::Deserialize)]
struct PanelSelection {
    device: Option<String>,
    #[serde(default)]
    refresh: bool,
}

async fn thread_panel(
    State(app): State<App>,
    RoutePath(thread_id): RoutePath<i64>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    axum::extract::Query(selection): axum::extract::Query<PanelSelection>,
) -> Response {
    if let Err(error) = app.thread(thread_id) {
        return error.into_response();
    }
    render_thread_panel(&app, thread_id, principal, &headers, selection, None).await
}

async fn render_thread_panel(
    app: &App,
    thread_id: i64,
    principal: Principal,
    headers: &HeaderMap,
    selection: PanelSelection,
    error: Option<&str>,
) -> Response {
    use std::fmt::Write as _;
    let enabled = ws::device_prefs(app).enabled;
    if enabled && selection.refresh {
        let listing = discover(&Tools::resolve()).await;
        app.device_host.store_listing(&listing);
    }
    let (_, tools, devices) = snapshot(app).await;
    let thread_key = thread_id.to_string();
    let sessions = if enabled {
        app.device_host.sessions().into_iter().filter(|session| session.thread_id == thread_key)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let active = selection.device.as_deref()
        .and_then(|selected| sessions.iter().find(|session| session.device_id == selected))
        .or_else(|| sessions.last());

    let mut body = String::new();
    write!(body, r#"<header class="device-panel-header"><h1>Devices</h1><a class="icon-control" href="/?thread={thread_id}" target="_parent" aria-label="Close Devices">{}</a></header>"#,
        crate::web::symbol("close")).unwrap();
    if let Some(message) = error {
        write!(body, "<p class=\"device-panel-error\" role=\"alert\">{}</p>", esc(message)).unwrap();
    }
    if !enabled {
        body.push_str(r#"<p class="device-panel-empty">Turn on device support in <a href="/settings/devices" target="_parent">Settings</a> to open an emulator or phone.</p>"#);
    } else {
        body.push_str("<nav class=\"device-panel-tabs\" aria-label=\"Open devices\">");
        for session in &sessions {
            let label = devices.iter().find(|device| device.id == session.device_id)
                .map_or(session.device_id.as_str(), |device| device.name.as_str());
            let selected = active.is_some_and(|active| active.device_id == session.device_id);
            write!(body, r#"<a class="btn" href="?device={}"{}>{}</a>"#,
                crate::settings_ui::url_segment(&session.device_id),
                if selected { " aria-current=\"page\"" } else { "" },
                esc(label)).unwrap();
        }
        body.push_str("</nav>");

        if let Some(session) = active {
            let serial = crate::settings_ui::url_segment(&session.device_id);
            let label = devices.iter().find(|device| device.id == session.device_id)
                .map_or(session.device_id.as_str(), |device| device.name.as_str());
            let touch = if principal.operates() {
                format!(r#" data-device-shot="{}" data-device-stream"#, esc(&session.device_id))
            } else { String::new() };
            write!(body, r#"<section class="device-session"><div class="device-frame">
<img src="{DEVICE_HTTP_BASE}/{serial}/stream.mjpeg" alt="Live screen of {}"{touch}></div>"#, esc(label)).unwrap();
            if principal.operates() {
                write!(body, r#"<div class="device-control-bar">
<button class="btn" type="button" data-device-key="back">Back</button>
<button class="btn" type="button" data-device-key="home">Home</button>
<button class="btn" type="button" data-device-key="recents">Recents</button>
<form data-device-text><input type="text" name="text" aria-label="Text to send" placeholder="Send text" maxlength="250" required><button class="btn">Send</button></form>
<form method="post" action="/thread/{thread_id}/devices/close"><input type="hidden" name="device_id" value="{}"><button class="btn">Disconnect</button></form>
</div><p role="status" data-device-status></p>"#, esc(&session.device_id)).unwrap();
            }
            body.push_str("</section>");
        }
        if principal.operates() {
            write!(body, r#"<details class="device-picker"{}><summary>{}</summary>
<a class="btn" href="?refresh=true">Refresh devices</a>"#,
                if active.is_none() { " open" } else { "" },
                if active.is_none() { "Select a device" } else { "Open another device" }).unwrap();
            if devices.is_empty() {
                let detail = tools.android_unavailable_reason().unwrap_or_else(|| "Connect an Android device or start an emulator to get started.".into());
                write!(body, "<p>{}</p>", esc(&detail)).unwrap();
            }
            for device in &devices {
                if sessions.iter().any(|session| session.device_id == device.id) {
                    continue;
                }
                write!(body, r#"<form method="post" action="/thread/{thread_id}/devices/open"><input type="hidden" name="device_id" value="{}">
<div><strong>{}</strong><small>{}</small></div><button class="btn">{}</button></form>"#,
                    esc(&device.id), esc(&device.name), esc(&device.version),
                    if device.booted { "Open" } else { "Boot and open" }).unwrap();
            }
            body.push_str("</details>");
        } else if active.is_none() {
            body.push_str(r#"<p class="device-panel-empty">There are no devices open in this thread.</p>"#);
        }
    }
    body.push_str(r#"<script src="/workbench-device.js" defer></script>"#);
    let appearance = crate::settings_ui::theme_from_headers(headers).as_str();
    let html = crate::panels::document("Devices", &body)
        .replacen("class=\"workspace-panel\"", "class=\"device-panel\"", 1)
        .replacen("<html lang=\"en\">", &format!("<html lang=\"en\" data-appearance-mode=\"{appearance}\">"), 1);
    Html(html).into_response()
}

#[derive(serde::Deserialize)]
struct PanelDeviceForm {
    device_id: String,
}

async fn panel_open(
    State(app): State<App>,
    RoutePath(thread_id): RoutePath<i64>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<PanelDeviceForm>,
) -> Response {
    let payload = json!({"threadId": thread_id, "hostId": LOCAL_HOST_ID,
        "deviceId": form.device_id, "platform": "android", "boot": true});
    match ws::device_open(&app, principal, &payload).await {
        Ok(session) => {
            let device = session["deviceId"].as_str().unwrap_or_default();
            Redirect::to(&format!("/thread/{thread_id}/devices?device={}",
                crate::settings_ui::url_segment(device))).into_response()
        }
        Err(error) => render_thread_panel(&app, thread_id, principal, &headers, PanelSelection::default(), Some(&error)).await,
    }
}

async fn panel_close(
    State(app): State<App>,
    RoutePath(thread_id): RoutePath<i64>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<PanelDeviceForm>,
) -> Response {
    if let Err(error) = app.thread(thread_id) {
        return error.into_response();
    }
    let payload = json!({"threadId": thread_id, "hostId": LOCAL_HOST_ID, "deviceId": form.device_id});
    match ws::device_close(&app, principal, &payload).await {
        Ok(_) => Redirect::to(&format!("/thread/{thread_id}/devices")).into_response(),
        Err(error) => render_thread_panel(&app, thread_id, principal, &headers, PanelSelection::default(), Some(&error)).await,
    }
}

fn json_error(status: axum::http::StatusCode, message: &str) -> axum::response::Response {
    (
        status,
        axum::Json(json!({ "error": message })),
    )
        .into_response()
}

async fn list_devices(
    axum::extract::State(app): axum::extract::State<crate::server::App>,
) -> axum::response::Response {
    let prefs = crate::ws::device_prefs(&app);
    if prefs.enabled {
        let tools = Tools::resolve();
        let listing = discover(&tools).await;
        app.device_host.store_listing(&listing);
    }
    axum::Json(app.device_host.state_value(prefs, &Tools::resolve())).into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct ScreenshotQuery {
    frames: Option<u64>,
    ms: Option<u64>,
}

async fn screenshot_png(
    State(app): State<App>,
    axum::extract::Path(device_id): axum::extract::Path<String>,
    axum::extract::Query(_query): axum::extract::Query<ScreenshotQuery>,
) -> axum::response::Response {
    if let Err(message) = ws::device_require_enabled(&app) {
        return json_error(StatusCode::FORBIDDEN, &message);
    }
    let tools = Tools::resolve();
    match screenshot(&tools, &device_id).await {
        Ok((png, _, _)) => (
            [(
                axum::http::header::CONTENT_TYPE,
                "image/png",
            )],
            png,
        )
            .into_response(),
        Err(message) => {
            let status = if message.contains("was not found") {
                axum::http::StatusCode::NOT_FOUND
            } else if message.contains("unavailable") {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::BAD_GATEWAY
            };
            json_error(status, &message)
        }
    }
}

/// MJPEG stream of successive screencap frames (multipart/x-mixed-replace).
/// Unlike upstream's H.264 serve-emu feed this polls `screencap`; the
/// `frames` query bounds the stream for clients and tests that need a
/// finite response, `ms` clamps the poll interval to 100..=5000.
async fn screenshot_stream(
    State(app): State<App>,
    axum::extract::Path(device_id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<ScreenshotQuery>,
) -> axum::response::Response {
    if let Err(message) = ws::device_require_enabled(&app) {
        return json_error(StatusCode::FORBIDDEN, &message);
    }
    let tools = Tools::resolve();
    let device = match resolve_booted_android(&tools, &device_id).await {
        Ok(device) => device,
        Err(message) => {
            let status = if message.contains("was not found") {
                axum::http::StatusCode::NOT_FOUND
            } else if message.contains("unavailable") {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::BAD_GATEWAY
            };
            return json_error(status, &message);
        }
    };
    let interval = Duration::from_millis(query.ms.unwrap_or(500).clamp(100, 5000));
    let max_frames = query.frames;
    let serial = device.id.clone();
    let stream = futures_util::stream::unfold(
        (tools, serial, 0u64, max_frames),
        move |(tools, serial, sent, max_frames)| {
            let app = app.clone();
            async move {
            if max_frames.is_some_and(|max| sent >= max) || !ws::device_prefs(&app).enabled {
                return None;
            }
            match screenshot_serial(&tools, &serial).await {
                Ok((png, _, _)) => {
                    let mut part = Vec::with_capacity(png.len() + 128);
                    part.extend_from_slice(
                        format!(
                            "--frame\r\nContent-Type: image/png\r\nContent-Length: {}\r\n\r\n",
                            png.len()
                        )
                        .as_bytes(),
                    );
                    part.extend_from_slice(&png);
                    part.extend_from_slice(b"\r\n");
                    tokio::time::sleep(interval).await;
                    Some((
                        Ok::<Vec<u8>, std::io::Error>(part),
                        (tools, serial, sent + 1, max_frames),
                    ))
                }
                Err(_) => None,
            }
            }
        },
    );
    let body = axum::body::Body::from_stream(stream);
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "multipart/x-mixed-replace; boundary=frame",
        )],
        body,
    )
        .into_response()
}

async fn device_input(
    State(app): State<App>,
    axum::extract::Path(device_id): axum::extract::Path<String>,
    axum::Json(payload): axum::Json<Value>,
) -> axum::response::Response {
    if let Err(message) = ws::device_require_enabled(&app) {
        return json_error(StatusCode::FORBIDDEN, &message);
    }
    let command = match parse_input(&payload) {
        Ok(command) => command,
        Err(message) => {
            return json_error(axum::http::StatusCode::BAD_REQUEST, &message);
        }
    };
    let tools = Tools::resolve();
    match run_input(&tools, &device_id, &command).await {
        Ok(device) => axum::Json(json!({
            "ok": true,
            "device": serde_json::to_value(device).unwrap_or(Value::Null),
        }))
        .into_response(),
        Err(message) => {
            let status = if message.contains("was not found") {
                axum::http::StatusCode::NOT_FOUND
            } else if message.contains("unavailable") {
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            } else {
                axum::http::StatusCode::BAD_GATEWAY
            };
            json_error(status, &message)
        }
    }
}

/// A short-lived listing snapshot for server-rendered pages: rediscover
/// only when support is enabled and nothing was listed yet.
pub(crate) async fn snapshot(app: &crate::server::App) -> (Prefs, Tools, Vec<DeviceSummary>) {
    let prefs = crate::ws::device_prefs(app);
    let tools = Tools::resolve();
    if prefs.enabled && app.device_host.cached_devices().is_empty() {
        let listing = discover(&tools).await;
        app.device_host.store_listing(&listing);
    }
    let devices = if prefs.enabled {
        app.device_host.cached_devices()
    } else {
        Vec::new()
    };
    (prefs, tools, devices)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools_with(adb: Option<PathBuf>) -> Tools {
        Tools {
            adb,
            emulator: None,
            sdk_root: None,
        }
    }

    #[test]
    fn getprop_parsing_and_versions() {
        let props = parse_getprop("[ro.product.model]: [Pixel 8]\n[ro.build.version.release]: [14]\nnope\n[sys.boot_completed]: [1]\n");
        assert_eq!(props["ro.product.model"], "Pixel 8");
        assert_eq!(android_version(props.get("ro.build.version.release")), "Android 14.0");
        assert_eq!(android_version(Some(&"15".to_string())), "Android 15.0");
        assert_eq!(android_version(Some(&"Baklava".to_string())), "Android Baklava");
        assert_eq!(android_version(None), "Android");
    }

    #[test]
    fn shell_word_quoting_matches_upstream() {
        assert_eq!(shell_word("input"), "input");
        assert_eq!(shell_word("com.example.app"), "com.example.app");
        assert_eq!(shell_word("hello world"), "'hello world'");
        assert_eq!(shell_word("it's"), "'it'\\''s'");
        assert_eq!(shell_word(""), "''");
        assert_eq!(shell_word("a;b"), "'a;b'");
    }

    #[test]
    fn png_dimensions_read_ihdr() {
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1080u32.to_be_bytes());
        png.extend_from_slice(&2400u32.to_be_bytes());
        assert_eq!(png_dimensions(&png), Some((1080, 2400)));
        assert_eq!(png_dimensions(b"not a png........"), None);
        assert_eq!(png_dimensions(&png[..10]), None);
    }

    #[test]
    fn input_parsing_validates_targets() {
        assert_eq!(
            parse_input(&json!({"type":"tap","x":10,"y":20})).unwrap(),
            InputCommand::Tap { x: 10, y: 20 }
        );
        assert!(parse_input(&json!({"type":"tap","x":-1,"y":20})).is_err());
        assert!(parse_input(&json!({"type":"tap","y":20})).is_err());
        assert_eq!(
            parse_input(&json!({"type":"key","key":"home"})).unwrap(),
            InputCommand::Key { keycode: 3 }
        );
        assert_eq!(
            parse_input(&json!({"type":"button","button":"appSwitcher"})).unwrap(),
            InputCommand::Key { keycode: 187 }
        );
        assert_eq!(
            parse_input(&json!({"type":"key","keycode":66})).unwrap(),
            InputCommand::Key { keycode: 66 }
        );
        assert!(parse_input(&json!({"type":"key","key":"launch-missiles"})).is_err());
        assert_eq!(
            parse_input(&json!({"type":"text","text":"hi there"})).unwrap(),
            InputCommand::Text { text: "hi there".into() }
        );
        assert!(parse_input(&json!({"type":"text","text":""})).is_err());
        assert!(parse_input(&json!({"type":"swipe","x1":0,"y1":0,"x2":1,"y2":1,"durationMs":0})).is_err());
        assert!(parse_input(&json!({"type":"shell","command":"rm -rf /"})).is_err());
    }

    #[test]
    fn device_id_validation() {
        assert_eq!(validate_device_id(" emulator-5554 ").unwrap(), "emulator-5554");
        assert!(validate_device_id("").is_err());
        assert!(validate_device_id(&"x".repeat(257)).is_err());
        assert!(validate_device_id("a\0b").is_err());
    }

    #[test]
    fn find_device_exact_and_booted_avd_name() {
        let devices = vec![
            DeviceSummary {
                host_id: LOCAL_HOST_ID,
                id: "emulator-5554".into(),
                platform: "android",
                name: "Pixel_API".into(),
                version: "Android 14.0".into(),
                booted: true,
                physical: false,
            },
            DeviceSummary {
                host_id: LOCAL_HOST_ID,
                id: "Pixel_API_2".into(),
                platform: "android",
                name: "Pixel_API_2".into(),
                version: "Android".into(),
                booted: false,
                physical: false,
            },
        ];
        assert_eq!(find_device(&devices, "emulator-5554").unwrap().name, "Pixel_API");
        assert_eq!(find_device(&devices, "Pixel_API").unwrap().id, "emulator-5554");
        assert!(find_device(&devices, "missing").is_none());
    }

    #[test]
    fn explicit_adb_override_wins() {
        let fake = PathBuf::from("/nonexistent/fake-adb");
        let tools = Tools::resolve_with(|key| {
            if key == "WORKBENCH_ADB_BIN" {
                Some(fake.clone().into_os_string())
            } else if key == "HOME" {
                Some("/nonexistent/home".into())
            } else {
                None
            }
        });
        assert_eq!(tools.adb, Some(fake));
    }

    #[test]
    fn unavailable_reasons_without_adb() {
        let tools = tools_with(None);
        let reason = tools.android_unavailable_reason().unwrap();
        assert!(reason.contains("Android SDK was not found"), "{reason}");
        let platforms = tools.platform_availability();
        let ios = platforms.iter().find(|p| p.platform == "ios").unwrap();
        if cfg!(target_os = "macos") {
            // xcrun presence decides; either way the shape is valid.
            assert!(ios.reason.as_deref() != Some("iOS Simulators need macOS with Xcode."));
        } else {
            assert!(!ios.available);
            assert_eq!(ios.reason.as_deref(), Some("iOS Simulators need macOS with Xcode."));
        }
    }

    #[test]
    fn state_value_disabled_hides_devices() {
        let host = HostState::new();
        let tools = tools_with(None);
        let listing = Listing {
            devices: vec![DeviceSummary {
                host_id: LOCAL_HOST_ID,
                id: "R1".into(),
                platform: "android",
                name: "Phone".into(),
                version: "Android 14.0".into(),
                booted: true,
                physical: true,
            }],
            detail: None,
            android_discovery_incomplete: false,
        };
        host.store_listing(&listing);
        let disabled = host.state_value(Prefs::default(), &tools);
        assert_eq!(disabled["hostStatus"], "disabled");
        assert_eq!(disabled["devices"], json!([]));
        assert_eq!(disabled["hosts"][0]["id"], "local");
        assert_eq!(disabled["hosts"][0]["kind"], "local");
        assert_eq!(disabled["hubBasePath"], DEVICE_HTTP_BASE);
        let enabled = host.state_value(Prefs { enabled: true, ..Default::default() }, &tools_with(Some("/bin/adb".into())));
        assert_eq!(enabled["devices"][0]["id"], "R1");
        assert_eq!(enabled["hostStatus"], "ready");
    }

    #[test]
    fn landscape_native_detection_uses_last_size() {
        assert!(is_landscape_native("Physical size: 2400x1080"));
        assert!(!is_landscape_native("Physical size: 1080x2400"));
        assert!(is_landscape_native("Physical size: 1080x2400\nOverride size: 2400x1080"));
        assert!(!is_landscape_native(""));
    }

    #[test]
    fn app_id_validation() {
        assert!(valid_app_id("com.example.app"));
        assert!(!valid_app_id("com.example.app;rm"));
        assert!(!valid_app_id(""));
        assert!(!valid_app_id("-rf"));
    }
}
