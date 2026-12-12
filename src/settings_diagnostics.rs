use std::fmt::Write;

use axum::{
    Extension, Form,
    extract::{Query, Request, State},
    http::HeaderMap,
    response::{Html, IntoResponse, Response},
};

use crate::{
    auth::{self, Principal},
    diagnostics::{self, ProcessDiagnostics, ProcessSignal, SignalInput},
    server::{ApiError, App},
    settings_ui::{locale_for_request, render_shell, theme_from_headers, tr},
    web::{esc, symbol},
    ws,
};

pub(crate) async fn maintenance_page(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    req: Request,
) -> Result<Html<String>, ApiError> {
    let (used, free, _) = app.store.database_storage()?;
    let locale = locale_for_request(&app, req.headers());
    let operate = principal.operates();
    let settings = ws::merged_server_settings(&app).unwrap_or(serde_json::Value::Null);
    let cleanup = settings.get("storageCleanup").cloned().unwrap_or(serde_json::json!({}));
    let days_value = |key: &str| {
        cleanup
            .get(key)
            .and_then(serde_json::Value::as_i64)
            .map(|days| days.to_string())
            .unwrap_or_default()
    };
    let keep_when = cleanup
        .get("worktreeKeepWhen")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("uncommitted-changes")
        .to_string();
    let keep_options = ["uncommitted-changes", "tracked-changes", "any-local-files"]
        .iter()
        .map(|value| {
            let selected = if *value == keep_when { " selected" } else { "" };
            format!("<option value=\"{value}\"{selected}>{value}</option>")
        })
        .collect::<String>();
    let retention_form = if operate {
        format!(
            "<form class=\"inline-form\" method=\"post\" action=\"/settings/maintenance/retention\">\
             <label>Remove worktrees after (days) <input name=\"worktree_after_days\" type=\"number\" min=\"0\" value=\"{}\" placeholder=\"off\"></label> \
             <label>Keep when <select name=\"worktree_keep_when\">{keep_options}</select></label> \
             <label>Settled worktrees after (days) <input name=\"worktree_settled_after_days\" type=\"number\" min=\"0\" value=\"{}\" placeholder=\"off\"></label> \
             <label>Browser artifacts after (days) <input name=\"browser_artifacts_after_days\" type=\"number\" min=\"0\" value=\"{}\" placeholder=\"off\"></label> \
             <label>Logs after (days) <input name=\"logs_after_days\" type=\"number\" min=\"0\" value=\"{}\" placeholder=\"off\"></label> \
             <button class=\"btn\" type=\"submit\">Save retention</button></form>",
            days_value("worktreeAfterDays"),
            days_value("worktreeSettledAfterDays"),
            days_value("browserArtifactsAfterDays"),
            days_value("logsAfterDays"),
        )
    } else {
        String::new()
    };
    let report_html = match ws::stored_cleanup_report(&app) {
        Some(report) => {
            let counts = &report["counts"];
            let mut entries_html = String::new();
            if let Some(entries) = report["entries"].as_array() {
                for entry in entries.iter().take(20) {
                    let _ = write!(
                        entries_html,
                        "<div><dt>{}</dt><dd>{} · {} · {}</dd></div>",
                        esc(entry["outcome"].as_str().unwrap_or_default()),
                        esc(entry["path"].as_str().unwrap_or_default()),
                        esc(entry["reason"].as_str().unwrap_or_default()),
                        bytes(entry["bytes"].as_u64().unwrap_or(0) as f64),
                    );
                }
            }
            format!(
                "<p class=\"diagnostic-notice\">Last cleanup ({}) · removed {} · kept {} · failed {} · freed {}</p><dl>{entries_html}</dl>",
                esc(report["trigger"].as_str().unwrap_or("manual")),
                counts["removed"].as_u64().unwrap_or(0),
                counts["kept"].as_u64().unwrap_or(0),
                counts["failed"].as_u64().unwrap_or(0),
                bytes(report["bytesFreed"].as_u64().unwrap_or(0) as f64),
            )
        }
        None => "<p class=\"diagnostic-notice\">No cleanup has run yet.</p>".to_string(),
    };
    let actions = if operate {
        "<form class=\"inline-form\" method=\"post\" action=\"/settings/maintenance/cleanup\">\
         <button class=\"btn\" type=\"submit\">Run cleanup now</button></form> \
         <form class=\"inline-form\" method=\"post\" action=\"/settings/maintenance/reclaim\">\
         <button class=\"btn\" type=\"submit\">Reclaim database space</button></form>"
    } else {
        ""
    };
    let mut content = String::new();
    section(
        &mut content,
        "Database storage",
        "drive",
        None,
        None,
        &format!(
            r#"<div class="diagnostic-grid">{}</div><p class="diagnostic-notice">{actions}</p>"#,
            [
                metric("Database size", &bytes(used.max(0) as f64), "drive"),
                metric("Reusable space", &bytes(free.max(0) as f64), "archive"),
            ]
            .concat()
        ),
    );
    section(
        &mut content,
        "Worktree retention",
        "archive",
        None,
        None,
        &format!("{retention_form}{report_html}"),
    );
    section(
        &mut content,
        "Diagnostics",
        "pulse",
        None,
        None,
        r#"<div class="settings-row"><div><h3 class="settings-row-title">Resource monitor</h3>
<p class="settings-row-description">Inspect live processes, host resources, and traces.</p></div>
<a class="btn" href="/settings/diagnostics">Open diagnostics</a></div>"#,
    );
    Ok(Html(render_shell(
        &app,
        theme_from_headers(req.headers()),
        locale,
        "/settings/maintenance",
        "settings_maintenance",
        &content,
    )))
}

#[derive(serde::Deserialize)]
pub(crate) struct RetentionForm {
    pub worktree_after_days: Option<String>,
    pub worktree_keep_when: Option<String>,
    pub worktree_settled_after_days: Option<String>,
    pub browser_artifacts_after_days: Option<String>,
    pub logs_after_days: Option<String>,
}

fn parse_retention_days(value: &Option<String>) -> Result<Option<i64>, String> {
    match value.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => {
            let days: i64 = text
                .parse()
                .map_err(|_| "retention days must be whole numbers".to_string())?;
            if days < 0 {
                return Err("retention days must not be negative".to_string());
            }
            Ok(Some(days))
        }
    }
}

pub(crate) async fn maintenance_retention_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<RetentionForm>,
) -> Response {
    if !principal.operates() {
        return (axum::http::StatusCode::FORBIDDEN, "Operator access required").into_response();
    }
    let keep_when = form
        .worktree_keep_when
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("uncommitted-changes");
    if !matches!(
        keep_when,
        "uncommitted-changes" | "tracked-changes" | "any-local-files"
    ) {
        return (axum::http::StatusCode::BAD_REQUEST, "invalid keep-when mode").into_response();
    }
    let mut cleanup = serde_json::Map::new();
    for (key, value) in [
        ("worktreeAfterDays", &form.worktree_after_days),
        ("worktreeSettledAfterDays", &form.worktree_settled_after_days),
        ("browserArtifactsAfterDays", &form.browser_artifacts_after_days),
        ("logsAfterDays", &form.logs_after_days),
    ] {
        match parse_retention_days(value) {
            Ok(Some(days)) => {
                cleanup.insert(key.to_string(), serde_json::Value::Number(days.into()));
            }
            Ok(None) => {
                cleanup.insert(key.to_string(), serde_json::Value::Null);
            }
            Err(error) => {
                return (axum::http::StatusCode::BAD_REQUEST, error).into_response();
            }
        }
    }
    cleanup.insert(
        "worktreeKeepWhen".to_string(),
        serde_json::Value::String(keep_when.to_string()),
    );
    cleanup.insert("worktreeOnMerge".to_string(), serde_json::Value::Bool(false));
    cleanup.insert("worktreeOnDelete".to_string(), serde_json::Value::Bool(false));
    cleanup.insert("worktreeUnchanged".to_string(), serde_json::Value::Bool(false));
    let mut patch = serde_json::Map::new();
    patch.insert(
        "storageCleanup".to_string(),
        serde_json::Value::Object(cleanup),
    );
    match app.store.patch_server_settings(&patch) {
        Ok(()) => axum::response::Redirect::to("/settings/maintenance").into_response(),
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Could not save retention: {error:#}"),
        )
            .into_response(),
    }
}

pub(crate) async fn maintenance_cleanup_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if !principal.operates() {
        return (axum::http::StatusCode::FORBIDDEN, "Operator access required").into_response();
    }
    match ws::run_storage_cleanup(&app).await {
        Ok(_) => axum::response::Redirect::to("/settings/maintenance").into_response(),
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Cleanup failed: {error}"),
        )
            .into_response(),
    }
}

pub(crate) async fn maintenance_reclaim_form(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if !principal.operates() {
        return (axum::http::StatusCode::FORBIDDEN, "Operator access required").into_response();
    }
    match app.store.reclaim_database_space() {
        Ok(()) => axum::response::Redirect::to("/settings/maintenance").into_response(),
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            format!("Reclaim failed: {error:#}"),
        )
            .into_response(),
    }
}

pub(crate) async fn diagnostics_page(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_diagnostics(principal)?;
    Ok(render_diagnostics(&app, &headers, None).await)
}

pub(crate) async fn confirm_signal(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(input): Query<SignalInput>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    require_diagnostics(principal)?;
    if !matches!(input.signal, ProcessSignal::Kill) || input.pid == 0 {
        return Err(ApiError::bad("Invalid process signal"));
    }
    let content = format!(
        r#"<section class="settings-group"><div class="settings-row"><div>
<h2 class="settings-row-title">Send SIGKILL to process {}?</h2>
<p class="settings-row-description">The process cannot handle this signal.</p></div>
<form class="diagnostic-signal-actions" method="post" action="/settings/diagnostics/signal#processes">
{}
<a class="btn" href="/settings/diagnostics#processes">{}</a>
<button class="btn diagnostic-kill" name="signal" value="SIGKILL">Send SIGKILL</button>
</form></div></section>"#,
        input.pid,
        process_identity_fields(input.pid, input.start_time_ms),
        esc(&tr(locale_for_request(&app, &headers), "cancel")),
    );
    Ok(Html(render_shell(
        &app,
        theme_from_headers(&headers),
        locale_for_request(&app, &headers),
        "/settings/diagnostics",
        "settings_diagnostics",
        &content,
    )))
}

pub(crate) async fn send_signal(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(input): Form<SignalInput>,
) -> Result<Html<String>, ApiError> {
    require_diagnostics(principal)?;
    if input.pid == 0 {
        return Err(ApiError::bad("Process ID must be positive"));
    }
    let pid = input.pid;
    let notice = diagnostics::signal(input)
        .await
        .map_or_else(|error| error, |()| format!("Signal sent to process {pid}."));
    Ok(render_diagnostics(&app, &headers, Some(&notice)).await)
}

fn require_diagnostics(principal: Principal) -> Result<(), ApiError> {
    if principal.administers() {
        Ok(())
    } else {
        Err(ApiError::forbidden("Administrator access required"))
    }
}

async fn render_diagnostics(app: &App, headers: &HeaderMap, notice: Option<&str>) -> Html<String> {
    let theme = theme_from_headers(headers);
    let locale = locale_for_request(app, headers);
    let snapshot = diagnostics::sample().await;
    let processes = &snapshot.processes;
    let host = &snapshot.host;
    let availability = if snapshot.server_rss_bytes.is_some() {
        tr(locale, "available")
    } else {
        tr(locale, "unavailable")
    };
    let status = match &processes.error {
        Some(error) => format!(
            r#"<p class="diagnostic-notice" role="status">{}</p>"#,
            esc(&error.message)
        ),
        None => String::new(),
    };
    let total_cpu = snapshot
        .server_cpu_percent
        .map(|cpu| cpu + processes.total_cpu_percent);
    let total_memory = snapshot
        .server_rss_bytes
        .map(|rss| rss.saturating_add(processes.total_rss_bytes));
    let header = r#"<div class="diagnostic-intro"><div><p>T3 system footprint</p>
<span>Live CPU, resident memory, and disk throughput for the server and its descendant processes.</span></div>
<span class="diagnostic-sampling">On demand</span></div>"#;
    let metrics = [
        metric("Current CPU", &percent(total_cpu), "cpu"),
        metric("Resident memory", &memory(total_memory), "memory"),
        metric(
            "Process count",
            &snapshot
                .server_rss_bytes
                .map_or("—".into(), |_| (processes.process_count + 1).to_string()),
            "pulse",
        ),
        metric(
            "Read throughput",
            &rate(snapshot.read_bytes_per_second),
            "drive",
        ),
        metric(
            "Write throughput",
            &rate(snapshot.write_bytes_per_second),
            "drive",
        ),
        metric("CPU speed limit", "Unknown", "gauge"),
    ]
    .concat();
    let groups = [
        group(
            "Backend + agents",
            &format!(
                "{} processes",
                processes.process_count + usize::from(snapshot.server_rss_bytes.is_some())
            ),
            &[
                ("CPU", percent(total_cpu)),
                ("Memory", memory(total_memory)),
                ("Read", rate(snapshot.read_bytes_per_second)),
                ("Write", rate(snapshot.write_bytes_per_second)),
            ],
        ),
        group("Desktop", "Unavailable", &[]),
        group("Monitor overhead", "In-process sampling", &[]),
    ]
    .concat();

    let mut content = format!(
        r#"<div class="diagnostic-scope"><span>Applying settings for</span> <strong>All projects</strong> <span>across</span> <strong>{}</strong></div>"#,
        esc(&auth::environment_label(&app.store))
    );
    section(
        &mut content,
        "Resource monitor",
        "pulse",
        Some("resource"),
        Some(if processes.error.is_none() {
            "Native healthy"
        } else {
            "Collection incomplete"
        }),
        &format!(
            r#"{header}{status}<div class="diagnostic-grid">{metrics}</div><div class="diagnostic-groups">{groups}</div>"#
        ),
    );
    section(
        &mut content,
        "Host &amp; collection",
        "gauge",
        None,
        None,
        &format!(
            r#"<div class="diagnostic-host">
<div><p class="diagnostic-caption">Host resources</p><dl>{}</dl></div>
<div><p class="diagnostic-caption">Collection health</p><dl>{}</dl></div>
</div>"#,
            details(&[
                (
                    "CPU utilization",
                    percent(host.cpu_utilization.map(|fraction| fraction * 100.0))
                ),
                ("Logical CPUs", host.cpu_count.to_string()),
                (
                    "Available memory",
                    memory((host.total_memory_bytes > 0).then_some(host.available_memory_bytes))
                ),
                (
                    "Total memory",
                    memory((host.total_memory_bytes > 0).then_some(host.total_memory_bytes))
                ),
            ]),
            details(&[
                ("Process collector", availability.into()),
                (
                    "Observed processes",
                    (processes.process_count + usize::from(snapshot.server_rss_bytes.is_some()))
                        .to_string()
                ),
                ("Last sample", processes.read_at.clone()),
            ])
        ),
    );
    section(
        &mut content,
        "Live Processes",
        "terminal",
        Some("processes"),
        None,
        &live_processes(processes, notice),
    );
    section(
        &mut content,
        "Resource History",
        "activity",
        None,
        None,
        &resource_history(app).await,
    );
    let trace = ws::trace_diagnostics_value(app);
    let trace_notice = if trace["recordCount"].as_u64().unwrap_or(0) == 0 {
        r#"<p class="diagnostic-notice">No local spans have been recorded.</p>"#.to_string()
    } else {
        let top: Vec<String> = trace["topSpansByCount"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .take(5)
                    .filter_map(|item| {
                        let name = item["name"].as_str()?;
                        let count = item["count"].as_u64()?;
                        Some(format!("{name} ×{count}"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let failures: Vec<String> = trace["commonFailures"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .take(5)
                    .filter_map(|item| {
                        let name = item["name"].as_str()?;
                        let count = item["count"].as_u64()?;
                        Some(format!("{name} ×{count}"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut note = String::new();
        if !top.is_empty() {
            write!(note, "<p class=\"diagnostic-notice\">Top spans: {}</p>", esc(&top.join(" · "))).unwrap();
        }
        if !failures.is_empty() {
            write!(note, "<p class=\"diagnostic-notice\">Common failures: {}</p>", esc(&failures.join(" · "))).unwrap();
        }
        note
    };
    section(
        &mut content,
        "Trace Diagnostics",
        "details",
        Some("traces"),
        None,
        &format!(
            r#"<div class="diagnostic-grid">{}</div>{trace_notice}"#,
            [
                ("Spans", "recordCount"),
                ("Failures", "failureCount"),
                ("Slow spans", "slowSpanCount"),
                ("Parse errors", "parseErrorCount"),
            ]
            .map(|(label, field)| metric(
                label,
                &trace[field].as_u64().map_or("—".into(), |n| n.to_string()),
                "details"
            ))
            .concat()
        ),
    );
    Html(render_shell(
        app,
        theme,
        locale,
        "/settings/diagnostics",
        "settings_diagnostics",
        &content,
    ))
}

/// Retained-history section from the same ring the
/// `server.getResourceTelemetryHistory` RPC serves: recent aligned
/// buckets plus the top processes by sampled CPU.
async fn resource_history(app: &App) -> String {
    let history = ws::resource_telemetry_history_value(app, &serde_json::json!({})).await;
    let retained = history["retainedSampleCount"].as_u64().unwrap_or(0);
    if retained == 0 {
        return r#"<p class="diagnostic-notice">Sampler warming up — samples are retained for the last hour once collected.</p>"#
            .to_string();
    }
    let mut out = format!(
        r#"<div class="diagnostic-grid">{}</div>"#,
        [
            metric("Retained samples", &retained.to_string(), "activity"),
            metric(
                "Window",
                &format!("{} min", history["windowMs"].as_i64().unwrap_or(0) / 60_000),
                "activity",
            ),
            metric(
                "Bucket",
                &format!("{}s", history["bucketMs"].as_i64().unwrap_or(0) / 1000),
                "activity",
            ),
        ]
        .concat()
    );
    if let Some(buckets) = history["buckets"].as_array() {
        let recent: Vec<&serde_json::Value> = buckets.iter().rev().take(12).collect();
        if !recent.is_empty() {
            out.push_str(r#"<div class="diagnostic-table"><table><thead><tr><th scope="col">Bucket start</th><th scope="col">Avg CPU</th><th scope="col">Peak memory</th><th scope="col">Processes (incl. server)</th></tr></thead><tbody>"#);
            for bucket in recent.iter().rev() {
                let _ = write!(
                    out,
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    esc(bucket["startedAt"].as_str().unwrap_or_default()),
                    percent(bucket["avgCpuPercent"].as_f64()),
                    memory(bucket["maxRssBytes"].as_u64()),
                    bucket["maxProcessCount"].as_u64().unwrap_or(0),
                );
            }
            out.push_str("</tbody></table></div>");
        }
    }
    if let Some(processes) = history["topProcesses"].as_array() {
        if !processes.is_empty() {
            out.push_str(r#"<p class="diagnostic-caption">Top processes</p><dl>"#);
            for process in processes.iter().take(5) {
                let name = process["command"]
                    .as_str()
                    .filter(|text| !text.is_empty())
                    .or_else(|| process["name"].as_str())
                    .unwrap_or_default();
                let category = process["category"].as_str().unwrap_or_default();
                let avg = percent(process["avgCpuPercent"].as_f64());
                let rss = memory(process["currentRssBytes"].as_u64());
                let _ = write!(
                    out,
                    "<div><dt>{}</dt><dd>{} · {} · {}</dd></div>",
                    esc(name),
                    esc(category),
                    avg,
                    rss
                );
            }
            out.push_str("</dl>");
        }
    }
    out
}

fn section(
    out: &mut String,
    title: &str,
    icon: &str,
    refresh: Option<&str>,
    monitor: Option<&str>,
    content: &str,
) {
    out.push_str(r#"<section class="diagnostic-section"><header class="diagnostic-heading">"#);
    write!(out, "<h2>{}{title}</h2>", symbol(icon)).unwrap();
    if let Some(anchor) = refresh {
        if let Some(label) = monitor {
            write!(
                out,
                r#"<span class="diagnostic-source">{}</span>"#,
                esc(label)
            )
            .unwrap();
        }
        write!(out, r#"<form method="get" action="/settings/diagnostics#{anchor}"><button class="icon-control" id="{anchor}" name="refresh" value="{anchor}" aria-label="Refresh {title}" title="Refresh {title}">{}</button></form>"#,
            symbol("refresh")).unwrap();
    }
    write!(
        out,
        r#"</header><div class="settings-group">{content}</div></section>"#
    )
    .unwrap();
}

fn metric(label: &str, value: &str, icon: &str) -> String {
    format!(
        r#"<div class="diagnostic-metric"><p class="diagnostic-caption">{}<span>{label}</span></p><strong title="{}">{}</strong></div>"#,
        symbol(icon),
        esc(value),
        esc(value)
    )
}

fn group(label: &str, count: &str, values: &[(&str, String)]) -> String {
    format!(
        r#"<div class="diagnostic-group"><div><h3 class="diagnostic-caption">{label}</h3><span>{}</span></div><dl>{}</dl></div>"#,
        esc(count),
        details(values)
    )
}

fn details(values: &[(&str, String)]) -> String {
    let mut rows = String::new();
    for (label, value) in values {
        write!(rows, "<div><dt>{label}</dt><dd>{}</dd></div>", esc(value)).unwrap();
    }
    rows
}

fn live_processes(snapshot: &ProcessDiagnostics, notice: Option<&str>) -> String {
    let mut out = format!(
        r#"<div class="diagnostic-grid">{}</div>"#,
        [
            metric(
                "Child processes",
                &snapshot.process_count.to_string(),
                "pulse"
            ),
            metric("CPU", &percent(Some(snapshot.total_cpu_percent)), "cpu"),
            metric("Memory", &memory(Some(snapshot.total_rss_bytes)), "memory"),
            metric("Server PID", &snapshot.server_pid.to_string(), "terminal"),
        ]
        .concat()
    );
    if let Some(notice) = notice {
        write!(out, r#"<p class="diagnostic-notice" role="status">{}</p>"#, esc(notice)).unwrap();
    }
    if snapshot.processes.is_empty() {
        out.push_str(r#"<p class="diagnostic-notice">No live descendant processes found.</p>"#);
        return out;
    }
    out.push_str(r#"<div class="diagnostic-table"><table><thead><tr>
<th scope="col">Name</th><th scope="col">CPU</th><th scope="col">Memory</th><th scope="col">Status</th>
<th scope="col">PID</th><th scope="col">Parent PID</th><th scope="col">Elapsed</th>"#);
    if cfg!(target_os = "linux") {
        out.push_str(r#"<th scope="col">Actions</th>"#);
    }
    out.push_str("</tr></thead><tbody>");
    for row in &snapshot.processes {
        write!(out, r#"<tr><th scope="row">{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td>"#,
            esc(&row.command), percent(Some(row.cpu_percent)), memory(Some(row.rss_bytes)),
            esc(&row.status), row.pid, row.ppid, esc(&row.elapsed)).unwrap();
        if cfg!(target_os = "linux") {
            write!(out, r#"<td><form class="diagnostic-signal-actions" method="post" action="/settings/diagnostics/signal#processes">{}
<button class="btn" title="Send SIGINT" aria-label="Send SIGINT" name="signal" value="SIGINT">INT</button>
<button class="btn diagnostic-kill" title="Send SIGKILL" aria-label="Send SIGKILL" name="signal" value="SIGKILL" formmethod="get">KILL</button></form></td>"#,
                process_identity_fields(row.pid, row.start_time_ms)).unwrap();
        }
        out.push_str("</tr>");
    }
    out.push_str("</tbody></table></div>");
    out
}

fn process_identity_fields(pid: u32, start_time_ms: u64) -> String {
    format!(r#"<input type="hidden" name="pid" value="{pid}"><input type="hidden" name="startTimeMs" value="{start_time_ms}">"#)
}

fn percent(value: Option<f64>) -> String {
    value.map_or("—".into(), |value| format!("{value:.1}%"))
}

fn memory(value: Option<u64>) -> String {
    value.map_or("—".into(), |value| bytes(value as f64))
}

fn rate(value: Option<f64>) -> String {
    value.map_or("—".into(), |value| format!("{}/s", bytes(value)))
}

fn bytes(value: f64) -> String {
    if value.round() < 1_024.0 {
        return format!("{value:.0} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut scaled = value / 1_024.0;
    let mut unit = 0;
    while scaled.round() >= 1_024.0 && unit + 1 < units.len() {
        scaled /= 1_024.0;
        unit += 1;
    }
    let digits = if (scaled * 100.0).round() < 1_000.0 {
        2
    } else if (scaled * 10.0).round() < 1_000.0 {
        1
    } else {
        0
    };
    format!("{scaled:.digits$} {}", units[unit])
}
