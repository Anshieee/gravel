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

pub struct Page<'a> {
    pub projects: &'a [Project],
    pub threads: &'a [Thread],
    pub selected: Option<&'a Thread>,
    pub messages: &'a [Message],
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
    pub timestamp_format: &'static str,
    pub guest_pending: &'a [crate::store::GuestMessage],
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

fn display_title(thread: &Thread) -> &str {
    if thread.title.trim().is_empty() {
        "Untitled thread"
    } else {
        thread.title.as_str()
    }
}

fn project_label(projects: &[Project], project_id: i64) -> String {
    match projects.iter().find(|p| p.id == project_id) {
        Some(p) if !p.name.trim().is_empty() => p.name.clone(),
        Some(p) => p.path.clone(),
        None => format!("Project #{project_id}"),
    }
}

fn provider_options(providers: &[ProviderInfo], selected: Option<&str>) -> String {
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
            format!("{} (unavailable)", p.label)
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
/// `24-hour` (and `locale`, which server rendering cannot localize)
/// keeps the `YYYY-MM-DD HH:MM:SS UTC` form; `12-hour` converts the
/// hour with an AM/PM marker.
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

fn message_html(message: &Message, timestamp_format: &str) -> String {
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
        let ts = format_timestamp_mode(message.created_at, timestamp_format);
        let iso = ts.replace(" UTC", "Z").replace(' ', "T");
        format!("<time class=\"message-time\" datetime=\"{iso}\">{ts}</time>")
    } else {
        String::new()
    };
    let content = if role_token == "assistant" {
        format!(
            "<div class=\"message-markdown\">{}</div>",
            markdown(&message.text)
        )
    } else {
        format!("<p class=\"message-text\">{}</p>", esc(&message.text))
    };
    format!(
        "<li id=\"message-{id}\" class=\"message {role_class}\">\
         <div class=\"message-head\">\
         <span class=\"message-role\" data-role=\"{role_token}\">{role}</span>{time_html}\
         </div>\
         {content}\
         </li>",
        id = message.id,
        role_token = esc(&role_token),
        role = esc(role_label),
    )
}

fn markdown(text: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html};
    let mut output = String::new();
    let mut safe_links = Vec::new();
    let events = Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH)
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

fn messages_html(messages: &[Message], timestamp_format: &str) -> String {
    if messages.is_empty() {
        return "<p class=\"empty-note\">No messages yet.</p>".to_string();
    }
    let mut out = String::from("<ol class=\"messages\">\n");
    for message in messages {
        out.push_str(&message_html(message, timestamp_format));
        out.push('\n');
    }
    out.push_str("</ol>");
    out
}

fn head_html(title: &str, refresh_url: Option<i64>) -> String {
    let refresh = match refresh_url {
        Some(id) => format!("<meta http-equiv=\"refresh\" content=\"3; url=/transcript/{id}\">\n"),
        None => String::new(),
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n\
         <meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"color-scheme\" content=\"light dark\">\n\
         {refresh}\
         <title>{title}</title>\n\
         <link rel=\"stylesheet\" href=\"/workbench.css\">\n\
         </head>\n"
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
) -> String {
    let active = is_active(thread);
    let title = display_title(thread);
    let mut out = String::with_capacity(4096);
    let mut head = head_html(
        &format!("Transcript: {} — T3 Code", esc(title)),
        active.then_some(thread.id),
    )
    .replacen(
        "<html lang=\"en\">",
        &format!(
            "<html lang=\"en\" data-appearance-mode=\"{}\">",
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
        out.push_str("<p class=\"eyebrow\">T3 Code transcript</p>\n");
        out.push_str(&format!("<h1>{}</h1>\n", esc(title)));
        let model = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        out.push_str("<dl class=\"meta-line\" aria-label=\"Thread details\">\n");
        out.push_str(&format!(
            "<div><dt>Provider</dt> <dd>{}{}</dd></div>\n",
            esc(&thread.provider),
            model.map_or(" (default model)".to_string(), |m| format!(" ({})", esc(m)))
        ));
        out.push_str(&format!(
            "<div><dt>Status</dt> \
         <dd><span class=\"pill\" data-status=\"{}\">{}</span></dd></div>\n",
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
            "<p><a href=\"/?thread={}\">Open in T3 Code</a></p>\n",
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
        write!(
            out,
            r#"<section class="workspace-output panel" aria-label="Approval request">
<h2>{title}</h2><pre>{details}</pre>
<form method="post" target="_top" action="/thread/{id}/approval">
<input type="hidden" name="request_id" value="{request}">
<button class="btn btn-primary" type="submit" name="approved" value="true">Approve once</button>
<button class="btn" type="submit" name="approved" value="false">Decline</button></form>
</section>"#
        )
        .unwrap();
    }
    out.push_str("<section aria-label=\"Transcript messages\">\n");
    out.push_str(&messages_html(messages, timestamp_format));
    out.push_str("\n</section>\n</body>\n</html>\n");
    out
}

fn model_label<'a>(page: &'a Page<'_>, thread: &Thread) -> &'a str {
    page.providers
        .iter()
        .find(|provider| provider.id == thread.provider)
        .map_or("Provider", |provider| provider.label)
}

fn selected_thread_html(page: &Page<'_>, thread: &Thread) -> String {
    let active = is_active(thread);
    let id = thread.id;
    let title = display_title(thread);
    let project = page
        .projects
        .iter()
        .find(|project| project.id == thread.project_id);
    let mut out = format!(
        r#"<article class="selected-thread">{}<div class="thread-grid"><div class="conversation">
<section class="conversation-transcript" aria-label="Transcript">"#,
        thread_header(page, project, title),
    );
    if active {
        write!(out, r#"<iframe class="transcript-frame" src="/transcript/{id}?embed=true" title="Live transcript for {}"></iframe>"#, esc(title)).unwrap();
    } else {
        out.push_str(&messages_html(page.messages, page.timestamp_format));
    }
    out.push_str("</section>");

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
        let provider = esc(model_label(page, thread));
        let (model, reasoning) = thread
            .model
            .as_deref()
            .map(|model| model.rsplit_once('#').unwrap_or((model, "Default")))
            .unwrap_or(("", "Default"));
        let model = esc(model.rsplit('/').next().unwrap_or(model));
        let reasoning = esc(reasoning);
        let action = if active {
            "Queue prompt"
        } else {
            "Send prompt"
        };
        write!(out, r#"<form id="composer" class="composer-form" method="post" action="/thread/{id}/send" enctype="multipart/form-data">
<label class="visually-hidden" for="prompt">Prompt</label>
<textarea id="prompt" name="prompt" rows="2" placeholder="Ask anything. @ files, $ skills, / commands"{disabled}></textarea>
<div class="composer-toolbar">{}<span class="spacer"></span>
<a class="model-picker" href="/?thread={id}&amp;inspector=true#thread-settings" title="Change model">{} <span>{provider} {model}</span> <span class="reasoning-label">{reasoning}</span></a>
<button class="btn btn-primary send-button" type="submit" aria-label="{action}" title="{action}"{disabled}>{}</button>
</div></form>"#,
            attachment_input("message-attachments", disabled), symbol("provider"), symbol("send"),
        ).unwrap();
        if active {
            write!(
                out,
                r#"<form class="pause-turn" method="post" action="/thread/{id}/cancel">
<button class="btn" type="submit">Cancel run</button></form>"#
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

fn attachment_input(id: &str, disabled: &str) -> String {
    format!(
        r#"<label class="icon-control attachment-control" title="Attach UTF-8 text files">{}
<input id="{id}" type="file" class="visually-hidden" name="attachments" multiple aria-label="Attach UTF-8 text files"{disabled}></label>"#,
        symbol("clip"),
    )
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
    out.push_str(&format!(
        "<div><dt>Project</dt> <dd>{}</dd></div>\n",
        esc(&project)
    ));
    out.push_str(&format!(
        "<div class=\"meta-path\"><dt>Working directory</dt> <dd><code>{}</code></dd></div>\n",
        esc(&thread.cwd)
    ));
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
        out.push_str(&provider_options(page.providers, Some(&thread.provider)));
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
    if page.parent_id.is_some()
        || !page.children.is_empty()
        || (page.can_operate && !thread.archived)
    {
        use std::fmt::Write;
        let id = thread.id;
        out.push_str("<section class=\"panel workspace-output\"><h2>Delegation</h2>");
        if let Some(parent) = page.parent_id {
            write!(
                out,
                r#"<p><a href="/?thread={parent}">Parent thread</a></p>"#
            )
            .unwrap();
        }
        if !page.children.is_empty() {
            out.push_str("<ul>");
            for child in page.children {
                let title = page
                    .threads
                    .iter()
                    .find(|thread| thread.id == *child)
                    .map_or_else(|| format!("Thread {child}"), |thread| esc(&thread.title));
                write!(out, r#"<li><a href="/?thread={child}">{title}</a></li>"#).unwrap();
            }
            out.push_str("</ul>");
        }
        if page.can_operate && !thread.archived {
            let providers = provider_options(page.providers, Some("opencode"));
            write!(
                out,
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
        out.push_str("</section>");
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
    let avatar = match provider {
        "opencode" => r#"<svg viewBox="0 0 16 16" aria-hidden="true"><path fill="currentColor" d="M2 1h12v14H2z"/><path fill="var(--background)" d="M5 4h6v8H5z"/><path fill="currentColor" opacity=".3" d="M5 9h6v3H5z"/></svg>"#.into(),
        "codex" | "codex-app" => symbol("provider"),
        _ => esc(&label.chars().take(1).collect::<String>()),
    };
    format!(
        r#"<span class="provider-avatar" role="img" aria-label="{}" title="{}">{avatar}</span>"#,
        esc(label),
        esc(label),
    )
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
    let project = project.map_or_else(
        || "No project".to_owned(),
        |project| {
            format!(
                r#"{}<span title="{}">{}</span>"#,
                project_badge(project),
                esc(&project.path),
                esc(&project.name)
            )
        },
    );
    let (kind, label, icon) = match thread.status.as_str() {
        _ if thread.archived => ("idle", "Archived", ""),
        "limited" => ("limited", "Limited", "issue"),
        _ if page.limited_threads.contains(&thread.id) => ("limited", "Limited", "issue"),
        _ if is_active(thread) => ("working", "Working", "working"),
        "completed" | "done" | "finished" => ("done", "Done", "done"),
        "failed" | "error" => ("failed", "Failed", "issue"),
        "cancelled" | "interrupted" => ("idle", "Stopped", ""),
        _ => ("idle", "", ""),
    };
    let avatar = provider_avatar(&thread.provider, model_label(page, thread));
    format!(
        r#"<li><a class="thread-item" href="/?thread={}"{current}>
<span class="thread-row-meta"><span class="thread-project">{project}</span><span class="thread-row-status" data-status="{kind}">{}{label}</span></span>
<span class="thread-item-title">{}</span>
<span class="thread-row-meta"><span class="thread-environment">{}{}</span>{avatar}</span>
</a></li>"#,
        thread.id,
        if icon.is_empty() {
            String::new()
        } else {
            symbol(icon)
        },
        esc(display_title(thread)),
        symbol("cloud"),
        esc(page.environment_label),
    )
}

fn sidebar(page: &Page<'_>) -> String {
    let mut out = format!(
        r#"<aside class="sidebar" aria-label="Threads">
<header class="sidebar-header">
<div class="sidebar-brand-row">
<label class="icon-control sidebar-toggle" for="sidebar-closed" title="Toggle sidebar">{}</label>
<a class="sidebar-brand" href="/" aria-label="T3 Code"><strong>T3</strong> <span>Code</span></a>
</div>
<div class="sidebar-actions">
<form class="sidebar-search" action="/search" method="get">
{}<input type="search" name="q" aria-label="Search threads" placeholder="Search"></form>"#,
        symbol("sidebar"),
        symbol("search"),
    );
    if page.can_operate {
        write!(
            out,
            r#"<details class="add-project"><summary class="icon-control" title="Add project" aria-label="Add project">{}</summary>
<form method="post" action="/project" class="floating-form">
<label>Project path <input name="path" required autocomplete="off"></label>
<label>Name <input name="name" autocomplete="off"></label>
<button class="btn btn-primary" type="submit">Add project</button></form></details>"#,
            symbol("folder"),
        ).unwrap();
        if page.projects.len() < 2 {
            out.push_str(&icon_link("edit", "New thread", "/new"));
        } else {
            write!(out, r#"<details class="new-thread-picker"><summary class="icon-control" title="New thread" aria-label="New thread">{}</summary><nav class="draft-popover" aria-label="Projects">"#,
                symbol("edit")).unwrap();
            for project in page.projects {
                write!(
                    out,
                    r#"<a href="/new?project={}">{}{}</a>"#,
                    project.id,
                    project_badge(project),
                    esc(&project.name)
                )
                .unwrap();
            }
            out.push_str(r#"<a href="/new?scratch=true">No project</a></nav></details>"#);
        }
    }
    out.push_str(r#"</div></header><div class="sidebar-scroll">"#);
    if page.threads.is_empty() {
        out.push_str(r#"<p class="sidebar-empty">No threads yet</p>"#);
    }
    let mut working = Vec::new();
    let mut settled = Vec::new();
    out.push_str(r#"<ul class="thread-list sidebar-inbox">"#);
    for thread in page.threads {
        if !thread.pinned && !thread.archived && is_active(thread) {
            working.push(thread);
        } else if !thread.pinned && !thread.archived && page.settled_threads.contains(&thread.id) {
            settled.push(thread);
        } else {
            out.push_str(&sidebar_thread(page, thread));
        }
    }
    out.push_str("</ul>");
    for (label, threads) in [("Working", working), ("Settled", settled)] {
        let open = if threads.iter().any(|thread| {
            page.selected
                .is_some_and(|selected| selected.id == thread.id)
        }) {
            " open"
        } else {
            ""
        };
        write!(out, r#"<details class="sidebar-shelf"{open}><summary><span>{label}</span><span>{}</span>{}</summary><ul class="thread-list">"#,
            threads.len(), symbol("chevron"),
        ).unwrap();
        for thread in threads {
            out.push_str(&sidebar_thread(page, thread));
        }
        out.push_str("</ul></details>");
    }
    out.push_str(r#"</div><footer class="sidebar-footer">"#);
    out.push_str(&icon_link("settings", "Settings", "/settings"));
    if page.can_operate {
        out.push_str(&icon_link(
            "pull-request",
            "Pull requests",
            "/pull-requests",
        ));
        out.push_str(&icon_link("issue", "Issues", "/issues"));
        out.push_str(&icon_link("workflow", "Workflows", "/workflows"));
    }
    out.push_str(&icon_link("activity", "Usage", "/usage"));
    if page.can_manage_access {
        out.push_str(&icon_link("lock", "Device access", "/access"));
    }
    if page.signed_in {
        out.push_str(r#"<form method="post" action="/logout"><button type="submit" class="icon-control" title="Sign out" aria-label="Sign out">↪</button></form>"#);
    }
    out.push_str("</footer></aside>");
    out
}

fn thread_header(page: &Page<'_>, project: Option<&Project>, title: &str) -> String {
    let mut out = String::from(
        r#"<header class="thread-head"><div class="thread-breadcrumb"><label class="icon-control main-sidebar-toggle" for="sidebar-closed" title="Toggle sidebar">"#,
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
        out.push_str(&icon_link(
            "details",
            if page.inspector && !other_surface {
                "Hide details"
            } else {
                "Show details"
            },
            &format!("{context}{separator}inspector={}", !page.inspector || other_surface),
        ));
    }
    if page.selected.is_none() && !page.inspector_explicit && !page.scratch && project.is_some() {
        write!(out, r#"<a class="icon-control mobile-draft-details" href="{}" aria-label="Show details" title="Show details">{}</a>"#,
            esc(&format!("{context}{separator}inspector=true")), symbol("details")).unwrap();
    }
    if let Some(thread) = page.selected.filter(|_| page.devices_enabled) {
        let label = if page.devices { "Hide devices" } else { "Devices" };
        out.push_str(&icon_link(
            "device",
            label,
            &format!("/?thread={}&devices={}", thread.id, !page.devices),
        ));
    }
    if let Some(thread) = page.selected.filter(|_| page.can_operate) {
        let browser_label = if page.browser { "Hide browser" } else { "Browser" };
        let browser_url = format!("/?thread={}&browser={}", thread.id, !page.browser);
        out.push_str(&icon_link("globe", browser_label, &browser_url));
        out.push_str(&icon_link(
            "terminal",
            "Terminal",
            &format!("/thread/{}/terminal", thread.id),
        ));
        out.push_str(&icon_link(
            "panel",
            "Files",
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
    write!(
        out,
        r#"<details class="draft-branch"><summary{class}>{}<span>{}</span>{}</summary>
<form class="draft-popover" method="post" action="/project/{id}/branch{query}">
<label>Local branch <select name="branch">"#,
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
    out.push_str(r#"</select></label><button class="btn" type="submit">Switch branch</button></form></details>"#);
}

fn draft_inspector(
    page: &Page<'_>,
    project: &Project,
    workspace: &DraftWorkspace,
    branch: &str,
) -> String {
    let id = project.id;
    let query = draft_action_query(page);
    let mut out = format!(
        r#"<aside class="inspector" aria-label="Project details"><section class="inspector-card draft-inspector">
<details><summary class="inspector-row">{}<span>{}</span>{}{}</summary><p class="inspector-path"><code>{}</code></p>"#,
        symbol("cloud"),
        esc(page.environment_label),
        symbol("folder"),
        symbol("chevron"),
        esc(&project.path),
    );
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
    if page.can_operate {
        if workspace.editors.is_empty() {
            write!(out, r#"<div class="inspector-row inspector-unavailable" title="No supported editor is installed on this environment">{}<span>Open in editor</span>{}</div>"#,
                symbol("external"), symbol("chevron")).unwrap();
        } else {
            write!(
                out,
                r#"<details><summary class="inspector-row">{}<span>Open in editor</span>{}</summary>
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
            out.push_str(r#"</select></label><button class="btn" type="submit">Open</button></form></details>"#);
        }
        for script in &workspace.scripts {
            write!(out, r#"<details><summary class="inspector-row">{}<span>{}</span>{}</summary>
<div class="draft-inspector-form"><code>{}</code><form method="post" action="/project/{id}/scripts/{}/delete{query}">
<button class="btn" type="submit">Remove script</button></form></div></details>"#,
                symbol("terminal"), esc(&script.name), symbol("chevron"), esc(&script.command), script.id).unwrap();
        }
        write!(
            out,
            r#"<details><summary class="inspector-row">{}<span>Add project script</span></summary>
<form method="post" action="/project/{id}/scripts{query}" class="draft-inspector-form">
<label>Name <input name="name" required maxlength="96"></label>
<label>Command <textarea name="command" required maxlength="4096" rows="2"></textarea></label>
<button class="btn" type="submit">Add script</button></form></details>"#,
            symbol("plus")
        )
        .unwrap();
    }
    out.push_str(r#"<div class="inspector-footer">"#);
    if page.can_operate {
        branch_picker(&mut out, id, workspace, branch, true, &query);
    } else {
        write!(
            out,
            r#"<div class="inspector-row">{}<span>{}</span></div>"#,
            symbol("git"),
            esc(branch)
        )
        .unwrap();
    }
    if let Some(status) = &workspace.status {
        if page.can_operate && !status.has_primary_remote && status.ref_name.is_some() {
            write!(out, r#"<details><summary class="inspector-row">{}<span>Publish repository</span>{}</summary>
<form method="post" action="/project/{id}/publish{query}" class="draft-inspector-form">
<label>GitHub repository <input name="name" placeholder="owner/repository" required maxlength="200"></label>
<label>Visibility <select name="visibility"><option value="private">Private</option><option value="public">Public</option></select></label>
<button class="btn" type="submit">Publish and push</button></form></details>"#,
                symbol("upload"), symbol("chevron")).unwrap();
        }
        let change_state = if status.files.is_empty() {
            "Clean"
        } else {
            "Uncommitted"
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
            r#"{}<span class="inspector-changes-label">Changes <small>{change_state}</small></span>{counts}"#,
            symbol("changes")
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
    out.push_str("</div></section></aside>");
    out
}

fn draft_view(page: &Page<'_>) -> String {
    let project = page.draft_project;
    let workspace = page.draft_workspace;
    let branch = workspace
        .and_then(|workspace| workspace.status.as_ref()?.ref_name.as_deref())
        .unwrap_or("Select ref");
    let auto_inspector = if page.inspector_explicit {
        ""
    } else {
        " draft-inspector-auto"
    };
    let mut out = format!(
        r#"<article class="selected-thread draft-thread{auto_inspector}">{}<div class="thread-grid"><div class="conversation draft-view"><div class="draft-stack">"#,
        thread_header(page, project, "New thread")
    );
    out.push_str("<h2>What should we build");
    if let Some(project) = project {
        write!(
            out,
            r#"<span class="draft-desktop-project"> in <strong>{}</strong></span>"#,
            esc(&project.name)
        )
        .unwrap();
    }
    out.push_str("?</h2>");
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
            r#"<a class="draft-scratch-link" href="{}">or start without a project</a>"#,
            esc(&url)
        )
        .unwrap();
    } else if page.scratch && !page.projects.is_empty() {
        let url = draft_context_url(page, None, false);
        write!(
            out,
            r#"<a class="draft-scratch-link" href="{}">Choose a project</a>"#,
            esc(&url)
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
        let providers = provider_options(page.providers, provider.map(|provider| provider.id));
        let model = last_thread
            .and_then(|thread| thread.model.as_deref())
            .unwrap_or_default();
        let provider_label = provider.map_or("Select a provider", |provider| provider.label);
        let avatar = provider.map_or_else(
            || symbol("provider"),
            |provider| provider_avatar(provider.id, provider.label),
        );
        let supports_full_access =
            provider.is_some_and(|provider| crate::provider::supports_full_access(provider.id));
        let (mode, permissions) = match page.default_runtime_mode.unwrap_or("full-access") {
            "full-access" if supports_full_access => ("full-access", "Full access"),
            "auto-accept-edits" => ("auto-accept-edits", "Workspace write"),
            _ => ("approval-required", "Read only"),
        };
        write!(out,
            r#"<form class="composer-form" id="draft-composer" action="/thread/draft" method="post" enctype="multipart/form-data">
{target}{draft_field}
<label class="visually-hidden" for="draft-prompt">Prompt</label>
<textarea id="draft-prompt" name="prompt" rows="2" placeholder="Ask anything. @ files, $ skills, / commands"></textarea>
<div class="composer-toolbar">{}<span class="spacer"></span>
<details class="model-picker"><summary>{avatar} <span data-model-label>{}</span></summary>
<div class="picker-fields"><label>Provider <select name="provider" required>{providers}</select></label>
<label>Model <input name="model" value="{}" placeholder="Provider default"></label></div></details>
<button class="btn btn-primary send-button" type="submit" aria-label="Send prompt" title="Send prompt">{}</button></div>
</form>
<div class="composer-context">"#,
            attachment_input("draft-attachments", ""),
            esc(if model.is_empty() { provider_label } else { model }),
            esc(model),
            symbol("send"),
        ).unwrap();
        if let (Some(project), Some(workspace)) = (project, workspace) {
            write!(out, r#"<details class="checkout-picker"><summary>{} <span data-checkout-label>Current checkout</span></summary>
<div class="draft-popover"><label>New worktree branch <input name="branch" form="draft-composer" autocomplete="off"></label></div></details><span class="context-dot">·</span>"#,
                symbol("folder")).unwrap();
            branch_picker(
                &mut out,
                project.id,
                workspace,
                branch,
                false,
                &draft_action_query(page),
            );
        } else {
            write!(out, "<span>{} No project</span>", symbol("folder")).unwrap();
        }
        let mode_options = [
            ("approval-required", "Read only"),
            ("auto-accept-edits", "Workspace write"),
            ("full-access", "Full access"),
        ];
        write!(out, r#"<span class="context-dot">·</span><details class="permission-picker"><summary>{}<span data-permission-label>{permissions}</span></summary>
<div class="draft-popover"><label>Permissions <select name="runtime_mode" form="draft-composer">"#, symbol("lock")).unwrap();
        for (value, text) in mode_options {
            let selected = if value == mode { " selected" } else { "" };
            let disabled = if value == "full-access" && !supports_full_access {
                " disabled"
            } else {
                ""
            };
            write!(
                out,
                r#"<option value="{value}"{selected}{disabled}>{text}</option>"#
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
    let mut out = head_html("T3 Code", None).replacen(
        "<html lang=\"en\">",
        &format!(
            "<html lang=\"en\" data-appearance-mode=\"{}\">",
            esc(page.appearance)
        ),
        1,
    );
    if (page.selected.is_none() && page.can_operate) || page.sent_draft.is_some() {
        out = out.replacen(
            "</head>",
            r#"<script src="/workbench-composer.js" defer></script></head>"#,
            1,
        );
    }
    let sent_draft = page.sent_draft.map_or_else(String::new, |id| {
        format!(r#" data-sent-draft="{}""#, esc(id))
    });
    write!(out, r##"<body class="workspace-app"{sent_draft}><a class="skip-link" href="#main-content">Skip to main content</a>
<input id="sidebar-closed" class="visually-hidden" type="checkbox" aria-label="Hide sidebar">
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
    } else {
        out.push_str(&draft_view(&page));
    }
    out.push_str("</main></div></body></html>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    static EMPTY_IDS: std::sync::LazyLock<HashSet<i64>> = std::sync::LazyLock::new(HashSet::new);

    #[test]
    fn assistant_markdown_filters_active_content() {
        let content = markdown(concat!(
            "A **heading** with [a safe link](https://example.com).\n\n",
            "[unsafe link](javascript:alert%281%29) ![tracking](https://example.com/t.gif)\n\n",
            "<script>alert(1)</script>"
        ));
        assert!(content.contains("<strong>heading</strong>"));
        assert!(content.contains("href=\"https://example.com\""));
        assert!(content.contains("&lt;script&gt;"));
        assert!(!content.contains("href=\"javascript:"));
        assert!(!content.contains("<img"));
    }

    fn project() -> Project {
        Project {
            id: 1,
            name: "Demo \"<script>\"".to_string(),
            path: "/tmp/demo & co".to_string(),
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
            session_id: None,
        }
    }

    fn message() -> Message {
        Message {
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
            timestamp_format: "locale",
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
        assert!(html.contains("2023-11-14 22:13:20 UTC"));
        assert!(html.contains("datetime=\"2023-11-14T22:13:20Z\""));
        assert!(html.contains("<title>T3 Code</title>"));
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

        let live = transcript(&running, &messages, &[], false, "system", "24-hour");
        assert!(live.contains("http-equiv=\"refresh\" content=\"3; url=/transcript/7\""));
        assert!(live.contains("&lt;script&gt;"));

        let settled = transcript(&idle, &messages, &[], false, "system", "24-hour");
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
