//! Server-rendered Workbench UI.
//!
//! All HTML is generated in Rust and escaped before interpolation. The only
//! stylesheet is [`CSS`], served by the parent server at `/workbench.css`.
//! While a run is active the transcript is shown in a same-origin iframe
//! pointing at `/transcript/{id}`, whose document meta-refreshes itself;
//! the composer is outside that frame, so a typed draft is never replaced
//! by a refresh.

use std::{collections::HashSet, fmt::Write};

use crate::draft_workspace::DraftWorkspace;
use crate::provider::ProviderInfo;
use crate::store::{ApprovalRequest, Message, Project, QueuedPrompt, Thread, ThreadIssue};

pub const CSS: &str = include_str!("../assets/workbench.css");

/// Applies the cookie-backed appearance preferences (chat width, glass
/// opacity, contrast, HTML preview width, panel animation, typography)
/// as CSS custom properties before first paint, mirroring upstream's
/// `applyAppearanceContrast` / `applyAppearanceFontVariables`. Shared by
/// the workspace shell and the settings shell.
/// External appearance script tag. The body lives in
/// `assets/workbench-appearance.js` (served at `/workbench-appearance.js`)
/// because the shells' CSP (`script-src 'self'`) refuses inline
/// scripts — the prefs/themes application must run from a
/// same-origin file, before first paint via a blocking head script.
pub(crate) const APPEARANCE_SCRIPT: &str = r#"<script src="/workbench-appearance.js"></script>"#;

pub struct Page<'a> {
    pub projects: &'a [Project],
    pub threads: &'a [Thread],
    pub selected: Option<&'a Thread>,
    pub messages: &'a [Message],
    pub runs: &'a [crate::store::Run],
    pub queue: &'a [QueuedPrompt],
    pub parent_id: Option<i64>,
    pub children: &'a [i64],
    pub issues: &'a [ThreadIssue],
    pub providers: &'a [ProviderInfo],
    pub environment_label: &'a str,
    pub settled_threads: &'a HashSet<i64>,
    pub limited_threads: &'a HashSet<i64>,
    pub draft_project: Option<&'a Project>,
    pub draft_workspace: Option<&'a DraftWorkspace>,
    pub scratch: bool,
    pub scratch_project_id: Option<i64>,
    pub draft_id: Option<&'a str>,
    pub sent_draft: Option<&'a str>,
    pub default_runtime_mode: Option<&'a str>,
    pub notice: Option<&'a str>,
    pub signed_in: bool,
    pub can_operate: bool,
    pub can_manage_access: bool,
    pub inspector: bool,
    pub inspector_explicit: bool,
    pub browser: bool,
    pub devices: bool,
    pub devices_enabled: bool,
    pub appearance: &'static str,
    /// Boring-sidebar lab: group the main thread list into project
    /// folders (pinned stay on top, Working/Settled shelves below).
    pub boring_sidebar: bool,
    /// Sidebar project grouping mode (Settings → General; upstream
    /// `sidebarProjectGroupingMode`): `repository` (default),
    /// `repository_path`, or `separate`.
    pub project_grouping: &'static str,
    /// Sidebar project sort order (Settings → General; upstream
    /// `sidebarProjectSortOrder`): `updated_at` (default), `created_at`,
    /// or `manual`.
    pub project_sort: &'static str,
    /// Working-section preference (Settings → General; upstream
    /// `sidebarWorkingShelfEnabled`, default on). The boring sidebar
    /// has no Working section regardless.
    pub working_shelf: bool,
    /// Proactively opened panel (Settings → Diffs, upstream
    /// `proactivePanelsEnabled`): linked pull requests first, else
    /// Changes for edits to at least 3 files or 50 lines. Computed
    /// by the index handler only when the preference is on.
    pub proactive_panel: Option<ProactivePanel>,
    /// Draft-landing failure (upstream index retry state) when the
    /// landing draft workspace could not load.
    pub draft_error: Option<String>,
    /// No-projects hero (upstream `NoProjectsHero`) when the server
    /// has no projects and onboarding is complete.
    pub no_projects_hero: bool,
    /// Follow-up behavior (Settings → Chat): true = steer (default).
    pub follow_up_steer: bool,
    /// Tool call visibility (Settings → Chat): `showAll` (default),
    /// `hideSuccessful`, `hideAll`, or `zen`.
    pub tool_visibility: &'static str,
    /// Screen-reader announcement level (Settings → Chat):
    /// `status` (default), `messages`, or `everything`.
    pub sr_announcements: &'static str,
    /// Screen-reader window-title prefix preference (Settings → Chat).
    pub sr_window_title: bool,
    /// Subagent/side-chat open target (Settings → Chat): side panel
    /// (default) embeds transcripts; main view links plainly.
    pub side_thread_panel: bool,
    /// Snooze preset labels (Settings → Threads presets or upstream
    /// defaults), index-aligned with the presets the snooze form
    /// handler resolves.
    pub snooze_presets: Vec<String>,
    /// Enabled thread-detail items (Settings → Appearance); `None`
    /// means upstream's defaults (ten of fourteen on).
    pub thread_details: Option<Vec<&'static str>>,
    /// Thread-details card order (Settings → Appearance); `None`
    /// means registry order.
    pub thread_details_order: Option<Vec<&'static str>>,
    /// Sidebar thread-row layout (Settings → Appearance); `None`
    /// means upstream's default lines.
    pub sidebar_layout: Option<crate::settings_ui::SidebarRowLayout>,
    /// Per-thread sidebar extras (branch, running terminals, linked
    /// issues/pull request, subagents) for the layout tokens.
    pub sidebar_extras: std::collections::HashMap<i64, SidebarThreadExtra>,
    /// Discovered local-server URLs for the selected thread (the
    /// Servers thread-details section).
    pub detail_servers: Vec<String>,
    /// Schedules for the selected thread (the Automations section).
    pub detail_schedules: Vec<crate::store::Schedule>,
    /// Recorded provider-token total for the selected thread (the
    /// Usage limits / Context window sections).
    pub detail_tokens: i64,
    /// One-line host load summary for the Machine load section.
    pub detail_machine_load: Option<String>,
    /// Math rendering preference (Settings → Appearance).
    pub math_rendering: bool,
    pub timestamp_format: &'static str,
    pub locale: &'static str,
    pub guest_pending: &'a [crate::store::GuestMessage],
}

    /// The panel the proactive-panels preference opens first on a
/// thread page (Settings → Diffs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProactivePanel {
    PullRequest(Vec<ProactivePrLink>),
    Changes {
        files: usize,
        additions: u64,
        deletions: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProactivePrLink {
    pub number: i64,
    pub repository: String,
    pub url: String,
}


/// Host-fact sidebar extras merged in at page-build time.
#[derive(Debug, Clone, Default)]
pub struct SidebarThreadExtra {
    pub branch: Option<String>,
    pub terminals: usize,
    pub issues: usize,
    pub pull_request: Option<i64>,
    pub subagents: usize,
}

/// Escape text for both element and double-quoted attribute contexts.
pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Localized message for this page's locale (`crate::i18n`).
fn tr(page: &Page<'_>, id: &str) -> String {
    crate::i18n::t(page.locale, id)
}

/// Lowercase token safe for use in CSS class / `data-status` values.
fn token(s: &str) -> String {
    let mut out = String::new();
    for ch in s.trim().chars() {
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

fn is_active_status(status: &str) -> bool {
    matches!(
        token(status).as_str(),
        "running"
            | "active"
            | "streaming"
            | "working"
            | "busy"
            | "generating"
            | "in-progress"
            | "inprogress"
            | "queued"
            | "pending"
            | "processing"
            | "thinking"
            | "started"
            | "run"
            | "live"
    )
}

fn is_active(thread: &Thread) -> bool {
    is_active_status(&thread.status)
}

fn display_status(status: &str) -> &str {
    if status.trim().is_empty() {
        "Unknown"
    } else {
        status.trim()
    }
}

fn display_title(locale: &str, thread: &Thread) -> String {
    if thread.title.trim().is_empty() {
        crate::i18n::t(locale, "untitled_thread")
    } else {
        thread.title.clone()
    }
}

fn project_label(projects: &[Project], project_id: i64) -> String {
    match projects.iter().find(|p| p.id == project_id) {
        Some(p) if !p.name.trim().is_empty() => p.name.clone(),
        Some(p) => p.path.clone(),
        None => format!("Project #{project_id}"),
    }
}

fn provider_options(locale: &str, providers: &[ProviderInfo], selected: Option<&str>) -> String {
    let mut out = String::new();
    let selected = selected.filter(|s| !s.trim().is_empty());
    let has_selected = selected.is_some_and(|sel| providers.iter().any(|p| p.id == sel));

    // Preserve a current value the provider list no longer offers, so saving
    // settings does not silently change it.
    if let Some(sel) = selected.filter(|_| !has_selected) {
        out.push_str(&format!(
            "<option value=\"{}\" selected>{}</option>",
            esc(sel),
            esc(sel)
        ));
    }
    if providers.is_empty() && selected.is_none() {
        out.push_str("<option value=\"\" disabled selected>No providers configured</option>");
    }
    for p in providers {
        let is_selected = selected == Some(p.id);
        let label = if p.available {
            p.label.to_string()
        } else {
            // Parenthetical suffix: upstream "Unavailable" is capitalized
            // as a standalone pill; lowercase its first letter here.
            let unavailable = crate::i18n::t(locale, "unavailable");
            let mut suffix = unavailable.chars();
            let lowered = match suffix.next() {
                Some(first) => first.to_lowercase().collect::<String>() + suffix.as_str(),
                None => unavailable,
            };
            format!("{} ({})", p.label, lowered)
        };
        let mut attrs = String::new();
        if is_selected {
            attrs.push_str(" selected");
        }
        if !p.available {
            attrs.push_str(" disabled");
        }
        out.push_str(&format!(
            "<option value=\"{}\"{}>{}</option>",
            esc(p.id),
            attrs,
            esc(&label)
        ));
    }
    out
}

/// Format a Unix timestamp (seconds) as `YYYY-MM-DD HH:MM:SS UTC` without
/// external crates (civil-from-days algorithm).
pub(crate) fn format_timestamp(ts: i64) -> String {
    format_timestamp_mode(ts, "24-hour")
}

/// [`format_timestamp`] with the settings-page format preference:
/// `24-hour` keeps the `YYYY-MM-DD HH:MM:SS UTC` form; `12-hour` converts
/// the hour with an AM/PM marker. `locale` is localized by
/// `crate::i18n::format_datetime` at the renderer instead of here.
pub(crate) fn format_timestamp_mode(ts: i64, mode: &str) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let (hour, minute, second) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    if mode == "12-hour" {
        let meridiem = if hour < 12 { "AM" } else { "PM" };
        let hour12 = match hour % 12 {
            0 => 12,
            h => h,
        };
        format!("{year:04}-{month:02}-{day:02} {hour12:02}:{minute:02}:{second:02} {meridiem} UTC")
    } else {
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
    }
}

fn message_html(
    message: &Message,
    timestamp_format: &str,
    locale: &str,
    math_rendering: bool,
) -> String {
    let role_token = token(&message.role);
    let (role_class, role_label) = match role_token.as_str() {
        "user" => ("message-user", message.role.trim()),
        "assistant" => ("message-assistant", message.role.trim()),
        "system" | "status" => ("message-system", message.role.trim()),
        "tool" => ("message-tool", message.role.trim()),
        "error" => ("message-error", message.role.trim()),
        _ => ("message-other", message.role.trim()),
    };
    let role_label = if role_label.is_empty() {
        "Message"
    } else {
        role_label
    };
    let time_html = if message.created_at > 0 {
        let (display, iso) = if timestamp_format == "locale" {
            let (year, month, day, hour, minute, second) =
                crate::i18n::utc_parts(message.created_at);
            (
                crate::i18n::format_datetime(locale, message.created_at),
                format!(
                    "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
                ),
            )
        } else {
            let display = format_timestamp_mode(message.created_at, timestamp_format);
            let iso = display.replace(" UTC", "Z").replace(' ', "T");
            (display, iso)
        };
        format!("<time class=\"message-time\" datetime=\"{iso}\">{display}</time>")
    } else {
        String::new()
    };
    let content = if role_token == "assistant" {
        format!(
            "<div class=\"message-markdown\">{}</div>",
            markdown(&message.text, math_rendering)
        )
    } else {
        format!("<p class=\"message-text\">{}</p>", esc(&message.text))
    };
    let images = message.images.iter().map(|image| {
        format!("<img loading=\"lazy\" style=\"max-width:100%;max-height:240px;object-fit:contain\" src=\"/api/v1/threads/{}/messages/{}/images/{}\" alt=\"{}\">", message.thread_id, message.id, image.position, esc(&image.filename))
    }).collect::<String>();
    format!(
        "<li id=\"message-{id}\" class=\"message {role_class}\">\
         <div class=\"message-head\">\
         <span class=\"message-role\" data-role=\"{role_token}\">{role}</span>{time_html}\
         </div>\
         {images}{content}\
         </li>",
        id = message.id,
        role_token = esc(&role_token),
        role = esc(role_label),
    )
}

fn markdown(text: &str, math_rendering: bool) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
    let mut output = String::new();
    let mut safe_links = Vec::new();
    let mut options = Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH;
    if math_rendering {
        // Settings → Appearance math rendering: pulldown-cmark's
        // math parser emits InlineMath/DisplayMath spans (the
        // composer keeps TeX source editable, as upstream).
        options |= Options::ENABLE_MATH;
    }
    let events = Parser::new_ext(text, options)
        .filter_map(|event| match event {
            Event::Html(code) | Event::InlineHtml(code) => Some(Event::Text(code)),
            Event::Start(Tag::Image { .. }) | Event::End(TagEnd::Image) => None,
            Event::Start(Tag::Link { ref dest_url, .. }) => {
                let safe = reqwest::Url::parse(dest_url).is_ok_and(|url| {
                    matches!(url.scheme(), "https" | "http")
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                });
                safe_links.push(safe);
                safe.then_some(event)
            }
            Event::End(TagEnd::Link) => safe_links.pop().unwrap_or(false).then_some(event),
            _ => Some(event),
        });
    html::push_html(&mut output, events);
    output
}

/// Tool-call visibility (Settings → Chat): whether a stored message
/// shows under the preference. Tool steps are `tool`-role messages;
/// success is inferred from failure markers in their text (the
/// parsers' descriptions are not structured), which is the stated
/// simplification for `hideSuccessful`. Approvals, questions and
/// errors always show.
fn message_visible(message: &Message, visibility: &str) -> bool {
    let role = token(&message.role);
    match visibility {
        "hideAll" => role != "tool",
        "hideSuccessful" => {
            if role != "tool" {
                return true;
            }
            let text = message.text.to_lowercase();
            text.contains("error")
                || text.contains("failed")
                || text.contains("failure")
                || text.contains("exit 1")
                || text.contains("exit code 1")
                || text.contains("nonzero")
                || text.contains("panic")
        }
        "zen" => !matches!(role.as_str(), "tool" | "status" | "system"),
        _ => true,
    }
}

fn messages_html(
    locale: &str,
    messages: &[Message],
    timestamp_format: &str,
    math_rendering: bool,
    visibility: &str,
) -> String {
    let visible: Vec<&Message> = messages
        .iter()
        .filter(|message| message_visible(message, visibility))
        .collect();
    if visible.is_empty() {
        return format!(
            "<p class=\"empty-note\">{}</p>",
            esc(&crate::i18n::t(locale, "local.no_messages_yet"))
        );
    }
    let mut out = String::from("<ol class=\"messages\">\n");
    for message in visible {
        out.push_str(&message_html(message, timestamp_format, locale, math_rendering));
        out.push('\n');
    }
    out.push_str("</ol>");
    out
}

fn head_html(title: &str, refresh_url: Option<i64>, lang: &str) -> String {
    let refresh = match refresh_url {
        Some(id) => format!("<meta http-equiv=\"refresh\" content=\"3; url=/transcript/{id}\">\n"),
        None => String::new(),
    };
    format!(
        "<!doctype html>\n<html lang=\"{lang}\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n\
         {refresh}\
         <title>{title}</title>\n\
         <link rel=\"stylesheet\" href=\"/workbench.css\">\n\
         {appearance_script}\n\
         </head>\n", appearance_script = APPEARANCE_SCRIPT
    )
}

/// Standalone transcript document served at `/transcript/{thread_id}`.
/// Meta-refreshes every 3 seconds only while the thread's run is active.
pub fn transcript(
    thread: &Thread,
    messages: &[Message],
    approvals: &[ApprovalRequest],
    embed: bool,
    appearance: &str,
    timestamp_format: &str,
    locale: &str,
    math_rendering: bool,
    visibility: &str,
) -> String {
    let active = is_active(thread);
    let title = display_title(locale, thread);
    let mut out = String::with_capacity(4096);
    let mut head = head_html(
        &format!("Transcript: {} — Gravel", esc(&title)),
        active.then_some(thread.id),
        locale,
    )
    .replacen(
        &format!("<html lang=\"{locale}\">"),
        &format!(
            "<html lang=\"{}\" data-appearance-mode=\"{}\">",
            esc(locale),
            esc(appearance)
        ),
        1,
    );
    if embed {
        let source = format!("/transcript/{}", thread.id);
        head = head.replace(&format!("{source}\""), &format!("{source}?embed=true\""));
    }
    out.push_str(&head);
    if embed {
        out.push_str(r#"<body class="transcript-page transcript-embedded">"#);
    } else {
        out.push_str("<body class=\"transcript-page\">\n");
        out.push_str("<header class=\"transcript-page-head\">\n");
        out.push_str("<p class=\"eyebrow\">Gravel transcript</p>\n");
        out.push_str(&format!("<h1>{}</h1>\n", esc(&title)));
        let model = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        out.push_str(&format!(
            "<dl class=\"meta-line\" aria-label=\"{}\">\n",
            esc(&crate::i18n::t(locale, "thread_details"))
        ));
        out.push_str(&format!(
            "<div><dt>{}</dt> <dd>{}{}</dd></div>\n",
            esc(&crate::i18n::t(locale, "provider")),
            esc(&thread.provider),
            model.map_or_else(
                || format!(" ({})", esc(&crate::i18n::t(locale, "default_model"))),
                |m| format!(" ({})", esc(m))
            )
        ));
        out.push_str(&format!(
            "<div><dt>{}</dt> \
         <dd><span class=\"pill\" data-status=\"{}\">{}</span></dd></div>\n",
            esc(&crate::i18n::t(locale, "status")),
            esc(&token(&thread.status)),
            esc(display_status(&thread.status))
        ));
        out.push_str("</dl>\n");
        if active {
            out.push_str(
                "<p class=\"form-hint\" role=\"status\">Live — updating automatically.</p>\n",
            );
        }
        out.push_str(&format!(
            "<p><a href=\"/?thread={}\">Open in Gravel</a></p>\n",
            thread.id
        ));
        out.push_str("</header>\n");
    }
    for approval in approvals {
        use std::fmt::Write;
        let id = thread.id;
        let title = esc(&approval.title);
        let details = esc(&approval.details);
        let request = esc(&approval.request_id);
        let decline = esc(&crate::i18n::t(locale, "decline"));
        write!(
            out,
            r#"<section class="workspace-output panel" aria-label="Approval request">
<h2>{title}</h2><pre>{details}</pre>
<form method="post" target="_top" action="/thread/{id}/approval">
<input type="hidden" name="request_id" value="{request}">
<button class="btn btn-primary" type="submit" name="approved" value="true">Approve once</button>
<button class="btn" type="submit" name="approved" value="false">{decline}</button></form>
</section>"#
        )
        .unwrap();
    }
    out.push_str("<section aria-label=\"Transcript messages\">\n");
    out.push_str(&messages_html(locale, messages, timestamp_format, math_rendering, visibility));
    out.push_str("\n</section>\n</body>\n</html>\n");
    out
}

fn model_label(page: &Page<'_>, thread: &Thread) -> String {
    page.providers
        .iter()
        .find(|provider| provider.id == thread.provider)
        .map_or_else(|| tr(page, "provider"), |provider| provider.label.to_string())
}

/// Human status label shared by the window-title prefix and the
/// screen-reader live region (mirrored in workbench-composer.js).
pub(crate) fn thread_status_label(status: &str) -> &'static str {
    let token = status.trim().to_ascii_lowercase();
    if token.contains("approval") {
        "Needs approval"
    } else if token == "queued" || token == "pending" {
        "Queued"
    } else if token.contains("fail") || token.contains("error") {
        "Failed"
    } else if token.contains("interrupt") {
        "Interrupted"
    } else if is_active_status(&token) {
        "Working"
    } else if token == "idle" || token == "completed" || token == "done" {
        "Done"
    } else {
        ""
    }
}

fn sr_announcement_text(page: &Page<'_>, thread: &Thread) -> String {
    let label = thread_status_label(&thread.status);
    let title = display_title(page.locale, thread);
    let status_text = if label.is_empty() {
        title
    } else {
        format!("{label}: {title}")
    };
    let snippet = |message: &Message| -> String {
        let text: String = message.text.split_whitespace().collect::<Vec<_>>().join(" ");
        text.chars().take(160).collect()
    };
    match page.sr_announcements {
        "messages" => match page
            .messages
            .iter()
            .rev()
            .find(|message| token(&message.role) == "assistant")
        {
            Some(message) => format!("{status_text}. {}", snippet(message)),
            None => status_text,
        },
        "everything" => match page.messages.last() {
            Some(message) => format!("{status_text}. {}", snippet(message)),
            None => status_text,
        },
        _ => status_text,
    }
}

fn selected_thread_html(page: &Page<'_>, thread: &Thread) -> String {
    let active = is_active(thread);
    let id = thread.id;
    let title = display_title(page.locale, thread);
    let project = page
        .projects
        .iter()
        .find(|project| project.id == thread.project_id);
    let transcript_label = esc(&tr(page, "transcript"));
    let mut out = format!(
        r#"<article class="selected-thread">{}<div class="thread-grid"><div class="conversation">
<section class="conversation-transcript" aria-label="{transcript_label}">"#,
        thread_header(page, project, &title),
    );
    if active {
        write!(out, r#"<iframe class="transcript-frame" src="/transcript/{id}?embed=true" title="Live transcript for {}"></iframe>"#, esc(&title)).unwrap();
    } else {
        out.push_str(&messages_html(
            page.locale,
            page.messages,
            page.timestamp_format,
            page.math_rendering,
            page.tool_visibility,
        ));
    }
    out.push_str("</section>");
    {
        use std::fmt::Write as _;
        let _ = write!(
            out,
            r#"<div class="visually-hidden" aria-live="polite" data-sr-announcements="{}" data-thread-id="{}">{}</div>"#,
            esc(page.sr_announcements),
            thread.id,
            esc(&sr_announcement_text(page, thread)),
        );
    }

    if !page.runs.is_empty() {
        write!(
            out,
            "<details class=\"runs\"><summary>Runs ({})</summary><ol>",
            page.runs.len()
        )
        .unwrap();
        for run in page.runs.iter().rev() {
            let started = format_timestamp_mode(run.started_at, page.timestamp_format);
            write!(
                out,
                r#"<li><a href="/thread/{id}/runs/{run_id}/diff">Run #{run_id}</a> <span data-status="{}">{}</span> <time>{}</time></li>"#,
                token(&run.status),
                esc(&run.status),
                esc(&started),
                id = thread.id,
                run_id = run.id,
            )
            .unwrap();
        }
        out.push_str("</ol></details>");
    }

    if page.can_operate && !page.queue.is_empty() {
        write!(
            out,
            r#"<details class="queued-prompts"><summary>{} queued prompts</summary><ol>"#,
            page.queue.len()
        )
        .unwrap();
        for item in page.queue {
            let prompt = esc(&item.prompt);
            let prompt_id = item.id;
            write!(out, r#"<li><pre>{prompt}</pre><form method="post" action="/thread/{id}/queue/{prompt_id}/remove"><button class="btn" type="submit">Remove prompt</button></form></li>"#).unwrap();
        }
        out.push_str("</ol>");
        if !thread.archived {
            write!(out, r#"<form method="post" action="/thread/{id}/queue/start"><button class="btn" type="submit">Run next queued prompt</button></form>"#).unwrap();
        }
        out.push_str("</details>");
    }

    if page.can_operate && !page.guest_pending.is_empty() {
        write!(
            out,
            r#"<section class="guest-proposals" aria-label="Guest proposals"><h2>Guest proposals ({})</h2><ol>"#,
            page.guest_pending.len()
        )
        .unwrap();
        for message in page.guest_pending {
            write!(
                out,
                r#"<li><pre>{}</pre><form method="post" action="/thread/{id}/guest-messages/{}/send"><button class="btn btn-primary" type="submit">Send</button></form> <form method="post" action="/thread/{id}/guest-messages/{}/dismiss"><button class="btn" type="submit">Dismiss</button></form></li>"#,
                esc(&message.text),
                esc(&message.id),
                esc(&message.id),
            )
            .unwrap();
        }
        out.push_str("</ol></section>");
    }

    if page.can_operate {
        if thread.archived {
            out.push_str(r#"<p class="archived-note">This thread is archived. Restore it to send new prompts.</p>"#);
        }
        let disabled = if thread.archived { " disabled" } else { "" };
        let provider = esc(&model_label(page, thread));
        let (model, reasoning) = thread
            .model
            .as_deref()
            .map(|model| model.rsplit_once('#').unwrap_or((model, "Default")))
            .unwrap_or(("", "Default"));
        let model = esc(model.rsplit('/').next().unwrap_or(model));
        let reasoning = esc(reasoning);
        // Effort display consumer: the encoded `model#effort` suffix
        // drives both the word label and the bars meter (CSS shows
        // one or the other from the `data-effort-display` setting).
        let effort_level = match reasoning.to_ascii_lowercase().as_str() {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" | "max" | "maximum" => "xhigh",
            _ => "",
        };
        let effort_options = [("", "Default"), ("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "Extra high")]
            .iter()
            .map(|(value, label)| {
                let selected = if *value == effort_level { " selected" } else { "" };
                format!("<option value=\"{value}\"{selected}>{label}</option>")
            })
            .collect::<String>();
        let action = if active {
            tr(page, "local.queue_prompt")
        } else {
            tr(page, "local.send_prompt")
        };
        let prompt_label = esc(&tr(page, "prompt"));
        let placeholder = esc(&tr(page, "composer_placeholder"));
        let action_attr = esc(&action);
        // Inline provider/model picker (upstream composer model picker).
        // Its controls belong to `composer-settings`, a sibling form emitted
        // after the composer so forms are never nested.
        let provider_select =
            provider_options(page.locale, page.providers, Some(thread.provider.as_str()));
        let model_input = esc(
            thread
                .model
                .as_deref()
                .map(|model| model.rsplit_once('#').map_or(model, |(base, _)| base))
                .unwrap_or_default(),
        );
        write!(out, r#"<form id="composer" class="composer-form" method="post" action="/thread/{id}/send" enctype="multipart/form-data">
<input type="hidden" name="follow_up_behavior" data-follow-up-default value="{follow_up}">
<label class="visually-hidden" for="prompt">{prompt_label}</label>
<textarea id="prompt" name="prompt" rows="2" placeholder="{placeholder}"{disabled}></textarea>
<div class="composer-toolbar">{}<span class="spacer"></span>
<details class="model-picker" id="composer-model-picker"><summary title="Change model">{} <span>{provider} {model}</span> <span class="reasoning-label">{reasoning}</span><span class="effort-bars" data-effort-level="{effort_level}" role="img" aria-label="Effort: {reasoning}"><span></span><span></span><span></span><span></span></span></summary>
<div class="picker-fields"><label>{provider_word} <select name="provider" form="composer-settings" required>{provider_select}</select></label>
<label>{model_word} <input name="model" form="composer-settings" value="{model_input}" placeholder="{provider_default}"></label>
<label>Effort <select name="effort" form="composer-settings">{effort_options}</select></label>
<button class="btn" type="submit" form="composer-settings">{save}</button></div></details>
<button class="btn btn-primary send-button" type="submit" aria-label="{action_attr}" title="{action_attr}"{disabled}>{}</button>
</div></form>
<form id="composer-settings" method="post" action="/thread/{id}/settings"><input type="hidden" name="title" value="{title}"><input type="hidden" name="writable" value="{writable}"></form>"#,
            attachment_input(page.locale, "message-attachments", disabled), symbol("provider"), symbol("send"),
            provider_word = esc(&tr(page, "provider")),
            model_word = esc(&tr(page, "model")),
            provider_default = esc(&tr(page, "provider_default")),
            save = esc(&tr(page, "save")),
            title = esc(&thread.title),
            writable = if thread.writable { "true" } else { "" },
            follow_up = if page.follow_up_steer { "steer" } else { "queue" },
        ).unwrap();
        if active {
            let cancel_run_label = esc(&tr(page, "cancel_run"));
            write!(
                out,
                r#"<form class="pause-turn" method="post" action="/thread/{id}/cancel">
<button class="btn" type="submit">{cancel_run_label}</button></form>"#
            )
            .unwrap();
        }
    }
    out.push_str("</div>");
    if page.browser {
        write!(out, r#"<iframe class="workspace-browser" src="/thread/{id}/preview?embed=true" title="Browser"></iframe>"#).unwrap();
    } else if page.devices && page.devices_enabled {
        write!(out, r#"<iframe class="workspace-browser" src="/thread/{id}/devices" title="Devices"></iframe>"#).unwrap();
    } else if page.inspector {
        out.push_str(&thread_inspector(page, thread));
    }
    out.push_str("</div></article>");
    out
}

fn attachment_input(locale: &str, id: &str, disabled: &str) -> String {
    let attach_label = crate::i18n::t(locale, "local.attach_files");
    format!(
        r#"<label class="icon-control attachment-control" title="{attach_label}">{}
<input id="{id}" type="file" class="visually-hidden" name="attachments" multiple aria-label="{attach_label}"{disabled}></label>"#,
        symbol("clip"),
    )
}

/// Whether a thread-details card item is enabled for this page
/// (Settings → Appearance; `None` reads upstream's defaults).
fn thread_detail_on(page: &Page<'_>, item: &str) -> bool {
    match &page.thread_details {
        Some(items) => items.contains(&item),
        None => crate::settings_ui::thread_detail_default_on(item),
    }
}

/// The card section order for this page (Settings → Appearance);
/// `None` reads registry order.
fn thread_detail_order(page: &Page<'_>) -> Vec<&'static str> {
    page.thread_details_order.clone().unwrap_or_else(|| {
        crate::settings_ui::THREAD_DETAIL_ITEMS
            .iter()
            .map(|(id, _, _)| *id)
            .collect()
    })
}

fn thread_inspector(page: &Page<'_>, thread: &Thread) -> String {
    let active = is_active(thread);
    let model = thread
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty());
    let mut out = String::from(
        r#"<aside class="inspector" aria-label="Thread details"><section class="inspector-card">"#,
    );
    out.push_str("<dl class=\"meta-line\" aria-label=\"Thread details\">\n");
    let project = if Some(thread.project_id) == page.scratch_project_id {
        "No project".to_owned()
    } else {
        project_label(page.projects, thread.project_id)
    };
    if thread_detail_on(page, "environment") {
        out.push_str(&format!(
            "<div><dt>Project</dt> <dd>{}</dd></div>\n",
            esc(&project)
        ));
        out.push_str(&format!(
            "<div class=\"meta-path\"><dt>Working directory</dt> <dd><code>{}</code></dd></div>\n",
            esc(&thread.cwd)
        ));
    }
    out.push_str(&format!(
        "<div><dt>Provider</dt> <dd>{}{}</dd></div>\n",
        esc(&thread.provider),
        model.map_or(" (default model)".to_string(), |m| format!(" ({})", esc(m)))
    ));
    out.push_str(&format!(
        "<div><dt>Access</dt> <dd>{}{}</dd></div>\n",
        if thread.full_access {
            "<span class=\"pill\">Full access</span>"
        } else if thread.writable {
            "<span class=\"pill\">Writable</span>"
        } else {
            "<span class=\"pill\">Read-only</span>"
        },
        if thread.archived {
            " <span class=\"pill\">Archived</span>"
        } else {
            ""
        }
    ));
    out.push_str("</dl>\n");

    if page.can_operate {
        out.push_str("<nav class=\"actions-row\" aria-label=\"Thread tools\">\n");
        out.push_str(&format!(
            "<a class=\"action-link\" href=\"/thread/{}/git\">Git</a>\n",
            thread.id
        ));
        out.push_str(&format!(
            "<a class=\"action-link\" href=\"/thread/{}/files\">Files</a>\n",
            thread.id
        ));
        out.push_str(&format!(
            "<a class=\"action-link\" href=\"/thread/{}/terminal\">Terminal</a>\n",
            thread.id
        ));
        out.push_str(&format!(
            "<a class=\"action-link\" href=\"/transcript/{id}\">Transcript</a>\n\
         <a class=\"action-link\" href=\"/thread/{id}/schedules\">Schedules</a>\n\
         <a class=\"action-link\" href=\"/thread/{id}/source-control\">Source control</a>\n\
         <a class=\"action-link\" href=\"/thread/{id}/export\">Export transcript</a>\n",
            id = thread.id
        ));
        out.push_str("</nav>\n");

        out.push_str("<div class=\"controls-row\">\n");
        let pin_label = if thread.pinned {
            "Unpin thread"
        } else {
            "Pin thread"
        };
        out.push_str(&format!(
        "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/pin\">\
        <button class=\"btn\" type=\"submit\" name=\"pinned\" value=\"{}\">{pin_label}</button></form>",
        thread.id, !thread.pinned,
    ));
        if !active && !thread.archived {
            let settled = page.settled_threads.contains(&thread.id);
            let label = if settled {
                "Move to inbox"
            } else {
                "Settle thread"
            };
            write!(
                out,
                r#"<form class="inline-form" method="post" action="/thread/{}/settle">
<button class="btn" type="submit" name="settled" value="{}">{label}</button></form>"#,
                thread.id, !settled,
            )
            .unwrap();
        }
        if active {
            out.push_str(&format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/cancel\">\
             <button class=\"btn btn-danger\" type=\"submit\">Cancel run</button></form>\n",
                thread.id
            ));
        }
        if thread.archived {
            out.push_str(&format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/restore\">\
             <button class=\"btn\" type=\"submit\">Restore thread</button></form>\n",
                thread.id
            ));
        } else {
            out.push_str(&format!(
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/archive\">\
             <button class=\"btn\" type=\"submit\">Archive thread</button></form>\n",
                thread.id
            ));
        }
        out.push_str("</div>\n");

        // Settings
        out.push_str(r#"<details class="settings-details" id="thread-settings">"#);
        out.push_str("<summary>Thread settings</summary>\n");
        out.push_str(&format!(
            "<form class=\"stacked-form settings-form\" method=\"post\" \
         action=\"/thread/{}/settings\">\n",
            thread.id
        ));
        out.push_str(&format!(
            "<div class=\"field\"><label for=\"settings-title\">Title</label>\
         <input type=\"text\" id=\"settings-title\" name=\"title\" required \
         autocomplete=\"off\" value=\"{}\"></div>\n",
            esc(&thread.title)
        ));
        out.push_str(
            "<div class=\"field\"><label for=\"settings-provider\">Provider</label>\
         <select id=\"settings-provider\" name=\"provider\" required>",
        );
        out.push_str(&provider_options(page.locale, page.providers, Some(thread.provider.as_str())));
        out.push_str("</select></div>\n");
        out.push_str(&format!(
            "<div class=\"field\"><label for=\"settings-model\">Model</label>\
         <input type=\"text\" id=\"settings-model\" name=\"model\" \
         placeholder=\"Provider default\" autocomplete=\"off\" value=\"{}\"></div>\n",
            esc(thread.model.as_deref().unwrap_or_default())
        ));
        out.push_str(&format!(
            "<label class=\"checkbox-row\" for=\"settings-writable\">\
         <input type=\"checkbox\" id=\"settings-writable\" name=\"writable\" \
         value=\"true\"{}> Writable workspace</label>\n",
            if thread.writable { " checked" } else { "" }
        ));
        out.push_str("<button class=\"btn btn-primary\" type=\"submit\">Save settings</button>\n");
        out.push_str("</form>\n</details>\n");
    } else {
        out.push_str(&format!(
            "<p><a href=\"/thread/{}/export\">Export transcript</a></p>",
            thread.id
        ));
    }
    out.push_str("</section>");
    if page.can_operate {
        if !page.issues.is_empty() {
            let id = thread.id;
            out.push_str(r#"<section class="panel workspace-output"><h2>Linked issues</h2>"#);
            for issue in page.issues {
                let link = crate::tracker_panel::linked_issue_url(issue);
                out.push_str(&format!(
                    r#"<div class="controls-row"><a href="{}">{} {}</a>
<form method="post" action="/thread/{id}/issues/{}/remove"><button type="submit">Unlink</button></form></div>"#,
                    esc(&link), esc(&issue.key), esc(&issue.title), issue.id,
                ));
            }
            out.push_str("</section>");
        }
    }
    // Ordered thread-details sections (Settings → Appearance):
    // servers, automations, lineage (the delegation card), tasks,
    // usage, context window and machine load render here in the
    // saved card order when their item is enabled.
    let mut lineage_html = String::new();
    if thread_detail_on(page, "lineage")
        && (page.parent_id.is_some()
            || !page.children.is_empty()
            || (page.can_operate && !thread.archived))
    {
        use std::fmt::Write;
        let id = thread.id;
        lineage_html.push_str("<section class=\"panel workspace-output\"><h2>Delegation</h2>");
        if let Some(parent) = page.parent_id {
            write!(
                lineage_html,
                r#"<p><a href="/?thread={parent}">Parent thread</a></p>"#
            )
            .unwrap();
        }
        if !page.children.is_empty() {
            lineage_html.push_str("<ul>");
            for child in page.children {
                let title = page
                    .threads
                    .iter()
                    .find(|thread| thread.id == *child)
                    .map_or_else(|| format!("Thread {child}"), |thread| esc(&thread.title));
                if page.side_thread_panel {
                    write!(
                        lineage_html,
                        r#"<li><details class="side-thread-panel"><summary><a href="/?thread={child}">{title}</a></summary><iframe class="transcript-frame" src="/transcript/{child}" title="{title}"></iframe></details></li>"#
                    )
                    .unwrap();
                } else {
                    write!(lineage_html, r#"<li><a href="/?thread={child}">{title}</a></li>"#).unwrap();
                }
            }
            lineage_html.push_str("</ul>");
        }
        if page.can_operate && !thread.archived {
            let providers = provider_options(page.locale, page.providers, Some("opencode"));
            write!(
                lineage_html,
                r#"
<details><summary>Delegate a task</summary>
<form class="workspace-forms" method="post" action="/thread/{id}/delegate">
<label>Title <input name="title" required maxlength="240"></label>
<label>Task <textarea name="prompt" rows="4" required></textarea></label>
<label>Provider <select name="provider" required>{providers}</select></label>
<label>Model <input name="model" placeholder="Muse Ember 1.1 Free for OpenCode"></label>
<label>Worktree branch <input name="branch" placeholder="Optional"></label>
<label><input type="checkbox" name="writable" value="true"> Writable workspace</label>
<button class="btn" type="submit">Delegate</button>
</form></details>"#
            )
            .unwrap();
        }
        lineage_html.push_str("</section>");
    }
    {
        let mut sections: Vec<(&str, String)> = Vec::new();
        if thread_detail_on(page, "servers") {
            let mut html = String::from(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"servers\"><h2>Servers</h2>",
            );
            if page.detail_servers.is_empty() {
                html.push_str("<p class=\"empty-note\">No running local servers for this thread.</p>");
            } else {
                html.push_str("<ul>");
                for server in &page.detail_servers {
                    html.push_str(&format!(
                        "<li><a href=\"{}\">{}</a></li>",
                        esc(server),
                        esc(server)
                    ));
                }
                html.push_str("</ul>");
            }
            html.push_str("</section>");
            sections.push(("servers", html));
        }
        if thread_detail_on(page, "automations") {
            let mut html = String::from(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"automations\"><h2>Automations</h2>",
            );
            if page.detail_schedules.is_empty() {
                html.push_str("<p class=\"empty-note\">No automations scheduled for this thread.</p>");
            } else {
                html.push_str("<ul>");
                for schedule in &page.detail_schedules {
                    html.push_str(&format!(
                        "<li>{} <span class=\"pill\">{}</span></li>",
                        esc(&schedule.title),
                        if schedule.enabled { "Enabled" } else { "Disabled" }
                    ));
                }
                html.push_str("</ul>");
            }
            html.push_str(&format!(
                "<p><a href=\"/thread/{}/schedules\">Manage schedules</a></p></section>",
                thread.id
            ));
            sections.push(("automations", html));
        }
        if !lineage_html.is_empty() {
            sections.push(("lineage", lineage_html));
        }
        if thread_detail_on(page, "tasks") {
            let mut html = String::from(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"tasks\"><h2>Agent tasks</h2>",
            );
            if page.runs.is_empty() {
                html.push_str("<p class=\"empty-note\">No agent tasks for this thread yet.</p>");
            } else {
                html.push_str("<ul>");
                for run in page.runs {
                    html.push_str(&format!(
                        "<li>Run #{} <span>{}</span></li>",
                        run.id,
                        esc(&run.status)
                    ));
                }
                html.push_str("</ul>");
            }
            html.push_str("</section>");
            sections.push(("tasks", html));
        }
        if thread_detail_on(page, "usage") {
            let html = format!(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"usage\"><h2>Usage limits</h2>{}</section>",
                if page.detail_tokens > 0 {
                    format!(
                        "<p>{} recorded tokens for this thread. <a href=\"/usage\">Usage</a></p>",
                        page.detail_tokens
                    )
                } else {
                    "<p class=\"empty-note\">No recorded usage for this thread yet.</p>".to_string()
                }
            );
            sections.push(("usage", html));
        }
        if thread_detail_on(page, "context") {
            let model_label_text = model_label(page, thread);
            let html = format!(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"context\"><h2>Context window</h2>{}</section>",
                if page.detail_tokens > 0 {
                    format!(
                        "<p>{} \u{b7} {} recorded tokens in this thread's context history.</p>",
                        esc(&model_label_text),
                        page.detail_tokens
                    )
                } else {
                    "<p class=\"empty-note\">No context usage recorded for this thread yet.</p>".to_string()
                }
            );
            sections.push(("context", html));
        }
        if thread_detail_on(page, "machineLoad") {
            let html = format!(
                "<section class=\"panel workspace-output inspector-detail-section\" data-thread-detail=\"machineLoad\"><h2>Machine load</h2>{}</section>",
                page.detail_machine_load.as_deref().map_or_else(
                    || "<p class=\"empty-note\">Unavailable on this host.</p>".to_string(),
                    |load| format!("<p>{}</p>", esc(load))
                )
            );
            sections.push(("machineLoad", html));
        }
        if let Some(panel) = &page.proactive_panel {
            match panel {
                ProactivePanel::PullRequest(links) => {
                    out.push_str(
                        "<section class=\"panel workspace-output proactive-panel\" data-proactive-panel=\"pull-request\"><h2>Pull requests</h2><ul>",
                    );
                    for link in links {
                        let label = format!("#{} {}", link.number, link.repository);
                        out.push_str("<li>");
                        crate::panels::remote_link(&mut out, &link.url, &label);
                        out.push_str("</li>");
                    }
                    let _ = write!(
                        out,
                        "</ul><p><a href=\"/thread/{}/source-control\">Open source control</a></p></section>",
                        thread.id,
                    );
                }
                ProactivePanel::Changes {
                    files,
                    additions,
                    deletions,
                } => {
                    let _ = write!(
                        out,
                        "<section class=\"panel workspace-output proactive-panel\" data-proactive-panel=\"changes\"><h2>Changes</h2><p>{files} files · +{additions} −{deletions}</p><p><a href=\"/thread/{}/git\">Open changes</a></p></section>",
                        thread.id,
                    );
                }
            }
        }
        let order = thread_detail_order(page);
        sections.sort_by_key(|(id, _)| {
            order.iter().position(|candidate| candidate == id).unwrap_or(usize::MAX)
        });
        for (_, html) in sections {
            out.push_str(&html);
        }
    }

    out.push_str("</aside>");
    out
}

pub(crate) fn symbol(name: &str) -> String {
    let paths = match name {
        "sidebar" => {
            r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16m6-12-3 4 3 4"/>"#
        }
        "search" => r#"<circle cx="11" cy="11" r="7"/><path d="m20 20-4-4"/>"#,
        "folder" => {
            r#"<path d="M20 20H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h5l2 2h9a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2Z"/>"#
        }
        "edit" => {
            r#"<path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="m16 4 4 4m-1-5a2 2 0 0 1 3 3L12 16l-4 1 1-4Z"/>"#
        }
        "settings" => {
            r#"<circle cx="12" cy="12" r="3"/><path d="M10 3h4l1 3 3 1 2-1 2 4-2 2v2l2 2-2 4-2-1-3 1-1 3h-4l-1-3-3-1-2 1-2-4 2-2v-2L2 10l2-4 2 1 3-1Z"/>"#
        }
        "git" => {
            r#"<circle cx="6" cy="6" r="2"/><circle cx="6" cy="18" r="2"/><circle cx="18" cy="6" r="2"/><path d="M6 8v8m12-8a7 7 0 0 1-7 7H6"/>"#
        }
        "pull-request" => {
            r#"<circle cx="18" cy="18" r="3"/><circle cx="6" cy="6" r="3"/><path d="M13 6h3a2 2 0 0 1 2 2v7"/><path d="M6 9v3a6 6 0 0 0 6 6"/>"#
        }
        "issue" => r#"<circle cx="12" cy="12" r="9"/><path d="M12 8v4m0 4h.01"/>"#,
        "activity" => r#"<path d="M5 20V9m7 11V4m7 16v-7"/>"#,
        "pulse" => r#"<path d="M2 12h5l3-9 4 18 3-9h5"/>"#,
        "cpu" => r#"<rect x="6" y="6" width="12" height="12" rx="2"/><rect x="9" y="9" width="6" height="6"/><path d="M9 3v3m6-3v3m-6 12v3m6-3v3M3 9h3m-3 6h3m12-6h3m-3 6h3"/>"#,
        "memory" => r#"<rect x="2" y="7" width="20" height="10" rx="2"/><path d="M6 10v4m4-4v4m4-4v4m4-4v4M5 17v2m7-2v2m7-2v2"/>"#,
        "drive" => r#"<rect x="3" y="11" width="18" height="9" rx="2"/><path d="m3 12 3-7h12l3 7M7 16h1m3 0h1"/>"#,
        "gauge" => r#"<path d="M4.5 17a8 8 0 1 1 15 0M12 14l4-5"/><circle cx="12" cy="14" r="1"/>"#,
        "refresh" => r#"<path d="M20 11a8 8 0 0 0-13-6L4 8m0-5v5h5m-5 5a8 8 0 0 0 13 6l3-3m0 5v-5h-5"/>"#,
        "left" => r#"<path d="M20 12H4m7-7-7 7 7 7"/>"#,
        "right" => r#"<path d="M4 12h16m-7-7 7 7-7 7"/>"#,
        "close" => r#"<path d="m6 6 12 12M18 6 6 18"/>"#,
        "sliders" => r#"<path d="M3 7h4m4 0h10M3 17h10m4 0h4"/><circle cx="9" cy="7" r="2"/><circle cx="15" cy="17" r="2"/>"#,
        "palette" => r#"<path d="M12 3a9 9 0 1 0 0 18h2a1.5 1.5 0 0 0 1-2.6 1.5 1.5 0 0 1 1-2.6h2a3 3 0 0 0 3-3c0-5.5-4.1-9.8-9-9.8Z"/><path d="M7 11h.01M10 7h.01M15 8h.01m3 4h.01"/>"#,
        "chat" => r#"<path d="M21 11.5a8.5 8.5 0 1 1-4 7.2L3 21l2.3-4A8.5 8.5 0 0 1 13 3c4.4 0 8 3.8 8 8.5Z"/><path d="M8 10h8m-8 4h5"/>"#,
        "keyboard" => r#"<rect x="2" y="5" width="20" height="14" rx="2"/><path d="M6 9h.01M10 9h.01M14 9h.01M18 9h.01M6 13h.01M10 13h.01M14 13h.01M18 13h.01M8 16h8"/>"#,
        "mic" => r#"<rect x="9" y="2" width="6" height="13" rx="3"/><path d="M5 11v1a7 7 0 0 0 14 0v-1m-7 8v3"/>"#,
        "capture" => r#"<rect x="7" y="7" width="10" height="10" rx="2"/><path d="M7 3H3v4m14-4h4v4M3 17v4h4m10 0h4v-4"/>"#,
        "globe" => r#"<circle cx="12" cy="12" r="9"/><ellipse cx="12" cy="12" rx="4" ry="9"/><path d="M3 12h18"/>"#,
        "device" => r#"<rect x="6" y="2" width="12" height="20" rx="2"/><path d="M11 18h2"/>"#,
        "clock" => r#"<circle cx="12" cy="12" r="9"/><path d="M12 7v5l3 2"/>"#,
        "wrench" => r#"<path d="M14 6a5 5 0 0 0-6 6l-5 5a2 2 0 0 0 3 3l5-5a5 5 0 0 0 6-6l-3 3-2-2Z"/>"#,
        "lab" => r#"<path d="M9 3h6m-5 0v7l-5 8a2 2 0 0 0 2 3h10a2 2 0 0 0 2-3l-5-8V3m-6 13h8"/>"#,
        "archive" => r#"<rect x="3" y="3" width="18" height="5" rx="1"/><path d="M5 8v12h14V8m-9 5h4"/>"#,
        "workflow" => {
            r#"<rect width="8" height="8" x="3" y="3" rx="2"/><path d="M7 11v4a2 2 0 0 0 2 2h4"/><rect width="8" height="8" x="13" y="13" rx="2"/>"#
        }
        "details" => {
            r#"<rect x="4" y="3" width="16" height="18" rx="2"/><path d="M8 8h8m-8 4h8m-8 4h5"/>"#
        }
        "terminal" => {
            r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M3 15h18m-14-8 2 2-2 2m5 0h5"/>"#
        }
        "panel" => r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M15 4v16"/>"#,
        "chevron" => r#"<path d="m6 9 6 6 6-6"/>"#,
        "done" => r#"<circle cx="12" cy="12" r="10"/><path d="m8 12 3 3 5-6"/>"#,
        "working" => r#"<path d="M12 2a10 10 0 1 0 10 10"/>"#,
        "send" => r#"<path d="M12 19V5m-7 7 7-7 7 7"/>"#,
        "clip" => {
            r#"<path d="m20 11-9 9a5 5 0 1 1-7-7l10-10a3.5 3.5 0 1 1 5 5l-9 9a2 2 0 0 1-3-3l8-8"/>"#
        }
        "cloud" => r#"<path d="M20 17H6a4 4 0 1 1 1-8 6 6 0 0 1 11 2h2a3 3 0 0 1 0 6Z"/>"#,
        "external" => r#"<path d="M13 5h6v6m0-6-9 9"/><path d="M19 13v6H5V5h6"/>"#,
        "plus" => r#"<path d="M12 5v14M5 12h14"/>"#,
        "upload" => r#"<path d="M12 15V4m-4 4 4-4 4 4m-11 8v4h14v-4"/>"#,
        "changes" => {
            r#"<rect x="5" y="3" width="14" height="18" rx="2"/><path d="M8 9h5m-2-2v4m-3 5h6"/>"#
        }
        "lock" => {
            r#"<rect x="5" y="10" width="14" height="11" rx="2"/><path d="M8 10V7a4 4 0 0 1 8 0v3"/>"#
        }
        "provider" => {
            r#"<path d="M12 3a5 5 0 0 1 5 5v2m0-2a5 5 0 0 1 3 8l-2 1m2-1a5 5 0 0 1-5 5l-2-1m2 1a5 5 0 0 1-7-3v-2m0 2a5 5 0 0 1-5-6l2-2m-2 2a5 5 0 0 1 4-7l2 1m-2-1a5 5 0 0 1 5-2"/><path d="m9 10 3-2 3 2v4l-3 2-3-2Z"/>"#
        }
        _ => "",
    };
    format!(
        r#"<svg class="ui-icon" viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{paths}</svg>"#
    )
}

fn icon_link(name: &str, title: &str, href: &str) -> String {
    format!(
        r#"<a class="icon-control" href="{}" aria-label="{}" title="{}">{}</a>"#,
        esc(href),
        esc(title),
        esc(title),
        symbol(name),
    )
}

fn project_badge(project: &Project) -> String {
    let initials: String = project
        .name
        .chars()
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    let color = project.name.bytes().map(u32::from).sum::<u32>() % 5;
    format!(
        r#"<span class="project-badge" data-color="{color}" aria-hidden="true">{}</span>"#,
        esc(&initials),
    )
}

pub(crate) fn provider_avatar(provider: &str, label: &str) -> String {
    // Per-instance tint: distinct provider instances (accounts) get
    // distinct hues from a six-step rotation keyed on the instance id.
    let bucket = provider
        .bytes()
        .fold(0u32, |acc, byte| acc.wrapping_mul(31).wrapping_add(u32::from(byte)))
        % 6;
    let avatar = match provider {
        "opencode" => r#"<svg viewBox="0 0 16 16" aria-hidden="true"><path fill="currentColor" d="M2 1h12v14H2z"/><path fill="var(--background)" d="M5 4h6v8H5z"/><path fill="currentColor" opacity=".3" d="M5 9h6v3H5z"/></svg>"#.into(),
        "codex" | "codex-app" => symbol("provider"),
        _ => esc(&label.chars().take(1).collect::<String>()),
    };
    format!(
        r#"<span class="provider-avatar provider-avatar-instance-{bucket}" role="img" aria-label="{}" title="{}">{avatar}</span>"#,
        esc(label),
        esc(label),
    )
}

/// Short relative time for the sidebar time/status token
/// (upstream's `4m` / `1d` style).
fn relative_time(updated_at: i64) -> String {
    if updated_at <= 0 {
        return String::new();
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(updated_at);
    let diff = now - updated_at;
    if diff < 60 {
        "now".to_string()
    } else if diff < 3_600 {
        format!("{}m", diff / 60)
    } else if diff < 86_400 {
        format!("{}h", diff / 3_600)
    } else {
        format!("{}d", diff / 86_400)
    }
}

struct SidebarRowData {
    title: String,
    project_badge: String,
    project_name: String,
    project_title: String,
    status_kind: String,
    status_html: String,
    environment_label: String,
    provider_avatar: String,
    extra: SidebarThreadExtra,
}

/// Renders the top/middle/bottom lines of one sidebar thread row from
/// the saved layout (Settings → Appearance → Sidebar thread rows).
/// Hidden-line tokens do not render; a status whose time/status
/// token is hidden stays at the end of the top line, as upstream.
fn sidebar_row_lines(
    data: &SidebarRowData,
    layout: &crate::settings_ui::SidebarRowLayout,
) -> String {
    let token_html = |token: &crate::settings_ui::SidebarToken| -> String {
        match token.id {
            "spacer" => {
                r#"<span class="sidebar-spacer" data-sidebar-token="spacer" aria-hidden="true"></span>"#
                    .to_string()
            }
            "projectIcon" => {
                if data.project_badge.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span class=\"thread-project-icon\" data-sidebar-token=\"projectIcon\">{}</span>",
                        data.project_badge
                    )
                }
            }
            "projectName" => {
                if data.project_name.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span class=\"thread-project\" data-sidebar-token=\"projectName\" title=\"{}\">{}</span>",
                        esc(&data.project_title),
                        esc(&data.project_name)
                    )
                }
            }
            "timeStatus" => {
                if data.status_html.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span class=\"thread-row-status\" data-status=\"{}\" data-sidebar-token=\"timeStatus\">{}</span>",
                        esc(&data.status_kind),
                        data.status_html
                    )
                }
            }
            "title" => {
                let class = if token.form == Some("wrap") {
                    "thread-item-title is-wrap"
                } else {
                    "thread-item-title"
                };
                format!(
                    "<span class=\"{class}\" data-sidebar-token=\"title\">{}</span>",
                    esc(&data.title)
                )
            }
            "environment" => {
                if token.form == Some("compact") {
                    format!(
                        "<span class=\"thread-environment\" data-sidebar-token=\"environment\">{}</span>",
                        symbol("cloud")
                    )
                } else {
                    format!(
                        "<span class=\"thread-environment\" data-sidebar-token=\"environment\">{}<span>{}</span></span>",
                        symbol("cloud"),
                        esc(&data.environment_label)
                    )
                }
            }
            "terminals" => {
                if data.extra.terminals == 0 {
                    String::new()
                } else {
                    format!(
                        "<span class=\"sidebar-token\" data-sidebar-token=\"terminals\" title=\"Running terminals\">{}<span>{}</span></span>",
                        symbol("terminal"),
                        data.extra.terminals
                    )
                }
            }
            "subagents" => {
                if data.extra.subagents == 0 {
                    String::new()
                } else {
                    format!(
                        "<span class=\"sidebar-token\" data-sidebar-token=\"subagents\" title=\"Running subagents\">{}<span>{}</span></span>",
                        symbol("workflow"),
                        data.extra.subagents
                    )
                }
            }
            "pullRequest" => data.extra.pull_request.map_or_else(String::new, |number| {
                format!(
                    "<span class=\"sidebar-token\" data-sidebar-token=\"pullRequest\" title=\"Pull request\">{}<span>{number}</span></span>",
                    symbol("pull-request")
                )
            }),
            "issues" => {
                if data.extra.issues == 0 {
                    String::new()
                } else {
                    format!(
                        "<span class=\"sidebar-token\" data-sidebar-token=\"issues\" title=\"Linked issues\">{}<span>{}</span></span>",
                        symbol("issue"),
                        data.extra.issues
                    )
                }
            }
            "provider" => {
                if data.provider_avatar.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span data-sidebar-token=\"provider\">{}</span>",
                        data.provider_avatar
                    )
                }
            }
            "branch" => data.extra.branch.as_deref().map_or_else(String::new, |branch| {
                if token.form == Some("compact") {
                    format!(
                        "<span class=\"sidebar-token\" data-sidebar-token=\"branch\" aria-label=\"{}\" title=\"{}\">{}</span>",
                        esc(branch),
                        esc(branch),
                        symbol("git")
                    )
                } else {
                    format!(
                        "<span class=\"sidebar-token\" data-sidebar-token=\"branch\" title=\"{}\">{}<span>{}</span></span>",
                        esc(branch),
                        symbol("git"),
                        esc(branch)
                    )
                }
            }),
            _ => String::new(),
        }
    };
    let time_status_visible = ["top", "middle", "bottom"]
        .iter()
        .any(|line| layout.has_token(line, "timeStatus"));
    let mut out = String::new();
    for line in ["top", "middle", "bottom"] {
        let parts: Vec<String> = layout
            .line(line)
            .iter()
            .map(|token| token_html(token))
            .filter(|part| !part.is_empty())
            .collect();
        let mut parts = parts;
        if line == "top" && !time_status_visible && !data.status_html.is_empty() {
            parts.push(format!(
                "<span class=\"thread-row-status\" data-status=\"{}\" data-sidebar-token=\"timeStatus\">{}</span>",
                esc(&data.status_kind),
                data.status_html
            ));
        }
        if parts.is_empty() {
            continue;
        }
        let joined = parts.join("");
        if line == "middle" {
            out.push_str(&format!(
                "<span class=\"sidebar-line sidebar-line-middle\" data-sidebar-line=\"middle\">{joined}</span>"
            ));
        } else {
            out.push_str(&format!(
                "<span class=\"thread-row-meta sidebar-line sidebar-line-{line}\" data-sidebar-line=\"{line}\">{joined}</span>"
            ));
        }
    }
    out
}

fn sidebar_thread(page: &Page<'_>, thread: &Thread) -> String {
    let current = if page
        .selected
        .is_some_and(|selected| selected.id == thread.id)
    {
        r#" aria-current="page""#
    } else {
        ""
    };
    let project = page
        .projects
        .iter()
        .find(|project| project.id == thread.project_id);
    let (badge, project_name, project_title) = project.map_or_else(
        || (String::new(), tr(page, "no_project"), String::new()),
        |project| {
            (
                project_badge(project),
                project.name.clone(),
                project.path.clone(),
            )
        },
    );
    let (kind, label_id, icon) = match thread.status.as_str() {
        _ if thread.archived => ("idle", "archived", ""),
        "limited" => ("limited", "limited", "issue"),
        _ if page.limited_threads.contains(&thread.id) => ("limited", "limited", "issue"),
        _ if is_active(thread) => ("working", "working", "working"),
        "completed" | "done" | "finished" => ("done", "done", "done"),
        "failed" | "error" => ("failed", "failed", "issue"),
        "cancelled" | "interrupted" => ("idle", "stopped", ""),
        _ => ("idle", "", ""),
    };
    let label = if label_id.is_empty() {
        String::new()
    } else {
        tr(page, label_id)
    };
    // Upstream shows the status in place of the time; idle threads
    // show their relative time instead.
    let status_html = if !label.is_empty() {
        let icon_html = if icon.is_empty() { String::new() } else { symbol(icon) };
        format!("{icon_html}<span>{}</span>", esc(&label))
    } else {
        esc(&relative_time(thread.updated_at))
    };
    let extra = page
        .sidebar_extras
        .get(&thread.id)
        .cloned()
        .unwrap_or_default();
    let data = SidebarRowData {
        title: display_title(page.locale, thread),
        project_badge: badge,
        project_name,
        project_title,
        status_kind: kind.to_string(),
        status_html,
        environment_label: page.environment_label.to_string(),
        provider_avatar: provider_avatar(&thread.provider, &model_label(page, thread)),
        extra,
    };
    let layout = page
        .sidebar_layout
        .clone()
        .unwrap_or_else(crate::settings_ui::SidebarRowLayout::default_layout);
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let unread = !thread.archived
        && page.selected.is_none_or(|selected| selected.id != thread.id)
        && thread.updated_at > thread.last_visited_at;
    let unread_dot = if unread {
        " <span class=\"thread-unread\" title=\"Unread\" aria-label=\"Unread\"></span>"
    } else {
        ""
    };
    let snoozed_active = thread.snoozed_until.is_some_and(|until| until > now_millis);
    let controls = if !page.can_operate {
        String::new()
    } else if snoozed_active {
        format!(
            "<form class=\"inline-form thread-snooze-control\" method=\"post\" action=\"/thread/{}/unsnooze\"><button type=\"submit\">Wake</button></form>",
            thread.id,
        )
    } else if page.snooze_presets.is_empty() {
        String::new()
    } else {
        let mut buttons = String::new();
        for (index, label) in page.snooze_presets.iter().enumerate() {
            let _ = write!(
                buttons,
                "<form class=\"inline-form\" method=\"post\" action=\"/thread/{}/snooze\"><input type=\"hidden\" name=\"preset\" value=\"{index}\"><button type=\"submit\">{}</button></form>",
                thread.id,
                esc(label),
            );
        }
        format!("<details class=\"thread-snooze\"><summary>Snooze</summary>{buttons}</details>")
    };
    format!(
        r#"<li class="thread-row" data-thread-id="{}"><span class="thread-drag-handle" draggable="true" title="Drag to reorder" aria-hidden="true">⋮⋮</span><a class="thread-item" href="/?thread={}"{current}>{}{}</a>{}</li>"#,
        thread.id,
        thread.id,
        sidebar_row_lines(&data, &layout),
        unread_dot,
        controls,
    )
}

/// The customize dialog's sample preview rows (upstream sample
/// threads), rendered with the saved layout.
pub(crate) fn sidebar_preview_rows(
    layout: &crate::settings_ui::SidebarRowLayout,
) -> String {
    let sample = |title: &str,
                  badge_text: &str,
                  badge_color: u32,
                  project: &str,
                  status_kind: &str,
                  status: &str,
                  time: &str,
                  environment: &str,
                  avatar: &str,
                  extra: SidebarThreadExtra|
     -> String {
        let status_html = if status.is_empty() {
            esc(time)
        } else {
            format!("<span>{}</span>", esc(status))
        };
        let data = SidebarRowData {
            title: title.to_string(),
            project_badge: format!(
                "<span class=\"project-badge\" data-color=\"{badge_color}\" aria-hidden=\"true\">{badge_text}</span>"
            ),
            project_name: project.to_string(),
            project_title: project.to_string(),
            status_kind: status_kind.to_string(),
            status_html,
            environment_label: environment.to_string(),
            provider_avatar: format!(
                "<span class=\"provider-avatar\" role=\"img\" aria-label=\"{avatar}\" title=\"{avatar}\">{avatar}</span>"
            ),
            extra,
        };
        format!(
            "<div class=\"thread-item sidebar-preview-row\">{}</div>",
            sidebar_row_lines(&data, layout)
        )
    };
    let mut out = String::from(
        "<div class=\"sidebar-preview\" data-sidebar-preview \
         aria-label=\"Sidebar thread rows preview\">",
    );
    out.push_str(&sample(
        "Add dynamic workflows to mobile",
        "T3",
        0,
        "t3code",
        "working",
        "Working",
        "4m",
        "Oracle VM",
        "CA",
        SidebarThreadExtra { pull_request: Some(18642), issues: 2, ..Default::default() },
    ));
    out.push_str(&sample(
        "Rename the settings sections",
        "WS",
        1,
        "website",
        "input",
        "Input",
        "12m",
        "Oracle VM",
        "CA",
        SidebarThreadExtra::default(),
    ));
    out.push_str(&sample(
        "Fix the flaky deploy check",
        "T3",
        0,
        "t3code",
        "done",
        "Done",
        "35m",
        "Oracle VM",
        "CA",
        SidebarThreadExtra {
            pull_request: Some(18630),
            issues: 1,
            terminals: 1,
            ..Default::default()
        },
    ));
    out.push_str("</div>");
    out
}

/// Repository identity facts for one project, for sidebar grouping
/// (Settings → General project grouping): the canonical key derived from
/// the `origin` remote and the git top-level. Either is `None` when the
/// path is not a git checkout with a usable origin — grouping then falls
/// back to the physical path, mirroring upstream's
/// `derivePhysicalProjectKey` fallback in `projectGrouping.ts`.
struct ProjectIdentity {
    canonical: Option<String>,
    toplevel: Option<String>,
}

fn git_capture(root: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!text.is_empty() && output.status.success()).then_some(text)
}

/// Canonical repository key (`host/owner/name`, lowercased) from a git
/// remote URL — the same derivation as upstream's
/// `repositoryIdentity.canonicalKey` (`ws::repository_identity_value`).
fn repository_canonical_key(remote_url: &str) -> Option<String> {
    let (host, path) = if let Some((_, rest)) = remote_url.split_once("://") {
        let host_part = rest.split('/').next().unwrap_or_default();
        let host = host_part
            .rsplit('@')
            .next()
            .unwrap_or(host_part)
            .split(':')
            .next()
            .unwrap_or(host_part);
        (host, rest.splitn(2, '/').nth(1).unwrap_or_default())
    } else if let Some(rest) = remote_url.rsplit('@').next().filter(|_| remote_url.contains('@')) {
        let (host, path) = rest.split_once(':')?;
        (host, path)
    } else if let Some((host, path)) = remote_url.split_once(':') {
        (host, path)
    } else {
        return None;
    };
    let segments: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if host.is_empty() || segments.len() < 2 {
        return None;
    }
    let owner = segments[segments.len() - 2];
    let name = segments[segments.len() - 1].trim_end_matches(".git");
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{host}/{owner}/{name}").to_lowercase())
}

fn project_identity(path: &str) -> ProjectIdentity {
    ProjectIdentity {
        canonical: git_capture(path, &["remote", "get-url", "origin"])
            .and_then(|url| repository_canonical_key(&url)),
        toplevel: git_capture(path, &["rev-parse", "--show-toplevel"]),
    }
}

fn normalize_sidebar_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Upstream-relative project path inside its repository: `""` for the
/// repository root, the sub-path for a nested project, `None` when the
/// project path is not under the top-level.
fn repository_relative_path(project_path: &str, toplevel: &str) -> Option<String> {
    let project = normalize_sidebar_path(project_path);
    let root = normalize_sidebar_path(toplevel);
    if project == root {
        return Some(String::new());
    }
    let prefix = format!("{root}/");
    project.strip_prefix(&prefix).map(str::to_string)
}

/// Logical sidebar group key for a project under a grouping mode,
/// mirroring upstream `deriveLogicalProjectKey` (single-environment:
/// physical keys are path-based).
fn project_group_key(
    mode: &str,
    project: &Project,
    identity: Option<&ProjectIdentity>,
) -> String {
    let physical = format!("path:{}", normalize_sidebar_path(&project.path));
    match mode {
        "separate" => format!("id:{}", project.id),
        "repository_path" => {
            let Some(canonical) = identity.and_then(|i| i.canonical.as_deref()) else {
                return physical;
            };
            let relative = identity
                .and_then(|i| i.toplevel.as_deref())
                .and_then(|top| repository_relative_path(&project.path, top));
            match relative {
                Some(relative) if !relative.is_empty() => format!("{canonical}::{relative}"),
                _ => canonical.to_string(),
            }
        }
        _ => identity
            .and_then(|i| i.canonical.clone())
            .unwrap_or(physical),
    }
}

/// One sidebar project group: the projects merged under a grouping mode
/// plus the representative a picker/folder starts threads from (the
/// repository-root member when there is one, else the first member —
/// upstream `selectGroupDefaultProject`).
struct SidebarProjectGroup {
    key: String,
    project_ids: Vec<i64>,
    representative_id: i64,
}

fn build_sidebar_project_groups(
    mode: &str,
    projects: &[&Project],
    identities: &std::collections::HashMap<i64, ProjectIdentity>,
) -> Vec<SidebarProjectGroup> {
    let mut groups: Vec<SidebarProjectGroup> = Vec::new();
    for project in projects {
        let key = project_group_key(mode, project, identities.get(&project.id));
        if let Some(group) = groups.iter_mut().find(|group| group.key == key) {
            group.project_ids.push(project.id);
        } else {
            groups.push(SidebarProjectGroup {
                key,
                project_ids: vec![project.id],
                representative_id: project.id,
            });
        }
    }
    for group in &mut groups {
        let root_member = group.project_ids.iter().copied().find(|id| {
            projects
                .iter()
                .find(|project| project.id == *id)
                .is_some_and(|project| {
                    identities.get(id).is_some_and(|identity| {
                        identity.toplevel.as_deref().is_some_and(|top| {
                            repository_relative_path(&project.path, top).as_deref() == Some("")
                        })
                    })
                })
        });
        if let Some(root_member) = root_member {
            group.representative_id = root_member;
        }
    }
    groups
}

/// Identity facts for the given projects. `separate` grouping needs none
/// (and must not pay for git subprocesses per render).
fn sidebar_project_identities(
    mode: &str,
    projects: &[&Project],
) -> std::collections::HashMap<i64, ProjectIdentity> {
    let mut identities = std::collections::HashMap::new();
    if mode != "separate" {
        for project in projects {
            identities.insert(project.id, project_identity(&project.path));
        }
    }
    identities
}

/// Sort timestamp for a group under a project sort order, mirroring
/// upstream `getProjectSortTimestamp`: the latest activity over the
/// group's threads, falling back to the member projects' own timestamps.
/// This store carries no thread `created_at`, so `created_at` falls back
/// to the projects' timestamps upstream uses for thread-less groups.
fn sidebar_group_timestamp(
    sort: &str,
    group: &SidebarProjectGroup,
    projects: &[&Project],
    threads: &[&Thread],
) -> i64 {
    match sort {
        "created_at" => projects
            .iter()
            .filter(|project| group.project_ids.contains(&project.id))
            .map(|project| project.created_at)
            .max()
            .unwrap_or(0),
        "manual" => 0,
        _ => threads
            .iter()
            .filter(|thread| !thread.archived && group.project_ids.contains(&thread.project_id))
            .map(|thread| thread.updated_at)
            .max()
            .unwrap_or_else(|| {
                projects
                    .iter()
                    .filter(|project| group.project_ids.contains(&project.id))
                    .map(|project| {
                        if project.updated_at != 0 {
                            project.updated_at
                        } else {
                            project.created_at
                        }
                    })
                    .max()
                    .unwrap_or(0)
            }),
    }
}

/// Order project groups by the project sort order (upstream
/// `sortProjectsByActivity`): newest activity first, ties broken by
/// representative title then group key. `manual` keeps the given order.
fn sort_sidebar_project_groups(
    groups: &mut [SidebarProjectGroup],
    sort: &str,
    projects: &[&Project],
    threads: &[&Thread],
) {
    if sort == "manual" {
        return;
    }
    let title_of = |id: i64| -> String {
        projects
            .iter()
            .find(|project| project.id == id)
            .map_or_else(String::new, |project| {
                if project.name.trim().is_empty() {
                    project.path.clone()
                } else {
                    project.name.clone()
                }
                .to_lowercase()
            })
    };
    groups.sort_by(|left, right| {
        let by_timestamp = sidebar_group_timestamp(sort, right, projects, threads)
            .cmp(&sidebar_group_timestamp(sort, left, projects, threads));
        by_timestamp
            .then_with(|| {
                title_of(left.representative_id).cmp(&title_of(right.representative_id))
            })
            .then_with(|| left.key.cmp(&right.key))
    });
}

fn sidebar(page: &Page<'_>) -> String {
    let threads_label = esc(&tr(page, "threads"));
    let toggle_label = esc(&tr(page, "toggle_sidebar"));
    let search_threads_label = esc(&tr(page, "search_threads"));
    let search_label = esc(&tr(page, "search"));
    let same_height = page
        .sidebar_layout
        .as_ref()
        .is_some_and(|layout| layout.same_height);
    let mut out = format!(
        r#"<aside class="sidebar{same_height_class}" aria-label="{threads_label}">
<header class="sidebar-header">
<div class="sidebar-brand-row">
<label class="icon-control sidebar-toggle" for="sidebar-closed" title="{toggle_label}">{}</label>
<a class="sidebar-brand" href="/" aria-label="Gravel"><strong>Gravel</strong></a>
<span class="env-version-pill">v{}</span>
</div>
<div class="sidebar-actions">
<form class="sidebar-search" action="/search" method="get">
{}<input type="search" name="q" aria-label="{search_threads_label}" placeholder="{search_label}"></form>"#,
        symbol("sidebar"),
        env!("CARGO_PKG_VERSION"),
        symbol("search"),
        same_height_class = if same_height { " sidebar-rows-same" } else { "" },
    );
    if page.can_operate {
        let add_project_label = esc(&tr(page, "add_project"));
        write!(
            out,
            r#"<details class="add-project"><summary class="icon-control" title="{add_project_label}" aria-label="{add_project_label}">{}</summary>
<form method="post" action="/project" class="floating-form">
<label>{project_path_label} <input name="path" required autocomplete="off"></label>
<label>{name_label} <input name="name" autocomplete="off"></label>
<button class="btn btn-primary" type="submit">{add_project_label}</button></form></details>"#,
            symbol("folder"),
            project_path_label = esc(&tr(page, "local.project_path")),
            name_label = esc(&tr(page, "name")),
        ).unwrap();
        if page.projects.len() < 2 {
            out.push_str(&icon_link("edit", &tr(page, "new_thread"), "/new"));
        } else {
            let new_thread_label = esc(&tr(page, "new_thread"));
            let projects_label = esc(&tr(page, "projects"));
            write!(out, r#"<details class="new-thread-picker"><summary class="icon-control" title="{new_thread_label}" aria-label="{new_thread_label}">{}</summary><nav class="draft-popover" aria-label="{projects_label}">"#,
                symbol("edit")).unwrap();
            // The picker offers project *groups* (the grouping mode
            // decides what merges), ordered by the project sort order.
            let picker_projects: Vec<&Project> = page
                .projects
                .iter()
                .filter(|project| project.archived_at.is_none())
                .collect();
            let identities = sidebar_project_identities(page.project_grouping, &picker_projects);
            let mut picker_groups =
                build_sidebar_project_groups(page.project_grouping, &picker_projects, &identities);
            let picker_threads: Vec<&Thread> =
                page.threads.iter().filter(|thread| !thread.archived).collect();
            sort_sidebar_project_groups(
                &mut picker_groups,
                page.project_sort,
                &picker_projects,
                &picker_threads,
            );
            for group in &picker_groups {
                let Some(project) = picker_projects
                    .iter()
                    .find(|project| project.id == group.representative_id)
                else {
                    continue;
                };
                write!(
                    out,
                    r#"<a href="/new?project={}">{}{}</a>"#,
                    project.id,
                    project_badge(project),
                    esc(&project.name)
                )
                .unwrap();
            }
            write!(
                out,
                r#"<a href="/new?scratch=true">{}</a></nav></details>"#,
                esc(&tr(page, "no_project"))
            )
            .unwrap();
        }
    }
    out.push_str(r#"</div></header><div class="sidebar-scroll">"#);
    if page.threads.is_empty() {
        write!(
            out,
            r#"<p class="sidebar-empty">{}</p>"#,
            esc(&tr(page, "no_threads_yet"))
        )
        .unwrap();
    }
    let mut working = Vec::new();
    let mut settled = Vec::new();
    let mut snoozed_threads = Vec::new();
    let mut others: Vec<&Thread> = Vec::new();
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    out.push_str(r#"<ul class="thread-list sidebar-inbox">"#);
    // The Working section only exists when the preference is on and the
    // boring sidebar is off (upstream copy: "The boring sidebar in Labs
    // has no Working section."). Otherwise working threads stay in the
    // inbox with everything else.
    let working_shelf_enabled = page.working_shelf && !page.boring_sidebar;
    for thread in page.threads {
        if !thread.pinned
            && !thread.archived
            && thread.snoozed_until.is_some_and(|until| until > now_millis)
        {
            snoozed_threads.push(thread);
        } else if !thread.pinned && !thread.archived && working_shelf_enabled && is_active(thread) {
            working.push(thread);
        } else if !thread.pinned && !thread.archived && page.settled_threads.contains(&thread.id) {
            settled.push(thread);
        } else {
            others.push(thread);
        }
    }
    if page.boring_sidebar {
        // Pinned stay on top; the rest group into project folders. Folder
        // membership follows the project grouping mode, folder order the
        // project sort order.
        for thread in others.iter().filter(|thread| thread.pinned) {
            out.push_str(&sidebar_thread(page, thread));
        }
        let folder_projects: Vec<&Project> = page
            .projects
            .iter()
            .filter(|project| {
                others
                    .iter()
                    .any(|thread| !thread.pinned && thread.project_id == project.id)
            })
            .collect();
        let identities = sidebar_project_identities(page.project_grouping, &folder_projects);
        let mut groups =
            build_sidebar_project_groups(page.project_grouping, &folder_projects, &identities);
        let folder_threads: Vec<&Thread> = others.iter().copied().filter(|thread| !thread.pinned).collect();
        sort_sidebar_project_groups(
            &mut groups,
            page.project_sort,
            &folder_projects,
            &folder_threads,
        );
        // Orphan project ids (threads whose project row is gone) keep
        // their own folders after the known projects.
        let mut orphan_ids: Vec<i64> = Vec::new();
        for thread in &others {
            if !thread.pinned
                && !folder_projects.iter().any(|project| project.id == thread.project_id)
                && !orphan_ids.contains(&thread.project_id)
            {
                orphan_ids.push(thread.project_id);
            }
        }
        let mut folder_groups: Vec<(i64, Vec<i64>)> = groups
            .into_iter()
            .map(|group| (group.representative_id, group.project_ids))
            .collect();
        for orphan_id in orphan_ids {
            folder_groups.push((orphan_id, vec![orphan_id]));
        }
        for (representative_id, project_ids) in &folder_groups {
            let title = page
                .projects
                .iter()
                .find(|project| project.id == *representative_id)
                .map_or_else(
                    || format!("Project #{representative_id}"),
                    |project| {
                        if project.name.trim().is_empty() {
                            project.path.clone()
                        } else {
                            project.name.clone()
                        }
                    },
                );
            let count = others
                .iter()
                .filter(|thread| project_ids.contains(&thread.project_id) && !thread.pinned)
                .count();
            write!(
                out,
                r#"<li class="sidebar-folder" aria-label="{}"><span>{}</span><span>{}</span></li>"#,
                esc(&title),
                esc(&title),
                count
            )
            .unwrap();
            for thread in others
                .iter()
                .filter(|thread| project_ids.contains(&thread.project_id) && !thread.pinned)
            {
                out.push_str(&sidebar_thread(page, thread));
            }
        }
    } else {
        for thread in &others {
            out.push_str(&sidebar_thread(page, thread));
        }
    }
    out.push_str("</ul>");
    for (label_id, threads) in [("working", working), ("snoozed", snoozed_threads), ("settled", settled)] {
        let open = if threads.iter().any(|thread| {
            page.selected
                .is_some_and(|selected| selected.id == thread.id)
        }) {
            " open"
        } else {
            ""
        };
        let label = esc(&tr(page, label_id));
        write!(out, r#"<details class="sidebar-shelf"{open}><summary><span>{label}</span><span>{}</span>{}</summary><ul class="thread-list">"#,
            threads.len(), symbol("chevron"),
        ).unwrap();
        for thread in threads {
            out.push_str(&sidebar_thread(page, thread));
        }
        out.push_str("</ul></details>");
    }
    out.push_str(r#"</div><footer class="sidebar-footer">"#);
    out.push_str(&icon_link("settings", &tr(page, "settings"), "/settings"));
    if page.can_operate {
        out.push_str(&icon_link(
            "pull-request",
            &tr(page, "pull_requests"),
            "/pull-requests",
        ));
        out.push_str(&icon_link("issue", &tr(page, "issues"), "/issues"));
        out.push_str(&icon_link("workflow", &tr(page, "workflows"), "/workflows"));
    }
    out.push_str(&icon_link("activity", &tr(page, "usage"), "/usage"));
    if page.can_manage_access {
        out.push_str(&icon_link("lock", &tr(page, "local.device_access"), "/access"));
    }
    if page.signed_in {
        write!(
            out,
            r#"<form method="post" action="/logout"><button type="submit" class="icon-control" title="{sign_out_label}" aria-label="{sign_out_label}">↪</button></form>"#,
            sign_out_label = esc(&tr(page, "sign_out")),
        )
        .unwrap();
    }
    out.push_str("</footer></aside>");
    out
}

fn thread_header(page: &Page<'_>, project: Option<&Project>, title: &str) -> String {
    let mut out = String::from(
        format!(
            r#"<header class="thread-head"><div class="thread-breadcrumb"><label class="icon-control main-sidebar-toggle" for="sidebar-closed" title=\"{}\">"#,
            esc(&tr(page, "toggle_sidebar"))
        ),
    );
    out.push_str(&symbol("sidebar"));
    out.push_str("</label>");
    if let Some(project) = project {
        let url = draft_context_url(page, Some(project.id), false);
        write!(out, r#"<a href="{}" class="breadcrumb-project">{}{}</a><span class="breadcrumb-separator">/</span>"#,
            esc(&url), project_badge(project), esc(&project.name)).unwrap();
    }
    write!(
        out,
        r#"<h1>{}</h1></div><nav class="header-controls" aria-label="Workspace panels">"#,
        esc(title)
    )
    .unwrap();
    let context = match page.selected {
        Some(thread) => format!("/?thread={}", thread.id),
        None => draft_context_url(page, project.map(|project| project.id), page.scratch),
    };
    let separator = if context.contains('?') { '&' } else { '?' };
    if page.selected.is_some() || project.is_some() {
        let other_surface = page.browser || (page.devices && page.devices_enabled);
        let details_visible = page.inspector && !other_surface;
        let details_label = tr(page, if details_visible { "hide_details" } else { "show_details" });
        out.push_str(&icon_link(
            "details",
            &details_label,
            &format!("{context}{separator}inspector={}", !details_visible),
        ));
    }
    if page.selected.is_none() && !page.inspector_explicit && !page.scratch && project.is_some() {
        let show_details_label = esc(&tr(page, "show_details"));
        write!(out, r#"<a class="icon-control mobile-draft-details" href="{}" aria-label="{show_details_label}" title="{show_details_label}">{}</a>"#,
            esc(&format!("{context}{separator}inspector=true")), symbol("details")).unwrap();
    }
    if let Some(thread) = page.selected.filter(|_| page.devices_enabled) {
        let label = if page.devices { "Hide devices".into() } else { tr(page, "settings_devices") };
        out.push_str(&icon_link(
            "device",
            &label,
            &format!("/?thread={}&devices={}", thread.id, !page.devices),
        ));
    }
    if let Some(thread) = page.selected.filter(|_| page.can_operate) {
        let browser_label = if page.browser { "Hide browser".into() } else { tr(page, "browser") };
        let browser_url = format!("/?thread={}&browser={}", thread.id, !page.browser);
        out.push_str(&icon_link("globe", &browser_label, &browser_url));
        out.push_str(&icon_link(
            "terminal",
            &tr(page, "terminal"),
            &format!("/thread/{}/terminal", thread.id),
        ));
        out.push_str(&icon_link(
            "panel",
            &tr(page, "files"),
            &format!("/thread/{}/files", thread.id),
        ));
    }
    out.push_str("</nav></header>");
    out
}

fn draft_context_url(page: &Page<'_>, project_id: Option<i64>, scratch: bool) -> String {
    match page.draft_id {
        Some(id) => crate::server::draft_url(id, project_id, scratch),
        None if scratch => "/?scratch=true".into(),
        None if let Some(project_id) = project_id => format!("/?project={project_id}"),
        None => "/".into(),
    }
}

fn draft_action_query(page: &Page<'_>) -> String {
    page.draft_id
        .map_or_else(String::new, |id| format!("?draft={id}"))
}

fn branch_picker(
    page: &Page<'_>,
    out: &mut String,
    id: i64,
    workspace: &DraftWorkspace,
    branch: &str,
    inspector: bool,
    query: &str,
) {
    let class = if inspector {
        " class=\"inspector-row\""
    } else {
        ""
    };
    if workspace.branches.is_empty() {
        write!(
            out,
            "<span{class}>{}<span>{}</span></span>",
            symbol("git"),
            esc(branch)
        )
        .unwrap();
        return;
    }
    let local_branch_label = esc(&tr(page, "local_branch"));
    write!(
        out,
        r#"<details class="draft-branch"><summary{class}>{}<span>{}</span>{}</summary>
<form class="draft-popover" method="post" action="/project/{id}/branch{query}">
<label>{local_branch_label} <select name="branch">"#,
        symbol("git"),
        esc(branch),
        symbol("chevron")
    )
    .unwrap();
    for name in &workspace.branches {
        let selected = if name == branch { " selected" } else { "" };
        let name = esc(name);
        write!(out, r#"<option value="{name}"{selected}>{name}</option>"#).unwrap();
    }
    write!(
        out,
        r#"</select></label><button class="btn" type="submit">{}</button></form></details>"#,
        esc(&tr(page, "switch_branch"))
    )
    .unwrap();
}

fn draft_inspector(
    page: &Page<'_>,
    project: &Project,
    workspace: &DraftWorkspace,
    branch: &str,
) -> String {
    let id = project.id;
    let query = draft_action_query(page);
    // Thread-details visibility (Settings → Appearance): each card
    // section renders only when its item is enabled.
    let detail_on = |item: &str| thread_detail_on(page, item);
    let mut out = String::from(
        r#"<aside class="inspector" aria-label="Project details"><section class="inspector-card draft-inspector">"#,
    );
    if detail_on("environment") {
        out.push_str(&format!(
            r#"<details><summary class="inspector-row">{}<span>{}</span>{}{}</summary><p class="inspector-path"><code>{}</code></p>"#,
            symbol("cloud"),
            esc(page.environment_label),
            symbol("folder"),
            symbol("chevron"),
            esc(&project.path),
        ));
        if page.projects.len() > 1 {
            out.push_str(r#"<nav aria-label="Projects" class="draft-inspector-form">"#);
            for other in page.projects.iter().filter(|other| other.id != id) {
                write!(
                    out,
                    r#"<a href="{}">{}</a>"#,
                    esc(&draft_context_url(page, Some(other.id), false)),
                    esc(&other.name)
                )
                .unwrap();
            }
            out.push_str("</nav>");
        }
        out.push_str("</details>");
    }
    let open_in_editor_label = esc(&tr(page, "open_in_editor"));
    if page.can_operate && detail_on("openIn") {
        if workspace.editors.is_empty() {
            write!(out, r#"<div class="inspector-row inspector-unavailable" title="No supported editor is installed on this environment">{}<span>{open_in_editor_label}</span>{}</div>"#,
                symbol("external"), symbol("chevron")).unwrap();
        } else {
            write!(
                out,
                r#"<details><summary class="inspector-row">{}<span>{open_in_editor_label}</span>{}</summary>
<form method="post" action="/project/{id}/editor{query}" class="draft-inspector-form">
<label>Editor <select name="editor">"#,
                symbol("external"),
                symbol("chevron")
            )
            .unwrap();
            for editor in &workspace.editors {
                write!(
                    out,
                    r#"<option value="{}">{}</option>"#,
                    esc(editor),
                    esc(editor)
                )
                .unwrap();
            }
            write!(
                out,
                r#"</select></label><button class="btn" type="submit">{open_label}</button></form></details>"#,
                open_label = esc(&tr(page, "open"))
            )
            .unwrap();
        }
    }
    if page.can_operate && detail_on("scripts") {
        for script in &workspace.scripts {
            write!(out, r#"<details><summary class="inspector-row">{}<span>{}</span>{}</summary>
<div class="draft-inspector-form"><code>{}</code><form method="post" action="/project/{id}/scripts/{}/delete{query}">
<button class="btn" type="submit">Remove script</button></form></div></details>"#,
                symbol("terminal"), esc(&script.name), symbol("chevron"), esc(&script.command), script.id).unwrap();
        }
        let add_script_label = esc(&tr(page, "add_project_script"));
        write!(
            out,
            r#"<details><summary class="inspector-row">{}<span>{add_script_label}</span></summary>
<form method="post" action="/project/{id}/scripts{query}" class="draft-inspector-form">
<label>Name <input name="name" required maxlength="96"></label>
<label>Command <textarea name="command" required maxlength="4096" rows="2"></textarea></label>
<button class="btn" type="submit">Add script</button></form></details>"#,
            symbol("plus")
        )
        .unwrap();
    }
    out.push_str(r#"<div class="inspector-footer">"#);
    if detail_on("branch") && page.can_operate {
        branch_picker(page, &mut out, id, workspace, branch, true, &query);
    } else if detail_on("branch") {
        write!(
            out,
            r#"<div class="inspector-row">{}<span>{}</span></div>"#,
            symbol("git"),
            esc(branch)
        )
        .unwrap();
    }
    if let Some(status) = &workspace.status {
        let publish_label = esc(&tr(page, "publish_repository"));
        if page.can_operate
            && detail_on("gitActions")
            && !status.has_primary_remote
            && status.ref_name.is_some()
        {
            write!(out, r#"<details><summary class="inspector-row">{}<span>{publish_label}</span>{}</summary>
<form method="post" action="/project/{id}/publish{query}" class="draft-inspector-form">
<label>GitHub repository <input name="name" placeholder="owner/repository" required maxlength="200"></label>
<label>{visibility_label} <select name="visibility"><option value="private">{private_label}</option><option value="public">{public_label}</option></select></label>
<button class="btn" type="submit">{publish_push_label}</button></form></details>"#,
                symbol("upload"), symbol("chevron"), visibility_label = esc(&tr(page, "visibility")), private_label = esc(&tr(page, "private")), public_label = esc(&tr(page, "public")), publish_push_label = esc(&tr(page, "local.publish_and_push"))).unwrap();
        }
        if detail_on("changes") {
        let change_state = if status.files.is_empty() {
            tr(page, "clean")
        } else {
            tr(page, "uncommitted")
        };
        let counts = if status.files.is_empty() {
            String::new()
        } else {
            format!(
                r#"<small class="git-insertions">+{}</small><small class="git-deletions">−{}</small>"#,
                status.insertions, status.deletions
            )
        };
        let row = format!(
            r#"{}<span class="inspector-changes-label">{changes_label} <small>{change_state}</small></span>{counts}"#,
            symbol("changes"),
            changes_label = esc(&tr(page, "changes")),
        );
        if page.can_operate {
            write!(
                out,
                r#"<a class="inspector-row" href="/project/{id}/changes{query}">{row}</a>"#
            )
            .unwrap();
        } else {
            write!(out, r#"<div class="inspector-row">{row}</div>"#).unwrap();
        }
        }
    }
    out.push_str("</div></section></aside>");
    out
}

/// Upstream `NoProjectsHero`: shown on the index route when the
/// workspace has no projects (after onboarding).
fn no_projects_hero(page: &Page<'_>) -> String {
    let mut out = String::from(
        "<section class=\"no-projects-hero\"><h2>What should we work on?</h2>         <p>Add a project, or start without one.</p>",
    );
    if page.can_operate {
        out.push_str(
            "<form method=\"post\" action=\"/project\" class=\"hero-add-project\">             <label>Project path <input name=\"path\" required autocomplete=\"off\"></label>              <label>Name <input name=\"name\" autocomplete=\"off\"></label>              <button class=\"btn btn-primary\" type=\"submit\">Add project</button></form>",
        );
    }
    out.push_str("<p><a href=\"/new?scratch=true\">Start without a project</a></p></section>");
    out
}

/// Upstream index draft-start failure state, with retry.
fn draft_start_error(error: &str) -> String {
    format!(
        "<section class=\"draft-start-error\" role=\"alert\"><h2>Couldn’t start a new thread</h2>         <p>The project is still available. Try opening the draft again.</p>         <p class=\"form-hint\">{}</p>         <p><a class=\"btn\" href=\"/\">Try again</a></p></section>",
        esc(error),
    )
}

fn draft_view(page: &Page<'_>) -> String {
    let project = page.draft_project;
    let workspace = page.draft_workspace;
    let branch_owned = tr(page, "select_ref");
    let branch = workspace
        .and_then(|workspace| workspace.status.as_ref()?.ref_name.as_deref())
        .unwrap_or(&branch_owned);
    let auto_inspector = if page.inspector_explicit {
        ""
    } else {
        " draft-inspector-auto"
    };
    let mut out = format!(
        r#"<article class="selected-thread draft-thread{auto_inspector}">{}<div class="thread-grid"><div class="conversation draft-view"><div class="draft-stack">"#,
        thread_header(page, project, &tr(page, "new_thread"))
    );
    if let Some(project) = project {
        // Localized sentence with the project interpolated (upstream
        // `What should we build in {project}?`); the mobile span keeps the
        // bare localized question because the project name has its own
        // mobile line below.
        let template = tr(page, "what_should_we_build_in");
        let bare = esc(&tr(page, "what_should_we_build"));
        let desktop = match template.split_once("{project}") {
            Some((prefix, suffix)) => format!(
                "{prefix}<strong>{}</strong>{suffix}",
                esc(&project.name),
                prefix = esc(prefix),
                suffix = esc(suffix),
            ),
            None => esc(&template),
        };
        write!(
            out,
            r#"<h2><span class="draft-mobile-project">{bare}</span><span class="draft-desktop-project">{desktop}</span></h2>"#
        )
        .unwrap();
    } else {
        write!(
            out,
            "<h2>{}</h2>",
            esc(&tr(page, "what_should_we_build"))
        )
        .unwrap();
    }
    if let Some(project) = project {
        write!(
            out,
            r#"<p class="draft-mobile-project">{}</p>"#,
            esc(&project.name)
        )
        .unwrap();
    }
    if page.can_operate && project.is_some() {
        let url = page.draft_id.map_or_else(
            || "/new?scratch=true".into(),
            |_| draft_context_url(page, None, true),
        );
        write!(
            out,
            r#"<a class="draft-scratch-link" href="{}">{}</a>"#,
            esc(&url),
            esc(&tr(page, "start_without_project"))
        )
        .unwrap();
    } else if page.scratch && !page.projects.is_empty() {
        let url = draft_context_url(page, None, false);
        write!(
            out,
            r#"<a class="draft-scratch-link" href="{}">{}</a>"#,
            esc(&url),
            esc(&tr(page, "choose_a_project"))
        )
        .unwrap();
    }
    if page.can_operate {
        let target = if let Some(project) = project {
            format!(
                r#"<input name="project_id" type="hidden" value="{}">"#,
                project.id
            )
        } else {
            r#"<input name="scratch" type="hidden" value="true">"#.to_owned()
        };
        let draft_field = page.draft_id.map_or_else(String::new, |id| {
            format!(
                r#"<input name="draft_id" type="hidden" value="{}">"#,
                esc(id)
            )
        });
        let last_thread = page.threads.iter().find(|thread| {
            project.is_none_or(|project| thread.project_id == project.id)
                && page
                    .providers
                    .iter()
                    .any(|provider| provider.available && provider.id == thread.provider)
        });
        let provider = last_thread
            .and_then(|thread| {
                page.providers
                    .iter()
                    .find(|provider| provider.id == thread.provider)
            })
            .or_else(|| page.providers.iter().find(|provider| provider.available));
        let providers = provider_options(page.locale, page.providers, provider.map(|provider| provider.id));
        let model = last_thread
            .and_then(|thread| thread.model.as_deref())
            .unwrap_or_default();
        let provider_label = provider
        .map_or_else(|| tr(page, "local.select_provider"), |provider| provider.label.to_string());
        let avatar = provider.map_or_else(
            || symbol("provider"),
            |provider| provider_avatar(provider.id, provider.label),
        );
        let supports_full_access =
            provider.is_some_and(|provider| crate::provider::supports_full_access(provider.id));
        let (mode, permissions) = match page.default_runtime_mode.unwrap_or("full-access") {
            "full-access" if supports_full_access => ("full-access", tr(page, "full_access")),
            "auto-accept-edits" => ("auto-accept-edits", tr(page, "local.workspace_write")),
            _ => ("approval-required", tr(page, "read_only")),
        };
        let prompt_label = esc(&tr(page, "prompt"));
        let placeholder = esc(&tr(page, "composer_placeholder"));
        write!(out,
            r#"<form class="composer-form" id="draft-composer" action="/thread/draft" method="post" enctype="multipart/form-data">
{target}{draft_field}
<label class="visually-hidden" for="draft-prompt">{prompt_label}</label>
<textarea id="draft-prompt" name="prompt" rows="2" placeholder="{placeholder}"></textarea>
<div class="composer-toolbar">{}<span class="spacer"></span>
<details class="model-picker"><summary>{avatar} <span data-model-label>{}</span></summary>
<div class="picker-fields"><label>{provider_word} <select name="provider" required>{providers}</select></label>
<label>{model_word} <input name="model" value="{}" placeholder="{provider_default_label}"></label></div></details>
<button class="btn btn-primary send-button" type="submit" aria-label="{send_label}" title="{send_label}">{}</button></div>
</form>
<div class="composer-context">"#,
            attachment_input(page.locale, "draft-attachments", ""),
            esc(if model.is_empty() { &provider_label } else { model }),
            esc(model),
            symbol("send"),
            provider_word = esc(&tr(page, "provider")),
            model_word = esc(&tr(page, "model")),
            provider_default_label = esc(&tr(page, "provider_default")),
            send_label = esc(&tr(page, "local.send_prompt")),
        ).unwrap();
        if let (Some(project), Some(workspace)) = (project, workspace) {
            write!(out, r#"<details class="checkout-picker"><summary>{} <span data-checkout-label>{checkout_label}</span></summary>
<div class="draft-popover"><label>{new_branch_label} <input name="branch" form="draft-composer" autocomplete="off"></label></div></details><span class="context-dot">·</span>"#,
                symbol("folder"), checkout_label = esc(&tr(page, "current_checkout")), new_branch_label = esc(&tr(page, "local.new_worktree_branch"))).unwrap();
            branch_picker(
                page,
                &mut out,
                project.id,
                workspace,
                branch,
                false,
                &draft_action_query(page),
            );
        } else {
            write!(out, "<span>{} {}</span>", symbol("folder"), esc(&tr(page, "no_project"))).unwrap();
        }
        let mode_options = [
            ("approval-required", tr(page, "read_only")),
            ("auto-accept-edits", tr(page, "local.workspace_write")),
            ("full-access", tr(page, "full_access")),
        ];
        write!(out, r#"<span class="context-dot">·</span><details class="permission-picker"><summary>{}<span data-permission-label>{permissions}</span></summary>
<div class="draft-popover"><label>{permissions_label} <select name="runtime_mode" form="draft-composer">"#, symbol("lock"), permissions_label = esc(&tr(page, "permissions"))).unwrap();
        for (value, text) in mode_options {
            let selected = if value == mode { " selected" } else { "" };
            let disabled = if value == "full-access" && !supports_full_access {
                " disabled"
            } else {
                ""
            };
            write!(
                out,
                r#"<option value="{value}"{selected}{disabled}>{}</option>"#, esc(&text)
            )
            .unwrap();
        }
        out.push_str("</select></label></div></details></div>");
    }
    out.push_str("</div></div>");
    if page.inspector
        && let (Some(project), Some(workspace)) = (project, workspace)
    {
        out.push_str(&draft_inspector(page, project, workspace, branch));
    }
    out.push_str("</div></article>");
    out
}

pub fn render(page: Page<'_>) -> String {
    let mut title = "Gravel".to_string();
    if page.sr_window_title
        && let Some(thread) = page.selected
    {
        let label = thread_status_label(&thread.status);
        if !label.is_empty() {
            title = format!(
                "{label} · {} · Gravel",
                esc(&display_title(page.locale, thread))
            );
        }
    }
    let mut out = head_html(&title, None, page.locale).replacen(
        &format!("<html lang=\"{}\">", page.locale),
        &format!(
            "<html lang=\"{}\" data-appearance-mode=\"{}\">",
            esc(page.locale),
            esc(page.appearance)
        ),
        1,
    );
    // The workspace scripts run on thread pages too: the composer and
    // palette enhance the selected-thread composer, nav entries apply
    // everywhere, and thread notifications must suppress alerts for the
    // thread open in this window — which only exists on a thread page.
    if page.can_operate || page.selected.is_some() {
        out = out.replacen(
            "</head>",
            r#"<script src="/workbench-composer.js" defer></script><script src="/workbench-palette.js" defer></script><script src="/workbench-notifications.js" defer></script><script src="/workbench-nav.js" defer></script></head>"#,
            1,
        );
    }
    let sent_draft = page.sent_draft.map_or_else(String::new, |id| {
        format!(r#" data-sent-draft="{}""#, esc(id))
    });
    let skip_label = esc(&tr(&page, "local.skip_to_main_content"));
    let hide_label = esc(&tr(&page, "hide_sidebar"));
    write!(out, r##"<body class="workspace-app"{sent_draft}><a class="skip-link" href="#main-content">{skip_label}</a>
<input id="sidebar-closed" class="visually-hidden" type="checkbox" aria-label="{hide_label}">
<div class="layout">"##).unwrap();
    out.push_str(&sidebar(&page));
    out.push_str(r#"<main class="main" id="main-content">"#);
    if let Some(notice) = page.notice.filter(|notice| !notice.trim().is_empty()) {
        write!(
            out,
            r#"<p class="notice" role="status">{}</p>"#,
            esc(notice)
        )
        .unwrap();
    }
    if let Some(thread) = page.selected {
        out.push_str(&selected_thread_html(&page, thread));
    } else if page.no_projects_hero {
        out.push_str(&no_projects_hero(&page));
    } else if let Some(error) = &page.draft_error {
        out.push_str(&draft_start_error(error));
    } else {
        out.push_str(&draft_view(&page));
    }
    out.push_str("</main></div><div class=\"workbench-toasts\" data-workbench-toasts aria-live=\"polite\"></div></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    static EMPTY_IDS: std::sync::LazyLock<HashSet<i64>> = std::sync::LazyLock::new(HashSet::new);

    #[test]
    fn assistant_markdown_filters_active_content() {
        let content = markdown(
            concat!(
                "A **heading** with [a safe link](https://example.com).\n\n",
                "[unsafe link](javascript:alert%281%29) ![tracking](https://example.com/t.gif)\n\n",
                "<script>alert(1)</script>"
            ),
            false,
        );
        assert!(content.contains("<strong>heading</strong>"));
        assert!(content.contains("href=\"https://example.com\""));
        assert!(content.contains("&lt;script&gt;"));
        assert!(!content.contains("href=\"javascript:"));
        assert!(!content.contains("<img"));
    }

    #[test]
    fn markdown_math_only_when_enabled() {
        let on = markdown("Inline $x^2$ math.\n\n$$y^2$$", true);
        assert!(on.contains("math"), "{on}");
        assert!(on.contains("x^2"), "{on}");
        let off = markdown("Inline $x^2$ math.", false);
        assert!(!off.contains("class=\"math"), "{off}");
    }

    #[test]
    fn sidebar_preview_and_hidden_status_rule() {
        let preview = sidebar_preview_rows(
            &crate::settings_ui::SidebarRowLayout::default_layout(),
        );
        assert!(preview.contains("Add dynamic workflows to mobile"), "{preview}");
        assert!(preview.contains("data-sidebar-token=\"pullRequest\""), "{preview}");
        assert!(preview.contains("18642"), "{preview}");

        // With time/status hidden, the status stays at the top line end.
        let layout = crate::settings_ui::SidebarRowLayout::parse(
            "v1|fit|top:projectIcon,projectName|middle:title:truncate|bottom:environment:wide|hidden:timeStatus",
        );
        let data = SidebarRowData {
            title: "T".to_string(),
            project_badge: "B".to_string(),
            project_name: "P".to_string(),
            project_title: String::new(),
            status_kind: "working".to_string(),
            status_html: "Working".to_string(),
            environment_label: "Local".to_string(),
            provider_avatar: "A".to_string(),
            extra: SidebarThreadExtra {
                branch: Some("feat/x".to_string()),
                ..Default::default()
            },
        };
        let html = sidebar_row_lines(&data, &layout);
        assert!(html.contains("sidebar-line-top"), "{html}");
        assert!(html.contains("Working"), "{html}");
        assert!(!html.contains("data-sidebar-token=\"branch\""), "{html}");
        // Branch on a visible line renders with its name.
        let layout = crate::settings_ui::SidebarRowLayout::parse(
            "v1|fit|top:projectIcon|middle:title:truncate|bottom:branch:wide|hidden:",
        );
        let html = sidebar_row_lines(&data, &layout);
        assert!(html.contains("data-sidebar-token=\"branch\""), "{html}");
        assert!(html.contains("feat/x"), "{html}");
    }

    #[test]
    fn repository_canonical_key_parses_https_and_scp_remotes() {
        assert_eq!(
            repository_canonical_key("https://github.com/Acme/Demo.git").as_deref(),
            Some("github.com/acme/demo")
        );
        assert_eq!(
            repository_canonical_key("git@github.com:acme/demo.git").as_deref(),
            Some("github.com/acme/demo")
        );
        assert_eq!(repository_canonical_key("https://github.com/onlyowner"), None);
        assert_eq!(repository_canonical_key("/local/path"), None);
    }

    fn grouping_project(id: i64, name: &str, path: &str) -> Project {
        let mut project = project();
        project.id = id;
        project.name = name.to_string();
        project.path = path.to_string();
        project
    }

    #[test]
    fn project_grouping_modes_merge_by_repository_root_and_relative_path() {
        let root = grouping_project(1, "Demo root", "/tmp/repo-a");
        let sub = grouping_project(2, "Demo web", "/tmp/repo-a/packages/web");
        let other = grouping_project(3, "Other", "/tmp/repo-b");
        let projects: Vec<&Project> = vec![&root, &sub, &other];
        let mut identities = std::collections::HashMap::new();
        identities.insert(
            1,
            ProjectIdentity {
                canonical: Some("github.com/acme/demo".to_string()),
                toplevel: Some("/tmp/repo-a".to_string()),
            },
        );
        identities.insert(
            2,
            ProjectIdentity {
                canonical: Some("github.com/acme/demo".to_string()),
                toplevel: Some("/tmp/repo-a".to_string()),
            },
        );
        identities.insert(
            3,
            ProjectIdentity {
                canonical: Some("github.com/acme/other".to_string()),
                toplevel: Some("/tmp/repo-b".to_string()),
            },
        );

        let merged = build_sidebar_project_groups("repository", &projects, &identities);
        assert_eq!(merged.len(), 2, "repository mode merges root + subfolder");
        assert_eq!(merged[0].project_ids, vec![1, 2]);
        assert_eq!(merged[0].representative_id, 1, "root project represents the group");

        let by_path = build_sidebar_project_groups("repository_path", &projects, &identities);
        assert_eq!(by_path.len(), 3, "repository_path keeps the subfolder separate");
        assert!(by_path.iter().any(|group| group.key == "github.com/acme/demo::packages/web"));

        let separate = build_sidebar_project_groups("separate", &projects, &identities);
        assert_eq!(separate.len(), 3);
        assert!(separate.iter().all(|group| group.key.starts_with("id:")));
    }

    #[test]
    fn project_sort_orders_groups_by_latest_thread_activity() {
        let mut older = grouping_project(1, "Older", "/tmp/older");
        let mut newer = grouping_project(2, "Newer", "/tmp/newer");
        older.created_at = 100;
        newer.created_at = 200;
        let base = thread("idle");
        let mut old_thread = base.clone();
        old_thread.project_id = 1;
        old_thread.updated_at = 1_000;
        let mut new_thread = base;
        new_thread.project_id = 2;
        new_thread.updated_at = 2_000;
        let projects: Vec<&Project> = vec![&older, &newer];
        let threads: Vec<&Thread> = vec![&old_thread, &new_thread];
        let identities = std::collections::HashMap::new();

        let mut groups = build_sidebar_project_groups("separate", &projects, &identities);
        sort_sidebar_project_groups(&mut groups, "updated_at", &projects, &threads);
        assert_eq!(groups[0].representative_id, 2, "latest user message first");

        let mut groups = build_sidebar_project_groups("separate", &projects, &identities);
        sort_sidebar_project_groups(&mut groups, "created_at", &projects, &threads);
        assert_eq!(groups[0].representative_id, 2, "newest created project first");

        let mut groups = build_sidebar_project_groups("separate", &projects, &identities);
        sort_sidebar_project_groups(&mut groups, "manual", &projects, &threads);
        assert_eq!(groups[0].representative_id, 1, "manual keeps the given order");
    }

    #[test]
    fn working_shelf_preference_moves_running_threads_back_to_the_inbox() {
        let projects = vec![project()];
        let threads = vec![thread("running")];
        let providers = providers();
        let title = "Fix &lt;b&gt;bug&lt;/b&gt; &amp; ship";

        let page = sample_page(&projects, &threads, None, &[], &providers);
        let shelved = render(page);
        let shelf_at = shelved.find("sidebar-shelf").expect("working shelf renders");
        let title_at = shelved.find(title).expect("thread renders");
        assert!(title_at > shelf_at, "running thread folds into the Working shelf: {shelved}");

        let mut page = sample_page(&projects, &threads, None, &[], &providers);
        page.working_shelf = false;
        let unshelved = render(page);
        let shelf_at = unshelved.find("sidebar-shelf").expect("settled shelf renders");
        let title_at = unshelved.find(title).expect("thread renders");
        assert!(title_at < shelf_at, "working section off keeps the thread in the inbox: {unshelved}");

        let mut page = sample_page(&projects, &threads, None, &[], &providers);
        page.boring_sidebar = true;
        let boring = render(page);
        assert!(boring.contains("sidebar-folder"), "{boring}");
        let shelf_at = boring.find("sidebar-shelf").expect("settled shelf renders");
        let title_at = boring.find(title).expect("thread renders");
        assert!(title_at < shelf_at, "the boring sidebar has no Working section: {boring}");
    }

    #[test]
    fn index_landing_error_and_hero_render_upstream_states() {
        let providers = providers();
        let mut page = sample_page(&[], &[], None, &[], &providers);
        page.draft_error = Some("workspace unavailable".to_string());
        let html = render(page);
        assert!(html.contains("Couldn’t start a new thread"), "{html}");
        assert!(html.contains("The project is still available. Try opening the draft again."), "{html}");
        assert!(html.contains("Try again"), "{html}");
        assert!(html.contains("workspace unavailable"), "{html}");

        let mut page = sample_page(&[], &[], None, &[], &providers);
        page.no_projects_hero = true;
        let html = render(page);
        assert!(html.contains("What should we work on?"), "{html}");
        assert!(html.contains("Add a project, or start without one."), "{html}");
        assert!(html.contains("Start without a project"), "{html}");
    }

    fn project() -> Project {
        Project {
            id: 1,
            name: "Demo \"<script>\"".to_string(),
            path: "/tmp/demo & co".to_string(),
            default_model_selection_json: None,
            default_thread_env_mode: None,
            auto_pull: false,
            favicon_path: None,
            project_icon_json: None,
            scripts_json: "[]".to_string(),
            tracked_folders_json: "[]".to_string(),
            pinned_at: None,
            archived_at: None,
            created_at: 0,
            updated_at: 0,
            deleted_at: None,
            has_custom_title: false,
        }
    }

    fn thread(status: &str) -> Thread {
        Thread {
            id: 7,
            project_id: 1,
            title: "Fix <b>bug</b> & ship".to_string(),
            provider: "demo".to_string(),
            model: Some("demo-1".to_string()),
            status: status.to_string(),
            writable: true,
            full_access: false,
            cwd: "/tmp/demo".to_string(),
            archived: false,
            pinned: false,
            side_chat: false,
            updated_at: 1_700_000_000,
            session_id: None,
            snoozed_until: None,
            snoozed_at: None,
            last_visited_at: 1_700_000_000,
            created_at: Some(1_700_000_000),
            archived_at: None,
        }
    }

    fn message() -> Message {
        Message {
            images: Vec::new(),
            id: 1,
            thread_id: 7,
            role: "user".to_string(),
            text: "Hello <script>alert(1)</script>".to_string(),
            created_at: 1_700_000_000,
        }
    }

    fn providers() -> Vec<ProviderInfo> {
        vec![
            ProviderInfo {
                id: "demo",
                label: "Demo Provider",
                command: "demo",
                available: true,
            },
            ProviderInfo {
                id: "gone",
                label: "Gone Provider",
                command: "gone",
                available: false,
            },
        ]
    }

    fn sample_page<'a>(
        projects: &'a [Project],
        threads: &'a [Thread],
        selected: Option<&'a Thread>,
        messages: &'a [Message],
        providers: &'a [ProviderInfo],
    ) -> Page<'a> {
        Page {
            projects,
            threads,
            selected,
            messages,
            runs: &[],
            queue: &[],
            parent_id: None,
            children: &[],
            issues: &[],
            providers,
            environment_label: "Oracle VM",
            settled_threads: &EMPTY_IDS,
            limited_threads: &EMPTY_IDS,
            draft_project: projects.first(),
            draft_workspace: None,
            scratch: false,
            scratch_project_id: None,
            draft_id: None,
            sent_draft: None,
            default_runtime_mode: None,
            notice: Some("Saved <ok>"),
            signed_in: false,
            can_operate: true,
            can_manage_access: false,
            inspector: true,
            inspector_explicit: false,
            browser: false,
            devices: false,
            devices_enabled: false,
            appearance: "system",
            boring_sidebar: false,
            project_grouping: "repository",
            project_sort: "updated_at",
            working_shelf: true,
            proactive_panel: None,
            draft_error: None,
            no_projects_hero: false,
            follow_up_steer: true,
            tool_visibility: "showAll",
            sr_announcements: "status",
            sr_window_title: false,
            side_thread_panel: true,
            snooze_presets: Vec::new(),
            thread_details: None,
            thread_details_order: None,
            sidebar_layout: None,
            sidebar_extras: std::collections::HashMap::new(),
            detail_servers: Vec::new(),
            detail_schedules: Vec::new(),
            detail_tokens: 0,
            detail_machine_load: None,
            math_rendering: false,
            timestamp_format: "locale",
            locale: "en",
            guest_pending: &[],
        }
    }

    #[test]
    fn render_escapes_and_links() {
        let projects = vec![project()];
        let threads = vec![thread("idle")];
        let messages = vec![message()];
        let providers = providers();
        let html = render(sample_page(
            &projects,
            &threads,
            Some(&threads[0]),
            &messages,
            &providers,
        ));

        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&lt;b&gt;bug&lt;/b&gt; &amp; ship"));
        assert!(html.contains("Saved &lt;ok&gt;"));
        assert!(html.contains("/tmp/demo &amp; co"));
        assert!(html.contains("href=\"/?thread=7\""));
        assert!(html.contains("class=\"thread-environment\""));
        assert!(html.contains("href=\"/pull-requests\""));
        assert!(html.contains("href=\"/usage\""));
        assert!(html.contains("href=\"/issues\""));
        assert!(html.contains("href=\"/workflows\""));
        assert!(html.contains("href=\"/thread/7/git\""));
        assert!(html.contains("href=\"/thread/7/files\""));
        assert!(html.contains("href=\"/thread/7/terminal\""));
        assert!(html.contains("Nov 14, 2023 10:13:20 PM UTC"));
        assert!(html.contains("datetime=\"2023-11-14T22:13:20Z\""));
        assert!(html.contains("<title>Gravel</title>"));
    }

    #[test]
    fn render_forms_and_controls() {
        let projects = vec![project()];
        let threads = vec![thread("idle")];
        let messages = vec![message()];
        let providers = providers();
        let html = render(sample_page(
            &projects,
            &threads,
            Some(&threads[0]),
            &messages,
            &providers,
        ));

        for fragment in [
            "action=\"/project\"",
            "name=\"path\"",
            "name=\"name\"",
            "name=\"title\"",
            "name=\"provider\"",
            "name=\"model\"",
            "name=\"writable\"",
            "action=\"/thread/7/send\"",
            "name=\"prompt\"",
            "action=\"/thread/7/archive\"",
            "action=\"/thread/7/settings\"",
            "for=\"prompt\"",
            "for=\"settings-provider\"",
        ] {
            assert!(html.contains(fragment), "missing {fragment}");
        }
        // Unavailable providers are offered but disabled.
        assert!(html.contains("Gone Provider (unavailable)"));
        assert!(
            html.contains("value=\"gone\" disabled") || html.contains("value=\"gone\"  disabled")
        );
        assert!(!html.contains("<iframe"));
        assert!(!html.contains("http-equiv=\"refresh\""));
    }

    #[test]
    fn active_thread_uses_iframe_and_cancel_without_refresh_in_main() {
        let projects = vec![project()];
        let threads = vec![thread("running")];
        let messages = vec![message()];
        let providers = providers();
        let html = render(sample_page(
            &projects,
            &threads,
            Some(&threads[0]),
            &messages,
            &providers,
        ));
        assert!(
            html.contains("<iframe class=\"transcript-frame\" src=\"/transcript/7?embed=true\"")
        );
        assert!(html.contains("action=\"/thread/7/cancel\""));
        assert!(!html.contains("http-equiv=\"refresh\""));
    }

    #[test]
    fn archived_thread_offers_restore_and_disables_composer() {
        let projects = vec![project()];
        let mut t = thread("idle");
        t.archived = true;
        let threads = vec![t];
        let messages = vec![message()];
        let providers = providers();
        let html = render(sample_page(
            &projects,
            &threads,
            Some(&threads[0]),
            &messages,
            &providers,
        ));
        assert!(html.contains("action=\"/thread/7/restore\""));
        assert!(html.contains("disabled"));
        assert!(html.contains("This thread is archived"));
    }

    #[test]
    fn transcript_refreshes_only_while_active() {
        let running = thread("running");
        let idle = thread("idle");
        let messages = vec![message()];

        let live = transcript(&running, &messages, &[], false, "system", "24-hour", "en", false, "showAll");
        assert!(live.contains("http-equiv=\"refresh\" content=\"3; url=/transcript/7\""));
        assert!(live.contains("&lt;script&gt;"));

        let settled = transcript(&idle, &messages, &[], false, "system", "24-hour", "en", false, "showAll");
        assert!(!settled.contains("http-equiv=\"refresh\""));
        assert!(settled.contains("href=\"/workbench.css\""));
    }

    #[test]
    fn css_is_honest_and_adaptive() {
        assert!(CSS.contains("prefers-color-scheme: dark"));
        assert!(CSS.contains("@media (max-width: 920px)"));
        assert!(CSS.contains(".layout"));
        assert!(!CSS.contains("<script"));
    }

    #[test]
    fn timestamp_formatting() {
        assert_eq!(format_timestamp(1_700_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(format_timestamp(0), "1970-01-01 00:00:00 UTC");
    }

    #[test]
    fn active_status_detection() {
        assert!(is_active_status("running"));
        assert!(is_active_status("In Progress"));
        assert!(!is_active_status("idle"));
        assert!(!is_active_status("error"));
        assert!(!is_active_status(""));
    }
}
