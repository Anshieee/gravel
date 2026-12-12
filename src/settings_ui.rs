//! Server-rendered Workbench settings pages.
//!
//! Ports the appearance and structure of the upstream MIT T3 Code
//! `_chat.settings` route hierarchy (sidebar groups, breadcrumb header,
//! grouped settings rows) to plain Rust-rendered HTML. There is no inline
//! script and no inline CSS: styling lives in `/workbench.css` under the
//! `.settings-*` / `.appearance-*` classes used below.
//!
//! Root wiring (see `src/server.rs`): declare `mod settings_ui;` and merge
//! [`routes`] in the same position as `panels::routes()`, i.e. before the
//! auth-guard layer, so `Principal` is present in request extensions when
//! the guard runs. The index handler can call [`theme_from_headers`] and
//! put the result on `<html data-appearance-mode="…">`.
//!
//! Only sections with a real Rust backend render controls: Appearance
//! (System/Light/Dark in the `workbench_theme` cookie), Threads and
//! Archive (real thread rows, archive/restore forms), Providers (status
//! from the provider catalog), Sharing & access (link to the existing
//! `/access` page), diagnostics, maintenance, and About (package version). Other
//! upstream
//! section keeps its route and navigation entry but renders a pending
//! notice with no controls.

use std::fmt::Write;

use axum::{
    Form, Router,
    extract::{Extension, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};

use serde_json::{Value, json};

use crate::{
    auth::Principal,
    provider,
    server::{ApiError, App, iso_utc},
    settings_diagnostics,
    store::{Project, Thread},
    web::esc,
    ws,
};

/// Cookie carrying the appearance preference (`system` / `light` / `dark`).
pub const THEME_COOKIE: &str = "workbench_theme";
const THEME_COOKIE_MAX_AGE: u64 = 31_536_000;

pub fn routes() -> Router<App> {
    Router::new()
        .route("/settings", get(settings_root))
        .route(
            "/settings/appearance",
            get(appearance_page).post(appearance_form),
        )
        .route("/settings/appearance/theme-export", get(theme_export))
        .route("/settings/appearance/vsx-search", get(vsx_search))
        .route("/settings/threads", get(threads_page))
        .route("/settings/threads/defaults", axum::routing::post(threads_defaults_form))
        .route("/settings/threads/general", axum::routing::post(threads_general_form))
        .route("/settings/threads/snooze", axum::routing::post(threads_snooze_form))
        .route("/settings/archived", get(archived_page))
        .route("/settings/providers", get(providers_page))
        .route("/settings/access", get(access_page))
        .route("/settings/access/pairings", axum::routing::post(access_pairings_form))
        .route("/settings/access/pairings/{id}/revoke", axum::routing::post(access_pairing_revoke_form))
        .route("/settings/access/devices/{id}/revoke", axum::routing::post(access_device_revoke_form))
        .route("/settings/about", get(about_page))
        .route("/settings/maintenance", get(settings_diagnostics::maintenance_page))
        .route("/settings/maintenance/retention", axum::routing::post(settings_diagnostics::maintenance_retention_form))
        .route("/settings/maintenance/cleanup", axum::routing::post(settings_diagnostics::maintenance_cleanup_form))
        .route("/settings/maintenance/reclaim", axum::routing::post(settings_diagnostics::maintenance_reclaim_form))
        .route("/settings/diagnostics", get(settings_diagnostics::diagnostics_page))
        .route(
            "/settings/diagnostics/signal",
            get(settings_diagnostics::confirm_signal).post(settings_diagnostics::send_signal),
        )
        .route("/settings/labs", get(labs_page))
        .route("/settings/labs/toggle", axum::routing::post(labs_toggle_form))
        .route("/settings/labs/skipped-runs", axum::routing::post(labs_skipped_runs_form))
        .route("/settings/connections/revoke", axum::routing::post(connections_revoke_form))
        .route("/settings/beta", get(beta_redirect))
        .route("/settings/scheduled-tasks", get(scheduled_tasks_page))
        .route("/settings/scheduled-tasks/toggle", axum::routing::post(scheduled_task_toggle))
        .route("/settings/scheduled-tasks/delete", axum::routing::post(scheduled_task_delete))
        .route("/settings/scheduled-tasks/create", axum::routing::post(scheduled_task_create))
        .route("/settings/projects", get(projects_page))
        .route("/settings/projects/rename", axum::routing::post(project_rename))
        .route("/settings/projects/update", axum::routing::post(project_update))
        .route("/settings/projects/scripts/add", axum::routing::post(project_script_add))
        .route(
            "/settings/projects/scripts/remove",
            axum::routing::post(project_script_remove),
        )
        .route("/settings/projects/delete", axum::routing::post(project_delete))
        .route("/settings/source-control", get(source_control_page))
        .route("/settings/worktrees", get(worktrees_page).post(worktrees_form))
        .route("/settings/connections", get(connections_page))
        .route("/settings/keybindings", get(keybindings_page))
        .route("/settings/keybindings/add", axum::routing::post(keybinding_add))
        .route("/settings/keybindings/remove", axum::routing::post(keybinding_remove))
        .route("/settings/keybindings/reset", axum::routing::post(keybinding_reset))
        .route("/settings/general", get(general_page).post(general_form))
        .route("/settings/chat", get(chat_page).post(chat_form))
        .route("/settings/diffs", get(diffs_page).post(diffs_form))
        .route("/settings/tools", get(tools_page))
        .route("/settings/browser", get(browser_settings_page).post(browser_settings_form))
        .route("/settings/secrets", get(secrets_page))
        .route("/settings/devices", get(devices_page))
        .route("/settings/devices/revoke", axum::routing::post(device_revoke))
        .route("/settings/devices/revoke-pairing", axum::routing::post(device_revoke_pairing))
        .route("/settings/devices/host-configure", axum::routing::post(device_host_configure))
        .route("/settings/devices/input", axum::routing::post(device_input_form))
        .route("/settings/open-source-licenses", get(licenses_page))
        .route("/settings/voice", get(voice_page))
        .route("/settings/{section}", get(pending_page))
}

/// Appearance preference, mirroring upstream `appearanceMode` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    /// Parses a cookie/form value; anything else is `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

/// Reads the theme cookie from request headers. Missing or invalid values
/// fall back to [`ThemeMode::System`], so the index page can always render
/// `data-appearance-mode` from this helper.
pub fn theme_from_headers(headers: &HeaderMap) -> ThemeMode {
    for value in headers.get_all(header::COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for pair in value.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if name.trim() == THEME_COOKIE
                && let Some(mode) = ThemeMode::parse(value.trim().trim_matches('"'))
            {
                return mode;
            }
        }
    }
    ThemeMode::System
}

/// Cookie carrying the transcript timestamp format
/// (`locale` / `12-hour` / `24-hour`, upstream `timestampFormat`).
pub const TIMESTAMP_COOKIE: &str = "workbench_timestamp_format";
/// Cookie carrying the composer send shortcut
/// (`enter` / `mod-enter` / `mod-enter-multiline`).
pub const SEND_SHORTCUT_COOKIE: &str = "workbench_send_shortcut";
/// Chat preference cookies (upstream client settings of the same
/// names): rich-text composer (default on), skills in the slash menu
/// (default on), follow-up behavior (`queue`/`steer`, default
/// `steer`), side-thread open target (`panel` default/`main`), tool
/// call visibility (`showAll` default), screen-reader announcements
/// (`status` default) and screen-reader window title (default off).
pub const COMPOSER_RICH_TEXT_COOKIE: &str = "workbench_composer_rich_text";
pub const SKILLS_SLASH_COOKIE: &str = "workbench_skills_slash";
pub const FOLLOW_UP_BEHAVIOR_COOKIE: &str = "workbench_follow_up_behavior";
pub const SIDE_THREAD_TARGET_COOKIE: &str = "workbench_side_thread_target";
pub const TOOL_VISIBILITY_COOKIE: &str = "workbench_tool_visibility";
pub const SR_ANNOUNCEMENTS_COOKIE: &str = "workbench_sr_announcements";
pub const SR_WINDOW_TITLE_COOKIE: &str = "workbench_sr_window_title";
/// Cookie carrying the manual sidebar thread order (comma-separated
/// thread ids written by drag handles in the workspace shell).
pub const THREAD_ORDER_COOKIE: &str = "workbench_thread_order";
/// Cookie carrying the diff ignore-whitespace preference (`1`/`0`).
pub const DIFF_IGNORE_WS_COOKIE: &str = "workbench_diff_ignore_ws";
/// Cookie carrying the diff layout (`stacked` default / `split`;
/// upstream `diffLayout`).
pub const DIFF_LAYOUT_COOKIE: &str = "workbench_diff_layout";
/// Cookie carrying the default diff file state (`1` = collapsed,
/// upstream default `diffFilesCollapsed: true`).
pub const DIFF_FILES_COLLAPSED_COOKIE: &str = "workbench_diff_files_collapsed";
/// Cookie carrying the diff color scheme (`red-green` default /
/// `blue-orange`; upstream `diffColorScheme`).
pub const DIFF_COLORS_COOKIE: &str = "workbench_diff_colors";
/// Cookie carrying proactive panels (`1`/`0`; upstream
/// `proactivePanelsEnabled`, default off).
pub const PROACTIVE_PANELS_COOKIE: &str = "workbench_proactive_panels";
/// Cookie carrying PR-links-open-in-app (`1`/`0`; upstream
/// `pullRequestLinksOpenInApp`, default on).
pub const PR_LINKS_IN_APP_COOKIE: &str = "workbench_pr_links_in_app";
/// Cookie carrying the UI language setting (a supported locale code or
/// `system`, upstream client-settings `language`).
pub const LANGUAGE_COOKIE: &str = "workbench_language";
/// Cookie carrying the thread-notification mode (`off`, `notifications`,
/// `sound`, `notifications-and-sound`; upstream `notificationMode`).
pub const NOTIFICATION_MODE_COOKIE: &str = "workbench_notification_mode";
/// Cookie carrying the in-app toast preference (`1`/`0`; upstream
/// `inAppNotificationsEnabled`).
pub const IN_APP_NOTIFICATIONS_COOKIE: &str = "workbench_in_app_notifications";
/// Cookie carrying the visible sidebar navigation entries
/// (`pull_requests,issues,usage`; Settings is always visible).
pub const NAV_ENTRIES_COOKIE: &str = "workbench_nav_entries";
pub const CONFIRM_UNPIN_COOKIE: &str = "workbench_confirm_unpin";
pub const CONFIRM_ARCHIVE_COOKIE: &str = "workbench_confirm_archive";
pub const CONFIRM_DELETE_COOKIE: &str = "workbench_confirm_delete";
pub const CONFIRM_TERMINAL_CLOSE_COOKIE: &str = "workbench_confirm_terminal_close";
/// Cookie carrying the sidebar project grouping mode (`repository`,
/// `repository_path`, `separate`; upstream `sidebarProjectGroupingMode`,
/// default `repository`).
pub const PROJECT_GROUPING_COOKIE: &str = "workbench_project_grouping";
/// Cookie carrying the sidebar project sort order (`updated_at`,
/// `created_at`, `manual`; upstream `sidebarProjectSortOrder`, default
/// `updated_at`).
pub const PROJECT_SORT_COOKIE: &str = "workbench_project_sort";
/// Cookie carrying the Working-section preference (`1`/`0`; upstream
/// `sidebarWorkingShelfEnabled`, default on).
pub const WORKING_SHELF_COOKIE: &str = "workbench_working_shelf";
/// Cookie carrying the chat width preference (upstream `chatWidth`:
/// `comfortable` / `wide` / `full`; the legacy `compact` cookie value
/// still reads, mapping to the narrowest lane).
pub const CHAT_WIDTH_COOKIE: &str = "workbench_chat_width";
/// Cookie carrying the glass opacity preference (40–100 percent;
/// upstream `glassOpacity`).
pub const GLASS_OPACITY_COOKIE: &str = "workbench_glass_opacity";
/// Appearance remainder cookies (upstream client settings of the same
/// names): contrast 50–200, HTML preview width, effort display, math
/// rendering, panel animation duration, environment identification,
/// composer-context persistence, typography sizes/families/smoothing.
pub const APPEARANCE_CONTRAST_COOKIE: &str = "workbench_appearance_contrast";
pub const HTML_PREVIEW_WIDTH_COOKIE: &str = "workbench_html_preview_width";
pub const EFFORT_DISPLAY_COOKIE: &str = "workbench_effort_display";
pub const MATH_RENDERING_COOKIE: &str = "workbench_math_rendering";
pub const PANEL_ANIMATION_COOKIE: &str = "workbench_panel_animation_ms";
pub const ENV_IDENTIFICATION_COOKIE: &str = "workbench_env_identification";
pub const COMPOSER_CONTEXT_COOKIE: &str = "workbench_composer_context";
pub const FONT_SIZE_INTERFACE_COOKIE: &str = "workbench_font_size_interface";
pub const FONT_SIZE_PROMPT_COOKIE: &str = "workbench_font_size_prompt";
pub const FONT_SIZE_CODE_COOKIE: &str = "workbench_font_size_code";
pub const FONT_SIZE_TERMINAL_COOKIE: &str = "workbench_font_size_terminal";
pub const FONT_FAMILY_SANS_COOKIE: &str = "workbench_font_family_sans";
pub const FONT_FAMILY_COMPOSER_COOKIE: &str = "workbench_font_family_composer";
pub const FONT_FAMILY_CODE_COOKIE: &str = "workbench_font_family_code";
pub const FONT_FAMILY_TERMINAL_COOKIE: &str = "workbench_font_family_terminal";
pub const FONT_SMOOTHING_COOKIE: &str = "workbench_font_smoothing";
/// Browser settings cookies (upstream client settings): search engine
/// literal and the custom search URL template (percent-encoded).
pub const BROWSER_SEARCH_ENGINE_COOKIE: &str = "workbench_browser_search_engine";
pub const BROWSER_CUSTOM_SEARCH_URL_COOKIE: &str = "workbench_browser_custom_search_url";
/// Thread-details visibility cookie: comma-joined enabled item ids
/// (upstream `threadDetailsItems`, all fourteen registry items).
pub const THREAD_DETAILS_COOKIE: &str = "workbench_thread_details";
/// Thread-details card order cookie: comma-joined item ids
/// (upstream `threadDetailsOrder`).
pub const THREAD_DETAILS_ORDER_COOKIE: &str = "workbench_thread_details_order";
/// (id, label, default-visible) — upstream `threadDetailsItems` registry:
/// the first ten default on, tasks/usage/context/machineLoad default off.
pub const THREAD_DETAIL_ITEMS: [(&str, &str, bool); 14] = [
    ("environment", "Environment and worktree", true),
    ("openIn", "Open in editor", true),
    ("scripts", "Project scripts", true),
    ("branch", "Branch and pull request", true),
    ("gitActions", "Git actions", true),
    ("changes", "Changes", true),
    ("servers", "Servers", true),
    ("automations", "Automations", true),
    ("lineage", "Lineage", true),
    ("sideChats", "Side chats", true),
    ("tasks", "Agent tasks", false),
    ("usage", "Usage limits", false),
    ("context", "Context window", false),
    ("machineLoad", "Machine load", false),
];

pub(crate) fn thread_detail_default_on(id: &str) -> bool {
    THREAD_DETAIL_ITEMS
        .iter()
        .find(|(item, _, _)| *item == id)
        .is_some_and(|(_, _, on)| *on)
}

/// Enabled thread-detail items from the cookie: absent cookie reads as
/// upstream's defaults (ten on); a present cookie lists exactly the
/// enabled known ids (empty value = all off).
pub(crate) fn thread_details_from_headers(headers: &HeaderMap) -> Vec<&'static str> {
    match cookie_value(headers, THREAD_DETAILS_COOKIE) {
        None => THREAD_DETAIL_ITEMS
            .iter()
            .filter(|(_, _, on)| *on)
            .map(|(id, _, _)| *id)
            .collect(),
        Some(value) => THREAD_DETAIL_ITEMS
            .iter()
            .map(|(id, _, _)| *id)
            .filter(|id| value.split(',').any(|part| part.trim() == *id))
            .collect(),
    }
}

/// Card order for the thread-details sections: the saved order first
/// (unknown ids dropped, duplicates removed), then any missing known
/// items in registry order.
pub(crate) fn thread_details_order_from_headers(headers: &HeaderMap) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    if let Some(value) = cookie_value(headers, THREAD_DETAILS_ORDER_COOKIE) {
        for part in value.split(',') {
            let part = part.trim();
            if let Some((id, _, _)) = THREAD_DETAIL_ITEMS.iter().find(|(id, _, _)| *id == part)
                && !out.contains(id)
            {
                out.push(id);
            }
        }
    }
    for (id, _, _) in THREAD_DETAIL_ITEMS {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

/// Sidebar thread-row layout cookie (upstream `sidebarRowLayout`).
pub const SIDEBAR_ROW_LAYOUT_COOKIE: &str = "workbench_sidebar_row_layout";
/// Theme halves cookie: `light:<themeId>,dark:<themeId>` (upstream
/// `t3code:theme-halves:v1`).
pub const THEME_HALVES_COOKIE: &str = "workbench_theme_halves";
/// Stored custom themes cookie: percent-encoded JSON array of
/// `{id,label,appearance,colors,variants?,css?}` (upstream
/// `t3code:themes:v1` local-storage array, cookie-backed here like the
/// other appearance preferences).
pub const CUSTOM_THEMES_COOKIE: &str = "workbench_custom_themes";

/// One sidebar token placement: a catalog id plus its form (`wide` /
/// `compact` for icon+name items, `truncate` / `wrap` for the title).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarToken {
    pub id: &'static str,
    pub form: Option<&'static str>,
}

/// The sidebar thread-row layout: ordered tokens per line plus the
/// row-height mode (`same_height` = upstream "Same height", otherwise
/// "Fit each thread").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarRowLayout {
    pub lines: Vec<(&'static str, Vec<SidebarToken>)>,
    pub same_height: bool,
}

pub const SIDEBAR_LINE_IDS: [&str; 4] = ["top", "middle", "bottom", "hidden"];
/// Sidebar token catalog: (id, label, default form). `spacer` is the
/// flexible empty space token and may repeat within a line.
pub const SIDEBAR_TOKENS: [(&str, &str, Option<&str>); 12] = [
    ("projectIcon", "Project icon", None),
    ("projectName", "Project name", None),
    ("timeStatus", "Time and status", None),
    ("title", "Thread title", Some("truncate")),
    ("environment", "Environment", Some("wide")),
    ("terminals", "Running terminals", None),
    ("subagents", "Running subagents", None),
    ("pullRequest", "Pull request", None),
    ("issues", "Linked issues", None),
    ("provider", "Provider", None),
    ("branch", "Branch and worktree", Some("wide")),
    ("spacer", "space", None),
];

fn sidebar_token(id: &str, form: Option<&str>) -> Option<SidebarToken> {
    let (canonical, _, default_form) = SIDEBAR_TOKENS.iter().find(|(known, _, _)| *known == id)?;
    let allowed: &[&str] = match *canonical {
        "environment" | "branch" => &["wide", "compact"],
        "title" => &["truncate", "wrap"],
        _ => &[],
    };
    let form = match form {
        Some(value) if allowed.contains(&value) => Some(
            allowed.iter().find(|candidate| **candidate == value).copied().unwrap(),
        ),
        _ => default_form.map(|value| {
            allowed.iter().find(|candidate| **candidate == value).copied().unwrap_or(value)
        }).filter(|_| !allowed.is_empty()),
    };
    Some(SidebarToken { id: canonical, form })
}

impl SidebarRowLayout {
    /// Upstream's default layout (empty stored `sidebarRowLayout`).
    pub fn default_layout() -> Self {
        let tok = |id: &'static str, form: Option<&'static str>| SidebarToken { id, form };
        Self {
            lines: vec![
                (
                    "top",
                    vec![
                        tok("projectIcon", None),
                        tok("projectName", None),
                        tok("spacer", None),
                        tok("timeStatus", None),
                    ],
                ),
                ("middle", vec![tok("title", Some("truncate"))]),
                (
                    "bottom",
                    vec![
                        tok("environment", Some("wide")),
                        tok("spacer", None),
                        tok("terminals", None),
                        tok("subagents", None),
                        tok("pullRequest", None),
                        tok("issues", None),
                        tok("provider", None),
                    ],
                ),
                ("hidden", vec![tok("branch", Some("wide"))]),
            ],
            same_height: false,
        }
    }

    pub fn line(&self, line: &str) -> Vec<SidebarToken> {
        self.lines
            .iter()
            .find(|(id, _)| *id == line)
            .map(|(_, tokens)| tokens.clone())
            .unwrap_or_default()
    }

    pub fn has_token(&self, line: &str, id: &str) -> bool {
        self.line(line).iter().any(|token| token.id == id)
    }

    pub fn token_form(&self, line: &str, id: &str) -> Option<&'static str> {
        self.line(line)
            .iter()
            .find(|token| token.id == id)
            .and_then(|token| token.form)
    }

    /// Compact cookie encoding (before percent-encoding):
    /// `v1|fit|top:id,id:form|middle:...|bottom:...|hidden:...`.
    pub fn encode(&self) -> String {
        let mut out = format!("v1|{}|", if self.same_height { "same" } else { "fit" });
        for (index, (line, tokens)) in self.lines.iter().enumerate() {
            if index > 0 {
                out.push('|');
            }
            out.push_str(line);
            out.push(':');
            let parts: Vec<String> = tokens
                .iter()
                .map(|token| match token.form {
                    Some(form) => format!("{}:{form}", token.id),
                    None => token.id.to_string(),
                })
                .collect();
            out.push_str(&parts.join(","));
        }
        out
    }

    /// Parses the decoded cookie value; anything malformed falls back
    /// to the upstream default (unknown tokens dropped, non-spacer
    /// duplicates keep their first placement).
    pub fn parse(value: &str) -> Self {
        let default = Self::default_layout();
        let mut parts = value.split('|');
        if parts.next() != Some("v1") {
            return default;
        }
        let same_height = parts.next() == Some("same");
        let mut seen: Vec<&'static str> = Vec::new();
        let mut lines: Vec<(&'static str, Vec<SidebarToken>)> = Vec::new();
        for part in parts {
            let Some((line, rest)) = part.split_once(':') else {
                continue;
            };
            let Some(line_id) = SIDEBAR_LINE_IDS.iter().find(|candidate| **candidate == line)
            else {
                continue;
            };
            let mut tokens = Vec::new();
            for raw in rest.split(',').filter(|raw| !raw.trim().is_empty()) {
                let (id, form) = match raw.split_once(':') {
                    Some((id, form)) => (id.trim(), Some(form.trim())),
                    None => (raw.trim(), None),
                };
                let Some(token) = sidebar_token(id, form) else {
                    continue;
                };
                if token.id != "spacer" {
                    if seen.contains(&token.id) {
                        continue;
                    }
                    seen.push(token.id);
                }
                tokens.push(token);
            }
            if let Some((_, existing)) =
                lines.iter_mut().find(|(id, _)| id == line_id)
            {
                existing.extend(tokens);
            } else {
                lines.push((line_id, tokens));
            }
        }
        for line_id in SIDEBAR_LINE_IDS {
            if !lines.iter().any(|(id, _)| id == &line_id) {
                lines.push((line_id, Vec::new()));
            }
        }
        lines.sort_by_key(|(id, _)| {
            SIDEBAR_LINE_IDS.iter().position(|candidate| candidate == id).unwrap_or(usize::MAX)
        });
        Self { lines, same_height }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default_layout()
    }
}

/// The saved sidebar layout, or upstream's default when the cookie is
/// absent/malformed.
pub(crate) fn sidebar_layout_from_headers(headers: &HeaderMap) -> SidebarRowLayout {
    match cookie_value(headers, SIDEBAR_ROW_LAYOUT_COOKIE) {
        Some(value) if !value.trim().is_empty() => {
            SidebarRowLayout::parse(&cookie_decode(&value))
        }
        _ => SidebarRowLayout::default_layout(),
    }
}

/// Strict percent-encoding for JSON/structured cookie values: every
/// byte outside `[A-Za-z0-9._-]` becomes `%XX` (so a literal `%` in a
/// custom theme's CSS cannot be misread on the way back).
pub(crate) fn cookie_encode_strict(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// One theme palette (upstream's per-appearance color roles). Only
/// `canvas` and `accent` are required; the rest derive in the
/// appearance script when absent, as upstream derives its full
/// palette from the stored roles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ThemeColors {
    pub canvas: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    pub accent: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "accentSurface")]
    pub accent_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "messageSurface")]
    pub message_surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "messageAction")]
    pub message_action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub border: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "codeBackground")]
    pub code_background: Option<String>,
}

impl ThemeColors {
    pub fn message_action_or_accent(&self) -> &str {
        self.message_action.as_deref().unwrap_or(&self.accent)
    }

    fn role_values(&self) -> Vec<Option<&str>> {
        vec![
            Some(self.canvas.as_str()),
            self.foreground.as_deref(),
            self.sidebar.as_deref(),
            self.surface.as_deref(),
            Some(self.accent.as_str()),
            self.accent_surface.as_deref(),
            self.message_surface.as_deref(),
            self.message_action.as_deref(),
            self.border.as_deref(),
            self.code_background.as_deref(),
        ]
    }

    pub fn is_valid(&self) -> bool {
        if !is_literal_color(&self.canvas) || !is_literal_color(&self.accent) {
            return false;
        }
        self.role_values()
            .iter()
            .all(|value| value.is_none_or(|color| is_literal_color(color) && color.len() <= 64))
    }
}

/// A stored custom theme (upstream `t3code:themes:v1` entry): one
/// appearance's colors plus an optional variant for the other mode.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CustomTheme {
    pub id: String,
    pub label: String,
    pub appearance: String,
    pub colors: ThemeColors,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub variants: std::collections::BTreeMap<String, ThemeColors>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub css: Option<String>,
}

impl CustomTheme {
    pub fn is_valid(&self) -> bool {
        is_theme_id(&self.id)
            && !RESERVED_THEME_IDS.contains(&self.id.as_str())
            && is_theme_label(&self.label)
            && matches!(self.appearance.as_str(), "light" | "dark")
            && self.colors.is_valid()
            && self.variants.iter().all(|(mode, colors)| {
                matches!(mode.as_str(), "light" | "dark") && colors.is_valid()
            })
            && self
                .css
                .as_deref()
                .is_none_or(|css| css.len() <= 1500 && sanitize_theme_css(css).len() == css.len())
    }

    /// Colors for a mode: the base colors when the mode matches the
    /// theme's appearance, else its variant for that mode.
    pub fn colors_for(&self, mode: &str) -> Option<&ThemeColors> {
        if mode == self.appearance {
            Some(&self.colors)
        } else {
            self.variants.get(mode)
        }
    }
}

/// Upstream's reserved theme ids (boot-script `RESERVED_THEME_IDS`).
pub const RESERVED_THEME_IDS: [&str; 13] = [
    "system",
    "light",
    "dark",
    "t3-chat",
    "grove",
    "ocean",
    "ember",
    "iris",
    "t3-chat-dark",
    "t3-grove",
    "t3-ocean",
    "t3-ember",
    "t3-iris",
];

pub fn is_theme_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 48
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && value.as_bytes()[0].is_ascii_alphanumeric()
}

pub fn is_theme_label(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= 48
}

/// Slugifies a theme name into an upstream-shaped id
/// (`^[a-z0-9][a-z0-9-]{0,47}$`), falling back to `theme`.
pub fn theme_id_from_label(label: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true; // suppresses leading dashes
    for ch in label.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() { "theme".to_string() } else { out }
}

/// Whether a value is a literal CSS color upstream's theme store
/// accepts (no `var()`/`calc()`/system keywords/contextual colors).
pub fn is_literal_color(value: &str) -> bool {
    let color = value.trim();
    if color.is_empty() || color.len() > 64 {
        return false;
    }
    let lower = color.to_ascii_lowercase();
    if [
        "currentcolor", "inherit", "initial", "revert", "revert-layer", "unset", "transparent",
    ]
    .contains(&lower.as_str())
    {
        return false;
    }
    if lower.contains("var(")
        || lower.contains("env(")
        || lower.contains("calc(")
        || lower.contains("url(")
        || lower.contains(";")
        || lower.contains('{')
        || lower.contains('}')
        || lower.contains('<')
        || lower.contains('"')
        || lower.contains('\'')
    {
        return false;
    }
    let hex = lower.strip_prefix('#');
    if let Some(hex) = hex {
        return matches!(hex.len(), 3 | 4 | 6 | 8)
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    if color.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return true;
    }
    ["rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color("]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        && lower.ends_with(')')
        && !lower.contains("*/")
}

/// Removes the constructs custom CSS must never carry into the page:
/// closing style tags, HTML comments and `expression(`/javascript
/// URLs. Returns the sanitized stylesheet (also the validity check:
/// `fsanitize(x) == x` means the input was already clean).
pub fn sanitize_theme_css(css: &str) -> String {
    let lower = css.to_ascii_lowercase();
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    let mut low = lower.as_str();
    loop {
        let cut = ["</style", "<!--", "expression(", "javascript:"]
            .iter()
            .filter_map(|needle| low.find(needle).map(|index| (index, needle.len())))
            .min_by_key(|(index, _)| *index);
        match cut {
            Some((index, len)) => {
                out.push_str(&rest[..index]);
                rest = &rest[index + len..];
                low = &low[index + len..];
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// One built-in theme's light/dark palettes.
#[derive(Debug, Clone)]
pub struct BuiltinTheme {
    pub id: &'static str,
    pub label: &'static str,
    pub light: ThemeColors,
    pub dark: ThemeColors,
}

fn palette(canvas: &str, foreground: &str, accent: &str, sidebar: &str) -> ThemeColors {
    ThemeColors {
        canvas: canvas.to_string(),
        foreground: Some(foreground.to_string()),
        sidebar: Some(sidebar.to_string()),
        surface: None,
        accent: accent.to_string(),
        accent_surface: None,
        message_surface: None,
        message_action: None,
        border: None,
        code_background: None,
    }
}

/// The six built-in theme cards: upstream's default `T3 Code` palette
/// plus the five boot-script palettes (background/foreground/accent/
/// chrome), labels as upstream renders them.
pub fn built_in_themes() -> Vec<BuiltinTheme> {
    let mut default_light = palette("#fcfcfc", "#18181b", "#f4f4f5", "#fafafa");
    default_light.surface = Some("#ffffff".to_string());
    default_light.accent_surface = Some("#f4f4f5".to_string());
    default_light.message_surface = Some("#e4e4e7".to_string());
    default_light.message_action = Some("#4f46e5".to_string());
    let mut default_dark = palette("#0a0a0a", "#f5f5f5", "#1c1c1f", "#0f0f10");
    default_dark.surface = Some("#121212".to_string());
    default_dark.accent_surface = Some("#27272a".to_string());
    default_dark.message_surface = Some("#27272a".to_string());
    default_dark.message_action = Some("#8b9cff".to_string());
    vec![
        BuiltinTheme { id: "default", label: "T3 Code", light: default_light, dark: default_dark },
        BuiltinTheme {
            id: "t3-chat",
            label: "T3 Chat",
            light: palette(
                "oklch(0.982446 0.010114 325.653)",
                "oklch(0.325698 0.116116 325.037)",
                "oklch(0.591646 0.217985 0.584)",
                "oklch(0.982446 0.010114 325.653)",
            ),
            dark: palette(
                "oklch(0.22813 0.020366 307.469)",
                "oklch(0.980735 0.004092 301.426)",
                "oklch(0.460685 0.185347 4.099)",
                "oklch(0.22813 0.020366 307.469)",
            ),
        },
        BuiltinTheme {
            id: "grove",
            label: "Grove",
            light: palette(
                "oklch(0.972369 0.005497 157.15)",
                "oklch(0.222003 0.03479 328.979)",
                "oklch(0.523295 0.112292 158.089)",
                "oklch(0.972369 0.005497 157.15)",
            ),
            dark: palette(
                "oklch(0.260865 0.02152 162.75)",
                "oklch(0.990339 0.008411 325.64)",
                "oklch(0.796228 0.133058 157.319)",
                "oklch(0.260865 0.02152 162.75)",
            ),
        },
        BuiltinTheme {
            id: "ocean",
            label: "Ocean",
            light: palette(
                "oklch(0.974199 0.002856 241.597)",
                "oklch(0.222003 0.03479 328.979)",
                "oklch(0.536684 0.120219 247.01)",
                "oklch(0.974199 0.002856 241.597)",
            ),
            dark: palette(
                "oklch(0.242641 0.024125 250.573)",
                "oklch(0.990339 0.008411 325.64)",
                "oklch(0.758933 0.105833 241.548)",
                "oklch(0.242641 0.024125 250.573)",
            ),
        },
        BuiltinTheme {
            id: "ember",
            label: "Ember",
            light: palette(
                "oklch(0.976527 0.002685 60.725)",
                "oklch(0.222003 0.03479 328.979)",
                "oklch(0.552831 0.129438 44.656)",
                "oklch(0.976527 0.002685 60.725)",
            ),
            dark: palette(
                "oklch(0.245899 0.019144 42.044)",
                "oklch(0.990339 0.008411 325.64)",
                "oklch(0.762174 0.124117 52.082)",
                "oklch(0.245899 0.019144 42.044)",
            ),
        },
        BuiltinTheme {
            id: "iris",
            label: "Iris",
            light: palette(
                "oklch(0.976531 0.003855 303.226)",
                "oklch(0.222003 0.03479 328.979)",
                "oklch(0.525348 0.15373 294.176)",
                "oklch(0.976531 0.003855 303.226)",
            ),
            dark: palette(
                "oklch(0.225975 0.031062 293.741)",
                "oklch(0.990339 0.008411 325.64)",
                "oklch(0.671712 0.169136 293.929)",
                "oklch(0.225975 0.031062 293.741)",
            ),
        },
    ]
}

pub fn built_in_theme(id: &str) -> Option<BuiltinTheme> {
    built_in_themes().into_iter().find(|theme| theme.id == id)
}

/// Stored custom themes from the cookie (invalid entries dropped,
/// duplicate ids keep the first, like upstream's store reads).
pub(crate) fn custom_themes_from_headers(headers: &HeaderMap) -> Vec<CustomTheme> {
    let Some(value) = cookie_value(headers, CUSTOM_THEMES_COOKIE) else {
        return Vec::new();
    };
    let decoded = cookie_decode(&value);
    let Ok(parsed) = serde_json::from_str::<Vec<CustomTheme>>(&decoded) else {
        return Vec::new();
    };
    let mut out: Vec<CustomTheme> = Vec::new();
    for theme in parsed {
        if theme.is_valid() && !out.iter().any(|existing| existing.id == theme.id) {
            out.push(theme);
        }
    }
    out
}

/// The selected theme id for each appearance half
/// (`(light, dark)`), defaulting each half to `default` (T3 Code)
/// when unset or unknown.
pub(crate) fn theme_halves_from_headers(headers: &HeaderMap) -> (String, String) {
    let customs = custom_themes_from_headers(headers);
    let known = |id: &str| {
        id == "default"
            || built_in_theme(id).is_some()
            || customs.iter().any(|theme| theme.id == id)
    };
    let mut halves = ("default".to_string(), "default".to_string());
    if let Some(value) = cookie_value(headers, THEME_HALVES_COOKIE) {
        for part in value.split(',') {
            if let Some((half, id)) = part.trim().split_once(':') {
                let id = id.trim();
                if !known(id) {
                    continue;
                }
                match half.trim() {
                    "light" => halves.0 = id.to_string(),
                    "dark" => halves.1 = id.to_string(),
                    _ => {}
                }
            }
        }
    }
    halves
}

pub(crate) fn theme_halves_encode(light: &str, dark: &str) -> String {
    format!("light:{light},dark:{dark}")
}

/// Encodes the custom-theme library for its cookie, or `None` when it
/// would exceed a browser cookie's size budget.
pub(crate) fn custom_themes_cookie_value(themes: &[CustomTheme]) -> Option<String> {
    let json = serde_json::to_string(themes).ok()?;
    let encoded = cookie_encode_strict(&json);
    (encoded.len() <= 3800).then_some(encoded)
}

/// The gradient-orb swatch for one preview palette as inline SVG
/// (presentation attributes, since the shell CSP refuses inline
/// `style` attributes), mirroring upstream's swatch derivation:
/// radial accent + action glows blurred over the canvas blended
/// toward the mode target.
pub fn theme_swatch_svg(theme_id: &str, colors: &ThemeColors, mode: &str) -> String {
    let (base_target, accent_center, accent_mid_opacity, action_center) = if mode == "dark" {
        ("#09090b", (28, 78), 62, (82, 18))
    } else {
        ("#ffffff", (72, 22), 72, (18, 82))
    };
    let uid = format!(
        "{}-{}",
        theme_id
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect::<String>(),
        mode
    );
    let accent = esc(&colors.accent);
    let action = esc(colors.message_action_or_accent());
    format!(
        "<svg class=\"theme-orb-swatch\" viewBox=\"0 0 56 56\" aria-hidden=\"true\">\
         <defs>\
         <radialGradient id=\"g{uid}-a\" cx=\"{}%\" cy=\"{}%\" r=\"70%\">\
         <stop offset=\"0%\" stop-color=\"{accent}\"/>\
         <stop offset=\"28%\" stop-color=\"{accent}\" stop-opacity=\"{}\"/>\
         <stop offset=\"58%\" stop-color=\"{accent}\" stop-opacity=\"0\"/></radialGradient>\
         <radialGradient id=\"g{uid}-b\" cx=\"{}%\" cy=\"{}%\" r=\"70%\">\
         <stop offset=\"0%\" stop-color=\"{action}\"/>\
         <stop offset=\"55%\" stop-color=\"{action}\" stop-opacity=\"0\"/></radialGradient>\
         <filter id=\"g{uid}-blur\" x=\"-20%\" y=\"-20%\" width=\"140%\" height=\"140%\">\
         <feGaussianBlur stdDeviation=\"3\"/></filter></defs>\
         <rect width=\"56\" height=\"56\" fill=\"{base_target}\"/>\
         <rect width=\"56\" height=\"56\" fill=\"{}\" opacity=\"0.8\"/>\
         <g filter=\"url(#g{uid}-blur)\">\
         <rect width=\"56\" height=\"56\" fill=\"url(#g{uid}-a)\"/>\
         <rect width=\"56\" height=\"56\" fill=\"url(#g{uid}-b)\"/></g></svg>",
        accent_center.0,
        accent_center.1,
        accent_mid_opacity as f64 / 100.0,
        action_center.0,
        action_center.1,
        esc(&colors.canvas),
    )
}

pub(crate) fn chat_width_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, CHAT_WIDTH_COOKIE).as_deref() {
        Some("compact") => "compact",
        Some("wide") => "wide",
        Some("full") => "full",
        _ => "comfortable",
    }
}

/// One ranged numeric cookie, clamped to its upstream range or default.
pub(crate) fn ranged_cookie(
    headers: &HeaderMap,
    cookie: &str,
    min: u32,
    max: u32,
    default: u32,
) -> u32 {
    cookie_value(headers, cookie)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| (min..=max).contains(value))
        .unwrap_or(default)
}

/// One enumerated cookie preference, defaulting outside the literal set.
pub(crate) fn choice_cookie<'a>(
    headers: &HeaderMap,
    cookie: &str,
    choices: &[&'a str],
    default: &'a str,
) -> &'a str {
    match cookie_value(headers, cookie) {
        Some(value) => choices
            .iter()
            .find(|choice| **choice == value)
            .copied()
            .unwrap_or(default),
        None => default,
    }
}

/// One boolean cookie preference (`1`/`0`, else the upstream default).
pub(crate) fn bool_cookie(headers: &HeaderMap, cookie: &str, default: bool) -> bool {
    match cookie_value(headers, cookie).as_deref() {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => default,
    }
}

/// Diff viewer preferences (Settings → Diffs): layout, default file
/// state and color scheme, read from the device-local cookies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffPrefs {
    pub split: bool,
    pub collapsed: bool,
    pub blue_orange: bool,
}

pub(crate) fn diff_layout_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, DIFF_LAYOUT_COOKIE).as_deref() {
        Some("split") => "split",
        _ => "stacked",
    }
}

pub(crate) fn diff_files_collapsed_from_headers(headers: &HeaderMap) -> bool {
    bool_cookie(headers, DIFF_FILES_COLLAPSED_COOKIE, true)
}

pub(crate) fn diff_colors_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, DIFF_COLORS_COOKIE).as_deref() {
        Some("blue-orange") => "blue-orange",
        _ => "red-green",
    }
}

pub(crate) fn proactive_panels_from_headers(headers: &HeaderMap) -> bool {
    bool_cookie(headers, PROACTIVE_PANELS_COOKIE, false)
}

pub(crate) fn pr_links_open_in_app_from_headers(headers: &HeaderMap) -> bool {
    bool_cookie(headers, PR_LINKS_IN_APP_COOKIE, true)
}

pub fn diff_prefs_from_headers(headers: &HeaderMap) -> DiffPrefs {
    DiffPrefs {
        split: diff_layout_from_headers(headers) == "split",
        collapsed: diff_files_collapsed_from_headers(headers),
        blue_orange: diff_colors_from_headers(headers) == "blue-orange",
    }
}

/// Percent-encode a cookie value (font families, search URL templates):
/// everything outside the safe set is `%XX` so spaces, quotes and
/// semicolons survive the cookie round-trip.
pub(crate) fn cookie_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        let safe = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'.' | b'_' | b'~' | b':' | b'/' | b'?' | b'#' | b'=' | b'&' | b'%' | b'\'' | b',' | b'@'
            );
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Decode a `cookie_encode`d value; malformed escapes read literally.
pub(crate) fn cookie_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default();
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One free-text cookie preference (percent-encoded), capped in chars.
pub(crate) fn text_cookie(headers: &HeaderMap, cookie: &str, max_chars: usize) -> String {
    match cookie_value(headers, cookie) {
        Some(value) => {
            let decoded = cookie_decode(&value);
            if decoded.chars().count() <= max_chars {
                decoded
            } else {
                String::new()
            }
        }
        None => String::new(),
    }
}

/// Cookie carrying the boring-sidebar lab preference (`1`/`0`;
/// upstream client setting `boringSidebarEnabled`, default off).
pub const BORING_SIDEBAR_COOKIE: &str = "workbench_boring_sidebar";

pub(crate) fn boring_sidebar_from_headers(headers: &HeaderMap) -> bool {
    matches!(
        cookie_value(headers, BORING_SIDEBAR_COOKIE).as_deref(),
        Some("1" | "true" | "on")
    )
}

pub(crate) fn glass_opacity_from_headers(headers: &HeaderMap) -> u32 {
    cookie_value(headers, GLASS_OPACITY_COOKIE)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| (40..=100).contains(value))
        .unwrap_or(80)
}

/// Whether a confirmation is enabled: an explicit cookie wins, otherwise
/// the upstream default (unpin/archive off, delete/terminal-close on).
pub(crate) fn confirm_preference(headers: &HeaderMap, cookie: &str, default: bool) -> bool {
    match cookie_value(headers, cookie).as_deref() {
        Some("1" | "true" | "on") => true,
        Some("0" | "false" | "off") => false,
        _ => default,
    }
}

pub(crate) fn nav_entries_from_headers(headers: &HeaderMap) -> Vec<&'static str> {
    const ALL: [&str; 3] = ["pull_requests", "issues", "usage"];
    match cookie_value(headers, NAV_ENTRIES_COOKIE) {
        None => ALL.to_vec(),
        Some(value) => ALL
            .into_iter()
            .filter(|entry| value.split(',').any(|item| item.trim() == *entry))
            .collect(),
    }
}

pub(crate) fn notification_mode_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, NOTIFICATION_MODE_COOKIE).as_deref() {
        Some("notifications") => "notifications",
        Some("sound") => "sound",
        Some("notifications-and-sound") => "notifications-and-sound",
        _ => "off",
    }
}

/// Sidebar project grouping mode (upstream `sidebarProjectGroupingMode`):
/// invalid or absent cookies read as the upstream default `repository`.
pub(crate) fn project_grouping_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, PROJECT_GROUPING_COOKIE).as_deref() {
        Some("repository_path") => "repository_path",
        Some("separate") => "separate",
        _ => "repository",
    }
}

/// Sidebar project sort order (upstream `sidebarProjectSortOrder`):
/// invalid or absent cookies read as the upstream default `updated_at`.
pub(crate) fn project_sort_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, PROJECT_SORT_COOKIE).as_deref() {
        Some("created_at") => "created_at",
        Some("manual") => "manual",
        _ => "updated_at",
    }
}

/// Working-section preference (upstream `sidebarWorkingShelfEnabled`):
/// default on; only an explicit `0`/`false`/`off` cookie turns it off.
pub(crate) fn working_shelf_from_headers(headers: &HeaderMap) -> bool {
    !matches!(
        cookie_value(headers, WORKING_SHELF_COOKIE).as_deref(),
        Some("0" | "false" | "off")
    )
}

pub(crate) fn thread_order_from_headers(headers: &HeaderMap) -> Vec<i64> {
    cookie_value(headers, THREAD_ORDER_COOKIE)
        .map(|raw| {
            raw.split(',')
                .filter_map(|part| part.trim().parse::<i64>().ok())
                .filter(|id| *id > 0)
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn follow_up_behavior_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, FOLLOW_UP_BEHAVIOR_COOKIE).as_deref() {
        Some("queue") => "queue",
        _ => "steer",
    }
}

pub(crate) fn side_thread_target_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, SIDE_THREAD_TARGET_COOKIE).as_deref() {
        Some("main") => "main",
        _ => "panel",
    }
}

pub(crate) fn tool_visibility_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, TOOL_VISIBILITY_COOKIE).as_deref() {
        Some("hideSuccessful") => "hideSuccessful",
        Some("hideAll") => "hideAll",
        Some("zen") => "zen",
        _ => "showAll",
    }
}

pub(crate) fn sr_announcements_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, SR_ANNOUNCEMENTS_COOKIE).as_deref() {
        Some("messages") => "messages",
        Some("everything") => "everything",
        _ => "status",
    }
}

pub(crate) fn in_app_notifications_from_headers(headers: &HeaderMap) -> bool {
    matches!(
        cookie_value(headers, IN_APP_NOTIFICATIONS_COOKIE).as_deref(),
        Some("1" | "true" | "on")
    )
}

/// Saved language setting for a request: the browser cookie wins over the
/// shared server-settings store (`server.updateSettings` `language`), the
/// same split as upstream client vs server settings.
pub(crate) fn language_setting_from_headers(headers: &HeaderMap) -> Option<String> {
    cookie_value(headers, LANGUAGE_COOKIE).filter(|value| !value.trim().is_empty())
}

/// The sparse stored server-settings `language`, if one was ever saved.
pub(crate) fn stored_language_setting(app: &App) -> Option<String> {
    let text = app.store.server_settings_json().ok().flatten()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("language")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

/// Persist a language choice into the shared server-settings store (the
/// existing sparse `server_settings_json` contract behind WS
/// `server.getSettings`/`server.updateSettings`). The browser cookie is
/// set separately by the form handler and remains device-local.
pub(crate) fn persist_language_setting(app: &App, language: &str) -> Result<(), String> {
    let mut stored: serde_json::Map<String, Value> = match app
        .store
        .server_settings_json()
        .map_err(|error| error.to_string())?
    {
        Some(text) => serde_json::from_str::<Value>(&text)
            .map_err(|error| error.to_string())?
            .as_object()
            .cloned()
            .unwrap_or_default(),
        None => serde_json::Map::new(),
    };
    stored.insert("language".to_string(), Value::String(language.to_string()));
    let text = serde_json::to_string(&Value::Object(stored)).map_err(|error| error.to_string())?;
    app.store
        .set_server_settings_json(&text)
        .map_err(|error| error.to_string())
}

/// Catalog locale for a web request: cookie setting, then stored server
/// setting, then `Accept-Language` negotiation, then English
/// (`crate::i18n::resolve_request`).
pub(crate) fn locale_for_request(app: &App, headers: &HeaderMap) -> &'static str {
    let stored = stored_language_setting(app);
    let setting = language_setting_from_headers(headers).or(stored);
    let accept_language = headers
        .get(header::ACCEPT_LANGUAGE)
        .and_then(|value| value.to_str().ok());
    crate::i18n::resolve_request(setting.as_deref(), accept_language)
}

const PREF_COOKIE_MAX_AGE: u64 = 31_536_000;

/// Reads one cookie value from request headers.
pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(value) = value.to_str() else {
            continue;
        };
        for pair in value.split(';') {
            if let Some((key, val)) = pair.trim().split_once('=') {
                if key.trim() == name {
                    return Some(val.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// Effective transcript timestamp format for a request.
pub(crate) fn timestamp_format_from_headers(headers: &HeaderMap) -> &'static str {
    match cookie_value(headers, TIMESTAMP_COOKIE).as_deref() {
        Some("12-hour") => "12-hour",
        Some("24-hour") => "24-hour",
        _ => "locale",
    }
}

fn pref_set_cookie(name: &str, value: &str, secure: bool) -> HeaderValue {
    let mut cookie = format!("{name}={value}; Path=/; Max-Age={PREF_COOKIE_MAX_AGE}; SameSite=Lax");
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie).expect("preference cookie contains only safe ASCII")
}

fn request_secure(uri: &Uri, headers: &HeaderMap) -> bool {
    uri.scheme_str() == Some("https")
        || headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .next()
                    .is_some_and(|proto| proto.trim() == "https")
            })
}

fn theme_set_cookie(mode: ThemeMode, secure: bool) -> HeaderValue {
    let mut cookie = format!(
        "{THEME_COOKIE}={}; Path=/; Max-Age={THEME_COOKIE_MAX_AGE}; SameSite=Lax",
        mode.as_str()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie).expect("Theme cookie contains only fixed ASCII")
}

/// Lowercase token safe for CSS class / `data-status` values (mirrors the
/// helper in `web.rs`).
fn token(value: &str) -> String {
    let mut out = String::new();
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "unknown".to_string()
    } else {
        out
    }
}

fn principal(req: &Request) -> Option<Principal> {
    req.extensions().get::<Principal>().copied()
}

fn can_manage_access(app: &App, principal: Option<Principal>) -> bool {
    app.auth.requires_token() && principal.is_some_and(Principal::administers)
}

// ---------------------------------------------------------------------------
// Navigation model (upstream sidebar groups, labels, and order)
// ---------------------------------------------------------------------------

struct NavItem {
    path: &'static str,
    label: &'static str,
    supported: bool,
}

const fn nav(path: &'static str, label: &'static str) -> NavItem {
    NavItem {
        path,
        label,
        supported: true,
    }
}

const fn pending(path: &'static str, label: &'static str) -> NavItem {
    NavItem {
        path,
        label,
        supported: false,
    }
}

/// Upstream `settingsNavGroups`: heading, heading-hidden flag, paths.
/// Supported items link to real pages; pending items link to their route,
/// which renders a "not yet available" notice and no controls.
/// `label` fields hold i18n message ids (see `crate::i18n`), not display
/// text; the English catalog values reproduce the upstream labels.
const NAV_GROUPS: &[(&str, bool, &[NavItem])] = &[
    (
        "nav_preferences",
        true,
        &[
            nav("/settings/general", "settings_general"),
            nav("/settings/appearance", "settings_appearance"),
            nav("/settings/chat", "settings_chat"),
            nav("/settings/diffs", "settings_diffs"),
            nav("/settings/keybindings", "settings_keybindings"),
            nav("/settings/voice", "settings_voice"),
            pending("/settings/snap-shot", "settings_snapshots"),
        ],
    ),
    (
        "nav_agents",
        false,
        &[
            nav("/settings/providers", "settings_providers"),
            nav("/settings/tools", "settings_tools"),
            nav("/settings/threads", "settings_threads"),
            nav("/settings/browser", "settings_browser"),
            nav("/settings/devices", "settings_devices"),
            nav("/settings/scheduled-tasks", "settings_scheduled_tasks"),
        ],
    ),
    (
        "nav_code",
        false,
        &[
            nav("/settings/projects", "settings_projects"),
            nav("/settings/source-control", "settings_source_control"),
            nav("/settings/worktrees", "settings_worktrees"),
        ],
    ),
    (
        "nav_connections",
        false,
        &[
            nav("/settings/connections", "settings_environments"),
            nav("/settings/access", "settings_sharing_access"),
            nav("/settings/secrets", "settings_secrets"),
        ],
    ),
    (
        "nav_more",
        true,
        &[
            nav("/settings/maintenance", "settings_maintenance"),
            nav("/settings/labs", "settings_labs"),
            nav("/settings/about", "settings_about"),
            nav("/settings/archived", "settings_archive"),
        ],
    ),
];

/// Section label message id for a `/settings/…` path, including detail
/// pages that have no navigation entry of their own (upstream breadcrumb
/// labels). Ids resolve through `crate::i18n::t` at render time.
fn section_label(path: &str) -> Option<&'static str> {
    match path {
        "/settings/general" => Some("settings_general"),
        "/settings/appearance" => Some("settings_appearance"),
        "/settings/chat" => Some("settings_chat"),
        "/settings/diffs" => Some("settings_diffs"),
        "/settings/keybindings" => Some("settings_keybindings"),
        "/settings/voice" => Some("settings_voice"),
        "/settings/snap-shot" => Some("settings_snapshots"),
        "/settings/providers" => Some("settings_providers"),
        "/settings/tools" => Some("settings_tools"),
        "/settings/threads" => Some("settings_threads"),
        "/settings/browser" => Some("settings_browser"),
        "/settings/devices" => Some("settings_devices"),
        "/settings/scheduled-tasks" => Some("settings_scheduled_tasks"),
        "/settings/projects" => Some("settings_projects"),
        "/settings/source-control" => Some("settings_source_control"),
        "/settings/worktrees" => Some("settings_worktrees"),
        "/settings/connections" => Some("settings_environments"),
        "/settings/access" => Some("settings_sharing_access"),
        "/settings/secrets" => Some("settings_secrets"),
        "/settings/maintenance" => Some("settings_maintenance"),
        "/settings/diagnostics" => Some("settings_diagnostics"),
        "/settings/labs" | "/settings/beta" => Some("settings_labs"),
        "/settings/about" => Some("settings_about"),
        "/settings/archived" => Some("settings_archive"),
        "/settings/open-source-licenses" => Some("settings_licenses"),
        _ => None,
    }
}

/// Navigation entry highlighted for detail pages (upstream parents).
fn active_nav_path(path: &str) -> &str {
    match path {
        "/settings/diagnostics" => "/settings/maintenance",
        "/settings/open-source-licenses" => "/settings/about",
        other => other,
    }
}

const SUPPORTED_PATHS: &[&str] = &[
    "/settings/appearance",
    "/settings/providers",
    "/settings/threads",
    "/settings/archived",
    "/settings/access",
    "/settings/about",
    "/settings/maintenance",
    "/settings/diagnostics",
    "/settings/labs",
    "/settings/scheduled-tasks",
    "/settings/projects",
    "/settings/source-control",
    "/settings/worktrees",
    "/settings/connections",
    "/settings/keybindings",
    "/settings/general",
    "/settings/chat",
    "/settings/diffs",
    "/settings/tools",
    "/settings/browser",
    "/settings/secrets",
    "/settings/devices",
    "/settings/open-source-licenses",
    "/settings/voice",
];

// ---------------------------------------------------------------------------
// Page shell
// ---------------------------------------------------------------------------

/// Localized message lookup for this module's renderers.
pub(crate) fn tr(locale: &str, id: &str) -> String {
    crate::i18n::t(locale, id)
}

/// Curated cross-page search rows (href, title, extra terms): the
/// section entries come from `NAV_GROUPS`; these rows let the settings
/// search find a control on another page (upstream's searchable
/// settings registry, reduced to the rows this shell renders).
const SETTINGS_SEARCH_ROWS: &[(&str, &str, &str)] = &[
    ("/settings/appearance", "Contrast", "colors borders"),
    ("/settings/appearance", "Glass opacity", "solid menus dialogs composer"),
    ("/settings/appearance", "Chat width", "messages grow wide full"),
    ("/settings/appearance", "HTML preview width", "previews chat wider"),
    ("/settings/appearance", "Effort display", "reasoning bars word"),
    ("/settings/appearance", "Math rendering", "latex tex equations"),
    ("/settings/appearance", "Panel animation duration", "fast panels open close"),
    ("/settings/appearance", "Environment identification", "artwork pill version sidebar"),
    ("/settings/appearance", "Composer context", "branch worktree controls"),
    ("/settings/appearance", "Thread details", "card shows items"),
    ("/settings/appearance", "Interface font", "font size family"),
    ("/settings/appearance", "Prompt font", "composer font size family"),
    ("/settings/appearance", "Code font", "code blocks diffs font"),
    ("/settings/appearance", "Terminal font", "terminal font size"),
    ("/settings/appearance", "Font smoothing", "grayscale text thinning"),
    ("/settings/threads", "Add project base directory", "folder browser starts"),
    ("/settings/threads", "Clone into host folders", "ghq github owner repo"),
    ("/settings/threads", "Model", "default model new threads"),
    ("/settings/threads", "Fallback model", "usage provider out"),
    ("/settings/threads", "Default permissions", "supervised full access"),
    ("/settings/threads", "Workspace", "current checkout new worktree"),
    ("/settings/threads", "Add a preset", "snooze presets remind later"),
    ("/settings/threads", "Limited threads", "usage limits resume snooze"),
    ("/settings/threads", "Auto-settle merged threads", "settle merge pull request"),
    ("/settings/threads", "Text generation model", "titles generated text"),
    ("/settings/threads", "Thread title instructions", "titles prompt"),
    ("/settings/threads", "Response streaming", "paragraph turn"),
    ("/settings/browser", "Agent browser access", "agents shared browser"),
    ("/settings/browser", "Search engine", "address bar duckduckgo google"),
    ("/settings/browser", "Custom search URL", "template percent s"),
    ("/settings/browser", "Headless browser capture", "chromium binary capture"),
    ("/settings/appearance", "Color scheme", "theme system light dark"),
    ("/settings/appearance", "Themes", "theme library built-in cards grove ocean ember iris"),
    ("/settings/appearance", "Create theme", "new custom theme colors background accent css"),
    ("/settings/appearance", "Add theme", "import theme file json vscode open vsx community"),
    ("/settings/appearance", "Sidebar thread rows", "sidebar cards layout customize row height"),
];

/// Cross-page settings search index as JSON (sections + curated rows),
/// embedded in the shell for `workbench-settings.js`.
fn settings_search_index(locale: &str) -> String {
    let mut entries: Vec<Value> = Vec::new();
    for (_heading, _hidden, items) in NAV_GROUPS {
        for item in items.iter().filter(|item| item.supported) {
            let label = tr(locale, item.label);
            entries.push(json!({
                "href": item.path,
                "section": label,
                "title": label,
                "terms": "",
            }));
        }
    }
    for (href, title, terms) in SETTINGS_SEARCH_ROWS {
        let section = section_label(href).map(|id| tr(locale, id)).unwrap_or_default();
        entries.push(json!({
            "href": href,
            "section": section,
            "title": title,
            "terms": terms,
        }));
    }
    serde_json::Value::Array(entries).to_string().replace("</", "<\\/")
}

fn settings_nav(locale: &str, active_path: &str) -> String {
    let mut out = format!(
        r#"<nav class="settings-nav" aria-label="{}">"#,
        esc(&tr(locale, "settings_sections"))
    );
    for (index, (heading, heading_hidden, items)) in NAV_GROUPS.iter().enumerate() {
        let heading_id = format!("settings-nav-group-{index}");
        write!(
            out,
            "<div class=\"settings-nav-group\"{}>",
            if *heading_hidden {
                " data-heading-hidden=\"true\""
            } else {
                ""
            }
        )
        .unwrap();
        write!(
            out,
            "<h3 class=\"settings-nav-heading\" id=\"{heading_id}\">{}</h3>",
            esc(&tr(locale, heading))
        )
        .unwrap();
        write!(
            out,
            "<div role=\"group\" aria-labelledby=\"{heading_id}\"><ul>"
        )
        .unwrap();
        for item in items.iter() {
            let is_active = item.path == active_path;
            let class = match (is_active, item.supported) {
                (true, true) => "settings-nav-item is-active",
                (true, false) => "settings-nav-item is-active is-pending",
                (false, true) => "settings-nav-item",
                (false, false) => "settings-nav-item is-pending",
            };
            write!(out, "<li><a class=\"{class}\" href=\"{}\"", item.path).unwrap();
            if is_active {
                out.push_str(" aria-current=\"page\"");
            }
            let item_label = tr(locale, item.label);
            if !item.supported {
                write!(
                    out,
                    " aria-label=\"{} (not yet available)\"",
                    esc(&item_label)
                )
                .unwrap();
            } else {
                write!(out, " aria-label=\"{}\"", esc(&item_label)).unwrap();
            }
            let icon = match item.path {
                "/settings/general" => "sliders",
                "/settings/appearance" => "palette",
                "/settings/chat" | "/settings/threads" => "chat",
                "/settings/diffs" => "changes",
                "/settings/keybindings" => "keyboard",
                "/settings/voice" => "mic",
                "/settings/snap-shot" => "capture",
                "/settings/providers" | "/settings/tools" => "provider",
                "/settings/browser" => "globe",
                "/settings/devices" => "device",
                "/settings/scheduled-tasks" => "clock",
                "/settings/projects" => "panel",
                "/settings/source-control" | "/settings/worktrees" => "git",
                "/settings/connections" => "drive",
                "/settings/access" | "/settings/secrets" => "lock",
                "/settings/maintenance" => "wrench",
                "/settings/labs" => "lab",
                "/settings/archived" => "archive",
                _ => "issue",
            };
            write!(
                out,
                " data-settings-section=\"{}\">{}<span>{}</span></a></li>",
                item.path,
                crate::web::symbol(icon),
                esc(&item_label)
            )
            .unwrap();
        }
        out.push_str("</ul></div></div>");
    }
    out.push_str("</nav>");
    out
}

pub(crate) fn render_shell(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    active_path: &str,
    label_id: &str,
    content: &str,
) -> String {
    render_shell_with_dialog(app, theme, locale, active_path, label_id, content, None)
}

fn render_shell_with_dialog(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    active_path: &str,
    label_id: &str,
    content: &str,
    dialog: Option<&str>,
) -> String {
    let nav = settings_nav(locale, active_nav_path(active_path));
    let label = tr(locale, label_id);
    let settings_word = tr(locale, "settings");
    let close_label = esc(&tr(locale, "local.close_settings"));
    let search_label = esc(&tr(locale, "search"));
    let wide_content = matches!(active_path, "/settings/diagnostics" | "/settings/maintenance");
    let body_class = if wide_content { "settings-overlay settings-overlay-wide" } else { "settings-overlay" };
    let backdrop = r#"<iframe class="settings-backdrop" title="" src="/?inspector=false" tabindex="-1" aria-hidden="true" sandbox="allow-same-origin" loading="lazy"></iframe>"#;
    let close = format!(
        r#"<a class="icon-control" href="/" aria-label="{close_label}" title="{close_label}">{}</a>"#,
        crate::web::symbol("close")
    );
    let search = format!(
        r#"<label class="settings-search">{}<input type="search" aria-label="{search_label}" placeholder="{search_label}" autocomplete="off"><kbd aria-hidden="true">/</kbd></label>"#,
        crate::web::symbol("search")
    );
    // Scope controls (upstream's settings scope): this server hosts one
    // environment; the project scope narrows the Threads page today and
    // is carried across pages by the settings script.
    let project_options = app
        .store
        .projects()
        .map(|projects| {
            projects
                .iter()
                .map(|project| {
                    let name = if project.name.trim().is_empty() {
                        project.path.clone()
                    } else {
                        project.name.clone()
                    };
                    format!(
                        "<option value=\"{}\">{}</option>",
                        project.id,
                        esc(&name)
                    )
                })
                .collect::<String>()
        })
        .unwrap_or_default();
    let scope_form = format!(
        r#"<form class="settings-scope" method="get" action="{active_path}">
<label>Environment <select name="environment" aria-label="Environment scope"><option value="local" selected>Local (this server)</option></select></label>
<label>Project <select name="project" aria-label="Project scope"><option value="">All projects</option>{project_options}</select></label>
<button class="btn" type="submit">Scope</button></form>"#
    );
    let search_index = format!(
        r#"<script type="application/json" id="settings-search-index">{}</script>"#,
        settings_search_index(locale)
    );
    let sign_out = if app.auth.requires_token() {
        format!(
            r#"<div class="settings-sidebar-footer"><form method="post" action="/logout"><button class="btn" type="submit">{}</button></form></div>"#,
            esc(&tr(locale, "sign_out"))
        )
    } else {
        String::new()
    };
    format!(
        r##"<!doctype html>
<html lang="{lang}" data-appearance-mode="{mode}">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>{label} · {settings} · T3 Code</title><link rel="stylesheet" href="/workbench.css">{appearance_script}</head>
<body class="{body_class}"><a class="skip-link" href="#settings-content">{skip}</a>
{backdrop}
<div class="settings-shell"{inert}>
<aside class="settings-sidebar">{search}{nav}{sign_out}</aside>
<main class="settings-main" id="settings-content"><header class="settings-header">
<nav class="settings-breadcrumb" aria-label="Settings breadcrumb"><ol><li>{settings}</li><li aria-hidden="true">/</li><li aria-current="page">{label}</li></ol></nav>
{scope_form}
{close}
</header><div class="settings-content">
{content}
</div></main>
</div>
{dialog}
{search_index}<script src="/workbench-settings.js" defer></script><script src="/workbench-palette.js" defer></script><script src="/workbench-notifications.js" defer></script><script src="/workbench-nav.js" defer></script>
<div class="workbench-toasts" data-workbench-toasts aria-live="polite"></div>
</body></html>"##,
        lang = esc(locale),
        mode = theme.as_str(),
        label = esc(&label),
        settings = esc(&settings_word),
        skip = esc(&tr(locale, "local.skip_to_settings_content")),
        nav = nav,
        sign_out = sign_out,
        content = content,
        inert = if dialog.is_some() { " inert" } else { "" },
        dialog = dialog.unwrap_or_default(),
        appearance_script = crate::web::APPEARANCE_SCRIPT,
        scope_form = scope_form,
        search_index = search_index,
    )
}

fn settings_section(id: &str, title: &str, grouped: bool, body: &str) -> String {
    let heading_id = format!("{id}-heading");
    let inner = if grouped {
        format!("<div class=\"settings-group\">{body}</div>")
    } else {
        body.to_string()
    };
    format!(
        "<section class=\"settings-section\" aria-labelledby=\"{heading_id}\">\
         <h2 class=\"settings-section-title\" id=\"{heading_id}\">{title}</h2>{inner}</section>"
    )
}

fn settings_row(title: &str, description: Option<&str>, control: Option<&str>) -> String {
    let description = description.map_or_else(String::new, |text| {
        format!("<p class=\"settings-row-description\">{text}</p>")
    });
    let control = control.map_or_else(String::new, |html| {
        format!("<div class=\"settings-row-control\">{html}</div>")
    });
    format!(
        "<div class=\"settings-row\"><div class=\"settings-row-text\">\
         <h3 class=\"settings-row-title\">{title}</h3>{description}</div>{control}</div>"
    )
}

fn status_pill(status: &str) -> String {
    let label = if status.trim().is_empty() {
        "Unknown"
    } else {
        status.trim()
    };
    format!(
        "<span class=\"pill\" data-status=\"{}\">{}</span>",
        esc(&token(label)),
        esc(label)
    )
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

async fn settings_root() -> Redirect {
    Redirect::to("/settings/appearance")
}

fn preview_pane(mode: ThemeMode) -> String {
    format!(
        "<span class=\"appearance-preview-pane\" data-preview-mode=\"{}\">\
         <span class=\"appearance-preview-sidebar\" aria-hidden=\"true\"></span>\
         <span class=\"appearance-preview-main\" aria-hidden=\"true\">\
         <span class=\"appearance-preview-line\"></span>\
         <span class=\"appearance-preview-line\"></span></span>\
         <span class=\"appearance-preview-inspector\" aria-hidden=\"true\">\
         <span class=\"appearance-preview-line\"></span></span>\
         <span class=\"appearance-preview-composer\" aria-hidden=\"true\"></span></span>",
        mode.as_str()
    )
}

fn appearance_tiles(locale: &str, current: ThemeMode) -> String {
    let mut out = String::from(
        "<div class=\"appearance-modes\" role=\"group\" aria-label=\"Appearance mode\">",
    );
    for mode in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
        let is_active = mode == current;
        let preview = match mode {
            ThemeMode::System => format!(
                "<span class=\"appearance-preview\" aria-hidden=\"true\">{}{}</span>",
                preview_pane(ThemeMode::Light),
                preview_pane(ThemeMode::Dark)
            ),
            other => format!(
                "<span class=\"appearance-preview\" aria-hidden=\"true\">{}</span>",
                preview_pane(other)
            ),
        };
        write!(
            out,
            "<form class=\"appearance-mode-form\" method=\"post\" action=\"/settings/appearance\">\
             <input type=\"hidden\" name=\"theme\" value=\"{}\">\
             <button type=\"submit\" class=\"appearance-mode-tile{}\" aria-pressed=\"{}\" \
             aria-label=\"{}\">{preview}<span class=\"appearance-mode-label\">{}</span></button></form>",
            mode.as_str(),
            if is_active { " is-active" } else { "" },
            is_active,
            esc(&tr(
                locale,
                match mode {
                    ThemeMode::System => "follow_system_appearance",
                    ThemeMode::Light => "use_light_mode",
                    ThemeMode::Dark => "use_dark_mode",
                },
            )),
            esc(&tr(
                locale,
                match mode {
                    ThemeMode::System => "system",
                    ThemeMode::Light => "light",
                    ThemeMode::Dark => "dark",
                },
            )),
        )
        .unwrap();
    }
    out.push_str("</div>");
    out
}

/// One theme-card orb: a submit button carrying the mode's gradient
/// swatch (upstream's per-mode preview circles). Clicking it makes
/// this theme the light (or dark) half.
fn theme_orb(
    theme_id: &str,
    label: &str,
    mode: &str,
    colors: &ThemeColors,
    active: bool,
) -> String {
    let mode_label = if mode == "dark" { "dark" } else { "light" };
    let badge = if active {
        format!(
            "<span class=\"theme-orb-badge\" aria-hidden=\"true\">{}</span>",
            if mode == "dark" { "\u{263e}" } else { "\u{2600}" }
        )
    } else {
        String::new()
    };
    format!(
        "<form class=\"theme-orb-form\" method=\"post\" action=\"/settings/appearance\">\
         <input type=\"hidden\" name=\"appearance_row\" value=\"theme-half\">\
         <input type=\"hidden\" name=\"theme_id\" value=\"{}\">\
         <input type=\"hidden\" name=\"theme_half\" value=\"{mode}\">\
         <button type=\"submit\" class=\"theme-orb{}\" aria-pressed=\"{}\" \
         aria-label=\"Use {} {mode_label} mode\" title=\"Use {} for {mode_label} mode only\">\
         {}{badge}</button></form>",
        esc(theme_id),
        if active { " is-active" } else { "" },
        active,
        esc(label),
        esc(label),
        theme_swatch_svg(theme_id, colors, mode),
    )
}

fn theme_card_action(row: &str, theme_id: &str, glyph: &str, label: &str, danger: bool) -> String {
    format!(
        "<form class=\"theme-card-action\" method=\"post\" action=\"/settings/appearance\">\
         <input type=\"hidden\" name=\"appearance_row\" value=\"{row}\">\
         <input type=\"hidden\" name=\"theme_id\" value=\"{}\">\
         <button type=\"submit\" class=\"theme-action-btn{}\" aria-label=\"{}\" title=\"{}\">{glyph}</button></form>",
        esc(theme_id),
        if danger { " is-danger" } else { "" },
        esc(label),
        esc(label),
    )
}

/// One Themes-library card (upstream `ThemeLibrary`): light/dark
/// gradient orbs over the label and its actions (duplicate for every
/// theme; edit/export/remove additionally for custom themes).
fn theme_card(
    theme_id: &str,
    label: &str,
    previews: &[(&str, &ThemeColors)],
    halves: &(String, String),
    custom: bool,
) -> String {
    let orbs: String = previews
        .iter()
        .map(|(mode, colors)| {
            let active = (*mode == "light" && halves.0 == theme_id)
                || (*mode == "dark" && halves.1 == theme_id);
            theme_orb(theme_id, label, mode, colors, active)
        })
        .collect();
    let icon = |paths: &str| {
        format!(
            "<svg viewBox=\"0 0 24 24\" width=\"14\" height=\"14\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"1.8\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\">{paths}</svg>"
        )
    };
    let mut actions = theme_card_action(
        "theme-duplicate",
        theme_id,
        &icon("<rect x=\"9\" y=\"9\" width=\"12\" height=\"12\" rx=\"2\"/><path d=\"M5 15V5a2 2 0 0 1 2-2h10\"/>"),
        "Duplicate theme",
        false,
    );
    if custom {
        actions.push_str(&format!(
            "<a class=\"theme-action-btn\" href=\"/settings/appearance?edit={}\" aria-label=\"Edit theme\" title=\"Edit theme\">{}</a>",
            esc(theme_id),
            icon("<path d=\"M12 20h9\"/><path d=\"M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4Z\"/>")
        ));
    }
    actions.push_str(&format!(
        "<a class=\"theme-action-btn\" href=\"/settings/appearance/theme-export?id={}\" aria-label=\"Export theme file\" title=\"Export theme file\" download>{}</a>",
        esc(theme_id),
        icon("<path d=\"M12 3v12m0 0 4-4m-4 4-4-4\"/><path d=\"M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2\"/>")
    ));
    if custom {
        actions.push_str(&theme_card_action(
            "theme-remove",
            theme_id,
            &icon("<path d=\"M3 6h18\"/><path d=\"M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2\"/><path d=\"M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6\"/>"),
            "Remove theme",
            true,
        ));
    }
    format!(
        "<div class=\"theme-card\" data-theme-library-card data-theme-id=\"{}\">\
         <div class=\"theme-card-orbs\">{orbs}</div>\
         <div class=\"theme-card-foot\"><span class=\"theme-card-label\">{}</span>{actions}</div></div>",
        esc(theme_id),
        esc(label),
    )
}

fn theme_text_field(
    name: &str,
    label: &str,
    value: &str,
    placeholder: &str,
    required: bool,
) -> String {
    format!(
        "<label class=\"theme-field\"><span>{}</span>\
         <input name=\"{name}\" value=\"{}\" placeholder=\"{}\"{}></label>",
        esc(label),
        esc(value),
        esc(placeholder),
        if required { " required" } else { "" },
    )
}

/// The custom-theme color fields shared by the create and edit forms
/// (upstream's editor: two colors by default, the rest under
/// Advanced). Values come from `colors` when editing.
fn theme_color_fields(colors: Option<&ThemeColors>) -> String {
    let get = |pick: &dyn Fn(&ThemeColors) -> &Option<String>| -> String {
        colors
            .and_then(|palette| pick(palette).as_deref())
            .unwrap_or_default()
            .to_string()
    };
    let canvas = colors.map(|palette| palette.canvas.clone()).unwrap_or_default();
    let accent = colors.map(|palette| palette.accent.clone()).unwrap_or_default();
    format!(
        "{}{}{}{}{}{}{}{}{}{}",
        theme_text_field("theme_background", "Background", &canvas, "#fcfcfc", true),
        theme_text_field("theme_accent", "Accent color", &accent, "#1b4ed8", true),
        theme_text_field("theme_foreground", "Foreground", &get(&|p| &p.foreground), "Derived", false),
        theme_text_field("theme_sidebar", "Sidebar", &get(&|p| &p.sidebar), "Derived", false),
        theme_text_field("theme_surface", "Surface", &get(&|p| &p.surface), "Derived", false),
        theme_text_field("theme_accent_surface", "Accent surface", &get(&|p| &p.accent_surface), "Derived", false),
        theme_text_field("theme_message_surface", "Message surface", &get(&|p| &p.message_surface), "Derived", false),
        theme_text_field("theme_message_action", "Message action", &get(&|p| &p.message_action), "Derived", false),
        theme_text_field("theme_border", "Border", &get(&|p| &p.border), "Derived", false),
        theme_text_field("theme_code_background", "Code background", &get(&|p| &p.code_background), "Derived", false),
    )
}

fn appearance_options(current: &str) -> String {
    ["light", "dark"]
        .iter()
        .map(|value| {
            let selected = if *value == current { " selected" } else { "" };
            let label = if *value == "dark" { "Dark" } else { "Light" };
            format!("<option value=\"{value}\"{selected}>{label}</option>")
        })
        .collect()
}

/// The Themes section: library cards plus the create/add/edit forms
/// (upstream's Create-theme popover and Add-theme dialog rendered as
/// inline collapsible sections of this shell).
fn themes_section(headers: &HeaderMap, edit_id: Option<&str>) -> String {
    let customs = custom_themes_from_headers(headers);
    let halves = theme_halves_from_headers(headers);
    let mut cards = String::new();
    for theme in built_in_themes() {
        cards.push_str(&theme_card(
            theme.id,
            theme.label,
            &[("light", &theme.light), ("dark", &theme.dark)],
            &halves,
            false,
        ));
    }
    for theme in &customs {
        let mut previews: Vec<(&str, &ThemeColors)> = Vec::new();
        if let Some(colors) = theme.colors_for("light") {
            previews.push(("light", colors));
        }
        if let Some(colors) = theme.colors_for("dark") {
            previews.push(("dark", colors));
        }
        cards.push_str(&theme_card(&theme.id, &theme.label, &previews, &halves, true));
    }
    let editing = edit_id.and_then(|id| customs.iter().find(|theme| theme.id == id));
    let edit_form = editing.map_or_else(String::new, |theme| {
        format!(
            "<details class=\"theme-editor\" id=\"theme-edit\" open>\
             <summary>Edit theme</summary>\
             <form class=\"theme-editor-form\" method=\"post\" action=\"/settings/appearance\" enctype=\"application/x-www-form-urlencoded\">\
             <input type=\"hidden\" name=\"appearance_row\" value=\"theme-update\">\
             <input type=\"hidden\" name=\"theme_edit_id\" value=\"{}\">\
             {}<label class=\"theme-field\"><span>Appearance</span><select name=\"theme_appearance\">{}</select></label>\
             {}<label class=\"theme-field theme-css-field\"><span>Custom CSS</span>\
             <textarea name=\"theme_css\" rows=\"3\" placeholder=\":root {{ /* custom theme CSS */ }}\">{}</textarea></label>\
             <div class=\"theme-editor-actions\"><button class=\"btn btn-primary\" type=\"submit\">Update theme</button></div>\
             </form></details>",
            esc(&theme.id),
            theme_text_field("theme_name", "Theme name", &theme.label, "e.g. Rosewood", true),
            appearance_options(&theme.appearance),
            theme_color_fields(Some(&theme.colors)),
            esc(theme.css.as_deref().unwrap_or_default()),
        )
    });
    format!(
        concat!(
            "<section class=\"settings-section themes-section\" aria-labelledby=\"themes-heading\">",
            "<div class=\"themes-head\"><h2 class=\"settings-section-title\" id=\"themes-heading\">{}</h2>",
            "<div class=\"themes-head-actions\">",
            "<a class=\"btn\" href=\"#theme-create\">Create theme</a>",
            "<a class=\"btn\" href=\"#theme-add\">Add theme</a>",
            "</div></div>",
            "<div class=\"theme-grid\">{cards}</div>",
            "<details class=\"theme-editor\" id=\"theme-create\">\
             <summary>Create theme</summary>",
            "<form class=\"theme-editor-form\" method=\"post\" action=\"/settings/appearance\">",
            "<input type=\"hidden\" name=\"appearance_row\" value=\"theme-create\">",
            "{name_field}",
            "<label class=\"theme-field\"><span>Appearance</span><select name=\"theme_appearance\">{appearance}</select></label>",
            "<p class=\"theme-field-hint\">Two colors, rest derived</p>",
            "{color_fields}",
            "<label class=\"theme-field theme-css-field\"><span>Custom CSS</span>",
            "<textarea name=\"theme_css\" rows=\"3\"></textarea></label>",
            "<div class=\"theme-editor-actions\"><button class=\"btn\" type=\"reset\">Cancel</button>",
            "<button class=\"btn btn-primary\" type=\"submit\">Create theme</button></div>",
            "</form></details>",
            "{edit_form}",
            "<details class=\"theme-editor\" id=\"theme-add\">\
             <summary>Add a theme</summary>",
            "<section aria-labelledby=\"theme-search-heading\">",
            "<h4 id=\"theme-search-heading\">Search community themes</h4>",
            "<p class=\"theme-field-hint\">Find open-source themes from Open VSX.</p>",
            "<div class=\"theme-vsx-search\"><input id=\"theme-vsx-query\" type=\"search\" placeholder=\"Search themes...\" aria-label=\"Search themes\">",
            "<button class=\"btn\" type=\"button\" id=\"theme-vsx-button\">Search</button></div>",
            "<p class=\"theme-vsx-popular\">Popular ",
            "<button class=\"btn theme-chip\" type=\"button\" data-theme-query=\"Dracula\">Dracula</button>",
            "<button class=\"btn theme-chip\" type=\"button\" data-theme-query=\"Catppuccin\">Catppuccin</button>",
            "<button class=\"btn theme-chip\" type=\"button\" data-theme-query=\"Nord\">Nord</button>",
            "<button class=\"btn theme-chip\" type=\"button\" data-theme-query=\"Tokyo Night\">Tokyo Night</button></p>",
            "<div id=\"theme-vsx-results\" aria-live=\"polite\"></div>",
            "</section>",
            "<p class=\"theme-import-divider\">OR IMPORT A FILE</p>",
            "<form class=\"theme-editor-form\" method=\"post\" action=\"/settings/appearance\">",
            "<input type=\"hidden\" name=\"appearance_row\" value=\"theme-import\">",
            "<label class=\"theme-field\"><span>Theme file</span>",
            "<span class=\"theme-file-hint\">Drop T3 Code or VS Code .json files</span>",
            "<input type=\"file\" id=\"theme-file-input\" accept=\".json,application/json\" aria-label=\"Theme file\">",
            "</label><p class=\"form-hint\" id=\"theme-import-note\" role=\"status\"></p>",
            "<label class=\"theme-field theme-css-field\"><span>Theme JSON</span>",
            "<textarea name=\"theme_json\" id=\"theme-json\" rows=\"8\" placeholder=\"{{&#10;  &quot;version&quot;: 1,&#10;  &quot;name&quot;: &quot;Rosewood&quot;,&#10;  &quot;appearance&quot;: &quot;light&quot;,&#10;  &quot;colors&quot;: {{ ... }}&#10;}}\"></textarea></label>",
            "<div class=\"theme-editor-actions\"><button class=\"btn\" type=\"reset\">Cancel</button>",
            "<button class=\"btn btn-primary\" type=\"submit\">Add theme</button></div>",
            "</form></details></section>",
        ),
        "Themes",
        cards = cards,
        edit_form = edit_form,
        name_field = theme_text_field("theme_name", "Theme name", "", "e.g. Rosewood", true),
        appearance = appearance_options("light"),
        color_fields = theme_color_fields(None),
    )
}

/// One sidebar-customize control row for a catalog token: line
/// select, form select (where upstream offers one) and position.
fn sidebar_token_controls(
    layout: &SidebarRowLayout,
    token_id: &str,
    label: &str,
    default_form: Option<&str>,
) -> String {
    let mut placed: Option<(&str, &SidebarToken)> = None;
    for (line, tokens) in &layout.lines {
        if let Some(token) = tokens.iter().find(|token| token.id == token_id) {
            placed = Some((line, token));
            break;
        }
    }
    let (line, token) = placed.unwrap_or(("hidden", &SidebarToken { id: "spacer", form: None }));
    let position = layout
        .line(line)
        .iter()
        .position(|candidate| candidate.id == token_id)
        .map(|index| index + 1)
        .unwrap_or(0);
    let snake = {
        let mut out = String::new();
        for ch in token_id.chars() {
            if ch.is_ascii_uppercase() {
                out.push('_');
                out.push(ch.to_ascii_lowercase());
            } else {
                out.push(ch);
            }
        }
        out
    };
    let line_options: String = SIDEBAR_LINE_IDS
        .iter()
        .map(|candidate| {
            let selected = if *candidate == line { " selected" } else { "" };
            let label = match *candidate {
                "top" => "Top",
                "middle" => "Middle",
                "bottom" => "Bottom",
                _ => "Hidden",
            };
            format!("<option value=\"{candidate}\"{selected}>{label}</option>")
        })
        .collect();
    let form_select = match token_id {
        "environment" | "branch" => {
            let current = token.form.unwrap_or("wide");
            let opts = ["wide", "compact"]
                .iter()
                .map(|value| {
                    let selected = if *value == current { " selected" } else { "" };
                    let label = if *value == "compact" { "Icon only" } else { "Icon and name" };
                    format!("<option value=\"{value}\"{selected}>{label}</option>")
                })
                .collect::<String>();
            format!("<select name=\"sbf_{snake}\" aria-label=\"Show {label} as\">{opts}</select>")
        }
        "title" => {
            let current = token.form.unwrap_or("truncate");
            let opts = [("truncate", "One line"), ("wrap", "Wrap to two lines")]
                .iter()
                .map(|(value, label)| {
                    let selected = if *value == current { " selected" } else { "" };
                    format!("<option value=\"{value}\"{selected}>{label}</option>")
                })
                .collect::<String>();
            format!("<select name=\"sbf_{snake}\" aria-label=\"Thread title:\">{opts}</select>")
        }
        _ => {
            let _ = default_form;
            String::new()
        }
    };
    format!(
        "<div class=\"sidebar-token-row\" data-sidebar-token=\"{token_id}\">\
         <span class=\"sidebar-token-label\">{}</span>\
         <select name=\"sbl_{snake}\" aria-label=\"{label} line\">{line_options}</select>{form_select}\
         <input type=\"number\" name=\"sbp_{snake}\" min=\"0\" max=\"24\" value=\"{position}\" aria-label=\"{label} position\">\
         </div>",
        esc(label),
    )
}

/// The Sidebar thread rows customize block (upstream's dialog:
/// preview + per-line layout + row height), rendered inline.
fn sidebar_customize_section(layout: &SidebarRowLayout) -> String {
    let token_rows: String = SIDEBAR_TOKENS
        .iter()
        .filter(|(id, _, _)| *id != "spacer")
        .map(|(id, label, default_form)| sidebar_token_controls(layout, id, label, *default_form))
        .collect();
    let spacer_rows: String = SIDEBAR_LINE_IDS
        .iter()
        .map(|line| {
            let count = layout.line(line).iter().filter(|token| token.id == "spacer").count();
            let label = match *line {
                "top" => "Top",
                "middle" => "Middle",
                "bottom" => "Bottom",
                _ => "Hidden",
            };
            let mut controls = format!(
                "<div class=\"sidebar-token-row\"><span class=\"sidebar-token-label\">{label} space</span>\
                 <span>{count}</span>"
            );
            for index in 0..count {
                controls.push_str(&format!(
                    "<form class=\"inline-form\" method=\"post\" action=\"/settings/appearance\">\
                     <input type=\"hidden\" name=\"appearance_row\" value=\"sidebar-remove-spacer\">\
                     <input type=\"hidden\" name=\"sidebar_line\" value=\"{line}\">\
                     <input type=\"hidden\" name=\"sidebar_index\" value=\"{index}\">\
                     <button class=\"btn\" type=\"submit\">Remove space</button></form>"
                ));
            }
            if count < 3 {
                controls.push_str(&format!(
                    "<form class=\"inline-form\" method=\"post\" action=\"/settings/appearance\">\
                     <input type=\"hidden\" name=\"appearance_row\" value=\"sidebar-add-spacer\">\
                     <input type=\"hidden\" name=\"sidebar_line\" value=\"{line}\">\
                     <button class=\"btn\" type=\"submit\">Spacer</button></form>"
                ));
            }
            controls.push_str("</div>");
            controls
        })
        .collect();
    let fit_checked = if layout.same_height { "" } else { " checked" };
    let same_checked = if layout.same_height { " checked" } else { "" };
    format!(
        concat!(
            "<div class=\"sidebar-customize\" id=\"sidebar-thread-rows\">",
            "<h4>Sidebar thread rows</h4>",
            "<p class=\"theme-field-hint\">Choose what each thread row shows, and where.</p>",
            "{preview}",
            "<p class=\"theme-field-hint\">Layout \u{b7} drag items to move them (use the line and position controls)</p>",
            "{spacer_rows}",
            "<form class=\"sidebar-layout-form\" method=\"post\" action=\"/settings/appearance\">",
            "<input type=\"hidden\" name=\"appearance_row\" value=\"sidebar-layout\">",
            "{token_rows}",
            "<p class=\"theme-field-hint\">A thread\'s status, such as Working or Done, shows in place of its time. With the time hidden, the status stays at the end of the top line.</p>",
            "<fieldset class=\"sidebar-height\"><legend>Row height</legend>",
            "<label><input type=\"radio\" name=\"sidebar_row_height\" value=\"fit\"{fit_checked}> Fit each thread</label>",
            "<label><input type=\"radio\" name=\"sidebar_row_height\" value=\"same\"{same_checked}> Same height</label>",
            "</fieldset>",
            "<div class=\"theme-editor-actions\">",
            "<button class=\"btn\" type=\"submit\" name=\"sidebar_reset\" value=\"1\">Reset</button>",
            "<button class=\"btn btn-primary\" type=\"submit\">Done</button></div>",
            "</form></div>",
        ),
        preview = crate::web::sidebar_preview_rows(layout),
        spacer_rows = spacer_rows,
        token_rows = token_rows,
        fit_checked = fit_checked,
        same_checked = same_checked,
    )
}

fn render_appearance(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    headers: &HeaderMap,
    error: Option<&str>,
    edit_theme: Option<&str>,
) -> String {
    let alert = error.map_or_else(String::new, |message| {
        format!("<p class=\"form-hint\" role=\"alert\">{}</p>", esc(message))
    });
    let body = format!("{alert}{}", appearance_tiles(locale, theme));
    let chat_width = chat_width_from_headers(headers);
    let glass_opacity = glass_opacity_from_headers(headers);
    // The legacy `compact` cookie reads as the narrowest upstream lane
    // for prefill purposes (stored cookies are rewritten on save).
    let chat_width_current = if chat_width == "compact" { "comfortable" } else { chat_width };
    let width_options = ["comfortable", "wide", "full"]
        .iter()
        .map(|value| {
            let selected = if *value == chat_width_current { " selected" } else { "" };
            let label = match *value {
                "wide" => "Wide",
                "full" => "Full",
                _ => "Comfortable (default)",
            };
            format!("<option value=\"{value}\"{selected}>{label}</option>")
        })
        .collect::<String>();
    let contrast = ranged_cookie(headers, APPEARANCE_CONTRAST_COOKIE, 50, 200, 100);
    let html_width = choice_cookie(
        headers,
        HTML_PREVIEW_WIDTH_COOKIE,
        &["chat", "wide", "full"],
        "chat",
    );
    let html_width_options = [("chat", "Match chat (default)"), ("wide", "Wide"), ("full", "Full")]
        .iter()
        .map(|(value, label)| {
            let selected = if *value == html_width { " selected" } else { "" };
            format!("<option value=\"{value}\"{selected}>{label}</option>")
        })
        .collect::<String>();
    let effort = choice_cookie(headers, EFFORT_DISPLAY_COOKIE, &["label", "bars"], "label");
    let effort_options = [("label", "Word (default)"), ("bars", "Bars")]
        .iter()
        .map(|(value, label)| {
            let selected = if *value == effort { " selected" } else { "" };
            format!("<option value=\"{value}\"{selected}>{label}</option>")
        })
        .collect::<String>();
    let math_on = bool_cookie(headers, MATH_RENDERING_COOKIE, false);
    let panel_ms = ranged_cookie(headers, PANEL_ANIMATION_COOKIE, 0, 400, 0);
    let env_id = choice_cookie(
        headers,
        ENV_IDENTIFICATION_COOKIE,
        &["artwork", "nightly-artwork", "dev-artwork", "pill", "none"],
        "artwork",
    );
    // Latest channel: `artwork` shows nothing upstream, so it reads “None”.
    let env_id_options = [
        ("artwork", "None"),
        ("nightly-artwork", "Nightly artwork"),
        ("dev-artwork", "Dev artwork"),
        ("pill", "Version pill"),
        ("none", "None"),
    ]
    .iter()
    .map(|(value, label)| {
        let selected = if *value == env_id { " selected" } else { "" };
        format!("<option value=\"{value}\"{selected}>{label}</option>")
    })
    .collect::<String>();
    let composer_context = bool_cookie(headers, COMPOSER_CONTEXT_COOKIE, false);
    let checked = |on: bool| if on { " checked" } else { "" };
    let form_open = "<form class=\"inline-form\" method=\"post\" action=\"/settings/appearance\">";
    let interface_rows = format!(
        concat!(
            "{contrast_row}{glass_row}{chat_row}{html_row}{details_row}",
            "{sidebar_row}{sidebar_customize}{effort_row}",
            "{math_row}{anim_row}{env_row}{composer_row}",
        ),
        chat_row = settings_row(
            "Chat width",
            Some("Set how wide messages and the composer can grow on large screens."),
            Some(&format!(
                "{form_open}<select name=\"chat_width\" aria-label=\"Chat width\">{width_options}</select>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        glass_row = settings_row(
            "Glass opacity",
            Some("Higher values make menus, dialogs, and the composer more solid."),
            Some(&format!(
                "{form_open}<input type=\"range\" name=\"glass_opacity\" min=\"40\" max=\"100\" step=\"5\" value=\"{glass_opacity}\" aria-label=\"Glass opacity\">\
                 <span>{glass_opacity}%</span>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        contrast_row = settings_row(
            "Contrast",
            Some("Adjust the contrast of colors and borders across the interface."),
            Some(&format!(
                "{form_open}<input type=\"range\" name=\"appearance_contrast\" min=\"50\" max=\"200\" step=\"5\" value=\"{contrast}\" aria-label=\"Contrast\">\
                 <span>{contrast}%</span>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        html_row = settings_row(
            "HTML preview width",
            Some("Let HTML previews in a chat grow wider than its messages, which stay centered."),
            Some(&format!(
                "{form_open}<select name=\"html_preview_width\" aria-label=\"HTML preview width\">{html_width_options}</select>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        effort_row = settings_row(
            "Effort display",
            Some("Show reasoning effort in the composer as its name, such as High, or as bars."),
            Some(&format!(
                "{form_open}<select name=\"effort_display\" aria-label=\"Effort display\">{effort_options}</select>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        math_row = settings_row(
            "Math rendering",
            Some("Typeset LaTeX math, such as $x^2$ or \\[x^2\\], in messages and Markdown previews. The composer keeps TeX source editable."),
            Some(&format!(
                "{form_open}<input type=\"hidden\" name=\"appearance_row\" value=\"math\">\
                 <label><input type=\"checkbox\" name=\"math_rendering\"{}> Render math</label> \
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                checked(math_on)
            )),
        ),
        anim_row = settings_row(
            "Panel animation duration",
            Some("Set how fast panels open and close."),
            Some(&format!(
                "{form_open}<input type=\"range\" name=\"panel_animation_ms\" min=\"0\" max=\"400\" step=\"25\" value=\"{panel_ms}\" aria-label=\"Panel animation duration\">\
                 <span>{panel_ms} ms</span>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        env_row = settings_row(
            "Environment identification",
            Some("Show Dev or Nightly artwork in the sidebar header."),
            Some(&format!(
                "{form_open}<select name=\"env_identification\" aria-label=\"Environment identification\">{env_id_options}</select>\
                 <button class=\"btn\" type=\"submit\">Save</button></form>"
            )),
        ),
        composer_row = settings_row(
            "Composer context",
            Some("Keep branch and worktree controls below the composer after a thread starts."),
            Some(&format!(
                "{form_open}<input type=\"hidden\" name=\"appearance_row\" value=\"composer\">\
                 <label><input type=\"checkbox\" name=\"composer_context\"{}> Keep composer context visible in active threads</label> \
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                checked(composer_context)
            )),
        ),
        details_row = {
            let enabled = thread_details_from_headers(headers);
            let order = thread_details_order_from_headers(headers);
            let checkboxes = THREAD_DETAIL_ITEMS
                .iter()
                .map(|(id, label, _)| {
                    let snake = {
                        let mut out = String::new();
                        for ch in id.chars() {
                            if ch.is_ascii_uppercase() {
                                out.push('_');
                                out.push(ch.to_ascii_lowercase());
                            } else {
                                out.push(ch);
                            }
                        }
                        out
                    };
                    let position = order.iter().position(|item| item == id).map(|index| index + 1).unwrap_or(0);
                    format!(
                        "<label><input type=\"checkbox\" name=\"td_{snake}\"{checked}> {label} \
                         <input type=\"number\" name=\"tdo_{snake}\" min=\"1\" max=\"14\" value=\"{position}\" aria-label=\"{label} order\"></label>",
                        checked = checked(enabled.contains(id)),
                    )
                })
                .collect::<String>();
            settings_row(
                "Thread details",
                Some("Choose what the thread details card shows. On the card, right-click for this list or drag an item to move it."),
                Some(&format!(
                    "{form_open}<input type=\"hidden\" name=\"appearance_row\" value=\"thread-details\">\
                     <span class=\"thread-details-controls\">{checkboxes}</span> \
                     <button class=\"btn\" type=\"submit\">Save</button></form>"
                )),
            )
        },
        sidebar_row = {
            let layout = sidebar_layout_from_headers(headers);
            let reset = if layout.is_default() {
                String::new()
            } else {
                format!(
                    "{form_open}<input type=\"hidden\" name=\"appearance_row\" value=\"sidebar-reset\">\
                     <button class=\"btn\" type=\"submit\" aria-label=\"Reset sidebar thread rows to default\" title=\"Reset sidebar thread rows to default\">Reset</button></form>"
                )
            };
            settings_row(
                "Sidebar thread rows",
                Some("Choose what sidebar thread cards show, and where."),
                Some(&format!(
                    "<a class=\"btn\" href=\"#sidebar-thread-rows\">Customize</a>{reset}"
                )),
            )
        },
        sidebar_customize = sidebar_customize_section(&sidebar_layout_from_headers(headers)),
    );
    // Typography (upstream TypographySection): font size + family per
    // surface, plus smoothing. The family fields prepend to the default
    // stacks in the appearance script, as upstream.
    let font_row = |title: &str,
                    description: &str,
                    size_field: &str,
                    family_field: &str,
                    min: u32,
                    max: u32,
                    size: u32,
                    family: &str,
                    placeholder: &str|
     -> String {
        settings_row(
            title,
            Some(description),
            Some(&format!(
                "{form_open}<input type=\"range\" name=\"{size_field}\" min=\"{min}\" max=\"{max}\" step=\"1\" value=\"{size}\" aria-label=\"{title} size\">\
                 <span>{size}</span>\
                 <input name=\"{family_field}\" value=\"{}\" placeholder=\"{placeholder}\" aria-label=\"{title} family\">\
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                esc(family),
            )),
        )
    };
    let smoothing = bool_cookie(headers, FONT_SMOOTHING_COOKIE, true);
    let typography_rows = format!(
        "{}{}{}{}{}",
        font_row(
            "Interface font",
            "Everything outside code blocks and the terminal.",
            "font_size_interface",
            "font_family_sans",
            12,
            20,
            ranged_cookie(headers, FONT_SIZE_INTERFACE_COOKIE, 12, 20, 16),
            &text_cookie(headers, FONT_FAMILY_SANS_COOKIE, 200),
            "System default",
        ),
        font_row(
            "Prompt font",
            "Only the box you write prompts in. Mono works well here.",
            "font_size_prompt",
            "font_family_composer",
            12,
            20,
            ranged_cookie(headers, FONT_SIZE_PROMPT_COOKIE, 12, 20, 14),
            &text_cookie(headers, FONT_FAMILY_COMPOSER_COOKIE, 200),
            "System default",
        ),
        font_row(
            "Code font",
            "Code blocks, diffs, and file previews.",
            "font_size_code",
            "font_family_code",
            10,
            18,
            ranged_cookie(headers, FONT_SIZE_CODE_COOKIE, 10, 18, 13),
            &text_cookie(headers, FONT_FAMILY_CODE_COOKIE, 200),
            "System monospace",
        ),
        font_row(
            "Terminal font",
            "Terminal output, independent from code blocks and diffs.",
            "font_size_terminal",
            "font_family_terminal",
            8,
            20,
            ranged_cookie(headers, FONT_SIZE_TERMINAL_COOKIE, 8, 20, 12),
            &text_cookie(headers, FONT_FAMILY_TERMINAL_COOKIE, 200),
            "System monospace",
        ),
        settings_row(
            "Font smoothing",
            Some("Use thinner grayscale text smoothing instead of the macOS default."),
            Some(&format!(
                "{form_open}<input type=\"hidden\" name=\"appearance_row\" value=\"smoothing\">\
                 <label><input type=\"checkbox\" name=\"font_smoothing\"{}> Font smoothing</label> \
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                checked(smoothing)
            )),
        ),
    );
    let content = format!(
        "{}{}{}{}",
        settings_section("color-scheme", &tr(locale, "color_scheme"), false, &body),
        themes_section(headers, edit_theme),
        settings_section("interface", &tr(locale, "interface"), true, &interface_rows),
        settings_section("typography", "Typography", true, &typography_rows),
    );
    render_shell(app, theme, locale,
         "/settings/appearance", "settings_appearance", &content)
}

type SettingsResult = Result<Html<String>, ApiError>;

async fn appearance_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let edit_theme = req
        .uri()
        .query()
        .and_then(|query| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == "edit").then(|| value.to_string())
            })
        });
    Ok(Html(render_appearance(
        &app,
        theme,
        locale,
        req.headers(),
        None,
        edit_theme.as_deref(),
    )))
}

#[derive(Deserialize)]
struct AppearanceForm {
    theme: Option<String>,
    chat_width: Option<String>,
    glass_opacity: Option<String>,
    appearance_contrast: Option<String>,
    html_preview_width: Option<String>,
    effort_display: Option<String>,
    appearance_row: Option<String>,
    math_rendering: Option<String>,
    panel_animation_ms: Option<String>,
    env_identification: Option<String>,
    composer_context: Option<String>,
    font_size_interface: Option<String>,
    font_size_prompt: Option<String>,
    font_size_code: Option<String>,
    font_size_terminal: Option<String>,
    font_family_sans: Option<String>,
    font_family_composer: Option<String>,
    font_family_code: Option<String>,
    font_family_terminal: Option<String>,
    font_smoothing: Option<String>,
    td_environment: Option<String>,
    td_open_in: Option<String>,
    td_scripts: Option<String>,
    td_branch: Option<String>,
    td_git_actions: Option<String>,
    td_changes: Option<String>,
    td_servers: Option<String>,
    td_automations: Option<String>,
    td_lineage: Option<String>,
    td_side_chats: Option<String>,
    td_tasks: Option<String>,
    td_usage: Option<String>,
    td_context: Option<String>,
    td_machine_load: Option<String>,
    tdo_environment: Option<String>,
    tdo_open_in: Option<String>,
    tdo_scripts: Option<String>,
    tdo_branch: Option<String>,
    tdo_git_actions: Option<String>,
    tdo_changes: Option<String>,
    tdo_servers: Option<String>,
    tdo_automations: Option<String>,
    tdo_lineage: Option<String>,
    tdo_side_chats: Option<String>,
    tdo_tasks: Option<String>,
    tdo_usage: Option<String>,
    tdo_context: Option<String>,
    tdo_machine_load: Option<String>,
    theme_id: Option<String>,
    theme_half: Option<String>,
    theme_edit_id: Option<String>,
    theme_name: Option<String>,
    theme_appearance: Option<String>,
    theme_background: Option<String>,
    theme_accent: Option<String>,
    theme_foreground: Option<String>,
    theme_sidebar: Option<String>,
    theme_surface: Option<String>,
    theme_accent_surface: Option<String>,
    theme_message_surface: Option<String>,
    theme_message_action: Option<String>,
    theme_border: Option<String>,
    theme_code_background: Option<String>,
    theme_css: Option<String>,
    theme_json: Option<String>,
    theme_vsx_id: Option<String>,
    sidebar_reset: Option<String>,
    sidebar_row_height: Option<String>,
    sidebar_line: Option<String>,
    sidebar_index: Option<String>,
    sbl_project_icon: Option<String>,
    sbl_project_name: Option<String>,
    sbl_time_status: Option<String>,
    sbl_title: Option<String>,
    sbl_environment: Option<String>,
    sbl_terminals: Option<String>,
    sbl_subagents: Option<String>,
    sbl_pull_request: Option<String>,
    sbl_issues: Option<String>,
    sbl_provider: Option<String>,
    sbl_branch: Option<String>,
    sbf_title: Option<String>,
    sbf_environment: Option<String>,
    sbf_branch: Option<String>,
    sbp_project_icon: Option<String>,
    sbp_project_name: Option<String>,
    sbp_time_status: Option<String>,
    sbp_title: Option<String>,
    sbp_environment: Option<String>,
    sbp_terminals: Option<String>,
    sbp_subagents: Option<String>,
    sbp_pull_request: Option<String>,
    sbp_issues: Option<String>,
    sbp_provider: Option<String>,
    sbp_branch: Option<String>,
}

async fn appearance_form(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    Form(form): Form<AppearanceForm>,
) -> Response {
    let edit_id = form.theme_edit_id.clone();
    let fail = |message: &str| {
        (
            StatusCode::BAD_REQUEST,
            Html(render_appearance(
                &app,
                theme_from_headers(&headers),
                locale_for_request(&app, &headers),
                &headers,
                Some(message),
                edit_id.as_deref(),
            )),
        )
            .into_response()
    };
    let secure = uri.scheme_str() == Some("https")
        || headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .next()
                    .is_some_and(|proto| proto.trim() == "https")
            });
    let mut cookies: Vec<HeaderValue> = Vec::new();
    if let Some(theme) = form.theme.as_deref() {
        let Some(mode) = ThemeMode::parse(theme) else {
            return fail("Choose System, Light, or Dark.");
        };
        cookies.push(theme_set_cookie(mode, secure));
    }
    if let Some(width) = form.chat_width.as_deref() {
        let width = width.trim();
        // Upstream literals are comfortable/wide/full; the legacy
        // `compact` cookie value still saves, as the narrowest lane.
        let width = match width {
            "comfortable" | "wide" | "full" => width,
            "compact" => "comfortable",
            _ => return fail("Choose Comfortable, Wide, or Full chat width."),
        };
        cookies.push(pref_set_cookie(CHAT_WIDTH_COOKIE, width, secure));
    }
    if let Some(contrast) = form.appearance_contrast.as_deref() {
        let Ok(contrast) = contrast.trim().parse::<i64>() else {
            return fail("Contrast must be a whole percentage.");
        };
        if !(50..=200).contains(&contrast) {
            return fail("Contrast must be between 50 and 200.");
        }
        cookies.push(pref_set_cookie(
            APPEARANCE_CONTRAST_COOKIE,
            &contrast.to_string(),
            secure,
        ));
    }
    if let Some(width) = form.html_preview_width.as_deref() {
        let width = width.trim();
        if !matches!(width, "chat" | "wide" | "full") {
            return fail("Choose Match chat, Wide, or Full HTML preview width.");
        }
        cookies.push(pref_set_cookie(HTML_PREVIEW_WIDTH_COOKIE, width, secure));
    }
    if let Some(effort) = form.effort_display.as_deref() {
        let effort = effort.trim();
        if !matches!(effort, "label" | "bars") {
            return fail("Choose Word or Bars effort display.");
        }
        cookies.push(pref_set_cookie(EFFORT_DISPLAY_COOKIE, effort, secure));
    }
    if let Some(duration) = form.panel_animation_ms.as_deref() {
        let Ok(duration) = duration.trim().parse::<i64>() else {
            return fail("Panel animation duration must be a whole number of milliseconds.");
        };
        if !(0..=400).contains(&duration) {
            return fail("Panel animation duration must be between 0 and 400.");
        }
        cookies.push(pref_set_cookie(
            PANEL_ANIMATION_COOKIE,
            &duration.to_string(),
            secure,
        ));
    }
    if let Some(mode) = form.env_identification.as_deref() {
        let mode = mode.trim();
        if !matches!(mode, "artwork" | "nightly-artwork" | "dev-artwork" | "pill" | "none") {
            return fail("Choose an environment identification mode.");
        }
        cookies.push(pref_set_cookie(ENV_IDENTIFICATION_COOKIE, mode, secure));
    }
    // Checkbox rows carry a marker so an unchecked box (absent field)
    // still saves as off without touching other rows' fields.
    match form.appearance_row.as_deref().map(str::trim) {
        Some("math") => cookies.push(pref_set_cookie(
            MATH_RENDERING_COOKIE,
            if form.math_rendering.is_some() { "1" } else { "0" },
            secure,
        )),
        Some("composer") => cookies.push(pref_set_cookie(
            COMPOSER_CONTEXT_COOKIE,
            if form.composer_context.is_some() { "1" } else { "0" },
            secure,
        )),
        Some("smoothing") => cookies.push(pref_set_cookie(
            FONT_SMOOTHING_COOKIE,
            if form.font_smoothing.is_some() { "1" } else { "0" },
            secure,
        )),
        Some("thread-details") => {
            let submitted: [(&str, bool, Option<&String>); 14] = [
                ("environment", form.td_environment.is_some(), form.tdo_environment.as_ref()),
                ("openIn", form.td_open_in.is_some(), form.tdo_open_in.as_ref()),
                ("scripts", form.td_scripts.is_some(), form.tdo_scripts.as_ref()),
                ("branch", form.td_branch.is_some(), form.tdo_branch.as_ref()),
                ("gitActions", form.td_git_actions.is_some(), form.tdo_git_actions.as_ref()),
                ("changes", form.td_changes.is_some(), form.tdo_changes.as_ref()),
                ("servers", form.td_servers.is_some(), form.tdo_servers.as_ref()),
                ("automations", form.td_automations.is_some(), form.tdo_automations.as_ref()),
                ("lineage", form.td_lineage.is_some(), form.tdo_lineage.as_ref()),
                ("sideChats", form.td_side_chats.is_some(), form.tdo_side_chats.as_ref()),
                ("tasks", form.td_tasks.is_some(), form.tdo_tasks.as_ref()),
                ("usage", form.td_usage.is_some(), form.tdo_usage.as_ref()),
                ("context", form.td_context.is_some(), form.tdo_context.as_ref()),
                ("machineLoad", form.td_machine_load.is_some(), form.tdo_machine_load.as_ref()),
            ];
            let enabled: Vec<&str> = submitted
                .iter()
                .filter(|(_, on, _)| *on)
                .map(|(id, _, _)| *id)
                .collect();
            cookies.push(pref_set_cookie(
                THREAD_DETAILS_COOKIE,
                &enabled.join(","),
                secure,
            ));
            let mut positioned: Vec<(i64, usize, &str)> = submitted
                .iter()
                .enumerate()
                .map(|(index, (id, _, position))| {
                    let parsed = position
                        .and_then(|value| value.trim().parse::<i64>().ok())
                        .filter(|value| *value >= 1)
                        .unwrap_or(index as i64 + 1);
                    (parsed, index, *id)
                })
                .collect();
            positioned.sort();
            let ordered: Vec<&str> = positioned.iter().map(|(_, _, id)| *id).collect();
            cookies.push(pref_set_cookie(
                THREAD_DETAILS_ORDER_COOKIE,
                &ordered.join(","),
                secure,
            ));
        }
        Some("theme-half") => {
            let id = form.theme_id.as_deref().map(str::trim).unwrap_or_default();
            let half = form.theme_half.as_deref().map(str::trim).unwrap_or_default();
            let customs = custom_themes_from_headers(&headers);
            let known = id == "default"
                || built_in_theme(id).is_some()
                || customs.iter().any(|theme| theme.id == id);
            if !known || !matches!(half, "light" | "dark") {
                return fail("Choose a theme and mode.");
            }
            let (mut light, mut dark) = theme_halves_from_headers(&headers);
            if half == "light" {
                light = id.to_string();
            } else {
                dark = id.to_string();
            }
            cookies.push(pref_set_cookie(
                THEME_HALVES_COOKIE,
                &theme_halves_encode(&light, &dark),
                secure,
            ));
        }
        Some("theme-create") => {
            let theme = match theme_from_form_fields(&form, None) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            let mut customs = custom_themes_from_headers(&headers);
            let inserted = match insert_custom_theme(&customs, theme) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            let (mut light, mut dark) = theme_halves_from_headers(&headers);
            if inserted.appearance == "dark" {
                dark = inserted.id.clone();
            } else {
                light = inserted.id.clone();
            }
            customs.push(inserted);
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
            cookies.push(pref_set_cookie(
                THEME_HALVES_COOKIE,
                &theme_halves_encode(&light, &dark),
                secure,
            ));
        }
        Some("theme-update") => {
            let edit = form.theme_edit_id.as_deref().map(str::trim).unwrap_or_default();
            let mut customs = custom_themes_from_headers(&headers);
            let Some(slot) = customs.iter_mut().find(|theme| theme.id == edit) else {
                return fail("That theme could not be found.");
            };
            let replacement = match theme_from_form_fields(&form, Some(edit)) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            *slot = replacement;
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
        }
        Some("theme-duplicate") => {
            let id = form.theme_id.as_deref().map(str::trim).unwrap_or_default();
            let customs = custom_themes_from_headers(&headers);
            let source = if let Some(theme) = built_in_theme(id) {
                let mut variants = std::collections::BTreeMap::new();
                variants.insert("dark".to_string(), theme.dark.clone());
                CustomTheme {
                    id: theme_id_from_label(theme.label),
                    label: theme.label.to_string(),
                    appearance: "light".to_string(),
                    colors: theme.light,
                    variants,
                    css: None,
                }
            } else if let Some(theme) = customs.iter().find(|theme| theme.id == id) {
                theme.clone()
            } else {
                return fail("That theme could not be found.");
            };
            let inserted = match insert_custom_theme(&customs, source) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            let mut customs = customs;
            customs.push(inserted);
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
        }
        Some("theme-remove") => {
            let id = form.theme_id.as_deref().map(str::trim).unwrap_or_default();
            let mut customs = custom_themes_from_headers(&headers);
            let Some(position) = customs.iter().position(|theme| theme.id == id) else {
                return fail("Only a stored custom theme can be removed.");
            };
            customs.remove(position);
            let (mut light, mut dark) = theme_halves_from_headers(&headers);
            if light == id {
                light = "default".to_string();
            }
            if dark == id {
                dark = "default".to_string();
            }
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
            cookies.push(pref_set_cookie(
                THEME_HALVES_COOKIE,
                &theme_halves_encode(&light, &dark),
                secure,
            ));
        }
        Some("theme-import") => {
            let text = form.theme_json.as_deref().unwrap_or_default();
            let parsed = match parse_theme_import(text) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            let mut customs = custom_themes_from_headers(&headers);
            let inserted = match insert_custom_theme(&customs, parsed) {
                Ok(theme) => theme,
                Err(message) => return fail(&message),
            };
            let (mut light, mut dark) = theme_halves_from_headers(&headers);
            if inserted.appearance == "dark" {
                dark = inserted.id.clone();
            } else {
                light = inserted.id.clone();
            }
            customs.push(inserted);
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
            cookies.push(pref_set_cookie(
                THEME_HALVES_COOKIE,
                &theme_halves_encode(&light, &dark),
                secure,
            ));
        }
        Some("theme-import-vsx") => {
            let id = form.theme_vsx_id.as_deref().map(str::trim).unwrap_or_default();
            let imported = match import_vsx_extension(id).await {
                Ok(themes) => themes,
                Err(message) => return fail(&message),
            };
            if imported.is_empty() {
                return fail("That extension does not contain color themes.");
            }
            let mut customs = custom_themes_from_headers(&headers);
            let (mut light, mut dark) = theme_halves_from_headers(&headers);
            for theme in imported {
                match insert_custom_theme(&customs, theme) {
                    Ok(inserted) => {
                        if inserted.appearance == "dark" {
                            dark = inserted.id.clone();
                        } else {
                            light = inserted.id.clone();
                        }
                        customs.push(inserted);
                    }
                    Err(message) => return fail(&message),
                }
            }
            match custom_themes_cookie_value(&customs) {
                Some(value) => cookies.push(pref_set_cookie(CUSTOM_THEMES_COOKIE, &value, secure)),
                None => return fail("That theme library is too large for a browser cookie; remove a theme first."),
            }
            cookies.push(pref_set_cookie(
                THEME_HALVES_COOKIE,
                &theme_halves_encode(&light, &dark),
                secure,
            ));
        }
        Some("sidebar-layout") => {
            if form.sidebar_reset.is_some() {
                cookies.push(pref_set_cookie(SIDEBAR_ROW_LAYOUT_COOKIE, "", secure));
            } else {
                match sidebar_layout_from_form(&form, &headers) {
                    Ok(layout) => cookies.push(pref_set_cookie(
                        SIDEBAR_ROW_LAYOUT_COOKIE,
                        &cookie_encode_strict(&layout.encode()),
                        secure,
                    )),
                    Err(message) => return fail(&message),
                }
            }
        }
        Some("sidebar-reset") => {
            cookies.push(pref_set_cookie(SIDEBAR_ROW_LAYOUT_COOKIE, "", secure));
        }
        Some("sidebar-add-spacer") => {
            let line = form.sidebar_line.as_deref().map(str::trim).unwrap_or_default();
            let Some(line_id) = SIDEBAR_LINE_IDS.iter().find(|candidate| **candidate == line) else {
                return fail("Choose a sidebar row line.");
            };
            let _ = line_id;
            let mut layout = sidebar_layout_from_headers(&headers);
            let count = layout
                .line(line)
                .iter()
                .filter(|token| token.id == "spacer")
                .count();
            if count < 3 {
                if let Some((_, tokens)) =
                    layout.lines.iter_mut().find(|(id, _)| id == &line)
                {
                    tokens.push(SidebarToken { id: "spacer", form: None });
                }
            }
            cookies.push(pref_set_cookie(
                SIDEBAR_ROW_LAYOUT_COOKIE,
                &cookie_encode_strict(&layout.encode()),
                secure,
            ));
        }
        Some("sidebar-remove-spacer") => {
            let line = form.sidebar_line.as_deref().map(str::trim).unwrap_or_default();
            if !SIDEBAR_LINE_IDS.contains(&line) {
                return fail("Choose a sidebar row line.");
            }
            let Ok(index) = form
                .sidebar_index
                .as_deref()
                .unwrap_or_default()
                .trim()
                .parse::<usize>()
            else {
                return fail("Choose a space to remove.");
            };
            let mut layout = sidebar_layout_from_headers(&headers);
            if let Some((_, tokens)) = layout.lines.iter_mut().find(|(id, _)| id == &line) {
                let mut seen = 0usize;
                let mut remove_at = None;
                for (position, token) in tokens.iter().enumerate() {
                    if token.id == "spacer" {
                        if seen == index {
                            remove_at = Some(position);
                            break;
                        }
                        seen += 1;
                    }
                }
                if let Some(position) = remove_at {
                    tokens.remove(position);
                }
            }
            cookies.push(pref_set_cookie(
                SIDEBAR_ROW_LAYOUT_COOKIE,
                &cookie_encode_strict(&layout.encode()),
                secure,
            ));
        }
        _ => {}
    }
    // Typography size+family rows: each posts only its own pair.
    let font_rows: [(
        Option<&String>,
        Option<&String>,
        &str,
        &str,
        i64,
        i64,
        &str,
    ); 4] = [
        (
            form.font_size_interface.as_ref(),
            form.font_family_sans.as_ref(),
            FONT_SIZE_INTERFACE_COOKIE,
            FONT_FAMILY_SANS_COOKIE,
            12,
            20,
            "Interface font size",
        ),
        (
            form.font_size_prompt.as_ref(),
            form.font_family_composer.as_ref(),
            FONT_SIZE_PROMPT_COOKIE,
            FONT_FAMILY_COMPOSER_COOKIE,
            12,
            20,
            "Prompt font size",
        ),
        (
            form.font_size_code.as_ref(),
            form.font_family_code.as_ref(),
            FONT_SIZE_CODE_COOKIE,
            FONT_FAMILY_CODE_COOKIE,
            10,
            18,
            "Code font size",
        ),
        (
            form.font_size_terminal.as_ref(),
            form.font_family_terminal.as_ref(),
            FONT_SIZE_TERMINAL_COOKIE,
            FONT_FAMILY_TERMINAL_COOKIE,
            8,
            20,
            "Terminal font size",
        ),
    ];
    for (size, family, size_cookie, family_cookie, min, max, label) in font_rows {
        if let Some(size) = size {
            let Ok(size) = size.trim().parse::<i64>() else {
                return fail(&format!("{label} must be a whole number."));
            };
            if !(min..=max).contains(&size) {
                return fail(&format!("{label} must be between {min} and {max}."));
            }
            cookies.push(pref_set_cookie(size_cookie, &size.to_string(), secure));
        }
        if let Some(family) = family {
            let family = family.trim();
            if family.chars().count() > 200 {
                return fail("Font family must be at most 200 characters.");
            }
            cookies.push(pref_set_cookie(
                family_cookie,
                &cookie_encode(family),
                secure,
            ));
        }
    }
    if let Some(opacity) = form.glass_opacity.as_deref() {
        let Ok(opacity) = opacity.trim().parse::<i64>() else {
            return fail("Glass opacity must be a whole percentage.");
        };
        if !(40..=100).contains(&opacity) {
            return fail("Glass opacity must be between 40 and 100.");
        }
        cookies.push(pref_set_cookie(
            GLASS_OPACITY_COOKIE,
            &opacity.to_string(),
            secure,
        ));
    }
    let mut response = Redirect::to("/settings/appearance").into_response();
    for cookie in cookies {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

/// Builds a custom theme from the create/edit form fields. `keep_id`
/// preserves the id when editing (upstream keeps the stored id).
fn theme_from_form_fields(
    form: &AppearanceForm,
    keep_id: Option<&str>,
) -> Result<CustomTheme, String> {
    let label = form.theme_name.as_deref().unwrap_or_default().trim().to_string();
    if label.is_empty() {
        return Err("Name your theme first.".to_string());
    }
    if !is_theme_label(&label) {
        return Err("Theme names must be 48 characters or fewer.".to_string());
    }
    let appearance = form.theme_appearance.as_deref().map(str::trim).unwrap_or("light");
    if !matches!(appearance, "light" | "dark") {
        return Err("Choose Light or Dark for the theme appearance.".to_string());
    }
    let required = |value: &Option<String>, which: &str| -> Result<String, String> {
        let value = value.as_deref().map(str::trim).unwrap_or_default();
        if !is_literal_color(value) {
            return Err(format!("That {which} is not a literal CSS color."));
        }
        Ok(value.to_string())
    };
    let optional = |value: &Option<String>, which: &str| -> Result<Option<String>, String> {
        let value = value.as_deref().map(str::trim).unwrap_or_default();
        if value.is_empty() {
            return Ok(None);
        }
        if !is_literal_color(value) {
            return Err(format!("That {which} is not a literal CSS color."));
        }
        Ok(Some(value.to_string()))
    };
    let colors = ThemeColors {
        canvas: required(&form.theme_background, "background")?,
        foreground: optional(&form.theme_foreground, "foreground")?,
        sidebar: optional(&form.theme_sidebar, "sidebar")?,
        surface: optional(&form.theme_surface, "surface")?,
        accent: required(&form.theme_accent, "accent color")?,
        accent_surface: optional(&form.theme_accent_surface, "accent surface")?,
        message_surface: optional(&form.theme_message_surface, "message surface")?,
        message_action: optional(&form.theme_message_action, "message action")?,
        border: optional(&form.theme_border, "border")?,
        code_background: optional(&form.theme_code_background, "code background")?,
    };
    let css_raw = form.theme_css.as_deref().unwrap_or_default().trim();
    let css = if css_raw.is_empty() {
        None
    } else {
        let sanitized = sanitize_theme_css(css_raw);
        if sanitized != css_raw {
            return Err(
                "Custom CSS must not contain a closing style tag, HTML comments, \
                 expression() or javascript: URLs."
                    .to_string(),
            );
        }
        if css_raw.len() > 1500 {
            return Err("Custom CSS must be at most 1500 characters.".to_string());
        }
        Some(sanitized)
    };
    Ok(CustomTheme {
        id: keep_id.map(str::to_string).unwrap_or_else(|| theme_id_from_label(&label)),
        label,
        appearance: appearance.to_string(),
        colors,
        variants: std::collections::BTreeMap::new(),
        css,
    })
}

/// Stores a new custom theme, uniquifying its id/label upstream-style
/// (`Name (1)`, `Name (2)`, …) when they collide with a built-in,
/// reserved id or an existing custom theme.
fn insert_custom_theme(
    existing: &[CustomTheme],
    mut theme: CustomTheme,
) -> Result<CustomTheme, String> {
    let taken = |candidate: &CustomTheme| {
        RESERVED_THEME_IDS.contains(&candidate.id.as_str())
            || built_in_theme(&candidate.id).is_some()
            || existing.iter().any(|item| item.id == candidate.id)
    };
    if !taken(&theme) && is_theme_id(&theme.id) {
        return Ok(theme);
    }
    let base_label = theme.label.clone();
    for number in 1..100 {
        let label = {
            let mut candidate = format!("{base_label} ({number})");
            while candidate.chars().count() > 48 {
                candidate.pop();
            }
            candidate.trim_end().to_string()
        };
        theme.label = label;
        theme.id = theme_id_from_label(&theme.label);
        if !taken(&theme) {
            return Ok(theme);
        }
    }
    Err(format!("Too many copies of \"{base_label}\"."))
}

fn human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn hex_rgb(value: &str) -> Option<(u32, u32, u32)> {
    let hex = value.trim().strip_prefix('#')?;
    let expanded = match hex.len() {
        3 => hex.chars().flat_map(|ch| [ch, ch]).collect::<String>(),
        4 => hex[..3].chars().flat_map(|ch| [ch, ch]).collect::<String>(),
        6 | 8 => hex[..6].to_string(),
        _ => return None,
    };
    if !expanded.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some((
        u32::from_str_radix(&expanded[0..2], 16).ok()?,
        u32::from_str_radix(&expanded[2..4], 16).ok()?,
        u32::from_str_radix(&expanded[4..6], 16).ok()?,
    ))
}

fn relative_luminance(value: &str) -> Option<f64> {
    if let Some((red, green, blue)) = hex_rgb(value) {
        let linear = |channel: u32| {
            let channel = channel as f64 / 255.0;
            if channel <= 0.04045 {
                channel / 12.92
            } else {
                ((channel + 0.055) / 1.055).powf(2.4)
            }
        };
        return Some(0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue));
    }
    // oklch()/lab() lightness as a coarse fallback.
    let lower = value.trim().to_ascii_lowercase();
    for prefix in ["oklch(", "oklab(", "lab(", "lch("] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Ok(lightness) = rest.trim().split_whitespace().next().unwrap_or("").parse::<f64>() {
                let lightness = if rest.contains('%') { lightness / 100.0 } else { lightness };
                return Some(lightness * lightness);
            }
        }
    }
    None
}

fn contrast_ok(candidate: &str, other: &str) -> bool {
    match (relative_luminance(candidate), relative_luminance(other)) {
        (Some(a), Some(b)) => {
            let (light, dark) = if a >= b { (a, b) } else { (b, a) };
            (light + 0.05) / (dark + 0.05) >= 1.1
        }
        _ => true,
    }
}

/// Reads one role from a T3 theme file's `colors` object, accepting
/// upstream's role names and the `background` alias for `canvas`.
fn t3_role(colors: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| colors.get(*key).and_then(Value::as_str).map(str::to_string))
        .filter(|value| is_literal_color(value))
}

fn theme_colors_from_json(colors: &Value) -> Result<ThemeColors, String> {
    let Some(object) = colors.as_object() else {
        return Err("That theme file is invalid.".to_string());
    };
    let _ = object;
    let canvas = t3_role(colors, &["canvas", "background"])
        .ok_or_else(|| "That theme file is invalid.".to_string())?;
    let accent = t3_role(colors, &["accent"])
        .ok_or_else(|| "That theme file is invalid.".to_string())?;
    Ok(ThemeColors {
        canvas,
        foreground: t3_role(colors, &["foreground", "text"]),
        sidebar: t3_role(colors, &["sidebar", "chrome"]),
        surface: t3_role(colors, &["surface"]),
        accent,
        accent_surface: t3_role(colors, &["accentSurface"]),
        message_surface: t3_role(colors, &["messageSurface"]),
        message_action: t3_role(colors, &["messageAction"]),
        border: t3_role(colors, &["border"]),
        code_background: t3_role(colors, &["codeBackground"]),
    })
}

fn inferred_appearance(value: &Value, canvas: &str) -> String {
    match value.get("type").and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
        Some("light" | "hc-light") => return "light".to_string(),
        Some("dark" | "hc-black") => return "dark".to_string(),
        _ => {}
    }
    match relative_luminance(canvas) {
        Some(luminance) if luminance < 0.179 => "dark".to_string(),
        _ => "light".to_string(),
    }
}

/// Upstream's VS Code theme name cleanup: file-ish names split on
/// `-_.` become spaced title case, then clamp to 48 characters.
fn vscode_theme_label(value: &Value) -> String {
    for key in ["displayName", "name", "label"] {
        if let Some(name) = value.get(key).and_then(Value::as_str) {
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let cleaned = if !name.contains(char::is_whitespace) && name.contains(['-', '_', '.']) {
                name.split(['-', '_', '.'])
                    .filter(|part| !part.is_empty())
                    .map(|part| {
                        let mut chars = part.chars();
                        match chars.next() {
                            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                            None => String::new(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            } else {
                name.to_string()
            };
            return cleaned.chars().take(48).collect::<String>().trim_end().to_string();
        }
    }
    "VS Code theme".to_string()
}

/// Ports upstream's VS Code color-theme conversion (`_i` in the
/// appearance bundle) to the roles this shell consumes.
fn vscode_theme_from_value(
    value: &Value,
    label_hint: Option<&str>,
) -> Result<CustomTheme, String> {
    let Some(colors) = value.get("colors") else {
        return Err(
            "That VS Code theme has no \"editor.background\" color, so there is nothing to build a palette from."
                .to_string(),
        );
    };
    let pick = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|key| colors.get(*key).and_then(Value::as_str).map(str::to_string))
            .filter(|candidate| is_literal_color(candidate))
    };
    let Some(canvas) = pick(&["editor.background", "editorPane.background"]) else {
        return Err(
            "That VS Code theme has no \"editor.background\" color, so there is nothing to build a palette from."
                .to_string(),
        );
    };
    let appearance = inferred_appearance(value, &canvas);
    let surface = pick(&["editorWidget.background", "dropdown.background"]);
    let mut accent_candidate: Option<String> = None;
    for key in [
        "focusBorder",
        "button.background",
        "textLink.foreground",
        "activityBarBadge.background",
        "progressBar.background",
        "badge.background",
    ] {
        if let Some(candidate) = pick(&[key])
            && contrast_ok(&candidate, &canvas)
            && surface.as_deref().is_none_or(|surface| contrast_ok(&candidate, surface))
        {
            accent_candidate = Some(candidate);
            break;
        }
    }
    let accent = accent_candidate.unwrap_or_else(|| {
        if appearance == "dark" { "#8b9cff".to_string() } else { "#4f46e5".to_string() }
    });
    let message_action = pick(&["button.background"])
        .filter(|candidate| {
            contrast_ok(candidate, &canvas)
                && surface.as_deref().is_none_or(|surface| contrast_ok(candidate, surface))
        })
        .unwrap_or_else(|| accent.clone());
    let label = label_hint
        .map(str::trim)
        .filter(|hint| !hint.is_empty() && hint.chars().count() <= 48)
        .map(str::to_string)
        .unwrap_or_else(|| vscode_theme_label(value));
    Ok(CustomTheme {
        id: format!("{}-vscode", theme_id_from_label(&label)),
        label,
        appearance,
        colors: ThemeColors {
            canvas,
            foreground: pick(&["editor.foreground", "foreground"]),
            sidebar: pick(&["sideBar.background", "activityBar.background"]),
            surface,
            accent,
            accent_surface: pick(&["list.activeSelectionBackground", "list.hoverBackground"]),
            message_surface: None,
            message_action: Some(message_action),
            border: pick(&["panel.border", "editorGroup.border", "contrastBorder"]),
            code_background: pick(&["textCodeBlock.background"]),
        },
        variants: std::collections::BTreeMap::new(),
        css: None,
    })
}

fn is_vscode_theme(value: &Value) -> bool {
    if value.get("version").and_then(Value::as_u64) == Some(1) {
        return false;
    }
    let dotted = value
        .get("colors")
        .and_then(Value::as_object)
        .is_some_and(|colors| colors.keys().any(|key| key.contains('.')));
    dotted || value.get("tokenColors").is_some()
}

/// Parses an imported theme file's JSON text: T3 Code `version: 1`
/// theme files and VS Code color themes (upstream `parseThemeFile`).
pub fn parse_theme_import(text: &str) -> Result<CustomTheme, String> {
    if text.len() > 262_144 {
        return Err(format!(
            "That file is {}. Theme files are only a few KB, so this one was not read (limit 256 KB).",
            human_size(text.len())
        ));
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|_| "That theme file is not valid JSON.".to_string())?;
    if !value.is_object() {
        return Err("Theme files must contain a JSON object.".to_string());
    }
    if is_vscode_theme(&value) {
        return vscode_theme_from_value(&value, None);
    }
    let label = value
        .get("name")
        .or_else(|| value.get("label"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !is_theme_label(label) {
        return Err("That theme file is invalid.".to_string());
    }
    let colors_value = value
        .get("colors")
        .ok_or_else(|| "That theme file is invalid.".to_string())?;
    let colors = theme_colors_from_json(colors_value)?;
    let appearance = value
        .get("appearance")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let appearance = if matches!(appearance, "light" | "dark") {
        appearance.to_string()
    } else {
        inferred_appearance(&value, &colors.canvas)
    };
    let mut variants = std::collections::BTreeMap::new();
    if let Some(variant_values) = value.get("variants").and_then(Value::as_object) {
        for (mode, variant_colors) in variant_values {
            if matches!(mode.as_str(), "light" | "dark") && mode != &appearance {
                if let Ok(parsed) = theme_colors_from_json(variant_colors) {
                    variants.insert(mode.clone(), parsed);
                }
            }
        }
    }
    let css = value
        .get("css")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|css| !css.is_empty())
        .map(sanitize_theme_css)
        .filter(|css| !css.is_empty());
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| is_theme_id(id) && !RESERVED_THEME_IDS.contains(id))
        .map(str::to_string)
        .unwrap_or_else(|| theme_id_from_label(label));
    Ok(CustomTheme {
        id,
        label: label.to_string(),
        appearance,
        colors,
        variants,
        css,
    })
}

/// Rebuilds the sidebar layout from the customize form's line, form
/// and position selects, preserving the saved spacers' placement
/// relative to their preceding token.
fn sidebar_layout_from_form(
    form: &AppearanceForm,
    headers: &HeaderMap,
) -> Result<SidebarRowLayout, String> {
    let fields: [(&str, Option<&String>, Option<&String>, Option<&String>); 11] = [
        ("projectIcon", form.sbl_project_icon.as_ref(), None, form.sbp_project_icon.as_ref()),
        ("projectName", form.sbl_project_name.as_ref(), None, form.sbp_project_name.as_ref()),
        ("timeStatus", form.sbl_time_status.as_ref(), None, form.sbp_time_status.as_ref()),
        ("title", form.sbl_title.as_ref(), form.sbf_title.as_ref(), form.sbp_title.as_ref()),
        ("environment", form.sbl_environment.as_ref(), form.sbf_environment.as_ref(), form.sbp_environment.as_ref()),
        ("terminals", form.sbl_terminals.as_ref(), None, form.sbp_terminals.as_ref()),
        ("subagents", form.sbl_subagents.as_ref(), None, form.sbp_subagents.as_ref()),
        ("pullRequest", form.sbl_pull_request.as_ref(), None, form.sbp_pull_request.as_ref()),
        ("issues", form.sbl_issues.as_ref(), None, form.sbp_issues.as_ref()),
        ("provider", form.sbl_provider.as_ref(), None, form.sbp_provider.as_ref()),
        ("branch", form.sbl_branch.as_ref(), form.sbf_branch.as_ref(), form.sbp_branch.as_ref()),
    ];
    let mut placed: Vec<(&'static str, SidebarToken, i64, usize)> = Vec::new();
    for (index, (token_id, line_field, form_field, position_field)) in fields.iter().enumerate() {
        let line_name = line_field.as_deref().map(|value| value.trim()).unwrap_or_default();
        let Some(line) = SIDEBAR_LINE_IDS.iter().find(|candidate| **candidate == line_name)
        else {
            return Err("Choose a line for every sidebar row item.".to_string());
        };
        let form_value = form_field.as_deref().map(|value| value.trim());
        let Some(token) = sidebar_token(token_id, form_value) else {
            continue;
        };
        let position = position_field
            .and_then(|value| value.trim().parse::<i64>().ok())
            .filter(|value| (0..=24).contains(value))
            .unwrap_or(index as i64 + 1);
        placed.push((line, token, position, index));
    }
    let same_height = form.sidebar_row_height.as_deref().map(str::trim) == Some("same");
    let current = sidebar_layout_from_headers(headers);
    let mut lines: Vec<(&'static str, Vec<SidebarToken>)> = Vec::new();
    for line in SIDEBAR_LINE_IDS {
        let mut tokens: Vec<(i64, usize, SidebarToken)> = placed
            .iter()
            .filter(|(token_line, _, _, _)| *token_line == line)
            .map(|(_, token, position, index)| (*position, *index, token.clone()))
            .collect();
        tokens.sort_by_key(|(position, index, _)| (*position, *index));
        let mut line_tokens: Vec<SidebarToken> =
            tokens.into_iter().map(|(_, _, token)| token).collect();
        // Reinsert this line's saved spacers after the token that
        // preceded them in the saved layout (or at the end).
        let saved = current.line(line);
        let mut preceding: Option<&'static str> = None;
        for token in &saved {
            if token.id == "spacer" {
                let insert_at = preceding
                    .and_then(|after| {
                        line_tokens.iter().position(|candidate| candidate.id == after)
                    })
                    .map(|index| index + 1)
                    .unwrap_or(line_tokens.len());
                line_tokens.insert(
                    insert_at,
                    SidebarToken { id: "spacer", form: None },
                );
            } else {
                preceding = Some(token.id);
            }
        }
        lines.push((line, line_tokens));
    }
    Ok(SidebarRowLayout { lines, same_height })
}

fn vsx_base_url() -> String {
    std::env::var("WORKBENCH_OPENVSX_BASE_URL")
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "https://open-vsx.org".to_string())
}

const VSX_PERMISSIVE_LICENSES: [&str; 9] = [
    "0bsd",
    "apache-2.0",
    "bsd-2-clause",
    "bsd-3-clause",
    "cc0-1.0",
    "isc",
    "mit",
    "mpl-2.0",
    "unlicense",
];

/// Reads the entries of a zip archive: stored entries directly,
/// deflated entries through the host `unzip` binary (VSIX files are
/// normally deflated) when one is installed.
fn zip_entries(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
        bytes.get(offset..offset + 2).map(|slice| u16::from_le_bytes([slice[0], slice[1]]))
    }
    fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
        bytes
            .get(offset..offset + 4)
            .map(|slice| u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }
    let err = || "That Open VSX theme could not be downloaded.".to_string();
    let mut eocd = None;
    if bytes.len() < 22 {
        return Err(err());
    }
    let mut cursor = bytes.len().saturating_sub(22 + 65_535);
    while cursor + 22 <= bytes.len() {
        if u32_at(bytes, cursor) == Some(0x0605_4b50) {
            eocd = Some(cursor);
            break;
        }
        cursor += 1;
    }
    let eocd = eocd.ok_or_else(err)?;
    let count = u16_at(bytes, eocd + 10).ok_or_else(err)? as usize;
    let mut cursor = u32_at(bytes, eocd + 16).ok_or_else(err)? as usize;
    let mut out: Vec<(String, Vec<u8>)> = Vec::new();
    for _ in 0..count {
        if u32_at(bytes, cursor) != Some(0x0201_4b50) {
            break;
        }
        let method = u16_at(bytes, cursor + 10).ok_or_else(err)?;
        let compressed = u32_at(bytes, cursor + 20).ok_or_else(err)? as usize;
        let name_len = u16_at(bytes, cursor + 28).ok_or_else(err)? as usize;
        let extra_len = u16_at(bytes, cursor + 30).ok_or_else(err)? as usize;
        let comment_len = u16_at(bytes, cursor + 32).ok_or_else(err)? as usize;
        let local = u32_at(bytes, cursor + 42).ok_or_else(err)? as usize;
        let name = bytes
            .get(cursor + 46..cursor + 46 + name_len)
            .map(|slice| String::from_utf8_lossy(slice).into_owned())
            .ok_or_else(err)?;
        if u32_at(bytes, local) != Some(0x0403_4b50) {
            return Err(err());
        }
        let local_name = u16_at(bytes, local + 26).ok_or_else(err)? as usize;
        let local_extra = u16_at(bytes, local + 28).ok_or_else(err)? as usize;
        let data_start = local + 30 + local_name + local_extra;
        let data = bytes
            .get(data_start..data_start + compressed)
            .ok_or_else(err)?
            .to_vec();
        if method == 0 {
            out.push((name, data));
        } else if method == 8 {
            out.push((name.clone(), unzip_entry(bytes, &name).ok_or_else(err)?));
        } else {
            return Err(err());
        }
        cursor += 46 + name_len + extra_len + comment_len;
    }
    Ok(out)
}

fn unzip_entry(bytes: &[u8], entry: &str) -> Option<Vec<u8>> {
    use std::io::Write;
    let unique = format!(
        "workbench-vsix-{}-{}.zip",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    );
    let path = std::env::temp_dir().join(unique);
    std::fs::File::create(&path).ok()?.write_all(bytes).ok()?;
    let output =
        std::process::Command::new("unzip").args(["-p", path.to_string_lossy().as_ref(), entry]).output().ok();
    let _ = std::fs::remove_file(&path);
    match output {
        Some(output) if output.status.success() => Some(output.stdout),
        _ => None,
    }
}

fn zip_lookup<'a>(entries: &'a [(String, Vec<u8>)], normalized: &str) -> Option<&'a [u8]> {
    entries
        .iter()
        .find(|(name, _)| {
            let candidate = name.trim_start_matches("./");
            candidate == normalized || candidate == format!("extension/{normalized}")
        })
        .map(|(_, data)| data.as_slice())
}

fn normalize_zip_path(base_dir: &str, relative: &str) -> String {
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|part| !part.is_empty() && *part != ".").collect()
    };
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn merge_json(base: Value, overlay: Value) -> Value {
    match (base, overlay) {
        (Value::Object(mut base_map), Value::Object(overlay_map)) => {
            for (key, value) in overlay_map {
                let merged = match base_map.remove(&key) {
                    Some(existing) => merge_json(existing, value),
                    None => value,
                };
                base_map.insert(key, merged);
            }
            Value::Object(base_map)
        }
        (_, overlay) => overlay,
    }
}

/// Resolves a VS Code theme file's `include` chain inside the zip
/// (upstream's depth/cycle guards), returning the merged document.
fn resolve_vsx_theme_json(
    entries: &[(String, Vec<u8>)],
    path: &str,
    visited: &mut Vec<String>,
    depth: usize,
) -> Result<Value, String> {
    if depth > 8 {
        return Err("Theme includes are nested too deeply.".to_string());
    }
    if visited.iter().any(|seen| seen == path) {
        return Err("Theme includes contain a cycle.".to_string());
    }
    visited.push(path.to_string());
    let Some(bytes) = zip_lookup(entries, path) else {
        return Err("That Open VSX theme could not be downloaded.".to_string());
    };
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|_| "That theme file is not valid JSON.".to_string())?;
    if value.is_object() {
        if let Some(include) = value.get("include").and_then(Value::as_str) {
            let base_dir = path.rsplit_once('/').map(|(dir, _)| dir).unwrap_or_default();
            let included_path = normalize_zip_path(base_dir, include);
            let included = resolve_vsx_theme_json(entries, &included_path, visited, depth + 1)?;
            return Ok(merge_json(included, value));
        }
    }
    Ok(value)
}

/// Downloads an Open VSX theme extension and converts its color
/// themes, merging light/dark variants of one name (upstream's
/// `addOpenVsxExtension` flow, checksum included when offered).
async fn import_vsx_extension(id: &str) -> Result<Vec<CustomTheme>, String> {
    let err = || "That Open VSX theme could not be downloaded.".to_string();
    let Some((namespace, name)) = id.split_once('.') else {
        return Err(err());
    };
    if namespace.is_empty() || name.is_empty() {
        return Err(err());
    }
    let base = vsx_base_url();
    let client = reqwest::Client::new();
    let details_url = format!(
        "{base}/api/{}/{}{}",
        namespace,
        name,
        ""
    );
    let details: Value = client
        .get(&details_url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|_| err())?
        .error_for_status()
        .map_err(|_| err())?
        .json()
        .await
        .map_err(|_| err())?;
    if !details.is_object() {
        return Err("Open VSX returned malformed theme details.".to_string());
    }
    if let Some(license) = details.get("license").and_then(Value::as_str) {
        let license = license.trim().to_ascii_lowercase();
        if !license.is_empty() && !VSX_PERMISSIVE_LICENSES.contains(&license.as_str()) {
            return Err(err());
        }
    }
    let files = details.get("files").ok_or_else(err)?;
    let download_url = files
        .get("download")
        .and_then(Value::as_str)
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        .ok_or_else(|| "Open VSX returned malformed theme details.".to_string())?;
    let response = client
        .get(download_url)
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|_| err())?
        .error_for_status()
        .map_err(|_| err())?;
    // Read with the upstream 20 MiB cap.
    let mut bytes: Vec<u8> = Vec::new();
    let mut response = response;
    while let Some(chunk) = response.chunk().await.map_err(|_| err())? {
        if bytes.len() + chunk.len() > 20 * 1024 * 1024 {
            return Err("That extension is too large to import safely.".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    if let Some(sha_url) = files.get("sha256").and_then(Value::as_str) {
        if let Ok(expected) = client.get(sha_url).send().await.map_err(|_| err())?.error_for_status().map_err(|_| err())?.text().await.map_err(|_| err()) {
            let expected = expected.trim().to_ascii_lowercase();
            let actual = hex_lower(&ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref());
            if !expected.is_empty() && actual != expected {
                return Err("That Open VSX theme has an invalid checksum.".to_string());
            }
        }
    }
    let entries = zip_entries(&bytes)?;
    let Some(manifest_bytes) = zip_lookup(&entries, "extension/package.json")
        .or_else(|| zip_lookup(&entries, "package.json"))
    else {
        return Err("That extension does not contain color themes.".to_string());
    };
    let manifest: Value = serde_json::from_slice(manifest_bytes).map_err(|_| err())?;
    let themes = manifest
        .get("contributes")
        .and_then(|value| value.get("themes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if themes.is_empty() {
        return Err("That extension does not contain color themes.".to_string());
    }
    if themes.len() > 8 {
        return Err("That extension contains too many color themes to import safely.".to_string());
    }
    let mut converted: Vec<CustomTheme> = Vec::new();
    for theme in &themes {
        let Some(path) = theme.get("path").and_then(Value::as_str) else {
            continue;
        };
        let normalized = normalize_zip_path("", path.trim_start_matches("./"));
        let label_hint = theme
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty());
        let mut visited = Vec::new();
        let document = resolve_vsx_theme_json(&entries, &normalized, &mut visited, 0)?;
        converted.push(vscode_theme_from_value(&document, label_hint)?);
    }
    // Merge light/dark variants sharing a normalized label.
    let mut merged: Vec<CustomTheme> = Vec::new();
    for theme in converted {
        let key = theme
            .label
            .to_lowercase()
            .replace(" light", "")
            .replace(" dark", "")
            .replace("-light", "")
            .replace("-dark", "")
            .trim()
            .to_string();
        if let Some(existing) = merged.iter_mut().find(|candidate: &&mut CustomTheme| {
            candidate
                .label
                .to_lowercase()
                .replace(" light", "")
                .replace(" dark", "")
                .replace("-light", "")
                .replace("-dark", "")
                .trim()
                == key
                && candidate.appearance != theme.appearance
                && candidate.variants.is_empty()
        }) {
            let appearance = theme.appearance.clone();
            let colors = theme.colors.clone();
            let css = theme.css.clone().or_else(|| existing.css.clone());
            existing.variants.insert(appearance, colors);
            if existing.css.is_none() {
                existing.css = css;
            }
        } else {
            merged.push(theme);
        }
    }
    Ok(merged)
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Deserialize)]
struct ThemeExportQuery {
    id: String,
}

/// `GET /settings/appearance/theme-export?id=…` — downloads one
/// theme as `<id>.json` in the version-1 file format.
async fn theme_export(Query(query): Query<ThemeExportQuery>, headers: HeaderMap) -> Response {
    let document = if let Some(theme) = built_in_theme(&query.id) {
        let mut variants = serde_json::Map::new();
        variants.insert("dark".to_string(), serde_json::to_value(&theme.dark).unwrap_or(Value::Null));
        json!({
            "version": 1,
            "name": theme.label,
            "appearance": "light",
            "colors": serde_json::to_value(&theme.light).unwrap_or(Value::Null),
            "variants": variants,
        })
    } else if let Some(theme) = custom_themes_from_headers(&headers)
        .into_iter()
        .find(|theme| theme.id == query.id)
    {
        let mut document = json!({
            "version": 1,
            "id": theme.id,
            "name": theme.label,
            "appearance": theme.appearance,
            "colors": serde_json::to_value(&theme.colors).unwrap_or(Value::Null),
        });
        if !theme.variants.is_empty() {
            document["variants"] =
                serde_json::to_value(&theme.variants).unwrap_or(Value::Null);
        }
        if let Some(css) = &theme.css {
            document["css"] = Value::String(css.clone());
        }
        document
    } else {
        return (StatusCode::NOT_FOUND, "Theme not found").into_response();
    };
    let body = serde_json::to_string_pretty(&document).unwrap_or_default();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}.json\"", query.id),
        )
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Deserialize)]
struct VsxSearchQuery {
    q: Option<String>,
}

/// `GET /settings/appearance/vsx-search?q=…` — proxied Open VSX
/// theme-extension search for the Add-theme dialog.
async fn vsx_search(Query(query): Query<VsxSearchQuery>) -> Response {
    let base = vsx_base_url();
    let term = query.q.as_deref().unwrap_or_default().trim();
    let url = format!(
        "{base}/api/-/search?query={}&category=Themes&sortBy=downloadCount&sortOrder=desc&size=16",
        percent_query(term)
    );
    let client = reqwest::Client::new();
    let result: Result<Value, String> = async {
        let response = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
            .map_err(|_| "Open VSX search is unavailable right now.".to_string())?;
        if !response.status().is_success() {
            return Err("Open VSX search is unavailable right now.".to_string());
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| "Open VSX returned an unreadable search response.".to_string())
    }
    .await;
    match result {
        Ok(value) => {
            let themes: Vec<Value> = value
                .get("extensions")
                .and_then(Value::as_array)
                .map(|extensions| {
                    extensions
                        .iter()
                        .filter_map(|extension| {
                            let namespace = extension.get("namespace")?.as_str()?;
                            let name = extension.get("name")?.as_str()?;
                            if namespace.is_empty() || name.is_empty() {
                                return None;
                            }
                            Some(json!({
                                "id": format!("{namespace}.{name}"),
                                "name": extension.get("displayName").and_then(Value::as_str).unwrap_or(name),
                                "publisher": namespace,
                                "downloads": extension.get("downloadCount").and_then(Value::as_i64).unwrap_or(0),
                            }))
                        })
                        .collect()
                })
                .unwrap_or_default();
            axum::Json(json!({ "themes": themes })).into_response()
        }
        Err(message) => {
            axum::Json(json!({ "themes": [], "error": message })).into_response()
        }
    }
}

fn percent_query(term: &str) -> String {
    let mut out = String::new();
    for byte in term.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Threads / Archive
// ---------------------------------------------------------------------------

/// Threads grouped by project (project order first, then any thread whose
/// project is missing under its id).
fn thread_groups(projects: &[Project], threads: &[Thread]) -> Vec<(String, Vec<Thread>)> {
    let mut groups: Vec<(String, Vec<Thread>)> = Vec::new();
    for project in projects {
        let owned: Vec<Thread> = threads
            .iter()
            .filter(|thread| thread.project_id == project.id)
            .cloned()
            .collect();
        if !owned.is_empty() {
            let title = if project.name.trim().is_empty() {
                format!("Project #{}", project.id)
            } else {
                project.name.clone()
            };
            groups.push((title, owned));
        }
    }
    for thread in threads {
        if projects
            .iter()
            .any(|project| project.id == thread.project_id)
        {
            continue;
        }
        let title = format!("Project #{}", thread.project_id);
        match groups.iter_mut().find(|(name, _)| *name == title) {
            Some((_, owned)) => owned.push(thread.clone()),
            None => groups.push((title, vec![thread.clone()])),
        }
    }
    groups
}

fn thread_row(locale: &str, thread: &Thread, can_operate: bool, archived_page: bool) -> String {
    let title = if thread.title.trim().is_empty() {
        tr(locale, "untitled_thread")
    } else {
        thread.title.clone()
    };
    let model = thread
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let description = format!(
        "{} · {} · {} · {}",
        esc(&thread.provider),
        model.map_or_else(|| esc(&tr(locale, "default_model")), |model| esc(model)),
        status_pill(&thread.status),
        if thread.writable {
            esc(&tr(locale, "local.writable"))
        } else {
            esc(&tr(locale, "read_only_dash"))
        }
    );
    let control = if can_operate {
        let label = tr(locale, "local.restore_thread");
        let mut forms = format!(
            "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/restore\">\
             <button class=\"btn\" type=\"submit\" aria-label=\"{} {}\">{}</button></form>",
            thread.id,
            esc(&label),
            esc(&title),
            esc(&label)
        );
        if archived_page {
            forms.push_str(&format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/delete\">\
                 <button class=\"btn btn-danger\" type=\"submit\" aria-label=\"Delete {}\">Delete</button></form>",
                thread.id,
                esc(&title)
            ));
        } else {
            let label = tr(locale, "archive_thread");
            forms = format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/archive\">\
                 <button class=\"btn\" type=\"submit\" aria-label=\"{} {}\">{}</button></form>",
                thread.id,
                esc(&label),
                esc(&title),
                esc(&label)
            );
        }
        Some(forms)
    } else {
        None
    };
    settings_row(
        &format!("<a href=\"/?thread={}\">{}</a>", thread.id, esc(&title)),
        Some(&description),
        control.as_deref(),
    )
}

fn render_thread_list(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    path: &'static str,
    label: &'static str,
    can_operate: bool,
    archived_page: bool,
    environment_scope: Option<&str>,
    project_scope: Option<i64>,
) -> SettingsResult {
    let threads: Vec<Thread> = app
        .store
        .threads(archived_page)?
        .into_iter()
        .filter(|thread| project_scope.is_none_or(|id| thread.project_id == id))
        .collect();
    let projects = app.store.projects()?;
    let threads = &threads;
    // Environment scope (upstream's scoped settings): this server hosts
    // one environment (`local`); any other scope answers an honest
    // unknown-scope notice with no rows or forms, as on Projects.
    let scope = environment_scope.map(str::trim).filter(|text| !text.is_empty());
    let scope_known = scope.is_none_or(|text| text == "local");
    let scope_row = if archived_page {
        String::new()
    } else {
        settings_row(
            "Environment",
            Some("local · this server hosts one environment"),
            Some(
                "<form class=\"inline-form\" method=\"get\" action=\"/settings/threads\">\
                 <select name=\"environment\" aria-label=\"Environment scope\">\
                 <option value=\"local\" selected>Local (this server)</option></select> \
                 <button class=\"btn\" type=\"submit\">Scope</button></form>",
            ),
        )
    };
    if !scope_known {
        let notice = settings_row(
            "No threads in this environment",
            Some(&format!(
                "Unknown environment “{}” — this server hosts only the local environment.",
                esc(scope.unwrap_or_default())
            )),
            None,
        );
        let content = format!(
            "{}{}",
            scope_row,
            settings_section("threads-scope", &tr(locale, label), true, &notice)
        );
        return Ok(Html(render_shell(app, theme, locale, path, label, &content)));
    }
    let defaults = if archived_page {
        String::new()
    } else {
        threads_defaults_section(app, can_operate)
    };
    let content = format!("{scope_row}{defaults}{}", if threads.is_empty() {
        let (title, description) = if archived_page {
            (
                tr(locale, "no_archived_threads"),
                tr(locale, "archived_threads_appear_here"),
            )
        } else {
            (
                "No threads".to_string(),
                "Threads will appear here. Create one from the workspace.".to_string(),
            )
        };
        settings_section(
            "threads-empty",
            &tr(locale, label),
            true,
            &settings_row(&title, Some(&description), None),
        )
    } else {
        let mut out = String::new();
        for (index, (project_title, owned)) in thread_groups(&projects, &threads).iter().enumerate()
        {
            let rows: String = owned
                .iter()
                .map(|thread| thread_row(locale, thread, can_operate, archived_page))
                .collect();
            out.push_str(&settings_section(
                &format!("project-{index}"),
                &esc(project_title),
                true,
                &rows,
            ));
        }
        out
    });
    Ok(Html(render_shell(app, theme, locale,
         path, label, &content)))
}

/// Thread defaults (upstream ThreadsSettingsPanel subset with local
/// consumers): the Add Project base directory, and the auto-settle
/// idle window, followed by the general server-scoped sections
/// (`threads_general_sections`).
fn threads_defaults_section(app: &App, can_operate: bool) -> String {
    let settings = ws::merged_server_settings(app).unwrap_or(serde_json::Value::Null);
    let base = settings
        .get("addProjectBaseDirectory")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let days = settings
        .get("sidebarAutoSettleAfterDays")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(7);
    let keep_pr = settings
        .get("sidebarAutoSettleKeepPullRequests")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let control = if can_operate {
        Some(format!(
            "<form class=\"inline-form\" method=\"post\" action=\"/settings/threads/defaults\">\
             <input name=\"add_project_base\" value=\"{}\" placeholder=\"~/\" aria-label=\"Add project base directory\">\
             <input name=\"auto_settle_days\" type=\"number\" min=\"0\" max=\"3650\" value=\"{days}\" aria-label=\"Auto-settle after days\">\
             <label><input type=\"checkbox\" name=\"keep_pull_requests\"{}> Keep threads with a PR</label>\
             <button class=\"btn\" type=\"submit\">Save defaults</button></form>",
            esc(&base),
            if keep_pr { " checked" } else { "" },
        ))
    } else {
        None
    };
    let days_label = format!("<code>{days} days</code>");
    let rows = format!(
        "{}{}",
        settings_row(
            "Add project base directory",
            Some("Leave empty to use \"~/\" when the Add Project browser opens."),
            control.as_deref(),
        ),
        settings_row(
            "Auto-settle",
            Some("Sidebar threads with no activity for this long settle automatically. 0 turns auto-settle off; any new activity un-settles a thread."),
            if can_operate { None } else { Some(&days_label) },
        ),
    );
    format!(
        "{}{}",
        settings_section("thread-defaults", "Thread defaults", true, &rows),
        threads_general_sections(app, can_operate)
    )
}

#[derive(Deserialize)]
struct ThreadsDefaultsForm {
    add_project_base: Option<String>,
    auto_settle_days: Option<String>,
    keep_pull_requests: Option<String>,
}

async fn threads_defaults_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<ThreadsDefaultsForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return match render_thread_list(&app, theme, locale, "/settings/threads", "settings_threads", false, false, None, None) {
            Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
            Err(error) => error.into_response(),
        };
    }
    let days_text = form.auto_settle_days.as_deref().unwrap_or("7").trim();
    let Ok(days) = days_text.parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, Html("Auto-settle days must be a whole number.")).into_response();
    };
    if !(0..=3650).contains(&days) {
        return (StatusCode::BAD_REQUEST, Html("Auto-settle days must be between 0 and 3650.")).into_response();
    }
    let mut patch = serde_json::Map::new();
    patch.insert(
        "addProjectBaseDirectory".to_string(),
        serde_json::Value::String(form.add_project_base.unwrap_or_default().trim().to_string()),
    );
    patch.insert(
        "sidebarAutoSettleAfterDays".to_string(),
        serde_json::Value::Number(days.into()),
    );
    patch.insert(
        "sidebarAutoSettleKeepPullRequests".to_string(),
        serde_json::Value::Bool(form.keep_pull_requests.is_some()),
    );
    match app.store.patch_server_settings(&patch) {
        Ok(()) => Redirect::to("/settings/threads").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!("Could not save thread defaults: {error}")),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Threads: general sections (upstream ThreadsSettingsPanel rows that are
// server-scoped: New projects ghq layout, New threads defaults, Snooze
// presets, Usage limits, Auto-settle on merge, Text generation). This
// server hosts one environment, so scoped rows apply to it directly.
// ---------------------------------------------------------------------------

const THREADS_RUNTIME_MODES: [(&str, &str); 4] = [
    ("approval-required", "Supervised"),
    ("auto-accept-edits", "Auto-accept edits"),
    ("auto", "Auto"),
    ("full-access", "Full access"),
];
const SNOOZE_DAYS: [&str; 9] = [
    "today",
    "tomorrow",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

fn threads_bool(settings: &serde_json::Value, key: &str, default: bool) -> bool {
    settings.get(key).and_then(serde_json::Value::as_bool).unwrap_or(default)
}

fn threads_str(settings: &serde_json::Value, key: &str) -> String {
    settings.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_string()
}

fn provider_catalog_ids() -> Vec<String> {
    crate::provider::providers().iter().map(|p| p.id.to_string()).collect()
}

fn provider_instance_options(selected: &str, empty_label: Option<&str>) -> String {
    let mut out = String::new();
    if let Some(label) = empty_label {
        let mark = if selected.is_empty() { " selected" } else { "" };
        out.push_str(&format!("<option value=\"\"{mark}>{label}</option>"));
    }
    for provider in crate::provider::providers() {
        let mark = if provider.id == selected { " selected" } else { "" };
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            esc(provider.id),
            mark,
            esc(provider.label)
        ));
    }
    out
}

fn model_selection_parts(settings: &serde_json::Value, key: &str) -> (String, String) {
    let Some(selection) = settings.get(key).filter(|v| !v.is_null()) else {
        return (String::new(), String::new());
    };
    (
        selection.get("instanceId").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
        selection.get("model").and_then(serde_json::Value::as_str).unwrap_or_default().to_string(),
    )
}

fn snooze_time_valid(time: &str) -> bool {
    let Some((hour, minute)) = time.split_once(':') else {
        return false;
    };
    hour.len() == 2
        && minute.len() == 2
        && hour.bytes().all(|b| b.is_ascii_digit())
        && minute.bytes().all(|b| b.is_ascii_digit())
        && hour.parse::<u32>().is_ok_and(|h| h <= 23)
        && minute.parse::<u32>().is_ok_and(|m| m <= 59)
}

/// Upstream `DEFAULT_SNOOZE_PRESETS`.
pub(crate) fn default_snooze_presets() -> Vec<Value> {
    vec![
        serde_json::json!({ "kind": "after", "minutes": 60 }),
        serde_json::json!({ "kind": "after", "minutes": 180 }),
        serde_json::json!({ "kind": "at", "day": "today", "time": "18:00" }),
        serde_json::json!({ "kind": "at", "day": "tomorrow", "time": "09:00" }),
        serde_json::json!({ "kind": "at", "day": "monday", "time": "09:00" }),
    ]
}

/// The configured snooze presets, or upstream's defaults when the
/// setting is absent/empty (upstream `DEFAULT_SNOOZE_PRESETS`).
pub(crate) fn snooze_presets_for_app(app: &App) -> Vec<Value> {
    let settings = crate::ws::merged_server_settings(app).unwrap_or_else(|_| serde_json::json!({}));
    let presets = snooze_presets_from(&settings);
    if presets.is_empty() {
        default_snooze_presets()
    } else {
        presets
    }
}

pub(crate) fn snooze_preset_label_pub(preset: &Value) -> String {
    snooze_preset_label(preset)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    // Howard Hinnant's days_from_civil (proleptic Gregorian calendar,
    // days since 1970-01-01).
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Resolve one preset to its wake instant (epoch millis). `at`
/// presets resolve in UTC on this host (the server has no client
/// timezone); a weekday is its next occurrence, today included
/// when the time is still ahead.
pub(crate) fn snooze_preset_until_millis(preset: &Value, now_secs: i64) -> Option<i64> {
    match preset.get("kind").and_then(Value::as_str) {
        Some("after") => {
            let minutes = preset.get("minutes").and_then(Value::as_i64)?;
            (now_secs + minutes * 60).checked_mul(1000)
        }
        Some("at") => {
            let day = preset.get("day").and_then(Value::as_str)?;
            let time = preset.get("time").and_then(Value::as_str)?;
            if !snooze_time_valid(time) {
                return None;
            }
            let (hour, minute) = time.split_once(':')?;
            let time_secs = hour.parse::<i64>().ok()? * 3600 + minute.parse::<i64>().ok()? * 60;
            let today_days = now_secs.div_euclid(86_400);
            let today_weekday = (today_days + 4).rem_euclid(7); // 0 = Sunday
            let weekday_of = |name: &str| match name {
                "sunday" => Some(0),
                "monday" => Some(1),
                "tuesday" => Some(2),
                "wednesday" => Some(3),
                "thursday" => Some(4),
                "friday" => Some(5),
                "saturday" => Some(6),
                _ => None,
            };
            let (delta_days, roll_week) = match day {
                "today" => (0, false),
                "tomorrow" => (1, false),
                other => {
                    let target = weekday_of(other)?;
                    let delta = (target - today_weekday).rem_euclid(7);
                    (delta, true)
                }
            };
            let mut candidate = (today_days + delta_days) * 86_400 + time_secs;
            if candidate <= now_secs {
                candidate += if roll_week { 7 * 86_400 } else { 86_400 };
            }
            candidate.checked_mul(1000)
        }
        _ => None,
    }
}

fn snooze_presets_from(settings: &serde_json::Value) -> Vec<serde_json::Value> {
    let Some(items) = settings.get("snoozePresets").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item.get("kind").and_then(serde_json::Value::as_str) {
            Some("after") => {
                let minutes = item.get("minutes").and_then(serde_json::Value::as_i64)?;
                (1..=43_200).contains(&minutes).then(|| {
                    serde_json::json!({ "kind": "after", "minutes": minutes })
                })
            }
            Some("at") => {
                let day = item.get("day").and_then(serde_json::Value::as_str)?;
                let time = item.get("time").and_then(serde_json::Value::as_str)?;
                (SNOOZE_DAYS.contains(&day) && snooze_time_valid(time)).then(|| {
                    serde_json::json!({ "kind": "at", "day": day, "time": time })
                })
            }
            _ => None,
        })
        .collect()
}

fn snooze_preset_label(preset: &serde_json::Value) -> String {
    match preset.get("kind").and_then(serde_json::Value::as_str) {
        Some("after") => {
            let minutes = preset.get("minutes").and_then(serde_json::Value::as_i64).unwrap_or(0);
            if minutes > 0 && minutes % (24 * 60) == 0 {
                let days = minutes / (24 * 60);
                format!("In {days} {}", if days == 1 { "day" } else { "days" })
            } else if minutes > 0 && minutes % 60 == 0 {
                let hours = minutes / 60;
                format!("In {hours} {}", if hours == 1 { "hour" } else { "hours" })
            } else {
                format!("In {minutes} {}", if minutes == 1 { "minute" } else { "minutes" })
            }
        }
        Some("at") => {
            let day = preset.get("day").and_then(serde_json::Value::as_str).unwrap_or_default();
            let label = match day {
                "today" => "Today".to_string(),
                "tomorrow" => "Tomorrow".to_string(),
                other => {
                    let mut chars = other.chars();
                    match chars.next() {
                        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
                        None => String::new(),
                    }
                }
            };
            format!("{label} {}", preset.get("time").and_then(serde_json::Value::as_str).unwrap_or_default())
        }
        _ => "Preset".to_string(),
    }
}

fn threads_gate(app: &App, principal: &Principal, headers: &HeaderMap) -> Option<Response> {
    if principal.operates() {
        return None;
    }
    let theme = theme_from_headers(headers);
    let locale = locale_for_request(app, headers);
    match render_thread_list(app, theme, locale, "/settings/threads", "settings_threads", false, false, None, None) {
        Ok(html) => Some((StatusCode::FORBIDDEN, html).into_response()),
        Err(error) => Some(error.into_response()),
    }
}

fn threads_patch(app: &App, patch: serde_json::Map<String, serde_json::Value>) -> Response {
    match app.store.patch_server_settings(&patch) {
        Ok(()) => Redirect::to("/settings/threads").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!("Could not save thread settings: {error}")),
        )
            .into_response(),
    }
}

fn threads_bad_request(message: &str) -> Response {
    (StatusCode::BAD_REQUEST, Html(message.to_string())).into_response()
}

fn threads_general_sections(app: &App, can_operate: bool) -> String {
    let settings = ws::merged_server_settings(app).unwrap_or(serde_json::Value::Null);
    let checked = |on: bool| if on { " checked" } else { "" };
    let form_open = "<form class=\"inline-form\" method=\"post\" action=\"/settings/threads/general\">";
    let mut out = String::new();

    // New projects: ghq clone layout.
    let ghq = threads_bool(&settings, "ghqCloneLayout", false);
    let ghq_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"ghq\">\
             <label><input type=\"checkbox\" name=\"ghq_clone_layout\"{}> Clone into host folders</label> \
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            checked(ghq)
        ))
    } else {
        Some(format!("<code>{}</code>", if ghq { "on" } else { "off" }))
    };
    out.push_str(&settings_section(
        "new-projects",
        "New projects",
        true,
        &settings_row(
            "Clone into host folders",
            Some("Clones go to github.com/owner/repo under the folder above, like ghq."),
            ghq_control.as_deref(),
        ),
    ));

    // New threads defaults (upstream ProjectDefaultsSettings, general).
    let (model_instance, model_name) = model_selection_parts(&settings, "defaultModelSelection");
    let (fallback_instance, fallback_name) = model_selection_parts(&settings, "fallbackModelSelection");
    let runtime_mode = threads_str(&settings, "defaultRuntimeMode");
    let runtime_mode = if runtime_mode.is_empty() { "full-access".to_string() } else { runtime_mode };
    let workspace = threads_str(&settings, "defaultThreadEnvMode");
    let model_row = |title: &str,
                     description: &str,
                     section: &str,
                     instance_field: &str,
                     name_field: &str,
                     instance: &str,
                     model: &str,
                     empty_label: &str|
     -> String {
        let control = if can_operate {
            Some(format!(
                "{form_open}<input type=\"hidden\" name=\"section\" value=\"{section}\">\
                 <select name=\"{instance_field}\" aria-label=\"{title} provider\">{}</select>\
                 <input name=\"{name_field}\" value=\"{}\" placeholder=\"Model\" aria-label=\"{title}\">\
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                provider_instance_options(instance, Some(empty_label)),
                esc(model),
            ))
        } else if model.is_empty() {
            Some(format!("<code>{empty_label}</code>"))
        } else {
            Some(format!("<code>{} · {}</code>", esc(instance), esc(model)))
        };
        settings_row(title, Some(description), control.as_deref())
    };
    let permissions_options = THREADS_RUNTIME_MODES
        .iter()
        .map(|(value, label)| {
            let mark = if *value == runtime_mode { " selected" } else { "" };
            format!("<option value=\"{value}\"{mark}>{label}</option>")
        })
        .collect::<String>();
    let permissions_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"permissions\">\
             <select name=\"default_runtime_mode\" aria-label=\"Default permissions\">{permissions_options}</select>\
             <button class=\"btn\" type=\"submit\">Save</button></form>"
        ))
    } else {
        Some(format!("<code>{runtime_mode}</code>"))
    };
    let workspace_options = [
        ("", "Current checkout (default)"),
        ("local", "Current checkout"),
        ("worktree", "New worktree"),
    ]
        .iter()
        .map(|(value, label)| {
            let mark = if *value == workspace { " selected" } else { "" };
            format!("<option value=\"{value}\"{mark}>{label}</option>")
        })
        .collect::<String>();
    let workspace_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"workspace\">\
             <select name=\"default_workspace\" aria-label=\"Default workspace\">{workspace_options}</select>\
             <button class=\"btn\" type=\"submit\">Save</button></form>"
        ))
    } else if workspace.is_empty() {
        Some("<code>Current checkout (default)</code>".to_string())
    } else if workspace == "local" {
        Some("<code>Current checkout</code>".to_string())
    } else {
        Some("<code>New worktree</code>".to_string())
    };
    out.push_str(&settings_section(
        "new-threads",
        "New threads",
        true,
        &format!(
            "{}{}{}{}",
            model_row(
                "Model",
                "Default model for new threads, selected automatically when unset. Projects can override it.",
                "model",
                "model_instance",
                "model_name",
                &model_instance,
                &model_name,
                "Automatic (default)",
            ),
            model_row(
                "Fallback model",
                "Used for new threads when the default model's provider is out of usage.",
                "fallback",
                "fallback_instance",
                "fallback_name",
                &fallback_instance,
                &fallback_name,
                "None",
            ),
            settings_row(
                "Default permissions",
                Some("Default permissions for new threads. Projects can override them."),
                permissions_control.as_deref(),
            ),
            settings_row(
                "Workspace",
                Some("Where new threads start. Projects and their t3.json can override it."),
                workspace_control.as_deref(),
            ),
        ),
    ));

    // Snooze presets.
    let presets = snooze_presets_from(&settings);
    let mut snooze_rows = String::new();
    for (index, preset) in presets.iter().enumerate() {
        let label = snooze_preset_label(preset);
        let control = if can_operate {
            Some(format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/threads/snooze\">\
                 <input type=\"hidden\" name=\"action\" value=\"remove\">\
                 <input type=\"hidden\" name=\"index\" value=\"{index}\">\
                 <button class=\"btn\" type=\"submit\">Remove</button></form>"
            ))
        } else {
            None
        };
        snooze_rows.push_str(&settings_row(&esc(&label), None, control.as_deref()));
    }
    if can_operate {
        let day_options = SNOOZE_DAYS
            .iter()
            .map(|day| format!("<option value=\"{day}\">{}</option>", esc(&snooze_preset_label(&serde_json::json!({"kind":"at","day":day,"time":""})) .trim())))
            .collect::<String>();
        snooze_rows.push_str(&settings_row(
            "Add a preset",
            Some("Up to 8 presets. “In …” snoozes for a duration; a weekday/time snoozes until that local time."),
            Some(&format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/threads/snooze\">\
                 <input type=\"hidden\" name=\"action\" value=\"add\">\
                 <select name=\"kind\" aria-label=\"Preset kind\">\
                 <option value=\"after\">In</option><option value=\"at\">At</option></select>\
                 <input name=\"minutes\" type=\"number\" min=\"1\" max=\"43200\" placeholder=\"Minutes\" aria-label=\"Snooze minutes\">\
                 <select name=\"day\" aria-label=\"Snooze day\">{day_options}</select>\
                 <input name=\"time\" placeholder=\"18:00\" aria-label=\"Snooze time\">\
                 <button class=\"btn\" type=\"submit\">Add preset</button></form>"
            )),
        ));
    }
    out.push_str(&settings_section("snooze", "Snooze", true, &snooze_rows));

    // Usage limits.
    let auto_resume = threads_bool(&settings, "autoResumeLimitedThreads", false);
    let snooze_limited = threads_bool(&settings, "snoozeLimitedThreads", false);
    let usage_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"usage\">\
             <label><input type=\"checkbox\" name=\"auto_resume_limited\"{}> Resume after usage limits</label>\
             <label><input type=\"checkbox\" name=\"snooze_limited\"{}> Snooze until limits reset</label>\
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            checked(auto_resume),
            checked(snooze_limited),
        ))
    } else {
        Some(format!(
            "<code>resume: {}, snooze: {}</code>",
            if auto_resume { "on" } else { "off" },
            if snooze_limited { "on" } else { "off" },
        ))
    };
    out.push_str(&settings_section(
        "usage-limits",
        "Usage limits",
        true,
        &settings_row(
            "Limited threads",
            Some("Automatically resume threads when their usage limits reset, and snooze limited threads until the reset. You can cancel auto-resume in each thread."),
            usage_control.as_deref(),
        ),
    ));

    // Auto-settle on merge (the idle window itself is the form above).
    let on_merge = threads_bool(&settings, "sidebarAutoSettleOnMerge", true);
    let on_merge_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"auto-settle\">\
             <label><input type=\"checkbox\" name=\"auto_settle_on_merge\"{}> Auto-settle merged threads</label> \
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            checked(on_merge)
        ))
    } else {
        Some(format!("<code>{}</code>", if on_merge { "on" } else { "off" }))
    };
    out.push_str(&settings_section(
        "auto-settle",
        "Auto-settle",
        true,
        &settings_row(
            "Auto-settle merged threads",
            Some("Settle a thread when its pull request merges. Closed pull requests still settle automatically."),
            on_merge_control.as_deref(),
        ),
    ));

    // Text generation.
    let (textgen_instance, textgen_model) =
        model_selection_parts(&settings, "textGenerationModelSelection");
    let textgen_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"textgen\">\
             <select name=\"textgen_instance\" aria-label=\"Text generation provider\">{}</select>\
             <input name=\"textgen_model\" value=\"{}\" placeholder=\"Model\" aria-label=\"Text generation model\">\
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            provider_instance_options(&textgen_instance, None),
            esc(&textgen_model),
        ))
    } else {
        Some(format!("<code>{} · {}</code>", esc(&textgen_instance), esc(&textgen_model)))
    };
    let title_instructions = threads_str(&settings, "threadTitleInstructions");
    let title_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"title\">\
             <textarea name=\"thread_title_instructions\" rows=\"4\" placeholder=\"Keep titles to a few words. Lead with the main subject.\" aria-label=\"Thread title instructions\">{}</textarea>\
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            esc(&title_instructions),
        ))
    } else if title_instructions.is_empty() {
        None
    } else {
        Some(format!("<code>{}</code>", esc(&title_instructions)))
    };
    let streaming = threads_str(&settings, "responseStreamingMode");
    let streaming = if streaming == "turn" { "turn" } else { "paragraph" };
    let streaming_description = if streaming == "turn" {
        "Text appears once the agent finishes its turn."
    } else {
        "Each paragraph or code block appears as soon as it is complete."
    };
    let streaming_options = [("turn", "Wait for the full response"), ("paragraph", "Show finished paragraphs")]
        .iter()
        .map(|(value, label)| {
            let mark = if *value == streaming { " selected" } else { "" };
            format!("<option value=\"{value}\"{mark}>{label}</option>")
        })
        .collect::<String>();
    let streaming_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"streaming\">\
             <select name=\"response_streaming\" aria-label=\"Response streaming\">{streaming_options}</select>\
             <button class=\"btn\" type=\"submit\">Save</button></form>"
        ))
    } else {
        Some(format!("<code>{streaming}</code>"))
    };
    out.push_str(&settings_section(
        "text-generation",
        "Text generation",
        true,
        &format!(
            "{}{}{}",
            settings_row(
                "Text generation model",
                Some("For thread titles and other generated text. Workbench stores the selection here; generation drivers are not run by this host."),
                textgen_control.as_deref(),
            ),
            settings_row(
                "Thread title instructions",
                Some("Appended to the prompt for new and regenerated thread titles."),
                title_control.as_deref(),
            ),
            settings_row("Response streaming", Some(streaming_description), streaming_control.as_deref()),
        ),
    ));
    out
}

#[derive(Deserialize)]
struct ThreadsGeneralForm {
    section: Option<String>,
    ghq_clone_layout: Option<String>,
    model_instance: Option<String>,
    model_name: Option<String>,
    fallback_instance: Option<String>,
    fallback_name: Option<String>,
    default_runtime_mode: Option<String>,
    default_workspace: Option<String>,
    auto_resume_limited: Option<String>,
    snooze_limited: Option<String>,
    auto_settle_on_merge: Option<String>,
    textgen_instance: Option<String>,
    textgen_model: Option<String>,
    thread_title_instructions: Option<String>,
    response_streaming: Option<String>,
}

/// Build a `{instanceId, model}` selection (or null when both fields are
/// empty), validating the instance against the provider catalog.
fn build_model_selection(
    instance: Option<&str>,
    model: Option<&str>,
    empty_is_null: bool,
) -> Result<serde_json::Value, String> {
    let instance = instance.unwrap_or_default().trim();
    let model = model.unwrap_or_default().trim();
    if instance.is_empty() && model.is_empty() {
        if empty_is_null {
            return Ok(serde_json::Value::Null);
        }
        return Err("Choose a provider instance and a model.".to_string());
    }
    if model.is_empty() {
        return Err("Choose a model, or clear both fields to unset it.".to_string());
    }
    if instance.is_empty() {
        return Err("Choose a provider instance for this model.".to_string());
    }
    if !provider_catalog_ids().iter().any(|id| id == instance) {
        return Err(format!("Unknown provider instance “{instance}”."));
    }
    Ok(serde_json::json!({ "instanceId": instance, "model": model }))
}

async fn threads_general_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<ThreadsGeneralForm>,
) -> Response {
    if let Some(forbidden) = threads_gate(&app, &principal, &headers) {
        return forbidden;
    }
    let section = form.section.as_deref().unwrap_or_default().trim();
    let mut patch = serde_json::Map::new();
    match section {
        "ghq" => {
            patch.insert(
                "ghqCloneLayout".to_string(),
                serde_json::Value::Bool(form.ghq_clone_layout.is_some()),
            );
        }
        "model" | "fallback" => {
            let (instance, model, key) = if section == "model" {
                (form.model_instance.as_deref(), form.model_name.as_deref(), "defaultModelSelection")
            } else {
                (
                    form.fallback_instance.as_deref(),
                    form.fallback_name.as_deref(),
                    "fallbackModelSelection",
                )
            };
            match build_model_selection(instance, model, true) {
                Ok(selection) => {
                    patch.insert(key.to_string(), selection);
                }
                Err(message) => return threads_bad_request(&message),
            }
        }
        "permissions" => {
            let mode = form.default_runtime_mode.as_deref().unwrap_or_default().trim();
            if !THREADS_RUNTIME_MODES.iter().any(|(value, _)| *value == mode) {
                return threads_bad_request("Choose a default permission mode.");
            }
            patch.insert("defaultRuntimeMode".to_string(), serde_json::Value::String(mode.to_string()));
        }
        "workspace" => {
            let workspace = form.default_workspace.as_deref().unwrap_or_default().trim();
            let value = match workspace {
                "" => serde_json::Value::Null,
                "local" | "worktree" => serde_json::Value::String(workspace.to_string()),
                _ => return threads_bad_request("Choose Current checkout or New worktree workspace."),
            };
            patch.insert("defaultThreadEnvMode".to_string(), value);
        }
        "usage" => {
            patch.insert(
                "autoResumeLimitedThreads".to_string(),
                serde_json::Value::Bool(form.auto_resume_limited.is_some()),
            );
            patch.insert(
                "snoozeLimitedThreads".to_string(),
                serde_json::Value::Bool(form.snooze_limited.is_some()),
            );
        }
        "auto-settle" => {
            patch.insert(
                "sidebarAutoSettleOnMerge".to_string(),
                serde_json::Value::Bool(form.auto_settle_on_merge.is_some()),
            );
        }
        "textgen" => {
            let selection = match build_model_selection(
                form.textgen_instance.as_deref(),
                form.textgen_model.as_deref(),
                false,
            ) {
                Ok(selection) => selection,
                Err(message) => return threads_bad_request(&message),
            };
            // Keep the stored trait options only when the same
            // instance+model stays selected (upstream's picker rewrites
            // them through its traits control; there is none here).
            let settings = ws::merged_server_settings(&app).unwrap_or(serde_json::Value::Null);
            let (current_instance, current_model) =
                model_selection_parts(&settings, "textGenerationModelSelection");
            let mut selection = selection;
            let keep_options = settings
                .get("textGenerationModelSelection")
                .filter(|_| {
                    current_instance == selection["instanceId"].as_str().unwrap_or_default()
                        && current_model == selection["model"].as_str().unwrap_or_default()
                })
                .and_then(|current| current.get("options").cloned())
                .unwrap_or_else(|| serde_json::json!([]));
            selection["options"] = keep_options;
            patch.insert("textGenerationModelSelection".to_string(), selection);
        }
        "title" => {
            patch.insert(
                "threadTitleInstructions".to_string(),
                serde_json::Value::String(
                    form.thread_title_instructions.unwrap_or_default().trim().to_string(),
                ),
            );
        }
        "streaming" => {
            let mode = form.response_streaming.as_deref().unwrap_or_default().trim();
            if !matches!(mode, "turn" | "paragraph") {
                return threads_bad_request("Choose a response streaming mode.");
            }
            patch.insert(
                "responseStreamingMode".to_string(),
                serde_json::Value::String(mode.to_string()),
            );
        }
        _ => return threads_bad_request("Unknown thread settings section."),
    }
    threads_patch(&app, patch)
}

#[derive(Deserialize)]
struct ThreadsSnoozeForm {
    action: Option<String>,
    kind: Option<String>,
    minutes: Option<String>,
    day: Option<String>,
    time: Option<String>,
    index: Option<String>,
}

async fn threads_snooze_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<ThreadsSnoozeForm>,
) -> Response {
    if let Some(forbidden) = threads_gate(&app, &principal, &headers) {
        return forbidden;
    }
    let settings = ws::merged_server_settings(&app).unwrap_or(serde_json::Value::Null);
    let mut presets = snooze_presets_from(&settings);
    match form.action.as_deref().unwrap_or_default().trim() {
        "add" => {
            if presets.len() >= 8 {
                return threads_bad_request("Snooze presets are capped at 8.");
            }
            let preset = match form.kind.as_deref().unwrap_or_default().trim() {
                "after" => {
                    let minutes = form
                        .minutes
                        .as_deref()
                        .unwrap_or_default()
                        .trim()
                        .parse::<i64>()
                        .map_err(|_| "Snooze minutes must be a whole number between 1 and 43200.".to_string());
                    match minutes {
                        Ok(minutes) if (1..=43_200).contains(&minutes) => {
                            serde_json::json!({ "kind": "after", "minutes": minutes })
                        }
                        _ => {
                            return threads_bad_request(
                                "Snooze minutes must be a whole number between 1 and 43200.",
                            )
                        }
                    }
                }
                "at" => {
                    let day = form.day.as_deref().unwrap_or_default().trim();
                    let time = form.time.as_deref().unwrap_or_default().trim();
                    if !SNOOZE_DAYS.contains(&day) {
                        return threads_bad_request("Choose a snooze day.");
                    }
                    if !snooze_time_valid(time) {
                        return threads_bad_request("Snooze time must be HH:MM within one day.");
                    }
                    serde_json::json!({ "kind": "at", "day": day, "time": time })
                }
                _ => return threads_bad_request("Choose an “In …” or “At …” preset."),
            };
            presets.push(preset);
        }
        "remove" => {
            let index = match form.index.as_deref().unwrap_or_default().trim().parse::<usize>() {
                Ok(index) if index < presets.len() => index,
                _ => return threads_bad_request("No snooze preset at that position."),
            };
            presets.remove(index);
        }
        _ => return threads_bad_request("Unknown snooze action."),
    }
    let mut patch = serde_json::Map::new();
    patch.insert(
        "snoozePresets".to_string(),
        serde_json::Value::Array(presets),
    );
    threads_patch(&app, patch)
}

/// One percent-decoded query parameter (`+` reads as a space), mirroring
/// the Projects page scope parse.
fn query_param(req: &Request, name: &str) -> Option<String> {
    req.uri().query().and_then(|query| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| {
                let mut decoded = String::new();
                let mut chars = value.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '+' {
                        decoded.push(' ');
                    } else if c == '%' {
                        let hex: String = chars.by_ref().take(2).collect();
                        match u8::from_str_radix(&hex, 16) {
                            Ok(byte) => decoded.push(byte as char),
                            Err(_) => {
                                decoded.push('%');
                                decoded.push_str(&hex);
                            }
                        }
                    } else {
                        decoded.push(c);
                    }
                }
                decoded
            })
        })
    })
}

async fn threads_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let can_operate = principal(&req).is_some_and(Principal::operates);
    let scope = query_param(&req, "environment");
    let project_scope = query_param(&req, "project").and_then(|text| text.trim().parse::<i64>().ok());
    render_thread_list(
        &app,
        theme,
        locale,
        "/settings/threads",
        "settings_threads",
        can_operate,
        false,
        scope.as_deref(),
        project_scope,
    )
}

async fn archived_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let can_operate = principal(&req).is_some_and(Principal::operates);
    render_thread_list(
        &app,
        theme,
        locale,
        "/settings/archived",
        "settings_archive",
        can_operate,
        true,
        None,
        None,
    )
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct ProvidersQuery {
    registry: Option<bool>,
    query: Option<String>,
}

async fn providers_page(
    State(app): State<App>,
    Query(query): Query<ProvidersQuery>,
    req: Request,
) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let providers = provider::providers();
    let rows = if providers.is_empty() {
        settings_row(
            &tr(locale, "no_providers"),
            Some("No providers are configured on this host."),
            None,
        )
    } else {
        let mut out = String::new();
        for item in &providers {
            let (status, label) = if item.available {
                ("available", tr(locale, "available"))
            } else {
                ("unavailable", tr(locale, "unavailable"))
            };
            let control = format!("<span class=\"pill\" data-status=\"{status}\">{label}</span>");
            let description = format!("<code>{}</code> · {}", esc(item.command), esc(item.id));
            out.push_str(&settings_row(
                &esc(item.label),
                Some(&description),
                Some(&control),
            ));
        }
        out
    };
    let hint = "<p class=\"form-hint\">Availability is checked on this host \
                when the page loads.</p>";
    let content = format!(
        r#"<p class="settings-provider-actions"><a class="btn" href="/settings/providers?registry=true">Browse ACP Registry</a></p>{}{hint}"#,
        settings_section("providers", &tr(locale, "settings_providers"), true, &rows)
    );
    let dialog = if query.registry == Some(true) {
        let search = crate::acp_registry::Search { query: query.query.unwrap_or_default(), limit: None };
        let result = app.acp_catalog.search(&search).await;
        Some(acp_registry_dialog(locale, &search.query, result))
    } else {
        None
    };
    Ok(Html(render_shell_with_dialog(
        &app,
        theme,
        locale,
        "/settings/providers",
        "settings_providers",
        &content,
        dialog.as_deref(),
    )))
}

fn acp_registry_dialog(
    locale: &str,
    query: &str,
    result: Result<crate::acp_registry::SearchResult, String>,
) -> String {
    let mut content = format!(
        r#"<div class="acp-registry-overlay">
<section class="acp-registry-dialog" role="dialog" aria-modal="true" aria-labelledby="acp-registry-title">
<header><h2 id="acp-registry-title">ACP Registry</h2>
<a class="icon-control" href="/settings/providers" aria-label="Close ACP Registry" title="Close ACP Registry">{}</a></header>
<form method="get" action="/settings/providers" role="search">
<input type="hidden" name="registry" value="true">
<input type="search" name="query" maxlength="120" placeholder="Search agents…" aria-label="Search ACP Registry" value="{}" autofocus>
<button class="btn">{}</button></form>"#,
        crate::web::symbol("close"),
        esc(query),
        esc(&tr(locale, "search")),
    );
    match result {
        Err(error) => {
            write!(content, r#"<p role="alert" class="acp-registry-status">{}</p>"#, esc(&error)).unwrap();
        }
        Ok(result) if result.agents.is_empty() => {
            content.push_str(r#"<p role="status" class="acp-registry-status">No compatible agents found.</p>"#);
        }
        Ok(result) => {
            content.push_str(r#"<ul class="acp-registry-results" aria-label="Compatible agents">"#);
            for result in result.agents {
                let agent = result.agent;
                let link = agent.website.as_ref().or(agent.repository.as_ref());
                write!(content, r#"<li><div><strong>{}</strong><span class="pill">{}</span></div><p>{}</p>"#,
                    esc(&agent.name), esc(&agent.version), esc(&agent.description)).unwrap();
                if let Some(url) = link {
                    write!(content, r#"<a href="{}" target="_blank" rel="noreferrer">Provider details</a>"#, esc(url)).unwrap();
                }
                content.push_str("</li>");
            }
            content.push_str("</ul>");
        }
    }
    content.push_str("</section></div>");
    content
}

// ---------------------------------------------------------------------------
// Sharing & access / About / pending sections
// ---------------------------------------------------------------------------

async fn labs_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let on = crate::workflows::enabled(&app);
    let control = if principal(&req).is_some_and(Principal::administers) {
        let (true_selected, false_selected) = if on {
            (" selected", "")
        } else {
            ("", " selected")
        };
        Some(format!(
            "<form method=\"post\" action=\"/workflows/enable\">\
             <input type=\"hidden\" name=\"next\" value=\"/settings/labs\">\
             <label>{workflows_word} <select name=\"enabled\">\
             <option value=\"true\"{true_selected}>{on_word}</option>\
             <option value=\"false\"{false_selected}>{off_word}</option></select></label> \
             <button type=\"submit\">{save_word}</button></form>",
            workflows_word = esc(&tr(locale, "workflows")),
            on_word = esc(&tr(locale, "on")),
            off_word = esc(&tr(locale, "off")),
            save_word = esc(&tr(locale, "save")),
        ))
    } else {
        None
    };
    let row = settings_row(
        &tr(locale, "workflows"),
        Some(
            "Run multi-step workflows from files in the <a href=\"/workflows?definitions=true\">workflows folder</a> \
             of this server's home. While off, nothing in that folder runs; runs wait until it is on again.",
        ),
        control.as_deref(),
    );
    let admin = principal(&req).is_some_and(Principal::administers);
    let settings = ws::merged_server_settings(&app).unwrap_or(serde_json::Value::Null);
    let toggle_row = |title: &str, description: &str, key: &str, enabled: bool| {
        let control = if admin {
            let (true_selected, false_selected) = if enabled {
                (" selected", "")
            } else {
                ("", " selected")
            };
            Some(format!(
                "<form method=\"post\" action=\"/settings/labs/toggle\">\
                 <input type=\"hidden\" name=\"key\" value=\"{key}\">\
                 <select name=\"enabled\" aria-label=\"{}\">\
                 <option value=\"true\"{true_selected}>On</option>\
                 <option value=\"false\"{false_selected}>Off</option></select>\
                 <button type=\"submit\">Save</button></form>",
                esc(title)
            ))
        } else {
            None
        };
        settings_row(title, Some(description), control.as_deref())
    };
    let boring = boring_sidebar_from_headers(req.headers());
    let guest_on = settings
        .get("guestSharingEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let gateway_on = settings
        .get("mcpGatewayEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let skipped_kept = settings
        .get("workflowSkippedRunsKept")
        .and_then(Value::as_i64)
        .unwrap_or(500);
    let skipped_control = if admin {
        Some(format!(
            "<form method=\"post\" action=\"/settings/labs/skipped-runs\">\
             <input type=\"number\" name=\"kept\" min=\"0\" max=\"10000\" value=\"{skipped_kept}\" aria-label=\"Skipped runs kept\">\
             <button type=\"submit\">Save</button></form>"
        ))
    } else {
        None
    };
    let rows = format!(
        "{}{}{}{}{}",
        toggle_row(
            "Boring sidebar",
            "Group sidebar threads into project folders. Pinned threads stay on top, and Working and Settled stay below the folders.",
            "boring",
            boring,
        ),
        toggle_row(
            "Guest links",
            "Share a thread with a guest who watches it live in a browser and sends messages you approve.",
            "guest",
            guest_on,
        ),
        toggle_row(
            "MCP gateway",
            "Agents reach HTTP MCP servers through this server, which signs them in and keeps the sign-in out of the agent's config.",
            "gateway",
            gateway_on,
        ),
        row,
        settings_row(
            "Workflow skipped runs kept",
            Some("How many skipped runs each workflow keeps in its history. Older skipped runs are deleted; runs that did something are always kept."),
            skipped_control.as_deref(),
        ),
    );
    let content = settings_section("labs", &tr(locale, "settings_labs"), true, &rows);
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/labs",
        "settings_labs",
        &content,
    )))
}

#[derive(Deserialize)]
struct LabsToggleForm {
    key: String,
    enabled: String,
}

async fn labs_toggle_form(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<LabsToggleForm>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    let enabled = match form.enabled.trim() {
        "true" => true,
        "false" => false,
        _ => return (StatusCode::BAD_REQUEST, "enabled must be true or false").into_response(),
    };
    let secure = uri.scheme_str() == Some("https")
        || headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(',')
                    .next()
                    .is_some_and(|proto| proto.trim() == "https")
            });
    let mut response = Redirect::to("/settings/labs").into_response();
    match form.key.as_str() {
        "boring" => {
            response.headers_mut().append(
                header::SET_COOKIE,
                pref_set_cookie(BORING_SIDEBAR_COOKIE, if enabled { "1" } else { "0" }, secure),
            );
        }
        "guest" | "gateway" => {
            let key = if form.key == "guest" {
                "guestSharingEnabled"
            } else {
                "mcpGatewayEnabled"
            };
            let mut patch = serde_json::Map::new();
            patch.insert(key.to_string(), serde_json::Value::Bool(enabled));
            if let Err(error) = app.store.patch_server_settings(&patch) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not save the lab toggle: {error:#}"),
                )
                    .into_response();
            }
        }
        _ => return (StatusCode::BAD_REQUEST, "unknown lab toggle").into_response(),
    }
    response
}

#[derive(Deserialize)]
struct SkippedRunsForm {
    kept: String,
}

async fn labs_skipped_runs_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<SkippedRunsForm>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    let Ok(kept) = form.kept.trim().parse::<i64>() else {
        return (StatusCode::BAD_REQUEST, "kept must be a whole number").into_response();
    };
    if !(0..=10_000).contains(&kept) {
        return (StatusCode::BAD_REQUEST, "kept must be between 0 and 10000").into_response();
    }
    let mut patch = serde_json::Map::new();
    patch.insert(
        "workflowSkippedRunsKept".to_string(),
        serde_json::Value::Number(kept.into()),
    );
    match app.store.patch_server_settings(&patch) {
        Ok(()) => Redirect::to("/settings/labs").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save skipped-runs retention: {error:#}"),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct ConnectionRevokeForm {
    session_id: i64,
}

async fn connections_revoke_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ConnectionRevokeForm>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    match app.auth.devices.revoke(form.session_id) {
        Ok(true) => Redirect::to("/settings/connections").into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Device session not found").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not revoke the session: {error:#}"),
        )
            .into_response(),
    }
}

async fn access_page(State(app): State<App>, req: Request) -> SettingsResult {
    let headers = req.headers().clone();
    render_access_settings(&app, &headers, principal(&req), None)
}

#[derive(Deserialize)]
struct AccessPairingForm {
    label: String,
    #[serde(default)]
    access: Option<String>,
}

async fn access_pairings_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<AccessPairingForm>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    // Same label rule as the /access issuer (auth::issue).
    let label = form.label.trim();
    if label.is_empty() || label.len() > 80 || label.chars().any(char::is_control) {
        return (
            StatusCode::BAD_REQUEST,
            "Use a device label of up to 80 bytes on one line",
        )
            .into_response();
    }
    let grant = match form.access.as_deref() {
        Some("operator") => crate::devices::Grant::Operator,
        _ => crate::devices::Grant::ReadOnly,
    };
    match app.auth.devices.issue(label, grant) {
        Ok(invite) => match render_access_settings(&app, &headers, Some(principal), Some(&invite)) {
            Ok(html) => html.into_response(),
            Err(error) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Could not render device access: {error:?}"),
            )
                .into_response(),
        },
        Err(error) => (
            StatusCode::BAD_REQUEST,
            format!("Could not create pairing code: {error:#}"),
        )
            .into_response(),
    }
}

async fn access_pairing_revoke_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    match app.auth.devices.revoke_pairing(id) {
        Ok(true) => Redirect::to("/settings/access").into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Pairing code not found").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not revoke the pairing code: {error:#}"),
        )
            .into_response(),
    }
}

async fn access_device_revoke_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath(id): RoutePath<i64>,
) -> Response {
    if !principal.administers() {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    match app.auth.devices.revoke(id) {
        Ok(true) => Redirect::to("/settings/access").into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "Device session not found").into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not revoke the device session: {error:#}"),
        )
            .into_response(),
    }
}

/// Settings → Access body (upstream `ConnectionsSettings` view="access"
/// core: who may reach this environment — pairing links + authorized
/// clients inline). The upstream view's Connect-approval /
/// network-access / WSL / environment-picker subsections are not part
/// of this build (owner-gated subsystems elsewhere in the tracker).
fn render_access_settings(
    app: &App,
    headers: &HeaderMap,
    principal: Option<Principal>,
    invite: Option<&crate::devices::PairingCredential>,
) -> SettingsResult {
    let theme = theme_from_headers(headers);
    let locale = locale_for_request(app, headers);
    let mut content = String::new();
    if can_manage_access(app, principal) {
        let mut pair_html = String::new();
        if let Some(invite) = invite {
            pair_html.push_str(&format!(
                "<p role=\"status\">Enter this code on the other device within 10 minutes.</p><p><code>{}</code></p>",
                esc(&invite.code)
            ));
        }
        pair_html.push_str(
            "<form class=\"stacked-form\" method=\"post\" action=\"/settings/access/pairings\">             <label>Device label <input name=\"label\" required maxlength=\"80\"></label>              <label>Access <select name=\"access\"><option value=\"read-only\">Read-only</option>              <option value=\"operator\">Operator</option></select></label>              <p class=\"form-hint\">Operators can run agents and terminal commands on this host.</p>              <button class=\"btn btn-primary\" type=\"submit\">Create pairing code</button></form>",
        );
        content.push_str(&settings_section("pair-device", "Pair a device", true, &pair_html));
        let mut codes_html = String::new();
        match app.auth.devices.list_pairings() {
            Ok(pairings) if pairings.is_empty() => {
                codes_html.push_str("<p class=\"form-hint\">No outstanding codes.</p>");
            }
            Ok(pairings) => {
                for pairing in &pairings {
                    let control = format!(
                        "<form class=\"inline-form\" method=\"post\" action=\"/settings/access/pairings/{}/revoke\">                         <button class=\"btn\" type=\"submit\">Revoke code</button></form>",
                        pairing.id
                    );
                    codes_html.push_str(&settings_row(
                        &esc(&pairing.label),
                        Some(&format!(
                            "{} · expires {}",
                            esc(pairing.access.as_str()),
                            esc(&iso_utc(pairing.expires_at))
                        )),
                        Some(&control),
                    ));
                }
            }
            Err(_) => {
                codes_html.push_str("<p class=\"form-hint\">Could not load outstanding codes.</p>");
            }
        }
        content.push_str(&settings_section("outstanding-codes", "Outstanding codes", true, &codes_html));
        let mut clients_html = String::new();
        match app.auth.devices.list() {
            Ok(devices) if devices.is_empty() => {
                clients_html.push_str("<p class=\"form-hint\">No authorized clients.</p>");
            }
            Ok(devices) => {
                for device in &devices {
                    let control = format!(
                        "<form class=\"inline-form\" method=\"post\" action=\"/settings/access/devices/{}/revoke\">                         <button class=\"btn\" type=\"submit\">Revoke device</button></form>",
                        device.id
                    );
                    clients_html.push_str(&settings_row(
                        &esc(&device.label),
                        Some(&format!(
                            "{} · last seen {}",
                            esc(device.access.as_str()),
                            esc(&iso_utc(device.last_seen_at))
                        )),
                        Some(&control),
                    ));
                }
            }
            Err(_) => {
                clients_html.push_str("<p class=\"form-hint\">Could not load authorized clients.</p>");
            }
        }
        content.push_str(&settings_section("authorized-clients", "Authorized clients", true, &clients_html));
    } else if app.auth.requires_token() {
        let row = settings_row(
            &tr(locale, "local.device_access"),
            Some("Device access requires administrator access."),
            None,
        );
        content.push_str(&settings_section(
            "access",
            &tr(locale, "settings_sharing_access"),
            true,
            &row,
        ));
    } else {
        let row = settings_row(
            &tr(locale, "local.device_access"),
            Some(
                "Device access requires token authentication on the host, so                  there is nothing to manage here.",
            ),
            None,
        );
        content.push_str(&settings_section(
            "access",
            &tr(locale, "settings_sharing_access"),
            true,
            &row,
        ));
    }
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/access",
        "settings_sharing_access",
        &content,
    )))
}


async fn about_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let row = settings_row(
        &tr(locale, "version"),
        Some(&tr(locale, "current_version_description")),
        Some(&format!("<code>{}</code>", esc(env!("CARGO_PKG_VERSION")))),
    );
    let welcome_row = settings_row(
        "Welcome page",
        Some("See your agents, import projects, and set up your phone."),
        Some("<a class=\"btn\" href=\"/welcome\">Open</a>"),
    );
    let legal_rows = format!(
        "{}{}",
        settings_row(
            "Privacy policy",
            Some("How we handle your data, including the pseudonymous product usage data T3 Code collects."),
            Some("<a class=\"btn\" href=\"https://t3.codes/privacy-policy\" target=\"_blank\" rel=\"noreferrer noopener\">View policy</a>"),
        ),
        settings_row(
            "Open-source licenses",
            Some("Notices for dependencies, assets, and optional tools used by T3 Code."),
            Some("<a class=\"btn\" href=\"/settings/open-source-licenses\">View licenses</a>"),
        ),
    );
    let content = format!(
        "{}{}",
        settings_section("about", "App", true, &format!("{row}{welcome_row}")),
        settings_section("legal", "Legal", true, &legal_rows),
    );
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/about",
        "settings_about",
        &content,
    )))
}

fn can_operate(req: &Request) -> bool {
    principal(req).is_some_and(Principal::operates)
}

fn settings_alert(error: Option<&str>) -> String {
    error.map_or_else(String::new, |message| {
        format!("<p class=\"form-hint\" role=\"alert\">{}</p>", esc(message))
    })
}

/// Upstream's beta route was renamed to Labs (empty page redirecting
/// there); mirror the redirect instead of falling into the catch-all.
async fn beta_redirect() -> Redirect {
    Redirect::to("/settings/labs")
}

// ---------------------------------------------------------------------------
// Scheduled tasks (global view over the per-thread schedule store)
// ---------------------------------------------------------------------------

fn schedule_title(prompt: &str) -> String {
    prompt
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or("Scheduled prompt")
        .chars()
        .take(200)
        .collect()
}

fn render_scheduled_tasks(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    operate: bool,
    error: Option<&str>,
) -> SettingsResult {
    let schedules = app.store.all_schedules()?;
    let alert = settings_alert(error);
    let mut rows = String::new();
    if schedules.is_empty() {
        rows.push_str(&settings_row(
            &tr(locale, "no_scheduled_tasks"),
            Some("Schedules created for any thread will appear here."),
            None,
        ));
    }
    for schedule in &schedules {
        let thread = app.store.thread(schedule.thread_id).ok().flatten();
        let thread_title = thread
            .as_ref()
            .map(|thread| {
                if thread.title.trim().is_empty() {
                    format!("Thread #{}", thread.id)
                } else {
                    thread.title.clone()
                }
            })
            .unwrap_or_else(|| format!("Thread #{}", schedule.thread_id));
        let kind = if schedule.webhook_token.is_some() {
            format!("Webhook · <code>/api/hooks/{}/{}</code>", schedule.id, schedule.webhook_token.as_deref().unwrap_or_default())
        } else {
            match schedule.interval_seconds {
                Some(seconds) if seconds > 0 => format!("Every {seconds} seconds"),
                _ => format!("Once · {}", iso_utc(schedule.next_at)),
            }
        };
        let state = if schedule.enabled { "Scheduled" } else { "Inactive" };
        let description = format!(
            "<a href=\"/?thread={}\">{}</a> · {} · {}",
            schedule.thread_id,
            esc(&thread_title),
            esc(&kind.replace("<code>", "").replace("</code>", "")),
            status_pill(state),
        );
        let description = if schedule.webhook_token.is_some() {
            // Keep the webhook path readable as code, not as link text.
            format!(
                "<a href=\"/?thread={}\">{}</a> · Webhook · <code>{}</code> · {}",
                schedule.thread_id,
                esc(&thread_title),
                esc(&format!(
                    "/api/hooks/{}/{}",
                    schedule.id,
                    schedule.webhook_token.as_deref().unwrap_or_default()
                )),
                status_pill(state),
            )
        } else {
            description
        };
        let control = if operate {
            let (next_enabled, verb) = if schedule.enabled {
                ("false", tr(locale, "disable"))
            } else {
                ("true", tr(locale, "enable"))
            };
            Some(format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/scheduled-tasks/toggle\">\
                 <input type=\"hidden\" name=\"schedule_id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"thread_id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"enabled\" value=\"{}\">\
                 <button class=\"btn\" type=\"submit\">{verb}</button></form> \
                 <form class=\"inline-form\" method=\"post\" action=\"/settings/scheduled-tasks/delete\">\
                 <input type=\"hidden\" name=\"schedule_id\" value=\"{}\">\
                 <input type=\"hidden\" name=\"thread_id\" value=\"{}\">\
                 <button class=\"btn\" type=\"submit\">{delete_word}</button></form>",
                schedule.id, schedule.thread_id, next_enabled, schedule.id, schedule.thread_id, delete_word = esc(&tr(locale, "delete")),
            ))
        } else {
            None
        };
        rows.push_str(&settings_row(
            &esc(&schedule_title(&schedule.prompt)),
            Some(&description),
            control.as_deref(),
        ));
    }
    let mut content = format!(
        "{}{}",
        alert,
        settings_section("scheduled-tasks", &tr(locale, "settings_scheduled_tasks"), true, &rows)
    );
    if operate {
        let threads = app.store.threads(false)?;
        let mut options = String::new();
        for thread in &threads {
            let title = if thread.title.trim().is_empty() {
                format!("Thread #{}", thread.id)
            } else {
                thread.title.clone()
            };
            write!(
                options,
                "<option value=\"{}\">{}</option>",
                thread.id,
                esc(&title)
            )
            .unwrap();
        }
        let form = format!(
            "<form method=\"post\" action=\"/settings/scheduled-tasks/create\">\
             <label>Thread <select name=\"thread_id\" required>{options}</select></label> \
             <label>Prompt <textarea name=\"prompt\" rows=\"3\" required></textarea></label> \
             <label>Delay in seconds <input type=\"number\" name=\"delay_seconds\" min=\"0\" max=\"31536000\" value=\"300\" required></label> \
             <label>Repeat <select name=\"interval_seconds\">\
             <option value=\"0\">Once</option><option value=\"900\">Every 15 minutes</option>\
             <option value=\"3600\">Every hour</option><option value=\"86400\">Every day</option>\
             <option value=\"604800\">Every week</option></select></label> \
             <button class=\"btn\" type=\"submit\">Schedule prompt</button></form>"
        );
        content.push_str(&settings_section("scheduled-tasks-new", "New schedule", true, &form));
    }
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/scheduled-tasks",
        "settings_scheduled_tasks",
        &content,
    )))
}

async fn scheduled_tasks_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    render_scheduled_tasks(&app, theme, locale, can_operate(&req), None)
}

#[derive(Deserialize)]
struct ScheduleToggleForm {
    schedule_id: i64,
    thread_id: i64,
    enabled: bool,
}

#[derive(Deserialize)]
struct ScheduleDeleteForm {
    schedule_id: i64,
    thread_id: i64,
}

#[derive(Deserialize)]
struct ScheduleCreateForm {
    thread_id: i64,
    prompt: String,
    delay_seconds: i64,
    #[serde(default)]
    interval_seconds: i64,
}

fn operate_forbidden(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    path: &'static str,
    label: &'static str,
    render: impl FnOnce(&App, ThemeMode, &str, bool, Option<&str>) -> SettingsResult,
) -> Response {
    let _ = (path, label);
    match render(app, theme, locale, false, Some("This change requires operator access.")) {
        Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
        Err(error) => error.into_response(),
    }
}

async fn scheduled_task_toggle(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ScheduleToggleForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/scheduled-tasks", "settings_scheduled_tasks", |a, t, locale, op, e| {
            render_scheduled_tasks(a, t, locale, op, e)
        });
    }
    match app
        .store
        .set_schedule_enabled(form.thread_id, form.schedule_id, form.enabled)
    {
        Ok(_) => Redirect::to("/settings/scheduled-tasks").into_response(),
        Err(error) => match render_scheduled_tasks(
            &app,
            theme,
            locale, true,
            Some(&format!("Could not update the schedule: {error:#}")),
        ) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

async fn scheduled_task_delete(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ScheduleDeleteForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/scheduled-tasks", "settings_scheduled_tasks", |a, t, locale, op, e| {
            render_scheduled_tasks(a, t, locale, op, e)
        });
    }
    match app.store.delete_schedule(form.thread_id, form.schedule_id) {
        Ok(_) => Redirect::to("/settings/scheduled-tasks").into_response(),
        Err(error) => match render_scheduled_tasks(
            &app,
            theme,
            locale, true,
            Some(&format!("Could not delete the schedule: {error:#}")),
        ) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

async fn scheduled_task_create(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ScheduleCreateForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/scheduled-tasks", "settings_scheduled_tasks", |a, t, locale, op, e| {
            render_scheduled_tasks(a, t, locale, op, e)
        });
    }
    let fail = |app: &App, message: String| -> Response {
        match render_scheduled_tasks(app, theme, locale, true, Some(&message)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        }
    };
    let prompt = form.prompt.trim();
    if prompt.is_empty() {
        return fail(&app, "A schedule needs a prompt.".to_string());
    }
    if !(0..=31_536_000).contains(&form.delay_seconds) {
        return fail(&app, "Delay must be between zero seconds and one year.".to_string());
    }
    let interval = match form.interval_seconds {
        0 => None,
        seconds @ 60..=31_536_000 => Some(seconds),
        _ => {
            return fail(
                &app,
                "Repeating schedules require an interval from 60 seconds to one year."
                    .to_string(),
            );
        }
    };
    let thread = match app.store.thread(form.thread_id) {
        Ok(Some(thread)) => thread,
        Ok(None) => return fail(&app, "Thread not found.".to_string()),
        Err(error) => return fail(&app, format!("Could not load the thread: {error:#}")),
    };
    if thread.archived {
        return fail(&app, "Restore the thread before scheduling a prompt.".to_string());
    }
    match app.store.add_schedule(form.thread_id, prompt, form.delay_seconds, interval) {
        Ok(_) => Redirect::to("/settings/scheduled-tasks").into_response(),
        Err(error) => fail(&app, format!("Could not create the schedule: {error:#}")),
    }
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

fn render_projects(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    operate: bool,
    error: Option<&str>,
) -> SettingsResult {
    render_projects_scoped(app, theme, locale, operate, error, None)
}

/// `render_projects` with an environment scope filter. This server hosts
/// exactly one environment (`local`), so the scope selector offers that
/// one environment and any other scope answers an honest unknown-scope
/// notice with no project rows (upstream's machine/checkout selection
/// narrows its multi-environment catalog the same way).
fn render_projects_scoped(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    operate: bool,
    error: Option<&str>,
    environment_scope: Option<&str>,
) -> SettingsResult {
    let scope = environment_scope.map(str::trim).filter(|text| !text.is_empty());
    let scope_known = scope.is_none_or(|text| text == "local");
    let projects = app.store.projects()?;
    let active = app.store.threads(false)?;
    let archived = app.store.threads(true)?;
    let alert = settings_alert(error);
    let mut rows = String::new();
    if !scope_known {
        rows.push_str(&settings_row(
            "No projects in this environment",
            Some(&format!(
                "Unknown environment “{}” — this server hosts only the local environment.",
                esc(scope.unwrap_or_default())
            )),
            None,
        ));
    } else if projects.is_empty() {
        rows.push_str(&settings_row(
            "No projects",
            Some("Projects you add to the workspace will appear here."),
            None,
        ));
    }
    for project in if scope_known {
        &projects[..]
    } else {
        &[][..]
    } {
        let active_count = active.iter().filter(|t| t.project_id == project.id).count();
        let archived_count = archived.iter().filter(|t| t.project_id == project.id).count();
        let total = active_count + archived_count;
        let thread_text = if total == 1 {
            "1 thread".to_string()
        } else {
            format!("{total} threads")
        };
        let name = if project.name.trim().is_empty() {
            project.path.clone()
        } else {
            project.name.clone()
        };
        let mut description = format!(
            "<code>{}</code> · {} · {} archived",
            esc(&project.path),
            thread_text,
            archived_count,
        );
        if project.pinned_at.is_some() {
            description.push_str(" · pinned");
        }
        if project.archived_at.is_some() {
            description.push_str(" · archived");
        }
        if let Some(mode) = &project.default_thread_env_mode {
            description.push_str(&format!(" · new threads: {mode}"));
        }
        let (model_instance, model_name) = project
            .default_model_selection_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .map(|value| {
                (
                    value
                        .get("instanceId")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    value
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                )
            })
            .unwrap_or_default();
        if !model_instance.is_empty() {
            description.push_str(&format!(
                " · default model {} / {}",
                esc(&model_instance),
                esc(&model_name)
            ));
        }
        // Checkouts beyond the project root: managed task-folder roots
        // plus distinct thread working directories for this project.
        let mut checkouts: Vec<String> = Vec::new();
        for folder in app.store.task_folders_for_project(project.id)? {
            if folder.root != project.path && !checkouts.contains(&folder.root) {
                checkouts.push(folder.root);
            }
        }
        for thread in active.iter().chain(archived.iter()) {
            if thread.project_id == project.id
                && thread.cwd != project.path
                && !checkouts.contains(&thread.cwd)
            {
                checkouts.push(thread.cwd.clone());
            }
        }
        if !checkouts.is_empty() {
            description.push_str(&format!(
                "<br>Checkouts: {}",
                esc(&format!(
                    "{} · {}",
                    project.path,
                    checkouts.join(" · ")
                ))
            ));
        }
        // Project actions (scripts) stored on the project record.
        let scripts: Vec<serde_json::Value> = serde_json::from_str(&project.scripts_json)
            .ok()
            .and_then(|value: serde_json::Value| value.as_array().cloned())
            .unwrap_or_default();
        if scripts.is_empty() {
            description.push_str("<br>Actions: none");
        } else {
            let labels: Vec<String> = scripts
                .iter()
                .map(|script| {
                    let script_name =
                        script.get("name").and_then(serde_json::Value::as_str).unwrap_or_default();
                    let script_icon =
                        script.get("icon").and_then(serde_json::Value::as_str).unwrap_or_default();
                    if script_icon.is_empty() {
                        script_name.to_string()
                    } else {
                        format!("{script_name} ({script_icon})")
                    }
                })
                .collect();
            description.push_str(&format!("<br>Actions: {}", esc(&labels.join(" · "))));
        }
        // Current icon state, prefilled into the update form below.
        let (icon_kind, icon_text, icon_color) = project
            .project_icon_json
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .map(|value| {
                let kind = value
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let text = match kind.as_str() {
                    "monogram" => value
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    "emoji" => value
                        .get("emoji")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    "lucide" => value
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    _ => String::new(),
                };
                let color = value
                    .get("color")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                (kind, text, color)
            })
            .unwrap_or_default();
        let icon_kind_selected = |kind: &str| {
            if icon_kind == kind { " selected" } else { "" }
        };
        let icon_color_options = crate::ws::ICON_COLORS
            .iter()
            .map(|color| {
                let selected = if icon_color == *color { " selected" } else { "" };
                format!("<option value=\"{color}\"{selected}>{color}</option>")
            })
            .collect::<String>();
        let script_icon_options = crate::ws::SCRIPT_ICONS
            .iter()
            .map(|icon| format!("<option value=\"{icon}\">{icon}</option>"))
            .collect::<String>();
        let script_remove_forms = scripts
            .iter()
            .map(|script| {
                let script_id =
                    script.get("id").and_then(serde_json::Value::as_str).unwrap_or_default();
                let script_name =
                    script.get("name").and_then(serde_json::Value::as_str).unwrap_or_default();
                format!(
                    "<form class=\"inline-form\" method=\"post\" action=\"/settings/projects/scripts/remove\">\
                     <input type=\"hidden\" name=\"project_id\" value=\"{pid}\">\
                     <input type=\"hidden\" name=\"script_id\" value=\"{sid}\">\
                     <button class=\"btn\" type=\"submit\">Remove action {sname}</button></form> ",
                    pid = project.id,
                    sid = esc(script_id),
                    sname = esc(script_name),
                )
            })
            .collect::<String>();
        let checked = |on: bool| if on { " checked" } else { "" };
        let env_selected = |mode: &str| {
            if project.default_thread_env_mode.as_deref() == Some(mode) {
                " selected"
            } else {
                ""
            }
        };
        let control = if operate {
            Some(format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/projects/rename\">\
                 <input type=\"hidden\" name=\"project_id\" value=\"{id}\">\
                 <input name=\"name\" value=\"{name_value}\" aria-label=\"New name for {name}\" required>\
                 <button class=\"btn\" type=\"submit\">Rename</button></form> \
                 <form class=\"project-update-form\" method=\"post\" action=\"/settings/projects/update\">\
                 <input type=\"hidden\" name=\"project_id\" value=\"{id}\">\
                 <label><input type=\"checkbox\" name=\"pinned\"{pinned_checked}> Pinned</label> \
                 <label><input type=\"checkbox\" name=\"archived\"{archived_checked}> Archived</label> \
                 <label><input type=\"checkbox\" name=\"auto_pull\"{auto_pull_checked}> Auto-pull</label> \
                 <label>New threads <select name=\"env_mode\">\
                 <option value=\"\">Inherit</option>\
                 <option value=\"local\"{env_local}>Local</option>\
                 <option value=\"worktree\"{env_worktree}>Worktree</option></select></label> \
                 <input name=\"model_instance\" value=\"{model_instance}\" placeholder=\"Model instance\" aria-label=\"Default model instance for {name}\"> \
                 <input name=\"model_name\" value=\"{model_name}\" placeholder=\"Model\" aria-label=\"Default model for {name}\"> \
                 <label>Icon <select name=\"icon_kind\" aria-label=\"Icon kind for {name}\">\
                 <option value=\"\"{icon_none}>No icon</option>\
                 <option value=\"monogram\"{icon_monogram}>Monogram</option>\
                 <option value=\"emoji\"{icon_emoji}>Emoji</option>\
                 <option value=\"lucide\"{icon_lucide}>Lucide</option></select></label> \
                 <input name=\"icon_text\" value=\"{icon_text}\" placeholder=\"Icon text, emoji or lucide name\" aria-label=\"Icon text for {name}\"> \
                 <select name=\"icon_color\" aria-label=\"Icon color for {name}\">{icon_colors}</select> \
                 <button class=\"btn\" type=\"submit\">Save project settings</button></form> \
                 <form class=\"project-update-form\" method=\"post\" action=\"/settings/projects/scripts/add\">\
                 <input type=\"hidden\" name=\"project_id\" value=\"{id}\">\
                 <input name=\"name\" placeholder=\"Action name\" aria-label=\"New action name for {name}\" required> \
                 <input name=\"command\" placeholder=\"Command\" aria-label=\"New action command for {name}\" required> \
                 <select name=\"icon\" aria-label=\"New action icon for {name}\">{script_icons}</select> \
                 <label><input type=\"checkbox\" name=\"run_on_create\"> Run on worktree create</label> \
                 <button class=\"btn\" type=\"submit\">Add action</button></form> \
                 {script_remove} \
                 <form class=\"inline-form\" method=\"post\" action=\"/settings/projects/delete\">\
                 <input type=\"hidden\" name=\"project_id\" value=\"{id}\">\
                 <button class=\"btn\" type=\"submit\">Delete project</button></form>",
                id = project.id,
                name_value = esc(&project.name),
                name = esc(&name),
                pinned_checked = checked(project.pinned_at.is_some()),
                archived_checked = checked(project.archived_at.is_some()),
                auto_pull_checked = checked(project.auto_pull),
                env_local = env_selected("local"),
                env_worktree = env_selected("worktree"),
                model_instance = esc(&model_instance),
                model_name = esc(&model_name),
                icon_none = icon_kind_selected(""),
                icon_monogram = icon_kind_selected("monogram"),
                icon_emoji = icon_kind_selected("emoji"),
                icon_lucide = icon_kind_selected("lucide"),
                icon_text = esc(&icon_text),
                icon_colors = icon_color_options,
                script_icons = script_icon_options,
                script_remove = script_remove_forms,
            ))
        } else {
            None
        };
        rows.push_str(&settings_row(&esc(&name), Some(&description), control.as_deref()));
    }
    let hint = "<p class=\"form-hint\">To import or clone a project, use \
                <a href=\"/welcome\">Welcome</a>. Deleting a project with \
                threads is refused; archive or delete its threads first.</p>";
    let scope_row = settings_row(
        "Environment",
        Some("local · this server hosts one environment"),
        Some(
            "<form class=\"inline-form\" method=\"get\" action=\"/settings/projects\">\
             <select name=\"environment\" aria-label=\"Environment scope\">\
             <option value=\"local\" selected>Local (this server)</option></select> \
             <button class=\"btn\" type=\"submit\">Scope</button></form>",
        ),
    );
    let content = format!(
        "{}{}{}{hint}",
        alert,
        scope_row,
        settings_section("projects", "Projects", true, &rows)
    );
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/projects",
        "settings_projects",
        &content,
    )))
}

async fn projects_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let scope = req.uri().query().and_then(|query| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == "environment").then(|| {
                let mut decoded = String::new();
                let mut chars = value.chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '+' {
                        decoded.push(' ');
                    } else if c == '%' {
                        let hex: String = chars.by_ref().take(2).collect();
                        match u8::from_str_radix(&hex, 16) {
                            Ok(byte) => decoded.push(byte as char),
                            Err(_) => {
                                decoded.push('%');
                                decoded.push_str(&hex);
                            }
                        }
                    } else {
                        decoded.push(c);
                    }
                }
                decoded
            })
        })
    }).filter(|text| !text.trim().is_empty());
    render_projects_scoped(
        &app,
        theme,
        locale,
        can_operate(&req),
        None,
        scope.as_deref(),
    )
}

#[derive(Deserialize)]
struct ProjectRenameForm {
    project_id: i64,
    name: String,
}

#[derive(Deserialize)]
struct ProjectDeleteForm {
    project_id: i64,
}

async fn project_rename(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectRenameForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/projects", "settings_projects", |a, t, locale, op, e| {
            render_projects(a, t, locale, op, e)
        });
    }
    let name = form.name.trim();
    if name.is_empty() {
        return match render_projects(&app, theme, locale, true, Some("A project name must not be empty.")) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        };
    }
    match app.store.update_project(form.project_id, Some(name), None) {
        Ok(_) => Redirect::to("/settings/projects").into_response(),
        Err(error) => match render_projects(
            &app,
            theme,
            locale, true,
            Some(&format!("Could not rename the project: {error:#}")),
        ) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

#[derive(Deserialize)]
struct ProjectUpdateForm {
    project_id: i64,
    pinned: Option<String>,
    archived: Option<String>,
    auto_pull: Option<String>,
    env_mode: Option<String>,
    model_instance: Option<String>,
    model_name: Option<String>,
    icon_kind: Option<String>,
    icon_text: Option<String>,
    icon_color: Option<String>,
}

async fn project_update(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectUpdateForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/projects", "settings_projects", |a, t, locale, op, e| {
            render_projects(a, t, locale, op, e)
        });
    }
    let fail = |app: &App, theme: ThemeMode, locale: &str, message: String| {
        match render_projects(app, theme, locale, true, Some(&message)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        }
    };
    let instance = form.model_instance.as_deref().map(str::trim).unwrap_or_default();
    let model = form.model_name.as_deref().map(str::trim).unwrap_or_default();
    if instance.is_empty() != model.is_empty() {
        return fail(
            &app,
            theme,
            locale,
            "Set both the default model instance and model, or clear both.".to_string(),
        );
    }
    let mut patch = crate::store::ProjectPatch::default();
    patch.pinned = Some(form.pinned.is_some());
    patch.archived = Some(form.archived.is_some());
    patch.auto_pull = Some(form.auto_pull.is_some());
    patch.default_thread_env_mode = Some(match form.env_mode.as_deref().map(str::trim) {
        Some("local") => Some("local".to_string()),
        Some("worktree") => Some("worktree".to_string()),
        _ => None,
    });
    patch.default_model_selection_json = if instance.is_empty() {
        Some(None)
    } else {
        let selection = serde_json::json!({ "instanceId": instance, "model": model });
        Some(Some(selection.to_string()))
    };
    // Icon picker: an absent kind field leaves the stored icon alone
    // (programmatic posts); an explicit empty kind clears it; the kinds
    // validate through the same core as `projects.mutate`.
    if let Some(kind_raw) = form.icon_kind.as_deref() {
        let kind = kind_raw.trim();
        if kind.is_empty() {
            patch.project_icon_json = Some(None);
        } else {
            let text = form.icon_text.as_deref().map(str::trim).unwrap_or_default();
            let color = form
                .icon_color
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .unwrap_or("gray");
            let value = match kind {
                "monogram" => serde_json::json!({ "kind": "monogram", "text": text, "color": color }),
                "emoji" => serde_json::json!({ "kind": "emoji", "emoji": text }),
                "lucide" => serde_json::json!({ "kind": "lucide", "name": text, "color": color }),
                other => {
                    return fail(
                        &app,
                        theme,
                        locale,
                        format!("Invalid project icon kind: {other}"),
                    );
                }
            };
            match crate::ws::validate_project_icon_json(&value) {
                Ok(normalized) => patch.project_icon_json = Some(Some(normalized)),
                Err(error) => return fail(&app, theme, locale, error),
            }
        }
    }
    match app.store.update_project_full(form.project_id, &patch) {
        Ok(_) => Redirect::to("/settings/projects").into_response(),
        Err(error) => fail(
            &app,
            theme,
            locale,
            format!("Could not update the project: {error:#}"),
        ),
    }
}

#[derive(Deserialize)]
struct ProjectScriptAddForm {
    project_id: i64,
    name: String,
    command: String,
    icon: Option<String>,
    run_on_create: Option<String>,
}

#[derive(Deserialize)]
struct ProjectScriptRemoveForm {
    project_id: i64,
    script_id: String,
}

fn project_scripts_or_default(app: &App, project_id: i64) -> Result<Vec<serde_json::Value>, String> {
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    Ok(serde_json::from_str(&project.scripts_json)
        .ok()
        .and_then(|value: serde_json::Value| value.as_array().cloned())
        .unwrap_or_default())
}

fn persist_project_scripts(
    app: &App,
    project_id: i64,
    scripts: Vec<serde_json::Value>,
    grandfathered: &std::collections::HashSet<String>,
) -> Result<(), String> {
    let normalized =
        crate::ws::validate_scripts_json(&serde_json::Value::Array(scripts), grandfathered)?;
    let mut patch = crate::store::ProjectPatch::default();
    patch.scripts_json = Some(normalized);
    app.store
        .update_project_full(project_id, &patch)
        .map_err(|error| error.to_string())?;
    Ok(())
}

async fn project_script_add(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectScriptAddForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/projects", "settings_projects", |a, t, locale, op, e| {
            render_projects(a, t, locale, op, e)
        });
    }
    let fail = |app: &App, theme: ThemeMode, locale: &str, message: String| {
        match render_projects(app, theme, locale, true, Some(&message)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        }
    };
    let name = form.name.trim();
    let command = form.command.trim();
    if name.is_empty() || command.is_empty() {
        return fail(
            &app,
            theme,
            locale,
            "An action needs both a name and a command.".to_string(),
        );
    }
    let mut scripts = match project_scripts_or_default(&app, form.project_id) {
        Ok(scripts) => scripts,
        Err(error) => return fail(&app, theme, locale, error),
    };
    let id = crate::store::slugify_script_id(name);
    if id.is_empty() {
        return fail(
            &app,
            theme,
            locale,
            "Could not derive an action id from that name.".to_string(),
        );
    }
    if scripts
        .iter()
        .any(|script| script.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str()))
    {
        return fail(
            &app,
            theme,
            locale,
            format!("An action with id “{id}” already exists for this project."),
        );
    }
    let grandfathered: std::collections::HashSet<String> = scripts
        .iter()
        .filter_map(|script| {
            script
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let icon = form
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or("play");
    scripts.push(serde_json::json!({
        "id": id,
        "name": name,
        "command": command,
        "icon": icon,
        "runOnWorktreeCreate": form.run_on_create.is_some(),
    }));
    match persist_project_scripts(&app, form.project_id, scripts, &grandfathered) {
        Ok(()) => Redirect::to("/settings/projects").into_response(),
        Err(error) => fail(&app, theme, locale, format!("Could not add the action: {error}")),
    }
}

async fn project_script_remove(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectScriptRemoveForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/projects", "settings_projects", |a, t, locale, op, e| {
            render_projects(a, t, locale, op, e)
        });
    }
    let fail = |app: &App, theme: ThemeMode, locale: &str, message: String| {
        match render_projects(app, theme, locale, true, Some(&message)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        }
    };
    let mut scripts = match project_scripts_or_default(&app, form.project_id) {
        Ok(scripts) => scripts,
        Err(error) => return fail(&app, theme, locale, error),
    };
    let grandfathered: std::collections::HashSet<String> = scripts
        .iter()
        .filter_map(|script| {
            script
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let before = scripts.len();
    scripts.retain(|script| {
        script.get("id").and_then(serde_json::Value::as_str) != Some(form.script_id.trim())
    });
    if scripts.len() == before {
        return fail(
            &app,
            theme,
            locale,
            format!("No action with id “{}” on this project.", form.script_id.trim()),
        );
    }
    match persist_project_scripts(&app, form.project_id, scripts, &grandfathered) {
        Ok(()) => Redirect::to("/settings/projects").into_response(),
        Err(error) => {
            fail(&app, theme, locale, format!("Could not remove the action: {error}"))
        }
    }
}

async fn project_delete(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<ProjectDeleteForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/projects", "settings_projects", |a, t, locale, op, e| {
            render_projects(a, t, locale, op, e)
        });
    }
    match app.store.delete_project(form.project_id) {
        Ok(_) => Redirect::to("/settings/projects").into_response(),
        Err(error) => match render_projects(
            &app,
            theme,
            locale, true,
            Some(&format!("Could not delete the project: {error:#}")),
        ) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

// ---------------------------------------------------------------------------
// Source control (read-only environment scan + per-project identities)
// ---------------------------------------------------------------------------

async fn source_control_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let discovered = crate::ws::discover_source_control_async().await;
    let mut rows = String::new();
    if let Some(items) = discovered
        .get("versionControlSystems")
        .and_then(Value::as_array)
    {
        for item in items {
            let status = item.get("status").and_then(Value::as_str).unwrap_or("unknown");
            let label = item.get("label").and_then(Value::as_str).unwrap_or("Git");
            let hint = item.get("installHint").and_then(Value::as_str).unwrap_or_default();
            rows.push_str(&settings_row(
                &esc(label),
                Some(&esc(hint)),
                Some(&status_pill(status)),
            ));
        }
    }
    if let Some(items) = discovered
        .get("sourceControlProviders")
        .and_then(Value::as_array)
    {
        for item in items {
            let status = item.get("status").and_then(Value::as_str).unwrap_or("unknown");
            let label = item.get("label").and_then(Value::as_str).unwrap_or("Provider");
            let hint = item.get("installHint").and_then(Value::as_str).unwrap_or_default();
            let auth = item.get("auth").cloned().unwrap_or(Value::Null);
            let auth_text = match auth.get("status").and_then(Value::as_str) {
                Some("authenticated") => format!(
                    "Signed in as {}.",
                    esc(auth.get("account").and_then(Value::as_str).unwrap_or_default())
                ),
                Some("unauthenticated") => "Not signed in.".to_string(),
                _ => "Sign-in is checked by the provider tool itself when used.".to_string(),
            };
            let version_text = item
                .get("version")
                .and_then(Value::as_str)
                .map(|version| format!(" · {version}"))
                .unwrap_or_default();
            rows.push_str(&settings_row(
                &esc(label),
                Some(&format!(
                    "{}{version_text} {auth_text}",
                    esc(hint)
                )),
                Some(&status_pill(status)),
            ));
        }
    }
    let mut content = settings_section("source-control-scan", "This environment", true, &rows);
    let projects = app.store.projects()?;
    let mut project_rows = String::new();
    if projects.is_empty() {
        project_rows.push_str(&settings_row(
            "No projects",
            Some("Project source-control identities will appear here."),
            None,
        ));
    }
    for project in &projects {
        let identity = crate::ws::forge_identity(std::path::Path::new(&project.path)).await.map_err(ApiError::bad)?;
        let name = if project.name.trim().is_empty() {
            project.path.clone()
        } else {
            project.name.clone()
        };
        let description = if identity.repository.is_empty() {
            format!("<code>{}</code> · No origin remote detected", esc(&project.path))
        } else {
            format!(
                "<code>{}</code> · {} · {}",
                esc(&project.path),
                esc(&identity.kind),
                esc(&identity.repository),
            )
        };
        project_rows.push_str(&settings_row(
            &esc(&name),
            Some(&description),
            Some(&status_pill(&identity.kind)),
        ));
    }
    content.push_str(&settings_section(
        "source-control-projects",
        "Projects",
        true,
        &project_rows,
    ));
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/source-control",
        "settings_source_control",
        &content,
    )))
}

// ---------------------------------------------------------------------------
// Worktrees (managed root + retention controls with a real consumer)
// ---------------------------------------------------------------------------

const WORKTREE_KEEP_WHEN: &[&str] = &["any-local-files", "uncommitted-changes", "tracked-changes"];

fn render_worktrees(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    operate: bool,
    error: Option<&str>,
) -> SettingsResult {
    let settings = crate::ws::merged_server_settings(app).map_err(ApiError::bad)?;
    let cleanup = settings
        .get("storageCleanup")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let after_days = cleanup
        .get("worktreeAfterDays")
        .and_then(Value::as_i64)
        .map(|days| days.to_string())
        .unwrap_or_default();
    let keep_when = cleanup
        .get("worktreeKeepWhen")
        .and_then(Value::as_str)
        .unwrap_or("uncommitted-changes")
        .to_string();
    let alert = settings_alert(error);
    let mut rows = String::new();
    let configured_dir = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let directory_control = if operate {
        Some(format!(
            "<form method=\"post\" action=\"/settings/worktrees\">\
             <input type=\"hidden\" name=\"worktree_after_days\" value=\"{after_days}\">\
             <input type=\"hidden\" name=\"worktree_keep_when\" value=\"{}\">\
             <input name=\"worktrees_directory\" value=\"{}\" placeholder=\"Default\" aria-label=\"Worktrees directory\">\
             <button class=\"btn\" type=\"submit\">Save directory</button></form>",
            esc(&keep_when),
            esc(&configured_dir),
        ))
    } else {
        None
    };
    rows.push_str(&settings_row(
        "Worktrees directory",
        Some(&format!(
            "Managed worktrees live under <code>{}</code>. A custom directory (~/ allowed) applies from the next server start.",
            esc(&app.worktrees.to_string_lossy())
        )),
        directory_control.as_deref(),
    ));
    // Existing managed worktree checkouts (project dir → worktree dirs).
    let mut managed: Vec<String> = Vec::new();
    if let Ok(projects) = std::fs::read_dir(&app.worktrees) {
        for project in projects.flatten() {
            if let Ok(worktrees) = std::fs::read_dir(project.path()) {
                for worktree in worktrees.flatten() {
                    if worktree.path().is_dir() {
                        managed.push(worktree.path().to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    managed.sort();
    let managed_text = if managed.is_empty() {
        "No managed worktree checkouts on this host right now.".to_string()
    } else {
        let shown: Vec<String> = managed.iter().take(50).map(|path| esc(path)).collect();
        format!(
            "{} managed worktree(s):\n{}",
            managed.len(),
            shown.join("\n")
        )
    };
    rows.push_str(&settings_row(
        "Managed worktrees",
        Some(&format!("<code>{}</code>", esc(&managed_text).replace('\n', "<br>"))),
        None,
    ));
    let retention_label = if after_days.is_empty() {
        "Retention is not configured: cleanup keeps every worktree."
    } else {
        "Past-retention clean worktrees are removed by storage cleanup; dirty ones are kept per the rule below."
    };
    let control = if operate {
        let mut options = String::new();
        for value in WORKTREE_KEEP_WHEN {
            write!(
                options,
                "<option value=\"{value}\"{selected}>{value}</option>",
                selected = if *value == keep_when { " selected" } else { "" }
            )
            .unwrap();
        }
        Some(format!(
            "<form method=\"post\" action=\"/settings/worktrees\">\
             <label>Remove clean worktrees older than (days) \
             <input type=\"number\" name=\"worktree_after_days\" min=\"0\" max=\"3650\" value=\"{after_days}\" placeholder=\"Never\"></label> \
             <label>Keep when <select name=\"worktree_keep_when\">{options}</select></label> \
             <button class=\"btn\" type=\"submit\">Save retention</button></form>"
        ))
    } else {
        None
    };
    rows.push_str(&settings_row(
        "Worktree retention",
        Some(retention_label),
        control.as_deref(),
    ));
    let content = format!(
        "{}{}",
        alert,
        settings_section("worktrees", "Worktrees", true, &rows)
    );
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/worktrees",
        "settings_worktrees",
        &content,
    )))
}

async fn worktrees_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    render_worktrees(&app, theme, locale, can_operate(&req), None)
}

#[derive(Deserialize)]
struct WorktreesForm {
    #[serde(default)]
    worktree_after_days: String,
    worktree_keep_when: String,
    #[serde(default)]
    worktrees_directory: Option<String>,
}

async fn worktrees_form(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<WorktreesForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/worktrees", "settings_worktrees", |a, t, locale, op, e| {
            render_worktrees(a, t, locale, op, e)
        });
    }
    let fail = |app: &App, message: String| -> Response {
        match render_worktrees(app, theme, locale, true, Some(&message)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        }
    };
    if !WORKTREE_KEEP_WHEN.contains(&form.worktree_keep_when.as_str()) {
        return fail(&app, "Choose a valid keep-when rule.".to_string());
    }
    let after_raw = form.worktree_after_days.trim();
    let after_days: Value = if after_raw.is_empty() {
        Value::Null
    } else {
        match after_raw.parse::<i64>() {
            Ok(days) if (0..=3650).contains(&days) => json!(days),
            _ => return fail(&app, "Retention days must be blank or between 0 and 3650.".to_string()),
        }
    };
    let mut patch = json!({
        "storageCleanup": {
            "worktreeAfterDays": after_days,
            "worktreeKeepWhen": form.worktree_keep_when,
        }
    });
    // Only the directory form posts this field; retention-only saves
    // must not clear a configured directory.
    if let Some(directory) = form.worktrees_directory.as_deref() {
        patch["worktreesDirectory"] = json!(directory.trim());
    }
    match crate::ws::server_update_settings(&app, &json!({ "patch": patch })).await {
        Ok(_) => Redirect::to("/settings/worktrees").into_response(),
        Err(error) => fail(&app, format!("Could not save retention: {error}")),
    }
}

// ---------------------------------------------------------------------------
// Environments / connections (this single environment, read-only)
// ---------------------------------------------------------------------------

async fn connections_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let descriptor = crate::auth::environment_descriptor_value(&app.store);
    let auth_descriptor = crate::auth::auth_descriptor_value(&app.auth);
    let label = descriptor
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("Local")
        .to_string();
    let environment_id = descriptor
        .get("environmentId")
        .and_then(Value::as_str)
        .unwrap_or("local")
        .to_string();
    let platform = descriptor
        .get("platform")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let platform_text = format!(
        "{} / {}",
        platform.get("os").and_then(Value::as_str).unwrap_or("unknown"),
        platform.get("arch").and_then(Value::as_str).unwrap_or("unknown"),
    );
    let version = descriptor
        .get("serverVersion")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let capabilities = descriptor
        .get("capabilities")
        .and_then(Value::as_object)
        .map(|caps| {
            if caps.is_empty() {
                "None claimed".to_string()
            } else {
                caps.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        })
        .unwrap_or_else(|| "None claimed".to_string());
    let policy = auth_descriptor
        .get("policy")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    let mut rows = String::new();
    rows.push_str(&settings_row(
        &esc(&label),
        Some(&format!(
            "Environment <code>{}</code> · {} · server <code>{}</code>",
            esc(&environment_id),
            esc(&capabilities),
            esc(&version),
        )),
        Some(&status_pill(&platform_text)),
    ));
    rows.push_str(&settings_row(
        "Authentication",
        Some(&format!(
            "Policy <code>{}</code>. This host serves one environment; \
             multi-environment connection management is not part of the Rust build.",
            esc(&policy),
        )),
        None,
    ));
    let (device_description, device_control) = if can_manage_access(&app, principal(&req)) {
        (
            "Pair devices and manage authorized sessions for this environment.",
            Some("<a class=\"btn btn-primary\" href=\"/access\">Open device access</a>"),
        )
    } else if app.auth.requires_token() {
        ("Device access requires administrator access.", None)
    } else {
        (
            "Device access requires token authentication on the host, so \
             there is nothing to manage here.",
            None,
        )
    };
    rows.push_str(&settings_row(
        "Devices",
        Some(device_description),
        device_control,
    ));
    let content = settings_section("connections", "Environments", true, &rows);
    // Authorized clients (device sessions) for this environment.
    let is_admin = principal(&req).is_some_and(Principal::administers);
    let clients = if is_admin {
        match app.auth.devices.list() {
            Ok(devices) if devices.is_empty() => {
                "<p class=\"form-hint\">No authorized clients.</p>".to_string()
            }
            Ok(devices) => {
                let mut out = String::new();
                for device in &devices {
                    let control = format!(
                        "<form class=\"inline-form\" method=\"post\" action=\"/settings/connections/revoke\">\
                         <input type=\"hidden\" name=\"session_id\" value=\"{}\">\
                         <button class=\"btn\" type=\"submit\">Revoke</button></form>",
                        device.id
                    );
                    out.push_str(&settings_row(
                        &esc(&device.label),
                        Some(&format!(
                            "{} · last seen {}",
                            esc(device.access.as_str()),
                            esc(&iso_utc(device.last_seen_at))
                        )),
                        Some(&control),
                    ));
                }
                out
            }
            Err(_) => "<p class=\"form-hint\">Could not load authorized clients.</p>".to_string(),
        }
    } else {
        "<p class=\"form-hint\">Authorized clients require administrator access.</p>".to_string()
    };
    let content = format!(
        "{}{}",
        content,
        settings_section("authorized-clients", "Authorized clients", true, &clients)
    );
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/connections",
        "settings_environments",
        &content,
    )))
}

// ---------------------------------------------------------------------------
// Keybindings (over the persisted rule store the WS handlers already use)
// ---------------------------------------------------------------------------

/// Normalized chord for conflict detection: modifier tokens collapse
/// mod/cmd/ctrl/meta into one class (the upstream comparison is
/// platform-relative; this shell badge is advisory, so potential
/// collisions across those spellings are reported).
fn keybinding_chord_key(key: &str) -> String {
    let mut modifiers: Vec<String> = Vec::new();
    let mut plain: Vec<String> = Vec::new();
    for token in key.split('+') {
        let token = token.trim().to_lowercase();
        match token.as_str() {
            "mod" | "cmd" | "command" | "meta" | "ctrl" | "control" => {
                if !modifiers.contains(&"mod".to_string()) {
                    modifiers.push("mod".to_string());
                }
            }
            "alt" | "option" => modifiers.push("alt".to_string()),
            "shift" => modifiers.push("shift".to_string()),
            "" => {}
            other => plain.push(other.to_string()),
        }
    }
    modifiers.sort();
    plain.sort();
    modifiers.into_iter().chain(plain).collect::<Vec<_>>().join("+")
}

/// Per-rule conflict labels over the effective binding list: same
/// normalized chord whose `when` clauses overlap (equal, or either
/// unconditional).
fn keybinding_conflicts(rules: &[Value]) -> Vec<Vec<String>> {
    let when_of = |rule: &Value| {
        rule.get("when")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let chord_of = |rule: &Value| {
        keybinding_chord_key(rule.get("key").and_then(Value::as_str).unwrap_or_default())
    };
    rules
        .iter()
        .enumerate()
        .map(|(index, rule)| {
            let mut labels = Vec::new();
            for (other_index, other) in rules.iter().enumerate() {
                if other_index == index || chord_of(other) != chord_of(rule) {
                    continue;
                }
                let (when, other_when) = (when_of(rule), when_of(other));
                if when.is_empty() || other_when.is_empty() || when == other_when {
                    labels.push(crate::ws::keybinding_command_label(
                        other.get("command").and_then(Value::as_str).unwrap_or_default(),
                    ));
                }
            }
            labels
        })
        .collect()
}

const KEYBINDING_GROUPS: &[(&str, &[&str])] = &[
    (
        "Navigation",
        &[
            "navigation",
            "sidebar",
            "rightPanel",
            "commandPalette",
            "filePicker",
            "projectSearch",
            "editor",
        ],
    ),
    ("Threads", &["thread", "chat", "pullRequest"]),
    ("Composer", &["composer", "modelPicker"]),
    ("Terminal", &["terminal"]),
    ("Preview & diff", &["preview", "diff"]),
    ("Appearance", &["theme", "appearance", "themeEditor"]),
    ("Project scripts", &["script"]),
];

fn render_keybindings(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    operate: bool,
    error: Option<&str>,
) -> SettingsResult {
    let rules = crate::ws::raw_keybinding_rules(app).map_err(ApiError::bad)?;
    let alert = settings_alert(error);
    let mut rows = String::new();
    rows.push_str("<p class=\"form-hint\">Custom rules are stored on this \
                    server and replace every default for their command in \
                    clients that read the server config. The web UI itself \
                    executes no bindings besides the palette; clients that \
                    read the config apply them.</p>");
    if rules.is_empty() {
        rows.push_str(&settings_row(
            "No keybindings",
            Some("Custom keybinding rules will appear here."),
            None,
        ));
    }
    for rule in &rules {
        let key = rule.get("key").and_then(Value::as_str).unwrap_or_default();
        let command = rule.get("command").and_then(Value::as_str).unwrap_or_default();
        let when = rule.get("when").and_then(Value::as_str).unwrap_or_default();
        let resolved = crate::ws::resolved_keybindings(std::slice::from_ref(rule));
        let shortcut_text = resolved
            .first()
            .and_then(|entry| entry.get("shortcut"))
            .and_then(|shortcut| {
                let key_name = shortcut.get("key").and_then(Value::as_str).unwrap_or_default();
                let mut parts: Vec<String> = Vec::new();
                for (field, label) in [
                    ("modKey", "mod"),
                    ("ctrlKey", "ctrl"),
                    ("metaKey", "meta"),
                    ("altKey", "alt"),
                    ("shiftKey", "shift"),
                ] {
                    if shortcut.get(field) == Some(&Value::Bool(true)) {
                        parts.push(label.to_string());
                    }
                }
                if !key_name.is_empty() {
                    parts.push(key_name.to_string());
                }
                let text = parts.join("+");
                (!text.is_empty()).then_some(text)
            })
            .unwrap_or_else(|| key.to_string());
        let description = format!(
            "<code>{}</code> · {}",
            esc(&shortcut_text),
            if when.is_empty() {
                "always".to_string()
            } else {
                format!("when <code>{}</code>", esc(when))
            },
        );
        let control = if operate {
            Some(format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/keybindings/remove\">\
                 <input type=\"hidden\" name=\"key\" value=\"{}\">\
                 <input type=\"hidden\" name=\"command\" value=\"{}\">\
                 <input type=\"hidden\" name=\"when\" value=\"{}\">\
                 <button class=\"btn\" type=\"submit\">Remove</button></form>",
                esc(key),
                esc(command),
                esc(when),
            ))
        } else {
            None
        };
        rows.push_str(&settings_row(
            &esc(command),
            Some(&description),
            control.as_deref(),
        ));
    }

    // Catalogue: every effective binding (defaults merged with
    // overrides), grouped as upstream groups them.
    let effective = crate::ws::effective_keybinding_rules(app).map_err(ApiError::bad)?;
    let defaults = crate::ws::default_keybinding_rules();
    let is_default = |rule: &Value| {
        defaults.iter().any(|default| {
            default.get("command") == rule.get("command")
                && default.get("key") == rule.get("key")
                && default.get("when") == rule.get("when")
        })
    };
    let overridden: std::collections::HashSet<String> = rules
        .iter()
        .filter_map(|rule| rule.get("command").and_then(Value::as_str).map(str::to_string))
        .collect();
    let conflicts = keybinding_conflicts(&effective);
    let mut catalogue = String::new();
    for (group_title, prefixes) in KEYBINDING_GROUPS {
        let mut group_rows: Vec<(usize, &Value)> = effective
            .iter()
            .enumerate()
            .filter(|(_, rule)| {
                let command = rule.get("command").and_then(Value::as_str).unwrap_or_default();
                let prefix = command.split('.').next().unwrap_or_default();
                prefixes.contains(&prefix)
            })
            .collect();
        if group_rows.is_empty() {
            continue;
        }
        group_rows.sort_by(|(_, left), (_, right)| {
            let label_of = |rule: &Value| {
                crate::ws::keybinding_command_label(
                    rule.get("command").and_then(Value::as_str).unwrap_or_default(),
                )
            };
            label_of(left)
                .cmp(&label_of(right))
                .then_with(|| {
                    left.get("key")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .cmp(right.get("key").and_then(Value::as_str).unwrap_or_default())
                })
        });
        let _ = write!(
            catalogue,
            "<h3 class=\"settings-subsection-title\">{}</h3>",
            esc(group_title)
        );
        for (index, rule) in group_rows {
            let key = rule.get("key").and_then(Value::as_str).unwrap_or_default();
            let command = rule.get("command").and_then(Value::as_str).unwrap_or_default();
            let when = rule.get("when").and_then(Value::as_str).unwrap_or_default();
            let mut description = format!(
                "<code>{}</code> · <code>{}</code> · {}",
                esc(command),
                esc(key),
                if when.is_empty() {
                    "always".to_string()
                } else {
                    format!("when <code>{}</code>", esc(when))
                },
            );
            if is_default(rule) {
                description.push_str(" <span class=\"badge\">Default</span>");
            }
            if !conflicts[index].is_empty() {
                let _ = write!(
                    description,
                    " <span class=\"badge\">Conflicts with {}</span>",
                    esc(&conflicts[index].join(", "))
                );
            }
            let control = if operate {
                let reset = if overridden.contains(command) {
                    format!(
                        "<form class=\"inline-form\" method=\"post\" action=\"/settings/keybindings/reset\">\
                         <input type=\"hidden\" name=\"command\" value=\"{}\">\
                         <button class=\"btn\" type=\"submit\">Reset to default</button></form>",
                        esc(command),
                    )
                } else {
                    String::new()
                };
                Some(format!(
                    "<form class=\"inline-form\" method=\"post\" action=\"/settings/keybindings/add\">\
                     <input type=\"hidden\" name=\"replace_key\" value=\"{}\">\
                     <input type=\"hidden\" name=\"replace_command\" value=\"{}\">\
                     <input type=\"hidden\" name=\"replace_when\" value=\"{}\">\
                     <input name=\"key\" value=\"{}\" aria-label=\"Keybinding for {}\"> \
                     <button class=\"btn\" type=\"button\" data-record-shortcut>Record</button> \
                     <input name=\"when\" value=\"{}\" placeholder=\"When\" aria-label=\"When expression for {}\"> \
                     <button class=\"btn\" type=\"submit\">Save</button></form>{reset}",
                    esc(key),
                    esc(command),
                    esc(when),
                    esc(key),
                    esc(&crate::ws::keybinding_command_label(command)),
                    esc(when),
                    esc(&crate::ws::keybinding_command_label(command)),
                    reset = reset,
                ))
            } else {
                None
            };
            catalogue.push_str(&settings_row(
                &esc(&crate::ws::keybinding_command_label(command)),
                Some(&description),
                control.as_deref(),
            ));
        }
    }
    rows.push_str(&catalogue);

    let mut content = format!(
        "{}{}",
        alert,
        settings_section("keybindings", "Keybindings", true, &rows)
    );
    if operate {
        let mut options = String::new();
        let mut catalogue_commands = crate::ws::keybinding_catalogue_commands();
        catalogue_commands.sort_by(|left, right| {
            crate::ws::keybinding_command_label(left)
                .cmp(&crate::ws::keybinding_command_label(right))
        });
        for command in &catalogue_commands {
            let _ = write!(
                options,
                "<option value=\"{}\">{}</option>",
                esc(command),
                esc(&format!(
                    "{} ({})",
                    crate::ws::keybinding_command_label(command),
                    command
                )),
            );
        }
        let form = format!(
            "<form method=\"post\" action=\"/settings/keybindings/add\">\
             <label>Shortcut <input name=\"key\" placeholder=\"mod+shift+k\" required></label> \
             <button class=\"btn\" type=\"button\" data-record-shortcut>Record</button> \
             <label>Command <input name=\"command\" list=\"keybinding-commands\" placeholder=\"command.id\" required></label> \
             <datalist id=\"keybinding-commands\">{options}</datalist> \
             <label>When (optional) <input name=\"when\"></label> \
             <button class=\"btn\" type=\"submit\">Add keybinding</button></form>"
        );
        content.push_str(&settings_section(
            "keybindings-new",
            &tr(locale, "new_keybinding"),
            true,
            &form,
        ));
    }
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/keybindings",
        "settings_keybindings",
        &content,
    )))
}

async fn keybindings_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    render_keybindings(&app, theme, locale, can_operate(&req), None)
}

#[derive(Deserialize)]
struct KeybindingForm {
    key: String,
    command: String,
    #[serde(default)]
    when: String,
    #[serde(default)]
    replace_key: String,
    #[serde(default)]
    replace_command: String,
    #[serde(default)]
    replace_when: String,
}

async fn keybinding_add(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<KeybindingForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/keybindings", "settings_keybindings", |a, t, locale, op, e| {
            render_keybindings(a, t, locale, op, e)
        });
    }
    let mut payload = json!({ "key": form.key, "command": form.command });
    let when = form.when.trim();
    if !when.is_empty() {
        payload["when"] = json!(when);
    }
    if !form.replace_command.trim().is_empty() {
        payload["replace"] = json!({
            "key": form.replace_key,
            "command": form.replace_command,
            "when": form.replace_when,
        });
    }
    match crate::ws::upsert_keybinding(&app, &payload).await {
        Ok(_) => Redirect::to("/settings/keybindings").into_response(),
        Err(error) => match render_keybindings(&app, theme, locale, true, Some(&error)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

async fn keybinding_remove(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<KeybindingForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/keybindings", "settings_keybindings", |a, t, locale, op, e| {
            render_keybindings(a, t, locale, op, e)
        });
    }
    let payload = json!({ "key": form.key, "command": form.command, "when": form.when });
    match crate::ws::remove_keybinding(&app, &payload).await {
        Ok(_) => Redirect::to("/settings/keybindings").into_response(),
        Err(error) => match render_keybindings(&app, theme, locale, true, Some(&error)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

#[derive(Deserialize)]
struct KeybindingResetForm {
    command: String,
}

async fn keybinding_reset(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<KeybindingResetForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return operate_forbidden(&app, theme, locale, "/settings/keybindings", "settings_keybindings", |a, t, locale, op, e| {
            render_keybindings(a, t, locale, op, e)
        });
    }
    match crate::ws::reset_keybinding_command(&app, form.command.trim()).await {
        Ok(_) => Redirect::to("/settings/keybindings").into_response(),
        Err(error) => match render_keybindings(&app, theme, locale, true, Some(&error)) {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

fn pref_select_form(
    locale: &str,
    action: &str,
    field: &str,
    current: &str,
    options: &[(&str, String)],
) -> String {
    let mut opts = String::new();
    for (value, label) in options {
        write!(
            opts,
            "<option value=\"{value}\"{selected}>{label}</option>",
            selected = if *value == current { " selected" } else { "" }
        )
        .unwrap();
    }
    format!(
        "<form method=\"post\" action=\"{action}\">\
         <select name=\"{field}\" aria-label=\"{field}\">{opts}</select> \
         <button class=\"btn\" type=\"submit\">{}</button></form>",
        esc(&tr(locale, "save"))
    )
}

async fn general_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let current = timestamp_format_from_headers(req.headers());
    let control = pref_select_form(
        locale,
        "/settings/general",
        "timestamp_format",
        current,
        &[
            ("locale", "Locale (server default)".to_string()),
            ("12-hour", "12-hour".to_string()),
            ("24-hour", "24-hour".to_string()),
        ],
    );
    let row = settings_row(
        &tr(locale, "timestamp_format"),
        Some(
            "How message timestamps render in the workspace transcript. \
             “Locale” uses this language’s date order and clock convention.",
        ),
        Some(&control),
    );
    // Language (upstream General → Display → Language): System default
    // follows the browser/OS language; supported locales are shown in
    // their own language (native names, upstream `nativeLanguageName`).
    let language_setting = language_setting_from_headers(req.headers())
        .or_else(|| stored_language_setting(&app))
        .unwrap_or_else(|| crate::i18n::SYSTEM_LANGUAGE.to_string());
    let language_current = if crate::i18n::is_supported(&language_setting) {
        language_setting.clone()
    } else {
        crate::i18n::SYSTEM_LANGUAGE.to_string()
    };
    let mut language_options = format!(
        "<option value=\"system\"{}>{}</option>",
        if language_current == crate::i18n::SYSTEM_LANGUAGE {
            " selected"
        } else {
            ""
        },
        esc(&tr(locale, "system_default"))
    );
    for supported in crate::i18n::SUPPORTED_LOCALES {
        write!(
            language_options,
            "<option value=\"{supported}\"{selected}>{}</option>",
            esc(&crate::i18n::native_language_name(supported)),
            selected = if language_current == *supported {
                " selected"
            } else {
                ""
            }
        )
        .unwrap();
    }
    let language_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <select name=\"language\" aria-label=\"{}\">{language_options}</select> \
         <button class=\"btn\" type=\"submit\">{}</button></form>",
        esc(&tr(locale, "language")),
        esc(&tr(locale, "save"))
    );
    let language_row = settings_row(
        &tr(locale, "language"),
        Some(&tr(locale, "language_description")),
        Some(&language_control),
    );
    // Notifications (upstream General → Notifications). The browser keeps
    // the choice in cookies; assets/workbench-notifications.js consumes it
    // for OS notifications, sound and in-app toasts.
    let mode = notification_mode_from_headers(req.headers());
    let mode_options = [
        ("off", "Off"),
        ("notifications", "Notifications"),
        ("sound", "Sound"),
        ("notifications-and-sound", "Notifications and sound"),
    ]
    .into_iter()
    .map(|(value, label)| {
        format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == mode { " selected" } else { "" }
        )
    })
    .collect::<String>();
    let mode_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <select name=\"notification_mode\" aria-label=\"Thread notifications\">{mode_options}</select> \
         <button class=\"btn\" type=\"submit\">{}</button>\
         <p class=\"notification-permission-message\" role=\"alert\" hidden></p></form>",
        esc(&tr(locale, "save"))
    );
    let notifications_row = settings_row(
        "Thread notifications",
        Some(
            "System alerts when a thread finishes, fails, or needs input or \
             approval. Applies to this device while T3 Code is open.",
        ),
        Some(&mode_control),
    );
    let in_app = in_app_notifications_from_headers(req.headers());
    let in_app_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <label class=\"settings-toggle\"><input type=\"checkbox\" name=\"in_app_notifications\" value=\"1\"{}> \
         In-app notifications</label> <button class=\"btn\" type=\"submit\">{}</button></form>",
        if in_app { " checked" } else { "" },
        esc(&tr(locale, "save"))
    );
    let in_app_row = settings_row(
        "In-app notifications",
        Some(
            "Show a toast when another thread finishes, fails, or needs input \
             or approval while this app has focus.",
        ),
        Some(&in_app_control),
    );
    let enabled_entries = nav_entries_from_headers(req.headers());
    let nav_checkbox = |id: &str, label: &str| {
        format!(
            "<label class=\"settings-toggle\"><input type=\"checkbox\" name=\"nav_{id}\" value=\"1\"{}> {label}</label>",
            if enabled_entries.contains(&id) { " checked" } else { "" }
        )
    };
    let nav_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <input type=\"hidden\" name=\"nav_entries_form\" value=\"1\">\
         {} {} {} <button class=\"btn\" type=\"submit\">{}</button></form>",
        nav_checkbox("pull_requests", "Pull requests"),
        nav_checkbox("issues", "Issues"),
        nav_checkbox("usage", "Usage"),
        esc(&tr(locale, "save"))
    );
    let nav_row = settings_row(
        "Navigation entries",
        Some(
            "Choose which links appear in the sidebar footer. Settings always \
             stays visible. Saved on this device.",
        ),
        Some(&nav_control),
    );
    let confirm_checkbox = |cookie: &str, default: bool, name: &str, label: &str| {
        format!(
            "<label class=\"settings-toggle\"><input type=\"checkbox\" name=\"confirm_{name}\" value=\"1\"{}> {label}</label>",
            if confirm_preference(req.headers(), cookie, default) {
                " checked"
            } else {
                ""
            }
        )
    };
    let confirmations_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <input type=\"hidden\" name=\"confirmations_form\" value=\"1\">\
         {} {} {} {} <button class=\"btn\" type=\"submit\">{}</button></form>",
        confirm_checkbox(CONFIRM_UNPIN_COOKIE, false, "unpin", "Unpin"),
        confirm_checkbox(CONFIRM_ARCHIVE_COOKIE, false, "archive", "Archive"),
        confirm_checkbox(CONFIRM_DELETE_COOKIE, true, "delete", "Delete"),
        confirm_checkbox(
            CONFIRM_TERMINAL_CLOSE_COOKIE,
            true,
            "terminal_close",
            "Terminal close",
        ),
        esc(&tr(locale, "save"))
    );
    let confirmations_row = settings_row(
        "Confirmations",
        Some(
            "Ask before unpinning, archiving, deleting a thread, or closing a \
             terminal. Saved on this device.",
        ),
        Some(&confirmations_control),
    );
    // Project grouping (upstream General → Sidebar → Project grouping):
    // a switch in upstream (on = last enabled mode, off = separate); this
    // shell offers the mode itself. Consumed by the workspace sidebar's
    // project folders (boring sidebar) and new-thread project picker.
    let grouping = project_grouping_from_headers(req.headers());
    let grouping_options = [
        ("repository", "Group by repository"),
        ("repository_path", "Group by repository path"),
        ("separate", "Keep separate"),
    ]
    .into_iter()
    .map(|(value, label)| {
        format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == grouping { " selected" } else { "" }
        )
    })
    .collect::<String>();
    let grouping_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <select name=\"project_grouping\" aria-label=\"Project grouping\">{grouping_options}</select> \
         <button class=\"btn\" type=\"submit\">{}</button></form>",
        esc(&tr(locale, "save"))
    );
    let grouping_row = settings_row(
        "Project grouping",
        Some("Combine matching repositories across environments."),
        Some(&grouping_control),
    );
    // Project order (upstream General → Sidebar → Project order).
    let sort = project_sort_from_headers(req.headers());
    let sort_options = [
        ("updated_at", "Last user message"),
        ("created_at", "Created at"),
        ("manual", "Manual"),
    ]
    .into_iter()
    .map(|(value, label)| {
        format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == sort { " selected" } else { "" }
        )
    })
    .collect::<String>();
    let sort_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <select name=\"project_sort\" aria-label=\"Project order\">{sort_options}</select> \
         <button class=\"btn\" type=\"submit\">{}</button></form>",
        esc(&tr(locale, "save"))
    );
    let sort_row = settings_row(
        "Project order",
        Some("Order of projects in the sidebar project picker and command palette."),
        Some(&sort_control),
    );
    // Working section (upstream General → Sidebar → Working section).
    let working = working_shelf_from_headers(req.headers());
    let working_control = format!(
        "<form method=\"post\" action=\"/settings/general\">\
         <input type=\"hidden\" name=\"working_shelf_form\" value=\"1\">\
         <label class=\"settings-toggle\"><input type=\"checkbox\" name=\"working_shelf\" value=\"1\"{}> \
         Working section</label> <button class=\"btn\" type=\"submit\">{}</button></form>",
        if working { " checked" } else { "" },
        esc(&tr(locale, "save"))
    );
    let working_row = settings_row(
        "Working section",
        Some(
            "Fold working and monitoring threads into a Working section. They return to the top of \
             the inbox when they need you. The boring sidebar in Labs has no Working section.",
        ),
        Some(&working_control),
    );
    let content = settings_section(
        "general",
        &tr(locale, "settings_general"),
        true,
        &format!(
            "{language_row}{row}\
             <h3 class=\"settings-subsection-title\">Notifications</h3>\
             {notifications_row}{in_app_row}\
             <h3 class=\"settings-subsection-title\">Sidebar</h3>{nav_row}{grouping_row}{sort_row}{working_row}\
             <h3 class=\"settings-subsection-title\">Confirmations</h3>{confirmations_row}"
        ),
    );
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/general",
        "settings_general",
        &content,
    )))
}

#[derive(Deserialize)]
struct GeneralForm {
    #[serde(default)]
    timestamp_format: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    notification_mode: Option<String>,
    #[serde(default)]
    in_app_notifications: Option<String>,
    #[serde(default)]
    nav_entries_form: Option<String>,
    #[serde(default)]
    nav_pull_requests: Option<String>,
    #[serde(default)]
    nav_issues: Option<String>,
    #[serde(default)]
    nav_usage: Option<String>,
    #[serde(default)]
    confirmations_form: Option<String>,
    #[serde(default)]
    confirm_unpin: Option<String>,
    #[serde(default)]
    confirm_archive: Option<String>,
    #[serde(default)]
    confirm_delete: Option<String>,
    #[serde(default)]
    confirm_terminal_close: Option<String>,
    #[serde(default)]
    project_grouping: Option<String>,
    #[serde(default)]
    project_sort: Option<String>,
    #[serde(default)]
    working_shelf_form: Option<String>,
    #[serde(default)]
    working_shelf: Option<String>,
}

async fn general_form(
    State(app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<GeneralForm>,
) -> Response {
    if let Some(timestamp_format) = form.timestamp_format.as_deref()
        && !matches!(timestamp_format, "locale" | "12-hour" | "24-hour")
    {
        return (StatusCode::BAD_REQUEST, "Choose a timestamp format.").into_response();
    }
    if let Some(language) = form.language.as_deref()
        && language != crate::i18n::SYSTEM_LANGUAGE
        && !crate::i18n::is_supported(language)
    {
        return (StatusCode::BAD_REQUEST, "Choose a language.").into_response();
    }
    if let Some(mode) = form.notification_mode.as_deref()
        && !matches!(
            mode,
            "off" | "notifications" | "sound" | "notifications-and-sound"
        )
    {
        return (StatusCode::BAD_REQUEST, "Choose a notification mode.").into_response();
    }
    if let Some(grouping) = form.project_grouping.as_deref()
        && !matches!(grouping, "repository" | "repository_path" | "separate")
    {
        return (StatusCode::BAD_REQUEST, "Choose a project grouping.").into_response();
    }
    if let Some(sort) = form.project_sort.as_deref()
        && !matches!(sort, "updated_at" | "created_at" | "manual")
    {
        return (StatusCode::BAD_REQUEST, "Choose a project order.").into_response();
    }
    // The cookie is device-local (upstream client settings). The shared
    // server-settings store is only updated by callers allowed to operate
    // the host; read-only devices keep their local choice without moving
    // everyone else's.
    if let Some(language) = form.language.as_deref()
        && principal.operates()
        && let Err(error) = persist_language_setting(&app, language)
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response();
    }
    let secure = request_secure(&uri, &headers);
    let mut response = Redirect::to("/settings/general").into_response();
    if let Some(timestamp_format) = form.timestamp_format.as_deref() {
        response.headers_mut().insert(
            header::SET_COOKIE,
            pref_set_cookie(TIMESTAMP_COOKIE, timestamp_format, secure),
        );
    }
    if let Some(language) = form.language.as_deref() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(LANGUAGE_COOKIE, language, secure),
        );
    }
    if let Some(mode) = form.notification_mode.as_deref() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(NOTIFICATION_MODE_COOKIE, mode, secure),
        );
    }
    if form.in_app_notifications.is_some() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(IN_APP_NOTIFICATIONS_COOKIE, "1", secure),
        );
    } else if form.notification_mode.is_none()
        && form.timestamp_format.is_none()
        && form.language.is_none()
        && form.nav_entries_form.is_none()
        && form.confirmations_form.is_none()
        && form.project_grouping.is_none()
        && form.project_sort.is_none()
        && form.working_shelf_form.is_none()
    {
        // The checkbox has its own form; an unchecked submit arrives with
        // no field at all, which means "turn it off".
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(IN_APP_NOTIFICATIONS_COOKIE, "0", secure),
        );
    }
    if form.nav_entries_form.is_some() {
        let mut entries = Vec::new();
        if form.nav_pull_requests.is_some() {
            entries.push("pull_requests");
        }
        if form.nav_issues.is_some() {
            entries.push("issues");
        }
        if form.nav_usage.is_some() {
            entries.push("usage");
        }
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(NAV_ENTRIES_COOKIE, &entries.join(","), secure),
        );
    }
    if let Some(grouping) = form.project_grouping.as_deref() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(PROJECT_GROUPING_COOKIE, grouping, secure),
        );
    }
    if let Some(sort) = form.project_sort.as_deref() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(PROJECT_SORT_COOKIE, sort, secure),
        );
    }
    if form.working_shelf_form.is_some() {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(
                WORKING_SHELF_COOKIE,
                if form.working_shelf.is_some() { "1" } else { "0" },
                secure,
            ),
        );
    }
    if form.confirmations_form.is_some() {
        for (cookie, enabled) in [
            (CONFIRM_UNPIN_COOKIE, form.confirm_unpin.is_some()),
            (CONFIRM_ARCHIVE_COOKIE, form.confirm_archive.is_some()),
            (CONFIRM_DELETE_COOKIE, form.confirm_delete.is_some()),
            (
                CONFIRM_TERMINAL_CLOSE_COOKIE,
                form.confirm_terminal_close.is_some(),
            ),
        ] {
            response.headers_mut().append(
                header::SET_COOKIE,
                pref_set_cookie(cookie, if enabled { "1" } else { "0" }, secure),
            );
        }
    }
    response
}

async fn chat_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let headers = req.headers();
    let current = cookie_value(headers, SEND_SHORTCUT_COOKIE)
        .filter(|v| matches!(v.as_str(), "enter" | "mod-enter" | "mod-enter-multiline"))
        .unwrap_or_else(|| "enter".to_string());
    let control = pref_select_form(
        locale,
        "/settings/chat",
        "send_shortcut",
        &current,
        &[
            ("enter", "Enter".to_string()),
            (
                "mod-enter-multiline",
                "Ctrl/⌘ + Enter for multiline prompts".to_string(),
            ),
            ("mod-enter", "Ctrl/⌘ + Enter always".to_string()),
        ],
    );
    let row = settings_row(
        "Send shortcut",
        Some("Choose when Enter sends a prompt or inserts a new line"),
        Some(&control),
    );
    let checkbox_form = |marker: &str, field: &str, label: &str, checked: bool| {
        format!(
            "<form method=\"post\" action=\"/settings/chat\">\
             <input type=\"hidden\" name=\"{marker}\" value=\"1\">\
             <label class=\"settings-toggle\"><input type=\"checkbox\" name=\"{field}\" value=\"1\"{}> \
             {label}</label> <button class=\"btn\" type=\"submit\">{}</button></form>",
            if checked { " checked" } else { "" },
            esc(&tr(locale, "save"))
        )
    };
    let rich_row = settings_row(
        "Rich text composer",
        Some("Show formatted Markdown as you type."),
        Some(&checkbox_form(
            "rich_text_form",
            "composer_rich_text",
            "Rich text composer",
            bool_cookie(headers, COMPOSER_RICH_TEXT_COOKIE, true),
        )),
    );
    let skills_row = settings_row(
        "Show skills in slash menu",
        Some("Also include skills in the / command menu. Skills always appear when you type $."),
        Some(&checkbox_form(
            "skills_slash_form",
            "skills_in_slash",
            "Show skills in slash menu",
            bool_cookie(headers, SKILLS_SLASH_COOKIE, true),
        )),
    );
    let follow_up = follow_up_behavior_from_headers(headers);
    let follow_up_select = pref_select_form(
        locale,
        "/settings/chat",
        "follow_up_behavior",
        follow_up,
        &[
            ("queue", "Queue".to_string()),
            ("steer", "Steer".to_string()),
        ],
    );
    let follow_up_description = match current.as_str() {
        "mod-enter-multiline" => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl/⌘ + Enter for single-line prompts or Ctrl/⌘ + Shift + Enter for multiline prompts to do the opposite for one message."
        }
        "mod-enter" => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl/⌘ + Shift + Enter to do the opposite for one message."
        }
        _ => {
            "Queue follow-ups while the agent runs or steer the current run. Press Ctrl/⌘ + Enter to do the opposite for one message."
        }
    };
    let follow_up_row = settings_row(
        "Follow-up behavior",
        Some(follow_up_description),
        Some(&follow_up_select),
    );
    let side_target = side_thread_target_from_headers(headers);
    let side_select = pref_select_form(
        locale,
        "/settings/chat",
        "side_thread_target",
        side_target,
        &[
            ("panel", "Side panel".to_string()),
            ("main", "Main view".to_string()),
        ],
    );
    let side_description = if side_target == "panel" {
        "Where a click opens a subagent, a side chat, or a thread on a linked environment. Ctrl/⌘-click or middle-click opens it in the main view instead."
    } else {
        "Where a click opens a subagent, a side chat, or a thread on a linked environment. Ctrl/⌘-click or middle-click opens it in the side panel instead."
    };
    let side_row = settings_row(
        "Open subagents and side chats in",
        Some(side_description),
        Some(&side_select),
    );
    let visibility_select = pref_select_form(
        locale,
        "/settings/chat",
        "tool_visibility",
        tool_visibility_from_headers(headers),
        &[
            ("showAll", "Show all".to_string()),
            ("hideSuccessful", "Hide successful".to_string()),
            ("hideAll", "Hide all".to_string()),
            ("zen", "Zen".to_string()),
        ],
    );
    let visibility_row = settings_row(
        "Tool calls in chat",
        Some(
            "Hide the commands, edits, and searches agents run. Hide successful keeps failures. \
             Zen shows only final answers. Approvals, questions, and errors always show.",
        ),
        Some(&visibility_select),
    );
    let sr_select = pref_select_form(
        locale,
        "/settings/chat",
        "sr_announcements",
        sr_announcements_from_headers(headers),
        &[
            ("status", "Status only".to_string()),
            ("messages", "Status and messages".to_string()),
            ("everything", "Everything".to_string()),
        ],
    );
    let sr_row = settings_row(
        "Screen reader announcements",
        Some(
            "What a screen reader hears from the open thread: a turn starting, needing you, and ending. \
             Status and messages adds what the agent writes before its last message. Everything adds each step.",
        ),
        Some(&sr_select),
    );
    let sr_title_row = settings_row(
        "Screen reader window title",
        Some(
            "Start the window title with the thread's status, like Needs approval, and its name, \
             so screen readers read them first when you switch apps. Taskbars, shared screens, and time trackers see it too.",
        ),
        Some(&checkbox_form(
            "sr_title_form",
            "sr_window_title",
            "Screen reader window title",
            bool_cookie(headers, SR_WINDOW_TITLE_COOKIE, false),
        )),
    );
    let content = settings_section(
        "chat",
        "Chat",
        true,
        &format!(
            "<h3 class=\"settings-subsection-title\">Composer</h3>\
             {rich_row}{row}{skills_row}\
             <h3 class=\"settings-subsection-title\">Follow-ups</h3>\
             {follow_up_row}\
             <h3 class=\"settings-subsection-title\">Subagents and side chats</h3>\
             {side_row}\
             <h3 class=\"settings-subsection-title\">Activity</h3>\
             {visibility_row}\
             <h3 class=\"settings-subsection-title\">Screen reader</h3>\
             {sr_row}{sr_title_row}"
        ),
    );
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/chat",
        "settings_chat",
        &content,
    )))
}

#[derive(Deserialize)]
struct ChatForm {
    send_shortcut: Option<String>,
    rich_text_form: Option<String>,
    composer_rich_text: Option<String>,
    skills_slash_form: Option<String>,
    skills_in_slash: Option<String>,
    follow_up_behavior: Option<String>,
    side_thread_target: Option<String>,
    tool_visibility: Option<String>,
    sr_announcements: Option<String>,
    sr_title_form: Option<String>,
    sr_window_title: Option<String>,
}

async fn chat_form(
    State(_app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    Form(form): Form<ChatForm>,
) -> Response {
    if let Some(value) = form.send_shortcut.as_deref()
        && !matches!(value, "enter" | "mod-enter" | "mod-enter-multiline")
    {
        return (StatusCode::BAD_REQUEST, "Choose a send shortcut.").into_response();
    }
    if let Some(value) = form.follow_up_behavior.as_deref()
        && !matches!(value, "queue" | "steer")
    {
        return (StatusCode::BAD_REQUEST, "Choose a follow-up behavior.").into_response();
    }
    if let Some(value) = form.side_thread_target.as_deref()
        && !matches!(value, "panel" | "main")
    {
        return (StatusCode::BAD_REQUEST, "Choose where subagents and side chats open.").into_response();
    }
    if let Some(value) = form.tool_visibility.as_deref()
        && !matches!(value, "showAll" | "hideSuccessful" | "hideAll" | "zen")
    {
        return (StatusCode::BAD_REQUEST, "Choose tool call visibility.").into_response();
    }
    if let Some(value) = form.sr_announcements.as_deref()
        && !matches!(value, "status" | "messages" | "everything")
    {
        return (StatusCode::BAD_REQUEST, "Choose screen reader announcements.").into_response();
    }
    let secure = request_secure(&uri, &headers);
    let mut response = Redirect::to("/settings/chat").into_response();
    let mut set_cookie = |cookie: &str, value: &str, response: &mut Response| {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(cookie, value, secure),
        );
    };
    if let Some(value) = form.send_shortcut.as_deref() {
        set_cookie(SEND_SHORTCUT_COOKIE, value, &mut response);
    }
    if form.rich_text_form.is_some() {
        set_cookie(
            COMPOSER_RICH_TEXT_COOKIE,
            if form.composer_rich_text.is_some() { "1" } else { "0" },
            &mut response,
        );
    }
    if form.skills_slash_form.is_some() {
        set_cookie(
            SKILLS_SLASH_COOKIE,
            if form.skills_in_slash.is_some() { "1" } else { "0" },
            &mut response,
        );
    }
    if let Some(value) = form.follow_up_behavior.as_deref() {
        set_cookie(FOLLOW_UP_BEHAVIOR_COOKIE, value, &mut response);
    }
    if let Some(value) = form.side_thread_target.as_deref() {
        set_cookie(SIDE_THREAD_TARGET_COOKIE, value, &mut response);
    }
    if let Some(value) = form.tool_visibility.as_deref() {
        set_cookie(TOOL_VISIBILITY_COOKIE, value, &mut response);
    }
    if let Some(value) = form.sr_announcements.as_deref() {
        set_cookie(SR_ANNOUNCEMENTS_COOKIE, value, &mut response);
    }
    if form.sr_title_form.is_some() {
        set_cookie(
            SR_WINDOW_TITLE_COOKIE,
            if form.sr_window_title.is_some() { "1" } else { "0" },
            &mut response,
        );
    }
    response
}

async fn diffs_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let current = match cookie_value(req.headers(), DIFF_IGNORE_WS_COOKIE).as_deref() {
        Some("0") => "false",
        _ => "true",
    };
    let control = pref_select_form(
        locale,
        "/settings/diffs",
        "diff_ignore_whitespace",
        current,
        &[
            ("true", "Hide whitespace changes".to_string()),
            ("false", "Show whitespace changes".to_string()),
        ],
    );
    let row = settings_row(
        "Hide whitespace changes",
        Some("Set whether the diff panel ignores whitespace-only edits by default."),
        Some(&control),
    );
    let layout_control = pref_select_form(
        locale,
        "/settings/diffs",
        "diff_layout",
        diff_layout_from_headers(req.headers()),
        &[
            ("stacked", "Stacked".to_string()),
            ("split", "Split".to_string()),
        ],
    );
    let layout_row = settings_row(
        "Diff layout",
        Some("Show diffs stacked or side by side. The toggle in the diff toolbar changes this too."),
        Some(&layout_control),
    );
    let file_state_control = pref_select_form(
        locale,
        "/settings/diffs",
        "diff_file_state",
        if diff_files_collapsed_from_headers(req.headers()) {
            "collapsed"
        } else {
            "expanded"
        },
        &[
            ("collapsed", "Collapsed".to_string()),
            ("expanded", "Expanded".to_string()),
        ],
    );
    let file_state_row = settings_row(
        "Default diff file state",
        Some("Start with files expanded or collapsed when opening diffs or a pull request's Code tab."),
        Some(&file_state_control),
    );
    let colors_control = pref_select_form(
        locale,
        "/settings/diffs",
        "diff_colors",
        diff_colors_from_headers(req.headers()),
        &[
            ("red-green", "Red & green".to_string()),
            ("blue-orange", "Blue & orange".to_string()),
        ],
    );
    let colors_row = settings_row(
        "Diff colors",
        Some("Choose colors for additions and deletions, including change counts."),
        Some(&colors_control),
    );
    let proactive_control = {
        let checked = if proactive_panels_from_headers(req.headers()) {
            " checked"
        } else {
            ""
        };
        format!(
            "<form method=\"post\" action=\"/settings/diffs\">\
             <input type=\"hidden\" name=\"proactive_panels_form\" value=\"1\">\
             <label class=\"settings-toggle\"><input type=\"checkbox\" name=\"proactive_panels\" value=\"1\"{checked}> \
             Open pull requests and changes panels proactively</label> \
             <button class=\"btn\" type=\"submit\">{}</button></form>",
            esc(&tr(locale, "save"))
        )
    };
    let proactive_row = settings_row(
        "Open pull requests and changes panels proactively",
        Some(
            "Open linked pull requests first. Otherwise, open Changes for edits to at least 3 files or 50 lines.",
        ),
        Some(&proactive_control),
    );
    let pr_links_control = {
        let checked = if pr_links_open_in_app_from_headers(req.headers()) {
            " checked"
        } else {
            ""
        };
        format!(
            "<form method=\"post\" action=\"/settings/diffs\">\
             <input type=\"hidden\" name=\"pr_links_form\" value=\"1\">\
             <label class=\"settings-toggle\"><input type=\"checkbox\" name=\"pr_links_in_app\" value=\"1\"{checked}> \
             Open pull requests in T3 Code</label> \
             <button class=\"btn\" type=\"submit\">{}</button></form>",
            esc(&tr(locale, "save"))
        )
    };
    let pr_links_row = settings_row(
        "Open pull requests in T3 Code",
        Some(
            "Clicking a pull request link opens it in T3 Code. Turn off to open pull request links like any other link, on your git host.",
        ),
        Some(&pr_links_control),
    );
    let content = settings_section(
        "diffs",
        "Diffs & pull requests",
        true,
        &format!(
            "<h3 class=\"settings-subsection-title\">Diffs</h3>\
             {layout_row}{row}{file_state_row}{colors_row}\
             <h3 class=\"settings-subsection-title\">Pull requests</h3>\
             {proactive_row}{pr_links_row}"
        ),
    );
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/diffs",
        "settings_diffs",
        &content,
    )))
}

#[derive(Deserialize)]
struct DiffsForm {
    diff_ignore_whitespace: Option<String>,
    diff_layout: Option<String>,
    diff_file_state: Option<String>,
    diff_colors: Option<String>,
    proactive_panels_form: Option<String>,
    proactive_panels: Option<String>,
    pr_links_form: Option<String>,
    pr_links_in_app: Option<String>,
}

async fn diffs_form(
    State(_app): State<App>,
    uri: Uri,
    headers: HeaderMap,
    Form(form): Form<DiffsForm>,
) -> Response {
    if let Some(value) = form.diff_layout.as_deref()
        && !matches!(value, "stacked" | "split")
    {
        return (StatusCode::BAD_REQUEST, "Choose a diff layout.").into_response();
    }
    if let Some(value) = form.diff_file_state.as_deref()
        && !matches!(value, "collapsed" | "expanded")
    {
        return (StatusCode::BAD_REQUEST, "Choose a default diff file state.").into_response();
    }
    if let Some(value) = form.diff_colors.as_deref()
        && !matches!(value, "red-green" | "blue-orange")
    {
        return (StatusCode::BAD_REQUEST, "Choose diff colors.").into_response();
    }
    if let Some(value) = form.diff_ignore_whitespace.as_deref()
        && !matches!(value, "true" | "false")
    {
        return (StatusCode::BAD_REQUEST, "Choose whether to ignore whitespace.").into_response();
    }
    let secure = request_secure(&uri, &headers);
    let mut response = Redirect::to("/settings/diffs").into_response();
    let mut set_cookie = |cookie: &str, value: &str, response: &mut Response| {
        response.headers_mut().append(
            header::SET_COOKIE,
            pref_set_cookie(cookie, value, secure),
        );
    };
    if let Some(value) = form.diff_ignore_whitespace.as_deref() {
        set_cookie(
            DIFF_IGNORE_WS_COOKIE,
            if value == "true" { "1" } else { "0" },
            &mut response,
        );
    }
    if let Some(value) = form.diff_layout.as_deref() {
        set_cookie(DIFF_LAYOUT_COOKIE, value, &mut response);
    }
    if let Some(value) = form.diff_file_state.as_deref() {
        set_cookie(
            DIFF_FILES_COLLAPSED_COOKIE,
            if value == "collapsed" { "1" } else { "0" },
            &mut response,
        );
    }
    if let Some(value) = form.diff_colors.as_deref() {
        set_cookie(DIFF_COLORS_COOKIE, value, &mut response);
    }
    if form.proactive_panels_form.is_some() {
        set_cookie(
            PROACTIVE_PANELS_COOKIE,
            if form.proactive_panels.is_some() { "1" } else { "0" },
            &mut response,
        );
    }
    if form.pr_links_form.is_some() {
        set_cookie(
            PR_LINKS_IN_APP_COOKIE,
            if form.pr_links_in_app.is_some() { "1" } else { "0" },
            &mut response,
        );
    }
    response
}

async fn tools_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    let gateway = settings
        .get("mcpGatewayEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let stored_servers = settings
        .get("mcpServers")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    let mut rows = String::new();
    rows.push_str(&settings_row(
        &tr(locale, "mcp_gateway"),
        Some(&format!(
            "Gateway sign-in is {} on this host. No gateway accounts or \
             servers are configured here; the gateway list is empty.",
            if gateway { "enabled" } else { "disabled" }
        )),
        Some(&status_pill(if gateway { "enabled" } else { "disabled" })),
    ));
    rows.push_str(&settings_row(
        "Agent MCP servers",
        Some(&format!(
            "Stored MCP server entries: {stored_servers}. This server does \
             not connect to external MCP servers or inject them into agent \
             runs, so editing them here would have no effect and is not \
             offered."
        )),
        None,
    ));
    rows.push_str(&settings_row(
        "This server as an MCP endpoint",
        Some("Agents can read providers, projects, and threads from this host at <code>/mcp</code>."),
        Some("<a class=\"btn\" href=\"/mcp\">Open /mcp</a>"),
    ));
    let content = settings_section("tools", "Tools", true, &rows);
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/tools",
        "settings_tools",
        &content,
    )))
}

/// Whether a custom search URL template is usable (upstream
/// `isValidSearchUrlTemplate`): an http(s) URL containing `%s`, with
/// the same authority for two different fill queries.
fn browser_search_template_valid(template: &str) -> bool {
    if !template.contains("%s") {
        return false;
    }
    let Some((scheme, rest)) = template.split_once("://") else {
        return false;
    };
    if !matches!(scheme, "http" | "https") {
        return false;
    }
    // `%s` in the authority (host or credentials) would send the query
    // somewhere it cannot be a search: two fills would land on
    // different authorities (upstream's check).
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    !rest[..authority_end].contains("%s")
}

async fn browser_settings_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let can_operate = principal(&req).is_some_and(Principal::operates);
    let headers = req.headers();
    let settings = ws::merged_server_settings(&app).unwrap_or(serde_json::Value::Null);
    let agent_access = threads_bool(&settings, "enableAgentBrowserAccess", true);
    let checked = if agent_access { " checked" } else { "" };
    let form_open = "<form class=\"inline-form\" method=\"post\" action=\"/settings/browser\">";
    let agent_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"agent\">\
             <label><input type=\"checkbox\" name=\"agent_access\"{checked}> Agent browser access</label> \
             <button class=\"btn\" type=\"submit\">Save</button></form>"
        ))
    } else {
        Some(format!("<code>{}</code>", if agent_access { "on" } else { "off" }))
    };
    let agent_section = settings_section(
        "browser-agent-access",
        "Agent access",
        true,
        &settings_row(
            "Agent browser access",
            Some("Allow agents to use the shared browser. Projects can override it."),
            agent_control.as_deref(),
        ),
    );

    // Browsing: search engine (web-available upstream) + desktop-only rows.
    let engine = choice_cookie(
        headers,
        BROWSER_SEARCH_ENGINE_COOKIE,
        &["duckduckgo", "google", "bing", "brave", "kagi", "ecosia", "custom"],
        "duckduckgo",
    );
    let engine_options = [
        ("duckduckgo", "DuckDuckGo"),
        ("google", "Google"),
        ("bing", "Bing"),
        ("brave", "Brave Search"),
        ("kagi", "Kagi"),
        ("ecosia", "Ecosia"),
        ("custom", "Custom"),
    ]
    .iter()
    .map(|(value, label)| {
        let selected = if *value == engine { " selected" } else { "" };
        format!("<option value=\"{value}\"{selected}>{label}</option>")
    })
    .collect::<String>();
    let engine_control = if can_operate {
        Some(format!(
            "{form_open}<input type=\"hidden\" name=\"section\" value=\"search\">\
             <select name=\"browser_search_engine\" aria-label=\"Search engine\">{engine_options}</select>\
             <button class=\"btn\" type=\"submit\">Save</button></form>"
        ))
    } else {
        Some(format!("<code>{engine}</code>"))
    };
    let mut browsing_rows = settings_row(
        "Search engine",
        Some("What the address bar searches when you type something that isn't a URL."),
        engine_control.as_deref(),
    );
    if engine == "custom" {
        let custom_url = text_cookie(headers, BROWSER_CUSTOM_SEARCH_URL_COOKIE, 2048);
        let validity = if browser_search_template_valid(&custom_url) {
            ""
        } else {
            " Enter an http or https URL containing %s. Searches use DuckDuckGo until then."
        };
        let custom_control = if can_operate {
            Some(format!(
                "{form_open}<input type=\"hidden\" name=\"section\" value=\"custom\">\
                 <input name=\"browser_custom_search_url\" value=\"{}\" placeholder=\"https://example.com/search?q=%s\" aria-label=\"Custom search URL\">\
                 <button class=\"btn\" type=\"submit\">Save</button></form>",
                esc(&custom_url)
            ))
        } else if custom_url.is_empty() {
            None
        } else {
            Some(format!("<code>{}</code>", esc(&custom_url)))
        };
        browsing_rows.push_str(&settings_row(
            "Custom search URL",
            Some(&format!("Use %s where the search terms go.{validity}")),
            custom_control.as_deref(),
        ));
    }
    // Desktop-only rows: upstream's web panel disables these with this
    // notice (only the Electron desktop host owns them).
    let desktop_only = Some("Only available in the desktop app.");
    for (title, description) in [
        (
            "Browser profiles",
            Some("Profiles separate cookies and logins. Incognito data is cleared when the app closes."),
        ),
        (
            "Open links in",
            Some("Where links in the chat and terminal open. Hold ⌘ or Ctrl while clicking a link to open it in your default browser either way."),
        ),
        (
            "Auto-show floating preview",
            Some("Show the floating preview when an agent opens a browser or device unless the agent says otherwise, and when you close the right panel."),
        ),
        (
            "Default browser viewport",
            Some("Tab size for you and agents. Fill fits the panel; other sizes show the device toolbar."),
        ),
        ("Default browser zoom", Some("Page zoom applied to new browser tabs.")),
        (
            "Default browser appearance",
            Some("The color scheme pages are told to prefer. System follows your OS setting."),
        ),
    ] {
        browsing_rows.push_str(&settings_row(title, description, desktop_only));
    }
    let (status, description) = match crate::browser::browser_binary() {
        Ok(path) => (
            "available",
            format!(
                "Headless capture uses <code>{}</code> (override with \
                 <code>WORKBENCH_BROWSER_BIN</code>). Captures are \
                 1280×720 PNGs or ≤10s recordings from an isolated profile; \
                 interactive sessions run in the thread Browser surface.",
                esc(&path.to_string_lossy())
            ),
        ),
        Err(_) => (
            "unavailable",
            "No Chromium/Chrome executable was found on this host \
             (<code>WORKBENCH_BROWSER_BIN</code> can point at one), so \
             capture and interactive sessions are unavailable."
                .to_string(),
        ),
    };
    browsing_rows.push_str(&settings_row(
        "Headless browser capture",
        Some(&description),
        Some(&status_pill(status)),
    ));
    let browsing_section = settings_section("browser", "Browsing", true, &browsing_rows);
    let recordings_rows = format!(
        "{}{}{}",
        settings_row(
            "Browser recording frame rate",
            Some("Maximum recording rate. 30 fps saves CPU and storage; 60 fps is smoother."),
            desktop_only,
        ),
        settings_row(
            "Show key presses in recordings",
            Some("Show pressed keys and shortcuts in new recordings. Password fields are excluded."),
            desktop_only,
        ),
        settings_row(
            "Show mouse presses in recordings",
            Some("Highlight mouse presses and held buttons in new recordings."),
            desktop_only,
        ),
    );
    let recordings_section = settings_section("browser-recordings", "Recordings", true, &recordings_rows);
    let content = format!("{agent_section}{browsing_section}{recordings_section}");
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/browser",
        "settings_browser",
        &content,
    )))
}

#[derive(Deserialize)]
struct BrowserSettingsForm {
    section: Option<String>,
    agent_access: Option<String>,
    browser_search_engine: Option<String>,
    browser_custom_search_url: Option<String>,
}

async fn browser_settings_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    uri: Uri,
    headers: HeaderMap,
    Form(form): Form<BrowserSettingsForm>,
) -> Response {
    if !principal.operates() {
        return (StatusCode::FORBIDDEN, Html("Browser settings require operator access."))
            .into_response();
    }
    let secure = request_secure(&uri, &headers);
    match form.section.as_deref().map(str::trim) {
        Some("agent") => {
            let mut patch = serde_json::Map::new();
            patch.insert(
                "enableAgentBrowserAccess".to_string(),
                serde_json::Value::Bool(form.agent_access.is_some()),
            );
            match app.store.patch_server_settings(&patch) {
                Ok(()) => Redirect::to("/settings/browser").into_response(),
                Err(error) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(format!("Could not save browser settings: {error}")),
                )
                    .into_response(),
            }
        }
        Some("search") => {
            let engine = form.browser_search_engine.as_deref().unwrap_or_default().trim();
            if !matches!(
                engine,
                "duckduckgo" | "google" | "bing" | "brave" | "kagi" | "ecosia" | "custom"
            ) {
                return (StatusCode::BAD_REQUEST, Html("Choose a search engine.")).into_response();
            }
            let mut response = Redirect::to("/settings/browser").into_response();
            response.headers_mut().append(
                header::SET_COOKIE,
                pref_set_cookie(BROWSER_SEARCH_ENGINE_COOKIE, engine, secure),
            );
            response
        }
        Some("custom") => {
            let url = form.browser_custom_search_url.unwrap_or_default().trim().to_string();
            if url.chars().count() > 2048 {
                return (
                    StatusCode::BAD_REQUEST,
                    Html("Custom search URL must be at most 2048 characters."),
                )
                    .into_response();
            }
            let mut response = Redirect::to("/settings/browser").into_response();
            response.headers_mut().append(
                header::SET_COOKIE,
                pref_set_cookie(
                    BROWSER_CUSTOM_SEARCH_URL_COOKIE,
                    &cookie_encode(&url),
                    secure,
                ),
            );
            response
        }
        _ => (StatusCode::BAD_REQUEST, Html("Unknown browser settings section.")).into_response(),
    }
}

fn env_present(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

async fn secrets_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let settings = crate::ws::merged_server_settings(&app).map_err(ApiError::bad)?;
    let providers_count = settings
        .get("secretProviders")
        .and_then(Value::as_object)
        .map_or(0, serde_json::Map::len);
    let mut rows = String::new();
    rows.push_str(&settings_row(
        &tr(locale, "secret_providers"),
        Some(&format!(
            "Configured secret-provider entries: {providers_count}. No \
             secret resolver exists on this host, so stored entries are \
             never used to fulfil agent secret requests; values are not \
             shown here."
        )),
        None,
    ));
    const ENV_ROWS: &[(&str, &str)] = &[
        ("Linear token", "WORKBENCH_LINEAR_TOKEN"),
        ("Jira base URL", "WORKBENCH_JIRA_BASE_URL"),
        ("Jira email", "WORKBENCH_JIRA_EMAIL"),
        ("Jira token", "WORKBENCH_JIRA_TOKEN"),
        ("GitLab token", "WORKBENCH_GITLAB_TOKEN"),
        ("Forgejo token", "WORKBENCH_FORGEJO_TOKEN"),
        ("Codeberg token", "CODEBERG_TOKEN"),
        ("Bitbucket email", "WORKBENCH_BITBUCKET_EMAIL"),
        ("Bitbucket API token", "WORKBENCH_BITBUCKET_API_TOKEN"),
        ("Azure DevOps token", "WORKBENCH_AZURE_DEVOPS_TOKEN"),
    ];
    for (label, env_name) in ENV_ROWS {
        let present = env_present(env_name);
        rows.push_str(&settings_row(
            label,
            Some(&format!("<code>{env_name}</code> on the host")),
            Some(&status_pill(if present { "present" } else { "missing" })),
        ));
    }
    rows.push_str(&settings_row(
        "Host-specific tokens",
        Some(
            "Per-host variants such as <code>WORKBENCH_GITLAB_TOKEN__GITLAB_EXAMPLE_COM</code> \
             are also honoured by the forge drivers; only presence is reported here, never values.",
        ),
        None,
    ));
    let content = settings_section("secrets", "Secrets", true, &rows);
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/secrets",
        "settings_secrets",
        &content,
    )))
}

pub(crate) fn url_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

async fn render_devices(
    app: &App,
    theme: ThemeMode,
    locale: &str,
    manage: bool,
    can_operate: bool,
    error: Option<&str>,
) -> SettingsResult {
    let alert = settings_alert(error);
    let mut rows = String::new();
    if !manage {
        let description = if app.auth.requires_token() {
            "Device management requires administrator access."
        } else {
            "Device management requires token authentication on the host, so \
             there is nothing to manage here."
        };
        rows.push_str(&settings_row("Devices", Some(description), None));
    } else {
        let devices = app.auth.devices.list()?;
        if devices.is_empty() {
            rows.push_str(&settings_row(
                "No paired devices",
                Some("Devices paired with this environment will appear here."),
                None,
            ));
        }
        for device in &devices {
            let description = format!(
                "{} · created {} · last seen {}",
                esc(device.access.as_str()),
                iso_utc(device.created_at),
                iso_utc(device.last_seen_at),
            );
            let control = format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/settings/devices/revoke\">\
                 <input type=\"hidden\" name=\"device_id\" value=\"{}\">\
                 <button class=\"btn\" type=\"submit\">Revoke</button></form>",
                device.id,
            );
            rows.push_str(&settings_row(
                &esc(&device.label),
                Some(&description),
                Some(&control),
            ));
        }
        let pairings = app.auth.devices.list_pairings()?;
        if !pairings.is_empty() {
            rows.push_str(&settings_row(
                "Pending pairing codes",
                Some("Unredeemed pairing codes for this environment."),
                None,
            ));
            for pairing in &pairings {
                let description = format!(
                    "{} · expires {}",
                    esc(pairing.access.as_str()),
                    iso_utc(pairing.expires_at),
                );
                let control = format!(
                    "<form class=\"inline-form\" method=\"post\" action=\"/settings/devices/revoke-pairing\">\
                     <input type=\"hidden\" name=\"pairing_id\" value=\"{}\">\
                     <button class=\"btn\" type=\"submit\">Revoke code</button></form>",
                    pairing.id,
                );
                rows.push_str(&settings_row(
                    &esc(&pairing.label),
                    Some(&description),
                    Some(&control),
                ));
            }
        }
    }
    let paired_section = settings_section("devices", "Devices", true, &rows);

    // Local device host section: Android devices discovered through adb
    // on this machine, with a live screenshot and navigation controls.
    let (prefs, tools, host_devices) = crate::device_host::snapshot(app).await;
    let mut host_rows = String::new();
    let android_availability = tools
        .platform_availability()
        .into_iter()
        .find(|p| p.platform == "android")
        .expect("android availability");
    let ios_availability = tools
        .platform_availability()
        .into_iter()
        .find(|p| p.platform == "ios")
        .expect("ios availability");
    let host_description = format!(
        "Device support is {} · Android: {} · iOS: {}",
        if prefs.enabled { "on" } else { "off" },
        android_availability
            .reason
            .as_deref()
            .unwrap_or("available through adb"),
        ios_availability
            .reason
            .as_deref()
            .unwrap_or("available"),
    );
    let host_control = if can_operate {
        format!(
            "<form class=\"inline-form\" method=\"post\" action=\"/settings/devices/host-configure\">\
             <label>Device support <select name=\"enabled\">\
             <option value=\"true\"{}>On</option><option value=\"false\"{}>Off</option></select></label> \
             <label>Agent access <select name=\"agent_access_enabled\">\
             <option value=\"true\"{}>On</option><option value=\"false\"{}>Off</option></select></label> \
             <button class=\"btn\" type=\"submit\">Save</button></form>",
            if prefs.enabled { " selected" } else { "" },
            if prefs.enabled { "" } else { " selected" },
            if prefs.agent_access_enabled { " selected" } else { "" },
            if prefs.agent_access_enabled { "" } else { " selected" },
        )
    } else {
        String::new()
    };
    host_rows.push_str(&settings_row(
        "This machine (local)",
        Some(&esc(&host_description)),
        Some(&host_control),
    ));
    if !prefs.enabled {
        host_rows.push_str(&settings_row(
            "Android devices are hidden while device support is off.",
            Some("Turn device support on above, then refresh to discover devices connected through adb."),
            None,
        ));
    }
    let mut any_booted = false;
    for device in &host_devices {
        let state = if device.booted {
            if device.physical { "Booted · physical" } else { "Booted · emulator" }
        } else {
            "Off"
        };
        let description = format!(
            "{} {} · {} · id {}",
            esc(device.platform),
            esc(&device.version),
            state,
            esc(&device.id),
        );
        let mut control = String::new();
        if device.booted {
            any_booted = true;
            let encoded = url_segment(&device.id);
            control.push_str(&format!(
                "<img data-device-shot=\"{}\" class=\"device-shot\" alt=\"Live screenshot of {}\" \
                 src=\"/api/v1/devices/{}/screenshot\">",
                esc(&device.id),
                esc(&device.name),
                encoded,
            ));
            if can_operate {
                for (key, label_id) in [("home", "home"), ("back", "back"), ("recents", "recents")] {
                    let label = tr(locale, label_id);
                    let _ = write!(
                        control,
                        "<form class=\"inline-form\" method=\"post\" action=\"/settings/devices/input\">\
                         <input type=\"hidden\" name=\"device_id\" value=\"{}\">\
                         <input type=\"hidden\" name=\"key\" value=\"{}\">\
                         <button class=\"btn\" type=\"submit\">{}</button></form>",
                        esc(&device.id),
                        key,
                        label,
                    );
                }
            }
        }
        host_rows.push_str(&settings_row(
            &esc(&device.name),
            Some(&description),
            Some(&control),
        ));
    }
    host_rows.push_str(&settings_row(
        "Cloud and iOS device hosts are not available on this server.",
        Some("iOS simulators need macOS with Xcode; Expo (EAS) simulators need a paid Expo account and Simlock needs its own gateway — none run here."),
        None,
    ));
    let script = if any_booted {
        "<script src=\"/workbench-device.js\" defer></script>"
    } else {
        ""
    };
    let content = format!(
        "{}{}{}{}",
        alert,
        paired_section,
        settings_section("local-device-hosts", "Local device hosts", true, &host_rows),
        script,
    );
    Ok(Html(render_shell(
        app,
        theme,
        locale,
        "/settings/devices",
        "settings_devices",
        &content,
    )))
}

async fn devices_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let principal = principal(&req);
    let can_operate = principal.is_none_or(|p| p.operates());
    render_devices(
        &app,
        theme,
        locale,
        can_manage_access(&app, principal),
        can_operate,
        None,
    )
    .await
}

fn parse_bool_field(value: &str) -> Option<bool> {
    match value {
        "true" | "on" => Some(true),
        "false" | "off" => Some(false),
        _ => None,
    }
}

#[derive(Deserialize)]
struct DeviceHostConfigureForm {
    enabled: String,
    agent_access_enabled: String,
}

async fn device_host_configure(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<DeviceHostConfigureForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return match render_devices(&app, theme, locale, false, false, Some("This change requires operator access.")).await {
            Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
            Err(error) => error.into_response(),
        };
    }
    let (Some(enabled), Some(agent_access_enabled)) = (
        parse_bool_field(&form.enabled),
        parse_bool_field(&form.agent_access_enabled),
    ) else {
        return match render_devices(&app, theme, locale, false, true, Some("Device support settings must be on or off.")).await {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        };
    };
    let mut prefs = crate::ws::device_prefs(&app);
    prefs.enabled = enabled;
    prefs.agent_access_enabled = agent_access_enabled;
    if enabled {
        prefs.onboarding_completed = true;
    }
    if let Err(error) = crate::ws::device_persist_prefs(&app, prefs) {
        return match render_devices(&app, theme, locale, false, true, Some(&format!("Could not save device host settings: {error}"))).await {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        };
    }
    if !enabled {
        app.device_host.clear();
        app.device_host.bump();
    } else {
        let tools = crate::device_host::Tools::resolve();
        let listing = crate::device_host::discover(&tools).await;
        app.device_host.store_listing(&listing);
        app.device_host.bump();
    }
    Redirect::to("/settings/devices").into_response()
}

#[derive(Deserialize)]
struct DeviceInputForm {
    device_id: String,
    key: String,
}

async fn device_input_form(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<DeviceInputForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !principal.operates() {
        return match render_devices(&app, theme, locale, false, false, Some("This change requires operator access.")).await {
            Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
            Err(error) => error.into_response(),
        };
    }
    let command = crate::device_host::parse_input(&json!({ "type": "key", "key": form.key }));
    let result = async {
        let command = command?;
        let tools = crate::device_host::Tools::resolve();
        crate::device_host::run_input(&tools, &form.device_id, &command).await
    }
    .await;
    match result {
        Ok(_) => Redirect::to("/settings/devices").into_response(),
        Err(error) => {
            match render_devices(
                &app,
                theme,
                locale,
                false,
                true,
                Some(&format!("Could not send {} to the device: {error}", form.key)),
            )
            .await
            {
                Ok(html) => html.into_response(),
                Err(error) => error.into_response(),
            }
        }
    }
}

#[derive(Deserialize)]
struct DeviceRevokeForm {
    device_id: i64,
}

#[derive(Deserialize)]
struct PairingRevokeForm {
    pairing_id: i64,
}

async fn device_revoke(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<DeviceRevokeForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !can_manage_access(&app, Some(principal)) {
        return match render_devices(&app, theme, locale, false, false, Some("This change requires operator access.")).await {
            Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
            Err(error) => error.into_response(),
        };
    }
    match app.auth.devices.revoke(form.device_id) {
        Ok(_) => Redirect::to("/settings/devices").into_response(),
        Err(error) => match render_devices(
            &app,
            theme,
            locale,
            true,
            true,
            Some(&format!("Could not revoke the device: {error:#}")),
        )
        .await
        {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

async fn device_revoke_pairing(
    State(app): State<App>,
    headers: HeaderMap,
    Extension(principal): Extension<Principal>,
    Form(form): Form<PairingRevokeForm>,
) -> Response {
    let theme = theme_from_headers(&headers);
    let locale = locale_for_request(&app, &headers);
    if !can_manage_access(&app, Some(principal)) {
        return match render_devices(&app, theme, locale, false, false, Some("This change requires operator access.")).await {
            Ok(html) => (StatusCode::FORBIDDEN, html).into_response(),
            Err(error) => error.into_response(),
        };
    }
    match app.auth.devices.revoke_pairing(form.pairing_id) {
        Ok(_) => Redirect::to("/settings/devices").into_response(),
        Err(error) => match render_devices(
            &app,
            theme,
            locale,
            true,
            true,
            Some(&format!("Could not revoke the pairing code: {error:#}")),
        )
        .await
        {
            Ok(html) => html.into_response(),
            Err(error) => error.into_response(),
        },
    }
}

fn cargo_lock_packages() -> Vec<(String, String)> {
    let text = include_str!("../Cargo.lock");
    let mut packages: Vec<(String, String)> = Vec::new();
    let mut name: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            name = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("name = \"") {
            name = Some(rest.trim_end_matches('"').to_string());
        } else if let Some(rest) = line.strip_prefix("version = \"")
            && let Some(name) = name.take()
        {
            let version = rest.trim_end_matches('"').to_string();
            let entry = (name, version);
            if !packages.contains(&entry) {
                packages.push(entry);
            }
        }
    }
    packages.sort();
    packages.dedup();
    packages
}

async fn licenses_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let packages = cargo_lock_packages();
    let mut rows = String::new();
    rows.push_str(&settings_row(
        &format!("{} packages in Cargo.lock", packages.len()),
        Some(
            "Names and versions from this build’s lockfile. License texts \
             are not bundled with the Rust build, so only the package \
             inventory can be listed here.",
        ),
        None,
    ));
    for (name, version) in &packages {
        rows.push_str(&settings_row(
            &esc(name),
            None,
            Some(&format!("<code>{}</code>", esc(version))),
        ));
    }
    let content = settings_section("licenses", "Open source licenses", true, &rows);
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/open-source-licenses",
        "settings_licenses",
        &content,
    )))
}

async fn voice_page(State(app): State<App>, req: Request) -> SettingsResult {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let keys = crate::voice::cloud_keys_value(&app).await;
    let mut rows = String::new();
    rows.push_str(&settings_row(
        "Speech engine",
        Some(&format!(
            "{} Dictation shortcuts, microphone selection, and model \
             downloads need a speech engine this host does not have.",
            crate::voice::UNSUPPORTED_REASON
        )),
        Some(&status_pill("unsupported")),
    ));
    for (label, field) in [
        ("OpenAI key", "openai"),
        ("xAI key", "xai"),
        ("OpenRouter key", "openrouter"),
        ("ElevenLabs key", "elevenlabs"),
    ] {
        let present = keys.get(field) == Some(&Value::Bool(true));
        rows.push_str(&settings_row(
            label,
            Some("Stored in this environment’s cloud speech credentials (presence only; values are never shown)."),
            Some(&status_pill(if present { "present" } else { "missing" })),
        ));
    }
    rows.push_str(&settings_row(
        "Read-aloud voices",
        Some(
            "Hosted and local synthesis providers report an empty catalog \
             on this host; text-to-speech cannot start.",
        ),
        None,
    ));
    let content = settings_section("voice", "Voice", true, &rows);
    Ok(Html(render_shell(
        &app,
        theme,
        locale,
        "/settings/voice",
        "settings_voice",
        &content,
    )))
}

async fn pending_page(
    State(app): State<App>,
    RoutePath(section): RoutePath<String>,
    req: Request,
) -> Response {
    let theme = theme_from_headers(req.headers());
    let locale = locale_for_request(&app, req.headers());
    let path = format!("/settings/{section}");
    let (status, label, title, description) = match section_label(&path) {
        Some(label) if SUPPORTED_PATHS.contains(&path.as_str()) => {
            // Supported sections have their own handlers and never reach
            // this catch-all; keep a safe fallback if routing changes.
            (
                StatusCode::OK,
                label,
                label,
                "This section is not yet available.",
            )
        }
        Some(label) => (
            StatusCode::OK,
            label,
            "Not yet available",
            "This settings section is not yet part of the Rust build.",
        ),
        None => (
            StatusCode::NOT_FOUND,
            "settings",
            "Unknown settings section",
            "Check the address, or choose a section from the navigation.",
        ),
    };
    let row = settings_row(title, Some(description), None);
    let content = settings_section("pending", &tr(locale, label), true, &row);
    (
        status,
        Html(render_shell(&app, theme, locale, &path, label, &content)),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers_with_cookie(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        headers
    }

    #[test]
    fn theme_cookie_parsing() {
        assert_eq!(
            theme_from_headers(&headers_with_cookie("workbench_theme=dark")),
            ThemeMode::Dark
        );
        assert_eq!(
            theme_from_headers(&headers_with_cookie("other=1; workbench_theme=light; x=y")),
            ThemeMode::Light
        );
        assert_eq!(
            theme_from_headers(&headers_with_cookie("workbench_theme=system")),
            ThemeMode::System
        );
        // Missing or invalid values fall back to System.
        assert_eq!(theme_from_headers(&HeaderMap::new()), ThemeMode::System);
        assert_eq!(
            theme_from_headers(&headers_with_cookie("workbench_theme=neon")),
            ThemeMode::System
        );
        assert_eq!(ThemeMode::parse(" DARK "), Some(ThemeMode::Dark));
        assert_eq!(ThemeMode::parse(""), None);
    }

    #[test]
    fn nav_covers_the_upstream_hierarchy() {
        // Every upstream section keeps its route: supported ones render
        // real pages, the rest render the pending notice.
        for path in SUPPORTED_PATHS {
            assert!(section_label(path).is_some(), "missing label for {path}");
        }
        for slug in [
            "general",
            "chat",
            "diffs",
            "keybindings",
            "voice",
            "snap-shot",
            "tools",
            "browser",
            "devices",
            "scheduled-tasks",
            "projects",
            "source-control",
            "worktrees",
            "connections",
            "secrets",
            "maintenance",
            "diagnostics",
            "labs",
            "open-source-licenses",
        ] {
            assert!(
                section_label(&format!("/settings/{slug}")).is_some(),
                "missing pending label for {slug}"
            );
        }
        assert_eq!(
            active_nav_path("/settings/diagnostics"),
            "/settings/maintenance"
        );
        assert_eq!(
            active_nav_path("/settings/open-source-licenses"),
            "/settings/about"
        );
    }

    #[test]
    fn appearance_tiles_mark_only_the_current_mode() {
        let html = appearance_tiles("en", ThemeMode::Dark);
        assert!(html.contains("action=\"/settings/appearance\""));
        assert!(html.contains("name=\"theme\" value=\"dark\""));
        assert_eq!(html.matches("aria-pressed=\"true\"").count(), 1);
        assert_eq!(html.matches("aria-pressed=\"false\"").count(), 2);
        assert!(html.contains("aria-label=\"Follow the system appearance\""));
        assert!(html.contains("aria-label=\"Use light mode\""));
        assert!(html.contains("aria-label=\"Use dark mode\""));
        assert!(!html.contains("<script"));
        assert!(!html.contains("style=\""));
    }

    #[test]
    fn pending_sections_have_no_controls() {
        let row = settings_row(
            "Not yet available",
            Some("This settings section is not yet part of the Rust build."),
            None,
        );
        assert!(!row.contains("<button"));
        assert!(!row.contains("<form"));
        assert!(!row.contains("<input"));
    }

    #[test]
    fn sidebar_layout_default_round_trip_and_parse_guards() {
        let default = SidebarRowLayout::default_layout();
        assert!(default.is_default());
        assert_eq!(
            default.encode(),
            "v1|fit|top:projectIcon,projectName,spacer,timeStatus|middle:title:truncate|\
             bottom:environment:wide,spacer,terminals,subagents,pullRequest,issues,provider|\
             hidden:branch:wide"
        );
        assert_eq!(SidebarRowLayout::parse(&default.encode()), default);
        // Malformed encodings fall back to the default.
        assert_eq!(SidebarRowLayout::parse("garbage"), SidebarRowLayout::default_layout());
        assert_eq!(SidebarRowLayout::parse(""), SidebarRowLayout::default_layout());
        // Unknown tokens/forms are dropped or defaulted; duplicates keep
        // the first placement; spacers may repeat.
        let parsed = SidebarRowLayout::parse(
            "v1|same|top:title:bogus,unknownToken,spacer,spacer|middle:|bottom:environment:compact|hidden:branch",
        );
        assert!(parsed.same_height);
        assert_eq!(parsed.line("top")[0].form, Some("truncate"));
        assert_eq!(
            parsed.line("top").iter().filter(|token| token.id == "spacer").count(),
            2
        );
        assert_eq!(parsed.token_form("bottom", "environment"), Some("compact"));
        assert_eq!(parsed.token_form("hidden", "branch"), Some("wide"));
        assert!(parsed.line("middle").is_empty());
    }

    #[test]
    fn sidebar_layout_cookie_reads_through_headers() {
        let layout = SidebarRowLayout::parse(
            "v1|same|top:projectIcon|middle:title:wrap|bottom:|hidden:",
        );
        let encoded = cookie_encode_strict(&layout.encode());
        let headers = headers_with_cookie(&format!("workbench_sidebar_row_layout={encoded}"));
        assert_eq!(sidebar_layout_from_headers(&headers), layout);
        assert_eq!(
            sidebar_layout_from_headers(&HeaderMap::new()),
            SidebarRowLayout::default_layout()
        );
    }

    #[test]
    fn theme_import_parses_t3_and_vscode_files() {
        let t3 = parse_theme_import(
            r##"{"version":1,"name":"Rosewood","appearance":"light","colors":{"background":"#fcfcfc","accent":"#1b4ed8","foreground":"#111111"},"variants":{"dark":{"background":"#0a0a0a","accent":"#8b9cff"}}}"##,
        )
        .unwrap();
        assert_eq!(t3.id, "rosewood");
        assert_eq!(t3.appearance, "light");
        assert_eq!(t3.colors.canvas, "#fcfcfc");
        assert!(t3.variants.contains_key("dark"));

        let vscode = parse_theme_import(
            r##"{"name":"night-owl","type":"dark","colors":{"editor.background":"#0b1220","editor.foreground":"#d6deeb","sideBar.background":"#0d1526","button.background":"#7fdbca","editorWidget.background":"#101a2c"}}"##,
        )
        .unwrap();
        assert_eq!(vscode.label, "Night Owl");
        assert_eq!(vscode.id, "night-owl-vscode");
        assert_eq!(vscode.appearance, "dark");
        assert_eq!(vscode.colors.sidebar.as_deref(), Some("#0d1526"));
        assert_eq!(vscode.colors.message_action.as_deref(), Some("#7fdbca"));

        // Upstream's exact refusal strings.
        assert_eq!(
            parse_theme_import("not json").unwrap_err(),
            "That theme file is not valid JSON."
        );
        assert_eq!(
            parse_theme_import("[1,2]").unwrap_err(),
            "Theme files must contain a JSON object."
        );
        assert_eq!(
            parse_theme_import(r##"{"name":"x","colors":{"editor.foreground":"#ffffff"}}"##)
                .unwrap_err(),
            "That VS Code theme has no \"editor.background\" color, so there is nothing to build a palette from."
        );
    }

    #[test]
    fn custom_theme_ids_uniquify_and_css_sanitizes() {
        let base = CustomTheme {
            id: "grove".to_string(),
            label: "Grove".to_string(),
            appearance: "light".to_string(),
            colors: ThemeColors {
                canvas: "#ffffff".to_string(),
                foreground: None,
                sidebar: None,
                surface: None,
                accent: "#000000".to_string(),
                accent_surface: None,
                message_surface: None,
                message_action: None,
                border: None,
                code_background: None,
            },
            variants: Default::default(),
            css: None,
        };
        // `grove` is a built-in id, so the copy becomes Grove (1).
        let inserted = insert_custom_theme(&[], base).unwrap();
        assert_eq!(inserted.label, "Grove (1)");
        assert_eq!(inserted.id, "grove-1");

        assert_eq!(
            sanitize_theme_css("a{color:red}"),
            "a{color:red}"
        );
        assert_eq!(sanitize_theme_css("x</style><script>"), "x><script>");
        assert_eq!(sanitize_theme_css("a expression(b)"), "a b)");
        assert!(is_literal_color("oklch(0.5 0.1 20)"));
        assert!(!is_literal_color("var(--accent)"));
        assert!(!is_literal_color("#12345"));
        assert!(!is_literal_color("red; background:url(x)"));
    }

    #[test]
    fn thread_details_defaults_and_order() {
        let defaults = thread_details_from_headers(&HeaderMap::new());
        assert_eq!(defaults.len(), 10);
        assert!(defaults.contains(&"servers"));
        assert!(!defaults.contains(&"tasks"));
        let headers = headers_with_cookie("workbench_thread_details=environment,tasks");
        assert_eq!(
            thread_details_from_headers(&headers),
            vec!["environment", "tasks"]
        );
        let headers = headers_with_cookie(
            "workbench_thread_details_order=machineLoad,environment,environment,bogus,tasks",
        );
        let order = thread_details_order_from_headers(&headers);
        assert_eq!(order[0], "machineLoad");
        assert_eq!(order[1], "environment");
        assert_eq!(order.len(), 14);
    }
}
