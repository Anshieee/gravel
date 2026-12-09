use std::fmt::Write;

use axum::{
    extract::{Request, State},
    response::Html,
};

use crate::{
    auth,
    diagnostics::{self, ProcessDiagnostics},
    server::{ApiError, App},
    settings_ui::{render_shell, theme_from_headers},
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
        "/settings/maintenance",
        "Maintenance",
        &content,
    )))
}

pub(crate) async fn diagnostics_page(State(app): State<App>, req: Request) -> Html<String> {
    let theme = theme_from_headers(req.headers());
    let snapshot = diagnostics::sample().await;
    let processes = &snapshot.processes;
    let host = &snapshot.host;
    let availability = if snapshot.server_rss_bytes.is_some() {
        "Available"
    } else {
        "Unavailable"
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
        &live_processes(processes),
    );
    section(
        &mut content,
        "Resource History",
        "activity",
        None,
        None,
        r#"<p class="diagnostic-notice">No process resource samples are retained.</p>"#,
    );
    let trace = ws::trace_diagnostics_value();
    section(
        &mut content,
        "Trace Diagnostics",
        "details",
        Some("traces"),
        None,
        &format!(
            r#"<div class="diagnostic-grid">{}</div><p class="diagnostic-notice">No local spans have been recorded.</p>"#,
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
        &app,
        theme,
        "/settings/diagnostics",
        "Diagnostics",
        &content,
    ))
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

fn live_processes(snapshot: &ProcessDiagnostics) -> String {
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
    if snapshot.processes.is_empty() {
        out.push_str(r#"<p class="diagnostic-notice">No live descendant processes found.</p>"#);
        return out;
    }
    out.push_str(r#"<div class="diagnostic-table"><table><thead><tr>
<th scope="col">Name</th><th scope="col">CPU</th><th scope="col">Memory</th><th scope="col">Status</th>
<th scope="col">PID</th><th scope="col">Parent PID</th><th scope="col">Elapsed</th>
</tr></thead><tbody>"#);
    for row in &snapshot.processes {
        write!(out, r#"<tr><th scope="row">{}</th><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>"#,
            esc(&row.command), percent(Some(row.cpu_percent)), memory(Some(row.rss_bytes)),
            esc(&row.status), row.pid, row.ppid, esc(&row.elapsed)).unwrap();
    }
    out.push_str("</tbody></table></div>");
    out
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
