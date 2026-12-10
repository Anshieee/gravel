use std::fmt::Write;

use axum::{
    Extension, Form,
    extract::{Query, Request, State},
    http::HeaderMap,
    response::Html,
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
    req: Request,
) -> Result<Html<String>, ApiError> {
    let (used, free, _) = app.store.database_storage()?;
    let mut content = String::new();
    section(
        &mut content,
        "Database storage",
        "drive",
        None,
        None,
        &format!(
            r#"<div class="diagnostic-grid">{}</div>"#,
            [
                metric("Database size", &bytes(used.max(0) as f64), "drive"),
                metric("Reusable space", &bytes(free.max(0) as f64), "archive"),
            ]
            .concat()
        ),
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
        locale_for_request(&app, req.headers()),
        "/settings/maintenance",
        "settings_maintenance",
        &content,
    )))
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
            out.push_str(r#"<div class="diagnostic-table"><table><thead><tr><th scope="col">Bucket start</th><th scope="col">Avg CPU</th><th scope="col">Peak memory</th><th scope="col">Processes</th></tr></thead><tbody>"#);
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
