//! Server-rendered Workbench UI.
//!
//! All HTML is generated in Rust and escaped before interpolation. The only
//! stylesheet is [`CSS`], served by the parent server at `/workbench.css`.
//! While a run is active the transcript is shown in a same-origin iframe
//! pointing at `/transcript/{id}`, whose document meta-refreshes itself;
//! the composer is outside that frame, so a typed draft is never replaced
//! by a refresh.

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
    pub notice: Option<&'a str>,
    pub signed_in: bool,
    pub can_operate: bool,
    pub can_manage_access: bool,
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

fn project_options(projects: &[Project]) -> String {
    let mut out = String::new();
    if projects.is_empty() {
        out.push_str("<option value=\"\" disabled selected>No projects — add one first</option>");
    }
    for p in projects {
        let name = if p.name.trim().is_empty() {
            "Untitled project"
        } else {
            p.name.as_str()
        };
        out.push_str(&format!(
            "<option value=\"{}\">{}</option>",
            p.id,
            esc(name)
        ));
    }
    out
}

/// Format a Unix timestamp (seconds) as `YYYY-MM-DD HH:MM:SS UTC` without
/// external crates (civil-from-days algorithm).
pub(crate) fn format_timestamp(ts: i64) -> String {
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
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn message_html(message: &Message) -> String {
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
        let ts = format_timestamp(message.created_at);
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

fn messages_html(messages: &[Message]) -> String {
    if messages.is_empty() {
        return "<p class=\"empty-note\">No messages yet.</p>".to_string();
    }
    let mut out = String::from("<ol class=\"messages\">\n");
    for message in messages {
        out.push_str(&message_html(message));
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
pub fn transcript(thread: &Thread, messages: &[Message], approvals: &[ApprovalRequest]) -> String {
    let active = is_active(thread);
    let title = display_title(thread);
    let mut out = String::with_capacity(4096);
    out.push_str(&head_html(
        &format!("Transcript: {} — Workbench", esc(title)),
        active.then_some(thread.id),
    ));
    out.push_str("<body class=\"transcript-page\">\n");
    out.push_str("<header class=\"transcript-page-head\">\n");
    out.push_str("<p class=\"eyebrow\">Workbench transcript</p>\n");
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
        out.push_str("<p class=\"form-hint\" role=\"status\">Live — updating automatically.</p>\n");
    }
    out.push_str(&format!(
        "<p><a href=\"/?thread={}\">Open in Workbench</a></p>\n",
        thread.id
    ));
    out.push_str("</header>\n");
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
    out.push_str(&messages_html(messages));
    out.push_str("\n</section>\n</body>\n</html>\n");
    out
}

fn thread_list_html(page: &Page<'_>) -> String {
    if page.threads.is_empty() {
        return "<p class=\"empty-note\">No threads to show. \
                Create one with the form below.</p>"
            .to_string();
    }
    let mut out = String::new();
    for thread in page.threads {
        let is_selected = page.selected.is_some_and(|s| s.id == thread.id);
        let model = thread
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let mut badges = String::new();
        if thread.writable {
            badges.push_str("<span class=\"badge\">Writable</span>");
        }
        if thread.archived {
            badges.push_str("<span class=\"badge\">Archived</span>");
        }
        out.push_str(&format!(
            "<li><a class=\"thread-item{}\" href=\"/?thread={}\"{}>\
             <span class=\"thread-item-title\">{title}</span>\
             <span class=\"thread-meta\">{project}</span>\
             <span class=\"thread-meta\">{provider}{model}</span>\
             <span class=\"thread-meta-row\">\
             <span class=\"pill\" data-status=\"{status_token}\">{status}</span>{badges}\
             </span>\
             </a></li>\n",
            if is_selected { " is-selected" } else { "" },
            thread.id,
            if is_selected {
                " aria-current=\"page\""
            } else {
                ""
            },
            title = esc(display_title(thread)),
            project = esc(&project_label(page.projects, thread.project_id)),
            provider = esc(&thread.provider),
            model = model.map_or(String::new(), |m| format!(" · {}", esc(m))),
            status_token = esc(&token(&thread.status)),
            status = esc(display_status(&thread.status)),
        ));
    }
    out
}

fn selected_thread_html(page: &Page<'_>, thread: &Thread) -> String {
    let active = is_active(thread);
    let title = display_title(thread);
    let model = thread
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let mut out = String::with_capacity(8192);

    out.push_str("<article class=\"selected-thread\">\n");
    out.push_str("<header class=\"thread-head\">\n");
    out.push_str(&format!(
        "<p class=\"eyebrow\">Thread #{} \
         <span class=\"pill\" data-status=\"{}\">{}</span></p>\n",
        thread.id,
        esc(&token(&thread.status)),
        esc(display_status(&thread.status))
    ));
    out.push_str(&format!("<h1>{}</h1>\n", esc(title)));
    out.push_str("<dl class=\"meta-line\" aria-label=\"Thread details\">\n");
    out.push_str(&format!(
        "<div><dt>Project</dt> <dd>{}</dd></div>\n",
        esc(&project_label(page.projects, thread.project_id))
    ));
    out.push_str(&format!(
        "<div><dt>Working directory</dt> <dd><code>{}</code></dd></div>\n",
        esc(&thread.cwd)
    ));
    out.push_str(&format!(
        "<div><dt>Provider</dt> <dd>{}{}</dd></div>\n",
        esc(&thread.provider),
        model.map_or(" (default model)".to_string(), |m| format!(" ({})", esc(m)))
    ));
    out.push_str(&format!(
        "<div><dt>Access</dt> <dd>{}{}</dd></div>\n",
        if thread.writable {
            "<span class=\"badge\">Writable</span>"
        } else {
            "<span class=\"badge\">Read-only</span>"
        },
        if thread.archived {
            " <span class=\"badge\">Archived</span>"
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
        out.push_str("<details class=\"settings-details\">\n");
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
    out.push_str("</header>\n"); // closes .thread-head (settings inside header is valid)

    out.push_str("<div class=\"main-stack\">\n");

    // Transcript: live iframe while active, inline messages otherwise.
    out.push_str("<section class=\"panel\" aria-labelledby=\"transcript-heading\">\n");
    out.push_str("<div class=\"transcript-head\">\n");
    out.push_str("<h2 id=\"transcript-heading\">Transcript</h2>\n");
    if active {
        out.push_str("<span class=\"live-badge\" role=\"status\">Live · updating</span>\n");
    }
    out.push_str("<span class=\"spacer\"></span>\n");
    out.push_str(&format!(
        "<a href=\"/transcript/{}\">Open transcript</a>\n",
        thread.id
    ));
    out.push_str("</div>\n");
    if active {
        out.push_str(&format!(
            "<iframe class=\"transcript-frame\" src=\"/transcript/{}\" \
             title=\"Live transcript for {}\"></iframe>\n",
            thread.id,
            esc(title)
        ));
    } else {
        out.push_str("<div class=\"transcript-scroll\">\n");
        out.push_str(&messages_html(page.messages));
        out.push_str("\n</div>\n");
    }
    out.push_str("</section>\n");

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
        // Composer
        out.push_str("<section class=\"panel\" aria-labelledby=\"composer-heading\">\n");
        out.push_str("<h2 class=\"panel-title\" id=\"composer-heading\">Composer</h2>\n");
        if thread.archived {
            out.push_str(
                "<p class=\"empty-note\">This thread is archived. \
             Restore it to send new prompts.</p>\n",
            );
        }
        out.push_str(&format!(
            "<form class=\"composer-form\" method=\"post\" action=\"/thread/{}/send\">\n",
            thread.id
        ));
        let disabled = if thread.archived { " disabled" } else { "" };
        out.push_str(&format!(
            "<div class=\"field\"><label for=\"prompt\">Prompt</label>\
         <textarea id=\"prompt\" name=\"prompt\" rows=\"4\" required \
         placeholder=\"Message the agent…\" \
         aria-describedby=\"composer-hint\"{disabled}></textarea></div>\n"
        ));
        out.push_str(&format!(
            "<p class=\"form-hint\" id=\"composer-hint\">Sent to {}.</p>\n",
            esc(&thread.provider)
        ));
        let action = if active {
            "Queue prompt"
        } else {
            "Send prompt"
        };
        out.push_str(&format!(
        "<div><button class=\"btn btn-primary\" type=\"submit\"{disabled}>{action}</button></div>\n"
    ));
        out.push_str("</form>\n</section>\n");

        if !page.queue.is_empty() {
            use std::fmt::Write;
            let id = thread.id;
            out.push_str("<section class=\"panel workspace-output\"><h2>Queued prompts</h2><ol>");
            for item in page.queue {
                let prompt = esc(&item.prompt);
                let prompt_id = item.id;
                write!(
                    out,
                    r#"<li><pre>{prompt}</pre>
<form method="post" action="/thread/{id}/queue/{prompt_id}/remove">
<button class="btn" type="submit">Remove prompt</button></form></li>"#
                )
                .unwrap();
            }
            out.push_str("</ol>");
            if !thread.archived {
                write!(
                    out,
                    r#"<form method="post" action="/thread/{id}/queue/start">
            <button class="btn" type="submit">Run next queued prompt</button></form>"#
                )
                .unwrap();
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

    out.push_str("</div>\n</article>\n");
    out
}

/// Render the full Workbench page.
pub fn render(page: Page<'_>) -> String {
    let mut out = String::with_capacity(16_384);
    out.push_str(&head_html("Workbench", None));
    out.push_str("<body>\n");
    out.push_str("<a class=\"skip-link\" href=\"#main-content\">Skip to main content</a>\n");

    out.push_str("<header class=\"topbar\">\n");
    out.push_str(
        "<a class=\"brand\" href=\"/\" aria-label=\"Workbench home\">\
         <span class=\"brand-mark\" aria-hidden=\"true\">W</span>\
         <span class=\"brand-text\"><strong>Workbench</strong>\
         <small>Rust coding workspace</small></span></a>\n",
    );
    out.push_str(
        "<nav class=\"topnav\" aria-label=\"Workbench views\">\
         <a href=\"/\">Open threads</a>\
         <a href=\"/?archived=true\">Archived</a>\
         <a href=\"/search\">Search</a>\
         </nav>\n",
    );
    if page.can_operate {
        out.push_str("<a class=\"action-link\" href=\"/issues\">Issue trackers</a>");
        out.push_str("<a class=\"action-link\" href=\"#new-thread\">New thread</a>");
    }
    if page.can_manage_access {
        out.push_str("<a class=\"action-link\" href=\"/access\">Device access</a>");
    }
    if page.signed_in {
        out.push_str(
            r#"<form method="post" action="/logout">
<button class="btn" type="submit">Sign out</button></form>"#,
        );
    }
    out.push_str("</header>\n");

    if let Some(notice) = page.notice.filter(|n| !n.trim().is_empty()) {
        out.push_str("<div class=\"notice-wrap\"><p class=\"notice\" role=\"status\">");
        out.push_str(&esc(notice));
        out.push_str("</p></div>\n");
    }

    out.push_str("<div class=\"layout\">\n");

    // Sidebar: projects, threads, creation forms.
    out.push_str("<aside class=\"sidebar\" aria-label=\"Projects and threads\">\n");

    out.push_str("<section class=\"panel\" aria-labelledby=\"projects-heading\">\n");
    out.push_str(&format!(
        "<h2 class=\"panel-title\" id=\"projects-heading\">Projects \
         <span class=\"count\">{}</span></h2>\n",
        page.projects.len()
    ));
    if page.projects.is_empty() {
        out.push_str("<p class=\"empty-note\">No projects yet.</p>\n");
    } else {
        out.push_str("<ul class=\"project-list\">\n");
        for project in page.projects {
            let name = if project.name.trim().is_empty() {
                "Untitled project"
            } else {
                project.name.as_str()
            };
            out.push_str(&format!(
                "<li class=\"project-item\">\
                 <span class=\"project-name\">{}</span>\
                 <span class=\"project-path\">{}</span></li>\n",
                esc(name),
                esc(&project.path)
            ));
        }
        out.push_str("</ul>\n");
    }
    if page.can_operate {
        out.push_str(
            "<form class=\"stacked-form\" method=\"post\" action=\"/project\">\n\
         <div class=\"field\"><label for=\"project-path\">Project path</label>\
         <input type=\"text\" id=\"project-path\" name=\"path\" required \
         placeholder=\"/path/to/project\" autocomplete=\"off\"></div>\n\
         <div class=\"field\"><label for=\"project-name\">Name (optional)</label>\
         <input type=\"text\" id=\"project-name\" name=\"name\" \
         placeholder=\"Display name\" autocomplete=\"off\"></div>\n\
         <button class=\"btn\" type=\"submit\">Add project</button>\n\
         </form>\n",
        );
    }
    out.push_str("</section>\n");

    out.push_str("<section class=\"panel\" aria-labelledby=\"threads-heading\">\n");
    out.push_str(&format!(
        "<h2 class=\"panel-title\" id=\"threads-heading\">Threads \
         <span class=\"count\">{}</span></h2>\n",
        page.threads.len()
    ));
    if page.threads.is_empty() {
        out.push_str(&thread_list_html(&page));
    } else {
        out.push_str("<ul class=\"thread-list\">\n");
        out.push_str(&thread_list_html(&page));
        out.push_str("</ul>\n");
    }
    out.push_str("</section>\n");

    if page.can_operate {
        out.push_str(
            "<section class=\"panel\" id=\"new-thread\" aria-labelledby=\"new-thread-heading\">\n",
        );
        out.push_str("<h2 class=\"panel-title\" id=\"new-thread-heading\">New thread</h2>\n");
        out.push_str("<form class=\"stacked-form\" method=\"post\" action=\"/thread\">\n");
        out.push_str(&format!(
            "<div class=\"field\"><label for=\"thread-project\">Project</label>\
         <select id=\"thread-project\" name=\"project_id\" required>{}</select></div>\n",
            project_options(page.projects)
        ));
        out.push_str(
            "<div class=\"field\"><label for=\"thread-title\">Title</label>\
         <input type=\"text\" id=\"thread-title\" name=\"title\" required \
         placeholder=\"Thread title\" autocomplete=\"off\"></div>\n",
        );
        out.push_str(&format!(
            "<div class=\"field\"><label for=\"thread-provider\">Provider</label>\
         <select id=\"thread-provider\" name=\"provider\" required>{}</select></div>\n",
            provider_options(page.providers, None)
        ));
        out.push_str(
            "<div class=\"field\"><label for=\"thread-model\">Model (optional)</label>\
         <input type=\"text\" id=\"thread-model\" name=\"model\" \
         placeholder=\"Provider default\" autocomplete=\"off\"></div>\n",
        );
        out.push_str(
            "<label class=\"checkbox-row\" for=\"thread-writable\">\
         <input type=\"checkbox\" id=\"thread-writable\" name=\"writable\" \
         value=\"true\"> Writable workspace</label>\n",
        );
        out.push_str(
            "<div class=\"field\"><label for=\"thread-branch\">Branch (optional)</label>\
         <input type=\"text\" id=\"thread-branch\" name=\"branch\" \
         placeholder=\"New worktree branch\" autocomplete=\"off\"></div>\n\
         <p class=\"form-hint\">Leave branch blank to work in the project directory.</p>\n",
        );
        out.push_str("<button class=\"btn btn-primary\" type=\"submit\">Create thread</button>\n");
        out.push_str("</form>\n</section>\n");
    }

    out.push_str("</aside>\n");

    // Main column.
    out.push_str("<main class=\"main\" id=\"main-content\">\n");
    match page.selected {
        Some(thread) => out.push_str(&selected_thread_html(&page, thread)),
        None => {
            out.push_str(
                "<section class=\"panel empty-state\">\
                 <p class=\"eyebrow\">Workbench</p>\
                 <h1>Select a thread</h1>\
                 <p>Choose a thread from the sidebar to read its transcript \
                and send prompts, or create a new thread to get started.</p>\
                 </section>\n",
            );
        }
    }
    out.push_str("</main>\n");
    out.push_str("</div>\n");

    out.push_str(
        "<footer class=\"footer\"><p>Workbench — an unofficial, \
         from-scratch Rust rebuild interface. Server-rendered HTML.</p></footer>\n",
    );
    out.push_str("</body>\n</html>\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
            notice: Some("Saved <ok>"),
            signed_in: false,
            can_operate: true,
            can_manage_access: false,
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
        assert!(html.contains("href=\"/?archived=true\""));
        assert!(html.contains("href=\"/thread/7/git\""));
        assert!(html.contains("href=\"/thread/7/files\""));
        assert!(html.contains("href=\"/thread/7/terminal\""));
        assert!(html.contains("2023-11-14 22:13:20 UTC"));
        assert!(html.contains("datetime=\"2023-11-14T22:13:20Z\""));
        assert!(html.contains("<title>Workbench</title>"));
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
            "action=\"/thread\"",
            "name=\"project_id\"",
            "name=\"title\"",
            "name=\"provider\"",
            "name=\"model\"",
            "name=\"writable\"",
            "name=\"branch\"",
            "action=\"/thread/7/send\"",
            "name=\"prompt\"",
            "action=\"/thread/7/archive\"",
            "action=\"/thread/7/settings\"",
            "for=\"prompt\"",
            "for=\"thread-project\"",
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
        assert!(html.contains("<iframe class=\"transcript-frame\" src=\"/transcript/7\""));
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

        let live = transcript(&running, &messages, &[]);
        assert!(live.contains("http-equiv=\"refresh\" content=\"3; url=/transcript/7\""));
        assert!(live.contains("&lt;script&gt;"));

        let settled = transcript(&idle, &messages, &[]);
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
