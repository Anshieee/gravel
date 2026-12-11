//! Agent-awareness notifications, local-first edition.
//!
//! Upstream spec (0.1.15): `packages/contracts/src/relay.ts`
//! (`RelayDeviceRegistrationRequest`, `RelayAgentActivityState`,
//! `RelayAgentAwarenessPhase`/preferences), the server-side projection in
//! `packages/shared/src/agentAwareness.ts` (`projectThreadAwarenessV2`),
//! and the mobile registration/payload logic under
//! `apps/mobile/src/features/agent-awareness/`.
//!
//! Upstream publishes activity to the hosted T3 Connect relay, which fans
//! out to APNs/FCM. This module is the authenticated local analogue that
//! works without that relay:
//!
//! - A device registers itself (`POST /api/v1/agent-awareness/devices`)
//!   with the same registration shape (plus a local `web` platform for
//!   eframe consumers and an optional per-device `endpointUrl` webhook).
//!   Registration is the opt-in: with no registered device nothing is
//!   ever sent.
//! - Real thread events drive delivery: a recorded provider approval
//!   request (`waiting_for_approval`) and run completion/failure
//!   (`completed`/`failed`), wired in `server.rs`.
//! - Delivery channels, in order: the device's own webhook endpoint, or
//!   the operator-configured global webhook
//!   (`WORKBENCH_AGENT_AWARENESS_WEBHOOK_URL`, optional bearer token in
//!   `WORKBENCH_AGENT_AWARENESS_WEBHOOK_TOKEN`) — a generic HTTPS push
//!   bridge any real provider (ntfy/UnifiedPush/home-automation/custom)
//!   can sit behind — otherwise the persisted local inbox, which the
//!   mobile/desktop clients poll (`GET …/agent-awareness/deliveries`).
//! - APNs/FCM push tokens are stored when a device has them, but no
//!   provider is provisioned here: no APNs key, no FCM service account,
//!   no iOS ActivityKit extension, and no T3 Connect enrolment (no
//!   Clerk/DPoP/environment credential). Deliveries to token-only
//!   devices are recorded as inbox deliveries with provider detail
//!   `push_token_registered_provider_not_configured`, never reported as
//!   pushed. See PARITY.md §3/§4.

use std::collections::HashMap;

use anyhow::Result;
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, post},
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    auth::Principal,
    server::{ApiError, App},
    store::Store,
};

pub(crate) const ENVIRONMENT_ID: &str = "local";
pub(crate) const GLOBAL_WEBHOOK_URL_ENV: &str = "WORKBENCH_AGENT_AWARENESS_WEBHOOK_URL";
pub(crate) const GLOBAL_WEBHOOK_TOKEN_ENV: &str = "WORKBENCH_AGENT_AWARENESS_WEBHOOK_TOKEN";
const FAILED_DETAIL: &str = "The agent run failed.";
const COMPLETED_DETAIL: &str = "Review the completed task.";
const DETAIL_MAX_LENGTH: usize = 160;

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// ISO-8601 UTC with millisecond precision (upstream `DateTime.formatIso`).
pub(crate) fn format_iso8601(ms: i64) -> String {
    let secs = ms.div_euclid(1_000);
    let millis = ms.rem_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        sod / 3_600,
        (sod % 3_600) / 60,
        sod % 60,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Phase {
    Starting,
    Running,
    WaitingForApproval,
    WaitingForInput,
    Completed,
    Failed,
    Stale,
}

impl Phase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::WaitingForApproval => "waiting_for_approval",
            Phase::WaitingForInput => "waiting_for_input",
            Phase::Completed => "completed",
            Phase::Failed => "failed",
            Phase::Stale => "stale",
        }
    }

    fn headline(self) -> &'static str {
        // Verbatim from upstream `headlineForPhase` (agentAwareness.ts).
        match self {
            Phase::Starting => "Starting agent",
            Phase::Running => "Agent is working",
            Phase::WaitingForApproval => "Approval needed",
            Phase::WaitingForInput => "Waiting for input",
            Phase::Completed => "Agent finished",
            Phase::Failed => "Agent failed",
            Phase::Stale => "Update delayed",
        }
    }

    /// Whether the phase alerts a human (upstream push kinds). Starting,
    /// running and stale only refresh Live Activity/widget state there;
    /// here the aggregate snapshot carries them.
    fn alerts(self) -> bool {
        matches!(
            self,
            Phase::WaitingForApproval
                | Phase::WaitingForInput
                | Phase::Completed
                | Phase::Failed
        )
    }
}

/// `RelayAgentAwarenessPreferences` (relay.ts).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AwarenessPreferences {
    pub(crate) live_activities_enabled: bool,
    pub(crate) notifications_enabled: bool,
    pub(crate) notify_on_approval: bool,
    pub(crate) notify_on_input: bool,
    pub(crate) notify_on_completion: bool,
    pub(crate) notify_on_failure: bool,
}

/// `RelayDeviceRegistrationRequest` (relay.ts) plus two local fields:
/// platform `web` for eframe consumers, and `endpointUrl`, the device's
/// own generic push webhook (the local analogue of the relay's APNs/FCM
/// fan-out). Push tokens are accepted and stored but never returned.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeviceRegistrationRequest {
    pub(crate) device_id: String,
    pub(crate) label: String,
    pub(crate) platform: String,
    #[serde(default)]
    pub(crate) ios_major_version: Option<i64>,
    #[serde(default)]
    pub(crate) android_api_level: Option<i64>,
    #[serde(default)]
    pub(crate) app_version: Option<String>,
    #[serde(default)]
    pub(crate) bundle_id: Option<String>,
    #[serde(default)]
    pub(crate) aps_environment: Option<String>,
    #[serde(default)]
    pub(crate) push_token: Option<String>,
    #[serde(default)]
    pub(crate) push_to_start_token: Option<String>,
    #[serde(default)]
    pub(crate) endpoint_url: Option<String>,
    pub(crate) preferences: AwarenessPreferences,
}

fn trimmed_field(value: &Option<String>, name: &str, max: usize) -> std::result::Result<(), String> {
    if let Some(value) = value {
        if value.trim() != value.as_str() || value.is_empty() || value.chars().any(char::is_control)
        {
            return Err(format!("{name} must be a trimmed non-empty string"));
        }
        if value.len() > max {
            return Err(format!("{name} is too long"));
        }
    }
    Ok(())
}

impl DeviceRegistrationRequest {
    /// The platform/version matrix from relay.ts, extended with the local
    /// `web` consumer platform (which may not carry mobile version or
    /// APNs-only fields either).
    pub(crate) fn validate(&self) -> std::result::Result<(), String> {
        if self.device_id.trim() != self.device_id
            || self.device_id.is_empty()
            || self.device_id.len() > 128
            || self.device_id.chars().any(char::is_control)
        {
            return Err("deviceId must be a trimmed non-empty string".into());
        }
        if self.label.trim() != self.label
            || self.label.is_empty()
            || self.label.len() > 160
            || self.label.chars().any(char::is_control)
        {
            return Err("label must be a trimmed non-empty string".into());
        }
        match self.platform.as_str() {
            "ios" => {
                if !self.ios_major_version.is_some_and(|v| v >= 18) {
                    return Err("iOS registrations require iosMajorVersion >= 18".into());
                }
                if self.android_api_level.is_some() {
                    return Err("iOS registrations must not carry androidApiLevel".into());
                }
            }
            "android" => {
                if !self.android_api_level.is_some_and(|v| v >= 24) {
                    return Err("Android registrations require androidApiLevel >= 24".into());
                }
                if self.ios_major_version.is_some()
                    || self.aps_environment.is_some()
                    || self.push_to_start_token.is_some()
                {
                    return Err(
                        "Android registrations must not carry iOS-only fields".into()
                    );
                }
            }
            "web" => {
                if self.ios_major_version.is_some()
                    || self.android_api_level.is_some()
                    || self.aps_environment.is_some()
                    || self.push_to_start_token.is_some()
                {
                    return Err("web registrations must not carry mobile-only fields".into());
                }
            }
            other => return Err(format!("unknown platform: {other}")),
        }
        if let Some(env) = &self.aps_environment
            && env != "sandbox"
            && env != "production"
        {
            return Err("apsEnvironment must be sandbox or production".into());
        }
        trimmed_field(&self.app_version, "appVersion", 64)?;
        trimmed_field(&self.bundle_id, "bundleId", 256)?;
        trimmed_field(&self.push_token, "pushToken", 4096)?;
        trimmed_field(&self.push_to_start_token, "pushToStartToken", 4096)?;
        if let Some(url) = &self.endpoint_url {
            validate_endpoint_url(url)?;
        }
        Ok(())
    }
}

/// A device webhook is HTTPS anywhere, or plain HTTP on loopback only
/// (the fixture/dev configuration), with no embedded credentials.
fn validate_endpoint_url(url: &str) -> std::result::Result<(), String> {
    if url.len() > 2048 || url.chars().any(char::is_whitespace) {
        return Err("endpointUrl is invalid".into());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| "endpointUrl is invalid".to_string())?;
    if parsed.username() != "" || parsed.password().is_some() {
        return Err("endpointUrl must not carry credentials".into());
    }
    let ok = match parsed.scheme() {
        "https" => true,
        "http" => crate::server::local_url(&parsed),
        _ => false,
    };
    if !ok {
        return Err("endpointUrl must be HTTPS (plain HTTP is loopback-only)".into());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LiveActivityRegistrationRequest {
    pub(crate) device_id: String,
    pub(crate) activity_push_token: String,
}

#[derive(Debug, Clone)]
pub(crate) struct AwarenessDeviceRow {
    pub(crate) device_id: String,
    pub(crate) label: String,
    pub(crate) platform: String,
    pub(crate) ios_major_version: Option<i64>,
    pub(crate) android_api_level: Option<i64>,
    pub(crate) app_version: Option<String>,
    pub(crate) bundle_id: Option<String>,
    pub(crate) aps_environment: Option<String>,
    pub(crate) push_token: Option<String>,
    pub(crate) push_to_start_token: Option<String>,
    pub(crate) activity_push_token: Option<String>,
    pub(crate) endpoint_url: Option<String>,
    pub(crate) notifications_enabled: bool,
    pub(crate) notify_on_approval: bool,
    pub(crate) notify_on_input: bool,
    pub(crate) notify_on_completion: bool,
    pub(crate) notify_on_failure: bool,
    pub(crate) live_activities_enabled: bool,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
}

fn device_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<AwarenessDeviceRow> {
    Ok(AwarenessDeviceRow {
        device_id: row.get(0)?,
        label: row.get(1)?,
        platform: row.get(2)?,
        ios_major_version: row.get(3)?,
        android_api_level: row.get(4)?,
        app_version: row.get(5)?,
        bundle_id: row.get(6)?,
        aps_environment: row.get(7)?,
        push_token: row.get(8)?,
        push_to_start_token: row.get(9)?,
        activity_push_token: row.get(10)?,
        endpoint_url: row.get(11)?,
        notifications_enabled: row.get::<_, i64>(12)? != 0,
        notify_on_approval: row.get::<_, i64>(13)? != 0,
        notify_on_input: row.get::<_, i64>(14)? != 0,
        notify_on_completion: row.get::<_, i64>(15)? != 0,
        notify_on_failure: row.get::<_, i64>(16)? != 0,
        live_activities_enabled: row.get::<_, i64>(17)? != 0,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
    })
}

const DEVICE_COLUMNS: &str = "device_id, label, platform, ios_major_version, android_api_level,
    app_version, bundle_id, aps_environment, push_token, push_to_start_token,
    activity_push_token, endpoint_url, notifications_enabled, notify_on_approval,
    notify_on_input, notify_on_completion, notify_on_failure, live_activities_enabled,
    created_at, updated_at";

impl AwarenessDeviceRow {
    /// `RelayClientDeviceRecord` (relay.ts) plus local delivery fields.
    /// Push tokens are never serialized, only their presence.
    pub(crate) fn record(&self) -> Value {
        json!({
            "deviceId": self.device_id,
            "label": self.label,
            "platform": self.platform,
            "iosMajorVersion": self.ios_major_version,
            "androidApiLevel": self.android_api_level,
            "appVersion": self.app_version,
            "bundleId": self.bundle_id,
            "apsEnvironment": self.aps_environment,
            "hasPushToken": self.push_token.is_some(),
            "hasPushToStartToken": self.push_to_start_token.is_some(),
            "hasActivityPushToken": self.activity_push_token.is_some(),
            "endpointUrl": self.endpoint_url,
            "notifications": {
                "enabled": self.notifications_enabled,
                "notifyOnApproval": self.notify_on_approval,
                "notifyOnInput": self.notify_on_input,
                "notifyOnCompletion": self.notify_on_completion,
                "notifyOnFailure": self.notify_on_failure,
            },
            "liveActivities": { "enabled": self.live_activities_enabled },
            "createdAt": format_iso8601(self.created_at),
            "updatedAt": format_iso8601(self.updated_at),
        })
    }

    fn phase_enabled(&self, phase: Phase) -> bool {
        if !self.notifications_enabled {
            return false;
        }
        match phase {
            Phase::WaitingForApproval => self.notify_on_approval,
            Phase::WaitingForInput => self.notify_on_input,
            Phase::Completed => self.notify_on_completion,
            Phase::Failed => self.notify_on_failure,
            Phase::Starting | Phase::Running | Phase::Stale => false,
        }
    }
}

/// `RelayAgentActivityState` (relay.ts), as projected locally.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActivityState {
    pub(crate) environment_id: String,
    pub(crate) thread_id: String,
    pub(crate) project_title: String,
    pub(crate) thread_title: String,
    pub(crate) phase: Phase,
    pub(crate) headline: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
    pub(crate) model_title: String,
    pub(crate) updated_at: String,
    pub(crate) deep_link: String,
}

/// `RelayAgentActivityAggregateRow` (relay.ts).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AggregateRow {
    pub(crate) environment_id: String,
    pub(crate) thread_id: String,
    pub(crate) project_title: String,
    pub(crate) thread_title: String,
    pub(crate) model_title: String,
    pub(crate) phase: Phase,
    pub(crate) status: String,
    pub(crate) updated_at: String,
    pub(crate) deep_link: String,
}

/// `RelayAgentActivityAggregateState` (relay.ts).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AggregateState {
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) active_count: i64,
    pub(crate) updated_at: String,
    pub(crate) activities: Vec<AggregateRow>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeliveryRecord {
    pub(crate) id: i64,
    pub(crate) device_id: String,
    pub(crate) thread_id: String,
    pub(crate) phase: String,
    pub(crate) headline: String,
    pub(crate) detail: Option<String>,
    pub(crate) deep_link: String,
    pub(crate) channel: String,
    pub(crate) status: String,
    pub(crate) provider_detail: Option<String>,
    pub(crate) http_status: Option<i64>,
    pub(crate) error: Option<String>,
    pub(crate) created_at: String,
}

impl Store {
    pub(crate) fn awareness_upsert_device(
        &self,
        request: &DeviceRegistrationRequest,
    ) -> Result<AwarenessDeviceRow> {
        let now = now_ms();
        let p = &request.preferences;
        self.query(|conn| {
            conn.execute(
                "INSERT INTO agent_awareness_devices (
                    device_id, label, platform, ios_major_version, android_api_level,
                    app_version, bundle_id, aps_environment, push_token, push_to_start_token,
                    endpoint_url, notifications_enabled, notify_on_approval, notify_on_input,
                    notify_on_completion, notify_on_failure, live_activities_enabled,
                    created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18)
                 ON CONFLICT(device_id) DO UPDATE SET
                    label = excluded.label, platform = excluded.platform,
                    ios_major_version = excluded.ios_major_version,
                    android_api_level = excluded.android_api_level,
                    app_version = excluded.app_version, bundle_id = excluded.bundle_id,
                    aps_environment = excluded.aps_environment,
                    push_token = COALESCE(excluded.push_token, agent_awareness_devices.push_token),
                    push_to_start_token = COALESCE(excluded.push_to_start_token, agent_awareness_devices.push_to_start_token),
                    endpoint_url = excluded.endpoint_url,
                    notifications_enabled = excluded.notifications_enabled,
                    notify_on_approval = excluded.notify_on_approval,
                    notify_on_input = excluded.notify_on_input,
                    notify_on_completion = excluded.notify_on_completion,
                    notify_on_failure = excluded.notify_on_failure,
                    live_activities_enabled = excluded.live_activities_enabled,
                    updated_at = excluded.updated_at",
                params![
                    request.device_id,
                    request.label,
                    request.platform,
                    request.ios_major_version,
                    request.android_api_level,
                    request.app_version,
                    request.bundle_id,
                    request.aps_environment,
                    request.push_token,
                    request.push_to_start_token,
                    request.endpoint_url,
                    p.notifications_enabled as i64,
                    p.notify_on_approval as i64,
                    p.notify_on_input as i64,
                    p.notify_on_completion as i64,
                    p.notify_on_failure as i64,
                    p.live_activities_enabled as i64,
                    now,
                ],
            )?;
            Ok(conn.query_row(
                &format!("SELECT {DEVICE_COLUMNS} FROM agent_awareness_devices WHERE device_id = ?1"),
                [&request.device_id],
                device_row,
            )?)
        })
    }

    pub(crate) fn awareness_devices(&self) -> Result<Vec<AwarenessDeviceRow>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {DEVICE_COLUMNS} FROM agent_awareness_devices ORDER BY device_id"
            ))?;
            Ok(stmt
                .query_map([], device_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn awareness_device(&self, device_id: &str) -> Result<Option<AwarenessDeviceRow>> {
        self.query(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {DEVICE_COLUMNS} FROM agent_awareness_devices WHERE device_id = ?1"
                    ),
                    [device_id],
                    device_row,
                )
                .optional()?)
        })
    }

    pub(crate) fn awareness_unregister_device(&self, device_id: &str) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "DELETE FROM agent_awareness_devices WHERE device_id = ?1",
                [device_id],
            )? == 1)
        })
    }

    /// Record an iOS Live Activity push token for a registered device.
    /// The token is stored only; no ActivityKit surface exists locally
    /// to push updates to (see module docs / PARITY.md).
    pub(crate) fn awareness_register_live_activity(
        &self,
        device_id: &str,
        activity_push_token: &str,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "UPDATE agent_awareness_devices
                 SET activity_push_token = ?2, updated_at = ?3 WHERE device_id = ?1",
                params![device_id, activity_push_token, now_ms()],
            )? == 1)
        })
    }

    pub(crate) fn awareness_delivery_exists(&self, device_id: &str, dedupe_key: &str) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_awareness_deliveries
                 WHERE device_id = ?1 AND dedupe_key = ?2)",
                params![device_id, dedupe_key],
                |row| row.get::<_, bool>(0),
            )?)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn awareness_record_delivery(
        &self,
        device_id: &str,
        thread_id: i64,
        phase: Phase,
        headline: &str,
        detail: Option<&str>,
        deep_link: &str,
        channel: &str,
        status: &str,
        provider_detail: Option<&str>,
        http_status: Option<i64>,
        error: Option<&str>,
        dedupe_key: &str,
    ) -> Result<bool> {
        self.query(|conn| {
            Ok(conn.execute(
                "INSERT OR IGNORE INTO agent_awareness_deliveries (
                    device_id, thread_id, phase, headline, detail, deep_link, channel,
                    status, provider_detail, http_status, error, dedupe_key, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    device_id,
                    thread_id,
                    phase.as_str(),
                    headline,
                    detail,
                    deep_link,
                    channel,
                    status,
                    provider_detail,
                    http_status,
                    error,
                    dedupe_key,
                    now_ms(),
                ],
            )? == 1)
        })
    }

    pub(crate) fn awareness_deliveries(&self, limit: usize) -> Result<Vec<DeliveryRecord>> {
        self.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, device_id, thread_id, phase, headline, detail, deep_link,
                    channel, status, provider_detail, http_status, error, created_at
                 FROM agent_awareness_deliveries ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit as i64], |row| {
                Ok(DeliveryRecord {
                    id: row.get(0)?,
                    device_id: row.get(1)?,
                    thread_id: row.get::<_, i64>(2)?.to_string(),
                    phase: row.get(3)?,
                    headline: row.get(4)?,
                    detail: row.get(5)?,
                    deep_link: row.get(6)?,
                    channel: row.get(7)?,
                    status: row.get(8)?,
                    provider_detail: row.get(9)?,
                    http_status: row.get(10)?,
                    error: row.get(11)?,
                    created_at: format_iso8601(row.get::<_, i64>(12)?),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}

/// Message timestamps are stored as epoch seconds (runs use
/// milliseconds); normalize both to milliseconds for comparisons.
fn message_ms(created_at: i64) -> i64 {
    if created_at > 100_000_000_000 {
        created_at
    } else {
        created_at.saturating_mul(1_000)
    }
}

fn sanitize_detail(detail: &str) -> Option<String> {
    // Upstream relay sanitization: trim, cap at 160 chars, drop if empty.
    let trimmed: String = detail.trim().chars().take(DETAIL_MAX_LENGTH).collect();
    let trimmed = trimmed.trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Local edition of upstream `projectThreadAwarenessV2`
/// (`packages/shared/src/agentAwareness.ts`). `phase_override` is used by
/// the event-driven delivery path (the phase the event announced, even if
/// the next queued run has already started); `approval_title` is the
/// pending approval's title when a thread waits, or the event's title.
pub(crate) fn activity_state_for(
    store: &Store,
    thread_id: i64,
    phase_override: Option<Phase>,
    approval_title: Option<&str>,
) -> Result<Option<ActivityState>> {
    let Some(thread) = store.thread(thread_id)? else {
        return Ok(None);
    };
    if thread.archived {
        return Ok(None);
    }
    let Some(snapshot) = store.snapshot(thread_id)? else {
        return Ok(None);
    };
    let project_title = match store.project(thread.project_id)? {
        Some(project) => project.name,
        None => return Ok(None),
    };
    let latest_run = snapshot.runs.last();
    let phase = match phase_override {
        Some(phase) => phase,
        None => {
            if approval_title.is_some() {
                Phase::WaitingForApproval
            } else if thread.status == "running" {
                // `starting` until the run produces output beyond the
                // prompt (upstream: preparing/starting run statuses).
                let started = latest_run.map_or(0, |run| run.started_at);
                // Message timestamps truncate to whole seconds, so allow
                // the starting second itself.
                let produced = started > 0
                    && snapshot.messages.iter().any(|message| {
                        message_ms(message.created_at) + 999 >= started
                            && matches!(message.role.as_str(), "assistant" | "tool")
                    });
                if produced {
                    Phase::Running
                } else {
                    Phase::Starting
                }
            } else {
                match latest_run.map(|run| run.status.as_str()) {
                    Some("completed") => Phase::Completed,
                    Some("failed") => Phase::Failed,
                    _ => return Ok(None),
                }
            }
        }
    };
    // Settled threads project no completion/failure card (upstream
    // `settledOverride === "settled"` suppression). Starting a run clears
    // the settlement, so a live completion is never suppressed.
    if matches!(phase, Phase::Completed | Phase::Failed) {
        let (settled, _) = store.sidebar_thread_state()?;
        if settled.contains(&thread_id) {
            return Ok(None);
        }
    }
    let detail = match phase {
        Phase::Completed => Some(COMPLETED_DETAIL.to_owned()),
        // Failed details are redacted before leaving the host, exactly
        // as the upstream relay sanitizer does.
        Phase::Failed => Some(FAILED_DETAIL.to_owned()),
        Phase::WaitingForApproval | Phase::WaitingForInput => {
            approval_title.and_then(sanitize_detail)
        }
        _ => None,
    };
    let mut updated_ms = latest_run.map_or(0, |run| run.ended_at.unwrap_or(run.started_at));
    for message in &snapshot.messages {
        updated_ms = updated_ms.max(message_ms(message.created_at));
    }
    if updated_ms <= 0 {
        updated_ms = now_ms();
    }
    Ok(Some(ActivityState {
        environment_id: ENVIRONMENT_ID.into(),
        thread_id: thread_id.to_string(),
        project_title,
        thread_title: thread.title.clone(),
        phase,
        headline: phase.headline().into(),
        detail,
        model_title: thread.model.clone().unwrap_or_else(|| thread.provider.clone()),
        updated_at: format_iso8601(updated_ms),
        deep_link: format!("/threads/{ENVIRONMENT_ID}/{thread_id}"),
    }))
}

/// The current aggregate activity snapshot (`RelayAgentActivityAggregateState`).
pub(crate) fn aggregate_activity(
    store: &Store,
    pending_approvals: &HashMap<i64, String>,
) -> Result<AggregateState> {
    let mut rows = Vec::new();
    for thread in store.threads(false)? {
        let title = pending_approvals.get(&thread.id).map(String::as_str);
        if let Some(state) = activity_state_for(store, thread.id, None, title)? {
            rows.push(AggregateRow {
                environment_id: state.environment_id,
                thread_id: state.thread_id,
                project_title: state.project_title,
                thread_title: state.thread_title,
                model_title: state.model_title,
                status: state.phase.as_str().into(),
                phase: state.phase,
                updated_at: state.updated_at,
                deep_link: state.deep_link,
            });
        }
    }
    let active_count = rows
        .iter()
        .filter(|row| !matches!(row.phase, Phase::Completed | Phase::Failed))
        .count() as i64;
    let updated_at = rows
        .iter()
        .map(|row| row.updated_at.clone())
        .max()
        .unwrap_or_else(|| format_iso8601(now_ms()));
    Ok(AggregateState {
        title: "T3 Code".into(),
        subtitle: if active_count == 0 {
            "No agents working".into()
        } else {
            format!("{active_count} agent{} working", if active_count == 1 { "" } else { "s" })
        },
        active_count,
        updated_at,
        activities: rows,
    })
}

/// One alerting thread event (approval requested, run completed/failed).
#[derive(Debug, Clone)]
pub(crate) struct NotifyEvent {
    pub(crate) thread_id: i64,
    pub(crate) phase: Phase,
    /// Stable per-wait identity (`approval:{run}:{request}` /
    /// `run:{run}:completed`); deliveries are unique per device+key, so
    /// a re-emitted event never alerts twice (upstream dedupes by
    /// projected state identity for the same reason).
    pub(crate) dedupe_key: String,
    pub(crate) approval_title: Option<String>,
}

/// Fire-and-forget dispatch from synchronous event sites (`record_approval`)
/// and from the async run loop. Delivery records are persisted before
/// the task ends, so a shutdown mid-flight at worst loses the webhook
/// attempt, never the inbox record ordering claims.
pub(crate) fn spawn_notification(store: Store, event: NotifyEvent) {
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(async move {
            if let Err(error) = deliver(&store, &event).await {
                tracing::warn!(%error, thread = event.thread_id, phase = event.phase.as_str(), "agent-awareness delivery failed");
            }
        });
    }
}

fn global_webhook() -> (Option<String>, bool) {
    let url = std::env::var(GLOBAL_WEBHOOK_URL_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| validate_endpoint_url(value).is_ok());
    let has_token = std::env::var(GLOBAL_WEBHOOK_TOKEN_ENV)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    (url, has_token)
}

/// Deliver one event to every opted-in device. Returns how many devices
/// got a delivered record. Webhook endpoints get the relay-shaped
/// payload; everyone else gets the persisted local inbox record.
pub(crate) async fn deliver(store: &Store, event: &NotifyEvent) -> Result<usize> {
    // Snoozed threads stay quiet until their wake time (upstream
    // `isSnoozedForNotification`).
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    if store
        .thread(event.thread_id)
        .ok()
        .flatten()
        .and_then(|thread| thread.snoozed_until)
        .is_some_and(|until| until > now_millis)
    {
        return Ok(0);
    }
    if !event.phase.alerts() {
        return Ok(0);
    }
    let Some(state) = activity_state_for(
        store,
        event.thread_id,
        Some(event.phase),
        event.approval_title.as_deref(),
    )? else {
        return Ok(0);
    };
    let (global_url, global_has_token) = global_webhook();
    let mut delivered = 0;
    for device in store.awareness_devices()? {
        if !device.phase_enabled(event.phase) {
            continue;
        }
        if store.awareness_delivery_exists(&device.device_id, &event.dedupe_key)? {
            continue;
        }
        let (endpoint, is_global) = match (&device.endpoint_url, &global_url) {
            (Some(url), _) => (Some(url.clone()), false),
            (None, Some(url)) => (Some(url.clone()), true),
            (None, None) => (None, false),
        };
        let (channel, status, provider_detail, http_status, error) = match endpoint {
            Some(url) => {
                let body = notification_payload(&device.device_id, &state);
                match post_webhook(&url, body, is_global && global_has_token).await {
                    Ok(code) if (200..300).contains(&code) => {
                        ("webhook", "delivered", "webhook", Some(code as i64), None)
                    }
                    Ok(code) => (
                        "webhook",
                        "failed",
                        "webhook",
                        Some(code as i64),
                        Some(format!("webhook returned {code}")),
                    ),
                    Err(message) => ("webhook", "failed", "webhook", None, Some(message)),
                }
            }
            None => (
                "inbox",
                "delivered",
                if device.push_token.is_some() {
                    "push_token_registered_provider_not_configured"
                } else {
                    "local_inbox"
                },
                None,
                None,
            ),
        };
        let inserted = store.awareness_record_delivery(
            &device.device_id,
            event.thread_id,
            event.phase,
            &state.headline,
            state.detail.as_deref(),
            &state.deep_link,
            channel,
            status,
            Some(provider_detail),
            http_status,
            error.as_deref(),
            &event.dedupe_key,
        )?;
        if inserted && status == "delivered" {
            delivered += 1;
        }
    }
    Ok(delivered)
}

/// The generic push payload: relay activity fields at the top level, an
/// APNs/FCM-flavoured `notification`/`data` pair for bridges that map
/// straight onto native notifications.
fn notification_payload(device_id: &str, state: &ActivityState) -> Value {
    let body = state
        .detail
        .clone()
        .unwrap_or_else(|| format!("{} · {}", state.project_title, state.thread_title));
    json!({
        "deviceId": device_id,
        "kind": "push_notification",
        "phase": state.phase.as_str(),
        "headline": state.headline,
        "detail": state.detail,
        "environmentId": state.environment_id,
        "threadId": state.thread_id,
        "projectTitle": state.project_title,
        "threadTitle": state.thread_title,
        "modelTitle": state.model_title,
        "deepLink": state.deep_link,
        "updatedAt": state.updated_at,
        "notification": { "title": state.headline, "body": body },
        "data": {
            "deepLink": state.deep_link,
            "environmentId": state.environment_id,
            "threadId": state.thread_id,
            "phase": state.phase.as_str(),
        },
    })
}

async fn post_webhook(url: &str, body: Value, send_token: bool) -> std::result::Result<u16, String> {
    let builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .connect_timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none());
    let client = builder
        .build()
        .map_err(|error| format!("could not build webhook client: {error}"))?;
    let mut request = client.post(url).json(&body);
    if send_token {
        if let Ok(token) = std::env::var(GLOBAL_WEBHOOK_TOKEN_ENV)
            && !token.trim().is_empty()
        {
            request = request.bearer_auth(token.trim());
        }
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("webhook request failed: {error}"))?;
    let status = response.status().as_u16();
    // Drain a bounded body so the connection can close cleanly.
    let _ = response.bytes().await;
    Ok(status)
}

// --- HTTP surface -----------------------------------------------------------

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route(
            "/api/v1/agent-awareness/devices",
            get(list_devices).post(register_device),
        )
        .route(
            "/api/v1/agent-awareness/devices/{device_id}",
            delete(unregister_device),
        )
        .route(
            "/api/v1/agent-awareness/devices/{device_id}/live-activity",
            post(register_live_activity),
        )
        .route("/api/v1/agent-awareness/activity", get(activity_snapshot))
        .route("/api/v1/agent-awareness/deliveries", get(list_deliveries))
}

async fn register_device(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
    Json(request): Json<DeviceRegistrationRequest>,
) -> std::result::Result<Json<Value>, ApiError> {
    request.validate().map_err(ApiError::bad)?;
    let row = app.store.awareness_upsert_device(&request)?;
    Ok(Json(row.record()))
}

async fn list_devices(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    let devices: Vec<Value> = app
        .store
        .awareness_devices()?
        .iter()
        .map(|row| row.record())
        .collect();
    Ok(Json(json!({ "devices": devices })))
}

async fn unregister_device(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
    Path(device_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let removed = app.store.awareness_unregister_device(&device_id)?;
    Ok(Json(json!({ "ok": removed })))
}

async fn register_live_activity(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
    Path(device_id): Path<String>,
    Json(body): Json<LiveActivityRegistrationRequest>,
) -> std::result::Result<Json<Value>, ApiError> {
    if body.device_id != device_id {
        return Err(ApiError::bad(
            "deviceId in the body must match the path device id",
        ));
    }
    let token = body.activity_push_token.trim();
    if token.is_empty() || token.len() > 4096 || token.chars().any(char::is_control) {
        return Err(ApiError::bad(
            "activityPushToken must be a trimmed non-empty string",
        ));
    }
    if !app
        .store
        .awareness_register_live_activity(&device_id, token)?
    {
        return Err(ApiError::missing("Mobile device not registered"));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct DeliveriesQuery {
    limit: Option<usize>,
}

async fn list_deliveries(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
    Query(query): Query<DeliveriesQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let deliveries = app.store.awareness_deliveries(limit)?;
    Ok(Json(json!({ "deliveries": deliveries })))
}

async fn activity_snapshot(
    State(app): State<App>,
    Extension(_principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    let pending = app.pending_approval_titles();
    let aggregate = aggregate_activity(&app.store, &pending)?;
    Ok(Json(json!({ "aggregate": aggregate })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ThreadSettings;
    use std::path::Path;

    fn preferences() -> AwarenessPreferences {
        AwarenessPreferences {
            live_activities_enabled: false,
            notifications_enabled: true,
            notify_on_approval: true,
            notify_on_input: true,
            notify_on_completion: true,
            notify_on_failure: true,
        }
    }

    fn web_registration(device_id: &str) -> DeviceRegistrationRequest {
        DeviceRegistrationRequest {
            device_id: device_id.into(),
            label: "Fixture device".into(),
            platform: "web".into(),
            ios_major_version: None,
            android_api_level: None,
            app_version: Some("0.1.0".into()),
            bundle_id: None,
            aps_environment: None,
            push_token: None,
            push_to_start_token: None,
            endpoint_url: None,
            preferences: preferences(),
        }
    }

    fn store_with_thread() -> Result<(Store, i64, i64)> {
        let store = Store::open(Path::new(":memory:"))?;
        let project = store.add_project("/repo", "Repo")?;
        let thread = store.add_thread(
            project.id,
            "/repo",
            &ThreadSettings {
                title: "Review the build".into(),
                provider: "codex".into(),
                model: Some("gpt-fixture".into()),
                writable: true,
            },
        )?;
        Ok((store, project.id, thread.id))
    }

    #[test]
    fn iso8601_formats_epoch_and_known_timestamps() {
        assert_eq!(format_iso8601(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso8601(1_700_000_000_000), "2023-11-14T22:13:20.000Z");
        assert_eq!(format_iso8601(-1), "1969-12-31T23:59:59.999Z");
    }

    #[test]
    fn registration_validation_matches_the_relay_platform_matrix() {
        // iOS needs a major version >= 18 and no Android fields.
        let mut ios = web_registration("ios-1");
        ios.platform = "ios".into();
        assert!(ios.validate().is_err());
        ios.ios_major_version = Some(17);
        assert!(ios.validate().is_err());
        ios.ios_major_version = Some(18);
        assert!(ios.validate().is_ok());
        ios.android_api_level = Some(34);
        assert!(ios.validate().is_err());

        // Android needs an API level >= 24 and no iOS-only fields.
        let mut android = web_registration("android-1");
        android.platform = "android".into();
        android.ios_major_version = Some(18);
        android.android_api_level = Some(34);
        assert!(android.validate().is_err());
        android.ios_major_version = None;
        android.aps_environment = Some("production".into());
        assert!(android.validate().is_err());
        android.aps_environment = None;
        assert!(android.validate().is_ok());

        // Endpoint URLs: HTTPS anywhere, HTTP on loopback only.
        let mut local = web_registration("web-1");
        local.endpoint_url = Some("http://127.0.0.1:9/hook".into());
        assert!(local.validate().is_ok(), "{:?}", local.validate());
        local.endpoint_url = Some("http://192.0.2.1/hook".into());
        assert!(local.validate().is_err());
        local.endpoint_url = Some("https://push.example.test/hook".into());
        assert!(local.validate().is_ok());
        local.endpoint_url = Some("https://user:pw@push.example.test/hook".into());
        assert!(local.validate().is_err());

        // Untrimmed identity fields are refused.
        let mut sloppy = web_registration(" padded ");
        assert!(sloppy.validate().is_err());
        sloppy = web_registration("web-2");
        sloppy.label = " padded".into();
        assert!(sloppy.validate().is_err());
    }

    #[test]
    fn projection_matches_upstream_phase_rules() -> Result<()> {
        let (store, _, thread_id) = store_with_thread()?;
        // Idle, no runs: no awareness state (upstream returns null).
        assert!(activity_state_for(&store, thread_id, None, None)?.is_none());

        let (_, run_id) = store.start_run(thread_id, "Look at the build")?.unwrap();
        let state = activity_state_for(&store, thread_id, None, None)?.unwrap();
        assert_eq!(state.phase, Phase::Starting);
        assert_eq!(state.headline, "Starting agent");
        assert_eq!(state.deep_link, format!("/threads/local/{thread_id}"));
        assert_eq!(state.model_title, "gpt-fixture");

        store.add_message(thread_id, "assistant", "Build looks fine")?;
        let state = activity_state_for(&store, thread_id, None, None)?.unwrap();
        assert_eq!(state.phase, Phase::Running);

        store.finish_run(thread_id, run_id, "completed", None)?;
        let state = activity_state_for(&store, thread_id, None, None)?.unwrap();
        assert_eq!(state.phase, Phase::Completed);
        assert_eq!(state.detail.as_deref(), Some(COMPLETED_DETAIL));

        // A pending approval outranks run status.
        let state =
            activity_state_for(&store, thread_id, None, Some("Run cargo test"))?.unwrap();
        assert_eq!(state.phase, Phase::WaitingForApproval);
        assert_eq!(state.headline, "Approval needed");
        assert_eq!(state.detail.as_deref(), Some("Run cargo test"));
        Ok(())
    }

    #[tokio::test]
    async fn inbox_delivery_respects_opt_in_preferences_and_dedupes() -> Result<()> {
        let (store, _, thread_id) = store_with_thread()?;
        store.awareness_upsert_device(&web_registration("phone-1"))?;
        let mut opted_out = web_registration("phone-2");
        opted_out.preferences.notify_on_completion = false;
        store.awareness_upsert_device(&opted_out)?;

        let event = NotifyEvent {
            thread_id,
            phase: Phase::Completed,
            dedupe_key: "run:41:completed".into(),
            approval_title: None,
        };
        assert_eq!(deliver(&store, &event).await?, 1);
        // Re-emitting the same event must not alert twice.
        assert_eq!(deliver(&store, &event).await?, 0);

        let deliveries = store.awareness_deliveries(10)?;
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].device_id, "phone-1");
        assert_eq!(deliveries[0].channel, "inbox");
        assert_eq!(deliveries[0].status, "delivered");
        assert_eq!(deliveries[0].provider_detail.as_deref(), Some("local_inbox"));
        assert_eq!(deliveries[0].phase, "completed");
        Ok(())
    }

    #[tokio::test]
    async fn snoozed_thread_deliveries_are_suppressed_until_wake() -> Result<()> {
        let (store, _, thread_id) = store_with_thread()?;
        store.awareness_upsert_device(&web_registration("phone-1"))?;
        let event = NotifyEvent {
            thread_id,
            phase: Phase::Completed,
            dedupe_key: "run:99:completed".into(),
            approval_title: None,
        };
        let now_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        store.snooze_thread(thread_id, now_millis + 3_600_000)?;
        assert_eq!(deliver(&store, &event).await?, 0);
        assert!(store.awareness_deliveries(10)?.is_empty());
        store.unsnooze_thread(thread_id)?;
        assert_eq!(deliver(&store, &event).await?, 1);
        assert_eq!(store.awareness_deliveries(10)?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn webhook_delivery_posts_the_relay_shaped_payload_to_loopback() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (store, _, thread_id) = store_with_thread()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut registration = web_registration("phone-webhook");
        registration.endpoint_url = Some(format!("http://127.0.0.1:{port}/hook"));
        store.awareness_upsert_device(&registration)?;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut received = Vec::new();
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&received);
                if let Some(pos) = text.find("\r\n\r\n") {
                    let length: usize = text[..pos]
                        .lines()
                        .filter_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .next()
                        .unwrap_or(0);
                    if received.len() >= pos + 4 + length {
                        break;
                    }
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .unwrap();
            String::from_utf8_lossy(&received).into_owned()
        });

        let event = NotifyEvent {
            thread_id,
            phase: Phase::WaitingForApproval,
            dedupe_key: "approval:7:item-5".into(),
            approval_title: Some("Run cargo test".into()),
        };
        assert_eq!(deliver(&store, &event).await?, 1);
        let received = server.await?;
        assert!(received.starts_with("POST /hook"), "{received}");
        let body = received.split("\r\n\r\n").nth(1).unwrap_or_default();
        let payload: Value = serde_json::from_str(body)?;
        assert_eq!(payload["kind"], "push_notification");
        assert_eq!(payload["phase"], "waiting_for_approval");
        assert_eq!(payload["headline"], "Approval needed");
        assert_eq!(payload["data"]["deepLink"], format!("/threads/local/{thread_id}"));
        assert_eq!(payload["data"]["threadId"], thread_id.to_string());

        let deliveries = store.awareness_deliveries(10)?;
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].channel, "webhook");
        assert_eq!(deliveries[0].status, "delivered");
        assert_eq!(deliveries[0].http_status, Some(200));
        Ok(())
    }

    #[tokio::test]
    async fn webhook_failure_is_recorded_not_reported_delivered() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (store, _, thread_id) = store_with_thread()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let mut registration = web_registration("phone-webhook-500");
        registration.endpoint_url = Some(format!("http://127.0.0.1:{port}/hook"));
        store.awareness_upsert_device(&registration)?;
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 500 Broken\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await;
        });

        let event = NotifyEvent {
            thread_id,
            phase: Phase::Failed,
            dedupe_key: "run:9:failed".into(),
            approval_title: None,
        };
        assert_eq!(deliver(&store, &event).await?, 0);
        let deliveries = store.awareness_deliveries(10)?;
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].status, "failed");
        assert_eq!(deliveries[0].http_status, Some(500));
        // Failure details are redacted (upstream sanitizer).
        assert_eq!(deliveries[0].detail.as_deref(), Some(FAILED_DETAIL));
        Ok(())
    }
}
