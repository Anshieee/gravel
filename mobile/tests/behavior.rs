//! Behaviour tests against a stub Workbench HTTP server (std-only).
//!
//! These exercise the real transport functions against real sockets:
//! endpoint paths, bearer header, pair-redeem request/response handling,
//! send/cancel/approval bodies, and the redirect-refusal behaviour
//! (a 302 must surface as an error and must not be followed).

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
};

use workbench_mobile::{
    TerminalCommand, ThreadFilesView, add_local_project, agent_awareness_device_id, build_agent_awareness_registration,
    cancel_thread, decide_approval, extract_agent_notification_deep_link, fetch_agent_awareness_activity,
    fetch_agent_awareness_deliveries, fetch_agent_awareness_devices, fetch_archived_threads,
    fetch_issue_detail, fetch_issue_trackers, fetch_lists, fetch_older_issue_comments,
    answer_workflow_question, cancel_workflow_run, fetch_run_diff, fetch_schedules, fetch_scope_issues, fetch_snapshot,
    decode_image_rgba, extract_zip_entry, fetch_file_bytes, fetch_thread_files, fetch_thread_forge,
    fetch_thread_image, fetch_workflow_questions, fetch_workflow_run, fetch_workflow_runs,
    parse_epub, parse_zip_entries,
    fetch_thread_pull_requests, fetch_terminal_session, fetch_tracker_probe, fetch_workflow_definitions, http_client,
    redeem_pairing, register_agent_awareness_device, register_project, restore_run_checkpoint, run_terminal_command, send_prompt,
    resume_workflow_run, start_workflow_run, stop_schedule,
    set_thread_archived, strip_ansi_escapes, terminal_action, thread_id_from_deep_link,
    unregister_agent_awareness_device, update_thread_settings,
};

const DEVICE_TOKEN: &str = "wbd_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    authorization: Option<String>,
    body: String,
}

struct Stub {
    base: reqwest::Url,
    seen: Arc<Mutex<Vec<Recorded>>>,
    handle: thread::JoinHandle<()>,
}

fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    // Read until headers + Content-Length body are complete (or timeout).
    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(pos) = text.find("\r\n\r\n") {
            let content_length = text[..pos]
                .lines()
                .filter_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .next()
                .unwrap_or(0);
            if buf.len() >= pos + 4 + content_length {
                break;
            }
        }
        if buf.len() > 1_000_000 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let (head, body) = match text.split_once("\r\n\r\n") {
        Some((h, b)) => (h.to_owned(), b.to_owned()),
        None => (text, String::new()),
    };
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let authorization = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("authorization")
            .then(|| value.trim().to_owned())
    });
    Some(Recorded {
        method,
        path,
        authorization,
        body,
    })
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    respond_bytes(stream, status, content_type, body.as_bytes());
}

fn respond_bytes(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

/// Stateful fake for the one-terminal-per-thread session: `open` starts
/// it, `input`/`interrupt` append to its scrollback, `close` drops it.
#[derive(Default)]
struct StubTerminal {
    open: bool,
    text: String,
}

fn handle(
    stream: &mut TcpStream,
    seen: &Arc<Mutex<Vec<Recorded>>>,
    terminal: &Arc<Mutex<StubTerminal>>,
) {
    let Some(request) = read_request(stream) else {
        return;
    };
    let path = request.path.clone();
    let method = request.method.clone();
    let body = request.body.clone();
    seen.lock().unwrap().push(request);

    if path == "/api/v1/providers" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":"codex","label":"Codex","command":"codex","available":true}]"#,
        );
    } else if path == "/api/v1/projects" && method == "POST" {
        if body.contains("/missing") {
            respond(
                stream,
                "400 Bad Request",
                "application/json",
                r#"{"error":"Could not open project directory: No such file or directory (os error 2)"}"#,
            );
        } else {
            respond(
                stream,
                "201 Created",
                "application/json",
                r#"{"id":12,"name":"Cloned","path":"/srv/cloned"}"#,
            );
        }
    } else if path == "/api/v1/projects" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":1,"name":"Repo","path":"/repo"}]"#,
        );
    } else if path == "/api/v1/threads" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":7,"project_id":1,"title":"Review","provider":"codex","model":null,"status":"idle","writable":true,"cwd":"/repo","archived":false,"pinned":false}]"#,
        );
    } else if path == "/api/v1/threads/7" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"id":7,"project_id":1,"title":"Edited","provider":"claude","model":"sonnet","status":"idle","writable":false,"cwd":"/repo","archived":false,"pinned":false}"#,
        );
    } else if path == "/api/v1/threads/7" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"thread":{"id":7,"project_id":1,"title":"Review","provider":"codex","model":null,"status":"running","writable":true,"cwd":"/repo","archived":false,"pinned":false},"messages":[{"id":1,"thread_id":7,"role":"user","text":"hello","created_at":1700000000}],"runs":[{"id":3,"thread_id":7,"status":"running","started_at":1700000000,"ended_at":null}],"queue":[{"id":9,"prompt":"next"}],"approvals":[{"request_id":"item-5","title":"Run tests","details":"cargo test"}]}"#,
        );
    } else if path == "/api/v1/schedules" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":5,"thread_id":7,"prompt":"check the build","next_at":1800000000,"interval_seconds":3600,"enabled":true,"thread_title":"Review","project_id":1,"project_name":"Repo"}]"#,
        );
    } else if path == "/api/v1/threads/7/schedules/5/stop" && method == "POST" {
        respond(stream, "204 No Content", "text/plain", "");
    } else if path == "/api/v1/threads/7/runs/3/diff" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"run_id":3,"before":null,"after":"diff --git a/a.txt b/a.txt\n+two\n"}"#,
        );
    } else if path == "/api/v1/threads/7/runs/3/restore" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"restored":true,"runId":3}"#,
        );
    } else if path == "/api/v1/threads/7/send" {
        respond(
            stream,
            "202 Accepted",
            "application/json",
            r#"{"thread_id":7,"run_id":4,"queued_id":null}"#,
        );
    } else if path == "/api/v1/threads/7/cancel" {
        respond(stream, "202 Accepted", "text/plain", "");
    } else if path == "/api/v1/threads/7/approval" {
        respond(stream, "204 No Content", "text/plain", "");
    } else if path == "/api/v1/auth/pair/redeem" {
        respond(
            stream,
            "201 Created",
            "application/json",
            &format!(r#"{{"token":"{DEVICE_TOKEN}","id":5,"access":"operator"}}"#),
        );
    } else if path == "/api/v1/issue-trackers" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"tracker":"linear","host":"linear.app","configured":true,"detail":null},{"tracker":"jira","host":"atlassian.net","configured":false,"detail":"Jira is not configured; set WORKBENCH_JIRA_BASE_URL, WORKBENCH_JIRA_EMAIL and WORKBENCH_JIRA_TOKEN"}]"#,
        );
    } else if path == "/api/v1/issue-trackers/linear" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"tracker":"linear","host":"linear.app","account":"ada","workspace":"acme","scopes":[{"key":"ENG","name":"Engineering"},{"key":"OPS","name":"Operations"}]}"#,
        );
    } else if path == "/api/v1/issue-trackers/jira" {
        respond(
            stream,
            "409 Conflict",
            "application/json",
            r#"{"error":"Configure the Jira connection on the T3 Code host"}"#,
        );
    } else if path.starts_with("/api/v1/issue-trackers/linear/scopes/ENG/issues") {
        if path.contains("cursor=abc") {
            respond(
                stream,
                "200 OK",
                "application/json",
                r#"{"items":[{"tracker":"linear","host":"linear.app","scope":"ENG","key":"ENG-2","displayKey":"ENG-2","title":"Second page issue","url":"https://linear.app/acme/issue/ENG-2","author":null,"state":{"category":"open","name":"Todo"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","closedAt":null,"assignees":[],"labels":[],"commentCount":0}],"nextCursor":null}"#,
            );
        } else {
            respond(
                stream,
                "200 OK",
                "application/json",
                r#"{"items":[{"tracker":"linear","host":"linear.app","scope":"ENG","key":"ENG-1","displayKey":"ENG-1","title":"Fix parser","url":"https://linear.app/acme/issue/ENG-1","author":{"login":"ada"},"state":{"category":"open","name":"Todo"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","closedAt":null,"assignees":[{"login":"grace"}],"labels":[{"name":"bug"}],"commentCount":2}],"nextCursor":"abc"}"#,
            );
        }
    } else if path.starts_with("/api/v1/issue-trackers/linear/issues/ENG-1/comments") {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"comments":[{"id":"c0","author":{"login":"ada"},"body":"older note","createdAt":"2025-12-31T00:00:00Z","reactions":[]}],"nextCursor":null}"#,
        );
    } else if path == "/api/v1/issue-trackers/linear/issues/ENG-1" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"tracker":"linear","host":"linear.app","scope":"ENG","key":"ENG-1","displayKey":"ENG-1","title":"Fix parser","url":"https://linear.app/acme/issue/ENG-1","author":{"login":"ada"},"state":{"category":"open","name":"Todo"},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z","closedAt":null,"assignees":[{"login":"grace"}],"labels":[{"name":"bug"}],"commentCount":2,"body":"Parser body","viewer":"ada","viewerPermissions":{"setState":true,"comment":true,"edit":true,"labels":true,"assignees":true},"capabilities":{"create":true,"edit":true,"comment":true,"labels":true,"assignees":true,"reactions":true,"templates":false,"linkedPullRequests":true,"events":true,"search":true,"internalComments":false},"states":[{"category":"open","name":"Todo"},{"category":"closed","name":"Done"}],"reactions":[],"comments":[{"id":"c1","author":{"login":"grace"},"body":"first page note","createdAt":"2026-01-03T00:00:00Z","reactions":[]}],"commentsCursor":"older-1","commentAudiences":false,"events":[],"linkedPullRequests":[]}"#,
        );
    } else if path == "/api/v1/threads?archived=true" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":9,"project_id":1,"title":"Old thread","provider":"codex","model":null,"status":"idle","writable":true,"cwd":"/repo","archived":true,"pinned":false}]"#,
        );
    } else if path == "/api/v1/threads/9/archive" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"id":9,"project_id":1,"title":"Old thread","provider":"codex","model":null,"status":"idle","writable":true,"cwd":"/repo","archived":false,"pinned":false}"#,
        );
    } else if path.starts_with("/api/v1/threads/7/files") {
        if path.contains("file=true") {
            respond(
                stream,
                "200 OK",
                "application/json",
                r##"{"text":"# Fixture\n","revision":"rev1"}"##,
            );
        } else {
            respond(
                stream,
                "200 OK",
                "application/json",
                r#"{"entries":[{"name":"src","path":"src","directory":true},{"name":"README.md","path":"README.md","directory":false}]}"#,
            );
        }
    } else if path == "/api/auth/websocket-ticket/media" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"ticket":"tkt_media_1"}"#,
        );
    } else if path.starts_with("/api/v1/threads/7/file?") {
        let fixture: &[u8] = if path.contains("path=photo.jpg") {
            include_bytes!("fixtures/tiny.jpg")
        } else if path.contains("path=pic.webp") {
            include_bytes!("fixtures/tiny.webp")
        } else if path.contains("path=anim.gif") {
            include_bytes!("fixtures/tiny.gif")
        } else if path.contains("path=archive.zip") {
            include_bytes!("fixtures/archive.zip")
        } else if path.contains("path=book.epub") {
            include_bytes!("fixtures/book.epub")
        } else {
            b""
        };
        respond_bytes(stream, "200 OK", "application/octet-stream", fixture);
    } else if path == "/api/v1/threads/7/terminal" && method == "POST" {
        if body.contains("echo hello") {
            respond(
                stream,
                "200 OK",
                "application/json",
                r#"{"output":"hello\n"}"#,
            );
        } else {
            respond(
                stream,
                "400 Bad Request",
                "application/json",
                r#"{"error":"Command must contain 1 to 16,384 bytes of text"}"#,
            );
        }
    } else if path == "/api/v1/threads/7/forge" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"kind":"github"}"#,
        );
    } else if path == "/api/v1/threads/7/forge/pull-requests" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"fix/frob","baseRefName":"main","labels":["bug"],"mergeable":"MERGEABLE","reviewDecision":null,"checkSummary":null,"body":"Details"}]"#,
        );
    } else if path == "/api/v1/workflows/runs" && method == "GET" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"runs":[{"runId":"run-1","workflow":"nightly","version":1,"title":"Nightly check","status":"paused","detail":"waiting","startedAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-01T10:05:00Z","endedAt":null}]}"#,
        );
    } else if path == "/api/v1/workflows/runs" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"runId":"run-2"}"#,
        );
    } else if path == "/api/v1/workflows/runs/run-1" && method == "GET" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"run":{"runId":"run-1","workflow":"nightly","version":1,"title":"Nightly check","status":"paused","startedAt":"2026-12-01T10:00:00Z"},"steps":[{"name":"build","kind":"step","status":"completed","attempts":1,"detail":"built","startedAt":"2026-12-01T10:00:00Z","endedAt":"2026-12-01T10:02:00Z"}],"references":[],"questions":[{"runId":"run-1","name":"ship_it","request":{"title":"Ship it?","choices":[{"value":"yes","description":"Ship now"},{"value":"no","requireReason":true}]},"askedAt":"2026-12-01T10:03:00Z","kind":"ask"}],"children":[]}"#,
        );
    } else if path == "/api/v1/workflows/runs/run-1/answer" && method == "POST" {
        respond(stream, "200 OK", "application/json", r#"{"runId":"run-1"}"#);
    } else if path == "/api/v1/workflows/runs/run-1/resume" && method == "POST" {
        respond(stream, "200 OK", "application/json", r#"{"runId":"run-1"}"#);
    } else if path == "/api/v1/workflows/runs/run-1/cancel" && method == "POST" {
        respond(stream, "200 OK", "application/json", r#"{"runId":"run-1"}"#);
    } else if path == "/api/v1/workflows/questions" && method == "GET" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"questions":[{"runId":"run-1","name":"ship_it","request":{"title":"Ship it?","choices":[{"value":"yes","description":"Ship now"},{"value":"no","requireReason":true}]},"askedAt":"2026-12-01T10:03:00Z","kind":"ask"}]}"#,
        );
    } else if path == "/api/v1/workflows/definitions" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"directory":"/data/workflows","single":false,"files":[{"name":"nightly.ts","source":"T3.workflow({})","workflows":["nightly@1"],"problems":[]}],"problems":[],"revision":3,"problem":null}"#,
        );
    } else if path == "/api/v1/threads/7/terminal/session" {
        let snapshot = |state: &StubTerminal| {
            if state.open {
                serde_json::json!({ "text": state.text, "running": true }).to_string()
            } else {
                "null".to_owned()
            }
        };
        if method == "GET" {
            let state = terminal.lock().unwrap();
            respond(stream, "200 OK", "application/json", &snapshot(&state));
        } else {
            let parsed: serde_json::Value =
                serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
            let operation = parsed["operation"].as_str().unwrap_or_default();
            let mut state = terminal.lock().unwrap();
            match operation {
                "open" => {
                    state.open = true;
                    state.text = "$ ".to_owned();
                    respond(stream, "200 OK", "application/json", &snapshot(&state));
                }
                "input" if !state.open => {
                    respond(
                        stream,
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":"terminal for thread 7 is not open; open it first"}"#,
                    );
                }
                "input" => {
                    let input = parsed["input"].as_str().unwrap_or_default();
                    state.text.push_str(input);
                    if input.contains("mobile-hello") {
                        state.text.push_str("mobile-hello\r\n$ ");
                    }
                    respond(stream, "200 OK", "application/json", &snapshot(&state));
                }
                "interrupt" if !state.open => {
                    respond(
                        stream,
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":"terminal for thread 7 is not open; open it first"}"#,
                    );
                }
                "interrupt" => {
                    state.text.push_str("^C\r\n$ ");
                    respond(stream, "200 OK", "application/json", &snapshot(&state));
                }
                "close" => {
                    state.open = false;
                    state.text.clear();
                    respond(stream, "200 OK", "application/json", "null");
                }
                _ => {
                    respond(
                        stream,
                        "400 Bad Request",
                        "application/json",
                        r#"{"error":"unknown terminal operation"}"#,
                    );
                }
            }
        }
    } else if path == "/api/v1/agent-awareness/devices" && method == "POST" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"deviceId":"eframe-mobile-deadbeef","label":"Workbench mobile","platform":"web","iosMajorVersion":null,"androidApiLevel":null,"appVersion":"0.1.0","hasPushToken":false,"hasPushToStartToken":false,"hasActivityPushToken":false,"endpointUrl":null,"notifications":{"enabled":true,"notifyOnApproval":true,"notifyOnInput":true,"notifyOnCompletion":true,"notifyOnFailure":true},"liveActivities":{"enabled":false},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z"}"#,
        );
    } else if path == "/api/v1/agent-awareness/devices" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"devices":[{"deviceId":"eframe-mobile-deadbeef","label":"Workbench mobile","platform":"web","iosMajorVersion":null,"androidApiLevel":null,"appVersion":"0.1.0","hasPushToken":false,"hasPushToStartToken":false,"hasActivityPushToken":false,"endpointUrl":null,"notifications":{"enabled":true,"notifyOnApproval":true,"notifyOnInput":true,"notifyOnCompletion":true,"notifyOnFailure":true},"liveActivities":{"enabled":false},"createdAt":"2026-01-01T00:00:00Z","updatedAt":"2026-01-02T00:00:00Z"}]}"#,
        );
    } else if path == "/api/v1/agent-awareness/devices/eframe-mobile-deadbeef" && method == "DELETE" {
        respond(stream, "200 OK", "application/json", r#"{"ok":true}"#);
    } else if path.starts_with("/api/v1/agent-awareness/deliveries") {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"deliveries":[{"id":2,"deviceId":"eframe-mobile-deadbeef","threadId":"7","phase":"completed","headline":"Agent finished","detail":"Review the completed task.","deepLink":"/threads/local/7","channel":"inbox","status":"delivered","providerDetail":"local_inbox","httpStatus":null,"error":null,"createdAt":"2026-01-02T00:00:00Z"},{"id":1,"deviceId":"eframe-mobile-deadbeef","threadId":"7","phase":"waiting_for_approval","headline":"Approval needed","detail":"Run tests","deepLink":"/threads/local/7","channel":"inbox","status":"delivered","providerDetail":"local_inbox","httpStatus":null,"error":null,"createdAt":"2026-01-01T00:00:00Z"}]}"#,
        );
    } else if path == "/api/v1/agent-awareness/activity" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"aggregate":{"title":"T3 Code","subtitle":"1 agent working","activeCount":1,"updatedAt":"2026-01-02T00:00:00Z","activities":[{"environmentId":"local","threadId":"7","projectTitle":"Repo","threadTitle":"Review","modelTitle":"gpt-fixture","phase":"waiting_for_approval","status":"waiting_for_approval","updatedAt":"2026-01-02T00:00:00Z","deepLink":"/threads/local/7"}]}}"#,
        );
    } else if path.starts_with("/redirect-me") {
        // A redirect must never be followed (no token leakage).
        let _ = stream.write_all(
            b"HTTP/1.1 302 Found\r\nlocation: http://127.0.0.1:1/evil\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
        );
    } else {
        respond(
            stream,
            "404 Not Found",
            "application/json",
            r#"{"error":"missing"}"#,
        );
    }
}

fn start_stub() -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_thread = seen.clone();
    let terminal_thread = Arc::new(Mutex::new(StubTerminal::default()));
    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let seen = seen_thread.clone();
            let terminal = terminal_thread.clone();
            thread::spawn(move || handle(&mut stream, &seen, &terminal));
        }
    });
    Stub {
        base: reqwest::Url::parse(&format!("http://127.0.0.1:{port}")).unwrap(),
        seen,
        handle,
    }
}

impl Stub {
    fn recorded(&self) -> Vec<Recorded> {
        self.seen.lock().unwrap().clone()
    }
    fn shutdown(self) {
        // The listener thread is detached when the JoinHandle drops; the
        // test process exits right after, so no explicit teardown needed.
        drop(self.handle);
    }
}

#[tokio::test]
async fn lists_snapshot_and_mutations_hit_the_documented_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();

    let lists = fetch_lists(&client, &stub.base, Some("tok_test123"))
        .await
        .unwrap();
    assert_eq!(lists.providers.len(), 1);
    assert!(lists.providers[0].available);
    assert_eq!(lists.projects[0].name, "Repo");
    assert_eq!(lists.threads[0].id, 7);

    let snapshot = fetch_snapshot(&client, &stub.base, Some("tok_test123"), 7)
        .await
        .unwrap();
    assert_eq!(snapshot.thread.status, "running");
    assert_eq!(snapshot.messages.len(), 1);
    assert_eq!(snapshot.queue[0].prompt, "next");
    assert_eq!(snapshot.approvals[0].request_id, "item-5");

    let accepted = send_prompt(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        "  hello agent  ",
    )
    .await
    .unwrap();
    assert_eq!(accepted.run_id, Some(4));

    cancel_thread(&client, &stub.base, Some("tok_test123"), 7)
        .await
        .unwrap();
    decide_approval(&client, &stub.base, Some("tok_test123"), 7, "item-5", true)
        .await
        .unwrap();

    let seen = stub.recorded();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    for expected in [
        "/api/v1/providers",
        "/api/v1/projects",
        "/api/v1/threads",
        "/api/v1/threads/7",
        "/api/v1/threads/7/send",
        "/api/v1/threads/7/cancel",
        "/api/v1/threads/7/approval",
    ] {
        assert!(
            paths.contains(&expected),
            "missing {expected}; saw {paths:?}"
        );
    }
    // Bearer token on authenticated calls, JSON bodies on POSTs.
    let send = seen
        .iter()
        .find(|r| r.path == "/api/v1/threads/7/send")
        .unwrap();
    assert_eq!(send.method, "POST");
    assert_eq!(send.authorization.as_deref(), Some("Bearer tok_test123"));
    let send_body: serde_json::Value = serde_json::from_str(&send.body).unwrap();
    assert_eq!(
        send_body,
        serde_json::json!({ "prompt": "  hello agent  " })
    );
    let approval = seen
        .iter()
        .find(|r| r.path == "/api/v1/threads/7/approval")
        .unwrap();
    let approval_body: serde_json::Value = serde_json::from_str(&approval.body).unwrap();
    assert_eq!(
        approval_body,
        serde_json::json!({ "request_id": "item-5", "approved": true })
    );

    stub.shutdown();
}

#[tokio::test]
async fn register_project_posts_path_with_inferred_name_and_surfaces_errors() {
    let stub = start_stub();
    let client = http_client().unwrap();

    let project = register_project(&client, &stub.base, Some("tok_test123"), "/srv/cloned")
        .await
        .unwrap();
    assert_eq!(project.id, 12);
    assert_eq!(project.path, "/srv/cloned");

    // Server refusal (e.g. a nonexistent folder) surfaces its message.
    let err = register_project(&client, &stub.base, Some("tok_test123"), "/missing/nope")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("Could not open project directory"),
        "{}",
        err.message
    );
    assert!(!err.unauthorized);

    // Re-adding a locally known project makes no request at all.
    let before = stub.recorded().len();
    let added = add_local_project(
        &client,
        &stub.base,
        Some("tok_test123"),
        "/srv/cloned/",
        std::slice::from_ref(&project),
    )
    .await
    .unwrap();
    assert!(added.already_existed);
    assert_eq!(added.project.id, 12);
    assert_eq!(stub.recorded().len(), before, "no request may be sent");

    let seen = stub.recorded();
    let posts: Vec<&Recorded> = seen
        .iter()
        .filter(|r| r.path == "/api/v1/projects" && r.method == "POST")
        .collect();
    assert_eq!(posts.len(), 2);
    assert_eq!(
        posts[0].authorization.as_deref(),
        Some("Bearer tok_test123")
    );
    let first: serde_json::Value = serde_json::from_str(&posts[0].body).unwrap();
    assert_eq!(
        first,
        serde_json::json!({ "path": "/srv/cloned", "name": "cloned" })
    );

    stub.shutdown();
}

#[tokio::test]
async fn pairing_posts_code_without_token_and_accepts_device_token() {
    let stub = start_stub();
    let client = http_client().unwrap();

    let paired = redeem_pairing(&client, &stub.base, "wbp_testcode", None)
        .await
        .unwrap();
    assert_eq!(paired.id, 5);
    assert_eq!(paired.access, "operator");
    assert_eq!(paired.token, DEVICE_TOKEN);

    // Read-only downgrade request carries the access field.
    let paired = redeem_pairing(&client, &stub.base, "wbp_testcode", Some("read-only"))
        .await
        .unwrap();
    assert_eq!(paired.token, DEVICE_TOKEN);

    let seen = stub.recorded();
    let posts: Vec<&Recorded> = seen
        .iter()
        .filter(|r| r.path == "/api/v1/auth/pair/redeem")
        .collect();
    assert_eq!(posts.len(), 2);
    assert_eq!(
        posts[0].authorization, None,
        "pairing must not send a bearer token"
    );
    let first: serde_json::Value = serde_json::from_str(&posts[0].body).unwrap();
    assert_eq!(first, serde_json::json!({ "code": "wbp_testcode" }));
    let second: serde_json::Value = serde_json::from_str(&posts[1].body).unwrap();
    assert_eq!(
        second,
        serde_json::json!({ "code": "wbp_testcode", "access": "read-only" })
    );

    stub.shutdown();
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let url = stub.base.join("/redirect-me").unwrap();
    // fetch_snapshot builds its own path, so probe the client policy with
    // a raw request through the same client configuration instead.
    let response = client
        .get(url)
        .bearer_auth("tok_test123")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 302);
    let seen = stub.recorded();
    assert_eq!(seen.len(), 1, "redirect target must never be requested");
    assert!(seen[0].path.starts_with("/redirect-me"));
    stub.shutdown();
}

#[tokio::test]
async fn unauthorized_surfaces_and_bad_token_never_reaches_header() {
    let stub = start_stub();
    let client = http_client().unwrap();
    // No such route on the stub for thread 404 -> generic error path.
    let err = fetch_snapshot(&client, &stub.base, Some("tok_test123"), 999)
        .await
        .unwrap_err();
    assert!(err.message.contains("404"), "got: {}", err.message);
    assert!(!err.unauthorized);

    // A token with whitespace must be rejected before any request.
    let before = stub.recorded().len();
    let err = fetch_snapshot(&client, &stub.base, Some("bad token"), 7)
        .await
        .unwrap_err();
    assert!(err.message.contains("whitespace"), "got: {}", err.message);
    assert_eq!(stub.recorded().len(), before, "no request may be sent");

    stub.shutdown();
}

#[tokio::test]
async fn issue_discovery_listing_detail_and_older_comments_hit_tracker_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();

    // Discovery: configured Linear row + honest unconfigured Jira detail.
    let trackers = fetch_issue_trackers(&client, &stub.base, Some("tok_test123"))
        .await
        .unwrap();
    assert_eq!(trackers.len(), 2);
    assert!(trackers[0].configured);
    assert_eq!(trackers[0].tracker, "linear");
    assert!(!trackers[1].configured);
    assert!(
        trackers[1]
            .detail
            .as_deref()
            .unwrap()
            .contains("WORKBENCH_JIRA_BASE_URL"),
        "{}",
        trackers[1].detail.as_deref().unwrap()
    );

    // Probe: account + scopes for the configured tracker.
    let probe = fetch_tracker_probe(&client, &stub.base, Some("tok_test123"), "linear")
        .await
        .unwrap();
    assert_eq!(probe.account, "ada");
    assert_eq!(probe.workspace.as_deref(), Some("acme"));
    assert_eq!(probe.scopes.len(), 2);
    assert_eq!(probe.scopes[0].key, "ENG");

    // Unconfigured probe fails honestly with the server's message.
    let err = fetch_tracker_probe(&client, &stub.base, Some("tok_test123"), "jira")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("Configure the Jira connection"),
        "{}",
        err.message
    );

    // First listing page (default open state), then the cursor page.
    let page = fetch_scope_issues(
        &client,
        &stub.base,
        Some("tok_test123"),
        "linear",
        "ENG",
        "open",
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].key, "ENG-1");
    assert_eq!(page.items[0].title, "Fix parser");
    assert_eq!(page.items[0].labels[0].name, "bug");
    assert_eq!(page.next_cursor.as_deref(), Some("abc"));

    let page2 = fetch_scope_issues(
        &client,
        &stub.base,
        Some("tok_test123"),
        "linear",
        "ENG",
        "open",
        None,
        Some("abc"),
    )
    .await
    .unwrap();
    assert_eq!(page2.items[0].key, "ENG-2");
    assert_eq!(page2.next_cursor, None);

    // Read-only detail: flattened summary + body + first comment page.
    let detail = fetch_issue_detail(&client, &stub.base, Some("tok_test123"), "linear", "ENG-1")
        .await
        .unwrap();
    assert_eq!(detail.summary.key, "ENG-1");
    assert_eq!(detail.summary.scope, "ENG");
    assert_eq!(detail.body, "Parser body");
    assert!(detail.viewer_permissions.comment);
    assert_eq!(detail.comments[0].body, "first page note");
    assert_eq!(detail.comments_cursor.as_deref(), Some("older-1"));

    // Older comments page past the detail's cursor.
    let older = fetch_older_issue_comments(
        &client,
        &stub.base,
        Some("tok_test123"),
        "linear",
        "ENG-1",
        "older-1",
    )
    .await
    .unwrap();
    assert_eq!(older.comments[0].body, "older note");
    assert_eq!(older.next_cursor, None);

    // Unknown tracker kinds are refused before any request is sent.
    let before = stub.recorded().len();
    let err = fetch_scope_issues(
        &client,
        &stub.base,
        Some("tok_test123"),
        "github",
        "ENG",
        "open",
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.message.contains("Unknown issue tracker"),
        "{}",
        err.message
    );
    assert_eq!(stub.recorded().len(), before, "no request may be sent");

    let seen = stub.recorded();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    for expected in [
        "/api/v1/issue-trackers",
        "/api/v1/issue-trackers/linear",
        "/api/v1/issue-trackers/jira",
        "/api/v1/issue-trackers/linear/scopes/ENG/issues?state=open&limit=50",
        "/api/v1/issue-trackers/linear/scopes/ENG/issues?state=open&limit=50&cursor=abc",
        "/api/v1/issue-trackers/linear/issues/ENG-1",
        "/api/v1/issue-trackers/linear/issues/ENG-1/comments?cursor=older-1",
    ] {
        assert!(
            paths.contains(&expected),
            "missing {expected}; saw {paths:?}"
        );
    }
    // Bearer token on every tracker call (reads included).
    for request in &seen {
        if request.path.starts_with("/api/v1/issue-trackers") {
            assert_eq!(
                request.authorization.as_deref(),
                Some("Bearer tok_test123"),
                "{}",
                request.path
            );
            assert_eq!(request.method, "GET", "issue reads must be GETs");
        }
    }

    stub.shutdown();
}

#[tokio::test]
async fn archived_files_workflows_terminal_and_prs_hit_documented_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let token = Some("tok_test123");

    let archived = fetch_archived_threads(&client, &stub.base, token)
        .await
        .unwrap();
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].id, 9);
    assert!(archived[0].archived);

    let restored = set_thread_archived(&client, &stub.base, token, 9, false)
        .await
        .unwrap();
    assert!(!restored.archived);

    let listing = fetch_thread_files(&client, &stub.base, token, 7, "", false)
        .await
        .unwrap();
    match listing {
        ThreadFilesView::Directory { entries } => {
            assert_eq!(entries.len(), 2);
            assert!(entries[0].directory);
            assert_eq!(entries[1].name, "README.md");
        }
        ThreadFilesView::File { .. } => panic!("expected directory listing"),
    }
    let file = fetch_thread_files(&client, &stub.base, token, 7, "README.md", true)
        .await
        .unwrap();
    match file {
        ThreadFilesView::File { text, revision } => {
            assert_eq!(text, "# Fixture\n");
            assert_eq!(revision, "rev1");
        }
        ThreadFilesView::Directory { .. } => panic!("expected file contents"),
    }

    let definitions = fetch_workflow_definitions(&client, &stub.base, token)
        .await
        .unwrap();
    assert_eq!(definitions.files.len(), 1);
    assert_eq!(definitions.files[0].name, "nightly.ts");
    assert!(definitions.problems.is_empty());

    let run = run_terminal_command(&client, &stub.base, token, 7, "echo hello")
        .await
        .unwrap();
    assert_eq!(run.output, "hello\n");
    // Client-side validation refuses before any request is sent.
    let before = stub.recorded().len();
    assert!(
        run_terminal_command(&client, &stub.base, token, 7, &"x".repeat(16_385))
            .await
            .is_err()
    );
    assert_eq!(stub.recorded().len(), before, "oversize must not be sent");

    let forge = fetch_thread_forge(&client, &stub.base, token, 7)
        .await
        .unwrap();
    assert_eq!(forge.kind, "github");
    let prs = fetch_thread_pull_requests(&client, &stub.base, token, 7)
        .await
        .unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].number, 42);
    assert_eq!(prs[0].labels, vec!["bug".to_string()]);

    let seen = stub.recorded();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    for expected in [
        "/api/v1/threads?archived=true",
        "/api/v1/threads/9/archive",
        "/api/v1/threads/7/files?path=&file=false",
        "/api/v1/threads/7/files?path=README.md&file=true",
        "/api/v1/workflows/definitions",
        "/api/v1/threads/7/terminal",
        "/api/v1/threads/7/forge",
        "/api/v1/threads/7/forge/pull-requests",
    ] {
        assert!(
            paths.contains(&expected),
            "missing {expected}; saw {paths:?}"
        );
    }
    for request in &seen {
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer tok_test123"),
            "{}",
            request.path
        );
    }
    let archive = seen
        .iter()
        .find(|r| r.path == "/api/v1/threads/9/archive")
        .unwrap();
    assert_eq!(archive.method, "POST");
    assert!(archive.body.contains("\"archived\":false"), "{}", archive.body);
    let terminal = seen
        .iter()
        .find(|r| r.path == "/api/v1/threads/7/terminal")
        .unwrap();
    assert_eq!(terminal.method, "POST");
    assert!(terminal.body.contains("echo hello"), "{}", terminal.body);

    stub.shutdown();
}

#[tokio::test]
async fn terminal_open_type_interrupt_close_and_errors_hit_session_endpoint() {
    let stub = start_stub();
    let client = http_client().unwrap();

    // No terminal yet: the snapshot read answers `null`.
    assert_eq!(
        fetch_terminal_session(&client, &stub.base, Some("tok_test123"), 7)
            .await
            .unwrap(),
        None
    );

    // Typing before opening surfaces the host refusal verbatim.
    let err = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Input("echo mobile-hello".into()),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("not open"), "{}", err.message);
    assert!(!err.unauthorized);

    // Open starts the shell; the action answer is the live snapshot.
    let opened = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Open,
    )
    .await
    .unwrap()
    .expect("open returns a session");
    assert!(opened.running);
    assert_eq!(opened.text, "$ ");

    // A typed command round-trips (newline appended by the client) and
    // the refreshed snapshot carries the echoed output.
    let after_input = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Input("echo mobile-hello".into()),
    )
    .await
    .unwrap()
    .expect("input returns a session");
    assert!(
        strip_ansi_escapes(&after_input.text).contains("mobile-hello"),
        "output was: {:?}",
        after_input.text
    );
    let fetched = fetch_terminal_session(&client, &stub.base, Some("tok_test123"), 7)
        .await
        .unwrap()
        .expect("session stays open");
    assert_eq!(fetched.text, after_input.text);

    // Ctrl+C answers with the interrupted prompt line.
    let after_interrupt = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Interrupt,
    )
    .await
    .unwrap()
    .expect("interrupt returns a session");
    assert!(after_interrupt.text.contains("^C"));

    // Oversized / NUL input is refused locally: no request is sent.
    let before = stub.recorded().len();
    let err = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Input("x".repeat(16_385)),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("too large"), "{}", err.message);
    let err = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Input("a\0b".into()),
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("NUL"), "{}", err.message);
    assert_eq!(stub.recorded().len(), before, "no request may be sent");

    // Close ends the shell; afterwards the snapshot is `null` again and
    // typing fails honestly until reopened.
    assert_eq!(
        terminal_action(
            &client,
            &stub.base,
            Some("tok_test123"),
            7,
            &TerminalCommand::Close,
        )
        .await
        .unwrap(),
        None
    );
    assert_eq!(
        fetch_terminal_session(&client, &stub.base, Some("tok_test123"), 7)
            .await
            .unwrap(),
        None
    );
    let err = terminal_action(
        &client,
        &stub.base,
        Some("tok_test123"),
        7,
        &TerminalCommand::Interrupt,
    )
    .await
    .unwrap_err();
    assert!(err.message.contains("not open"), "{}", err.message);

    // Every terminal call hit the session endpoint with the bearer token;
    // bodies carry the exact host operation strings (and the newline).
    let seen = stub.recorded();
    let terminal_calls: Vec<&Recorded> = seen
        .iter()
        .filter(|r| r.path == "/api/v1/threads/7/terminal/session")
        .collect();
    assert!(!terminal_calls.is_empty());
    for call in &terminal_calls {
        assert_eq!(call.authorization.as_deref(), Some("Bearer tok_test123"));
    }
    let bodies: Vec<serde_json::Value> = terminal_calls
        .iter()
        .filter(|r| r.method == "POST")
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect();
    assert!(
        bodies
            .iter()
            .any(|b| b == &serde_json::json!({"operation":"open"}))
    );
    assert!(
        bodies
            .iter()
            .any(|b| b == &serde_json::json!({"operation":"input","input":"echo mobile-hello\n"})),
        "{bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .any(|b| b == &serde_json::json!({"operation":"interrupt"}))
    );
    assert!(
        bodies
            .iter()
            .any(|b| b == &serde_json::json!({"operation":"close"}))
    );

    stub.shutdown();
}

#[tokio::test]
async fn agent_awareness_register_deliveries_activity_and_unregister_hit_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let device_id = agent_awareness_device_id(&stub.base);
    assert!(device_id.starts_with("eframe-mobile-"));

    let registration = build_agent_awareness_registration(&device_id, "Workbench mobile", None);
    let record = register_agent_awareness_device(
        &client,
        &stub.base,
        Some(DEVICE_TOKEN),
        &registration,
    )
    .await
    .unwrap();
    assert_eq!(record.platform, "web");
    assert!(record.notifications.enabled);
    assert!(record.notifications.notify_on_completion);
    assert!(!record.live_activities.enabled);

    let devices = fetch_agent_awareness_devices(&client, &stub.base, Some(DEVICE_TOKEN))
        .await
        .unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].device_id, "eframe-mobile-deadbeef");

    let deliveries = fetch_agent_awareness_deliveries(&client, &stub.base, Some(DEVICE_TOKEN), 5)
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].phase, "completed");
    assert_eq!(deliveries[0].channel, "inbox");
    assert_eq!(deliveries[0].provider_detail.as_deref(), Some("local_inbox"));
    // The delivery carries the upstream-shaped deep link, resolvable to
    // the local thread (the stub's thread 7).
    assert_eq!(thread_id_from_deep_link(&deliveries[0].deep_link), Some(7));
    let data = serde_json::json!({
        "deepLink": deliveries[1].deep_link,
        "environmentId": "local",
        "threadId": deliveries[1].thread_id
    });
    assert_eq!(
        extract_agent_notification_deep_link(&data).as_deref(),
        Some("/threads/local/7")
    );

    let activity = fetch_agent_awareness_activity(&client, &stub.base, Some(DEVICE_TOKEN))
        .await
        .unwrap()
        .expect("aggregate present");
    assert_eq!(activity.active_count, 1);
    assert_eq!(activity.activities[0].phase, "waiting_for_approval");
    assert_eq!(thread_id_from_deep_link(&activity.activities[0].deep_link), Some(7));

    let removed =
        unregister_agent_awareness_device(&client, &stub.base, Some(DEVICE_TOKEN), "eframe-mobile-deadbeef")
            .await
            .unwrap();
    assert!(removed);

    // Every call carried the documented path and bearer token.
    let seen = stub.recorded();
    let hits = |method: &str, path_prefix: &str| {
        seen.iter()
            .any(|r| r.method == method && r.path.starts_with(path_prefix))
    };
    assert!(hits("POST", "/api/v1/agent-awareness/devices"), "{seen:?}");
    assert!(hits("GET", "/api/v1/agent-awareness/devices"), "{seen:?}");
    assert!(hits("GET", "/api/v1/agent-awareness/deliveries?limit=5"), "{seen:?}");
    assert!(hits("GET", "/api/v1/agent-awareness/activity"), "{seen:?}");
    assert!(
        hits("DELETE", "/api/v1/agent-awareness/devices/eframe-mobile-deadbeef"),
        "{seen:?}"
    );
    let expected_authorization = format!("Bearer {DEVICE_TOKEN}");
    for call in seen
        .iter()
        .filter(|r| r.path.starts_with("/api/v1/agent-awareness/"))
    {
        assert_eq!(
            call.authorization.as_deref(),
            Some(expected_authorization.as_str()),
            "{call:?}"
        );
    }
    stub.shutdown();
}

#[tokio::test]
async fn thread_settings_post_title_provider_model_and_writable() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let updated = update_thread_settings(
        &client,
        &stub.base,
        Some(DEVICE_TOKEN),
        7,
        "Edited",
        "claude",
        "sonnet",
        false,
    )
    .await
    .unwrap();
    assert_eq!(updated.title, "Edited");
    assert_eq!(updated.provider, "claude");
    assert_eq!(updated.model.as_deref(), Some("sonnet"));
    assert!(!updated.writable);

    let seen = stub.recorded();
    let call = seen
        .iter()
        .find(|call| call.method == "POST" && call.path == "/api/v1/threads/7")
        .expect("settings POST");
    assert_eq!(
        call.authorization.as_deref(),
        Some(format!("Bearer {DEVICE_TOKEN}").as_str())
    );
    let body: serde_json::Value = serde_json::from_str(&call.body).unwrap();
    assert_eq!(body["title"], "Edited");
    assert_eq!(body["provider"], "claude");
    assert_eq!(body["model"], "sonnet");
    assert_eq!(body["writable"], false);
    stub.shutdown();
}

#[tokio::test]
async fn run_diff_fetch_and_restore_hit_documented_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let diff = fetch_run_diff(&client, &stub.base, Some(DEVICE_TOKEN), 7, 3)
        .await
        .unwrap();
    assert_eq!(diff.run_id, 3);
    assert_eq!(diff.after.as_deref(), Some("diff --git a/a.txt b/a.txt\n+two\n"));

    let restored = restore_run_checkpoint(&client, &stub.base, Some(DEVICE_TOKEN), 7, 3)
        .await
        .unwrap();
    assert_eq!(restored["restored"], true);

    let seen = stub.recorded();
    assert!(seen.iter().any(|call| call.method == "GET"
        && call.path == "/api/v1/threads/7/runs/3/diff"));
    let restore = seen
        .iter()
        .find(|call| call.method == "POST" && call.path == "/api/v1/threads/7/runs/3/restore")
        .expect("restore call");
    assert_eq!(
        restore.authorization.as_deref(),
        Some(format!("Bearer {DEVICE_TOKEN}").as_str())
    );
    stub.shutdown();
}

#[tokio::test]
async fn schedules_list_and_stop_hit_documented_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let schedules = fetch_schedules(&client, &stub.base, Some(DEVICE_TOKEN))
        .await
        .unwrap();
    assert_eq!(schedules.len(), 1);
    assert_eq!(schedules[0].thread_title, "Review");
    assert_eq!(schedules[0].project_name, "Repo");
    assert!(schedules[0].enabled);

    stop_schedule(&client, &stub.base, Some(DEVICE_TOKEN), 7, 5)
        .await
        .unwrap();

    let seen = stub.recorded();
    assert!(seen
        .iter()
        .any(|call| call.method == "GET" && call.path == "/api/v1/schedules"));
    let stop = seen
        .iter()
        .find(|call| call.method == "POST" && call.path == "/api/v1/threads/7/schedules/5/stop")
        .expect("stop call");
    assert_eq!(
        stop.authorization.as_deref(),
        Some(format!("Bearer {DEVICE_TOKEN}").as_str())
    );
    stub.shutdown();
}

#[tokio::test]
async fn workflow_runs_questions_and_actions_hit_documented_endpoints() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let token = Some("tok_test123");

    let runs = fetch_workflow_runs(&client, &stub.base, token).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].run_id, "run-1");
    assert_eq!(runs[0].workflow, "nightly");
    assert_eq!(runs[0].status, "paused");

    let questions = fetch_workflow_questions(&client, &stub.base, token).await.unwrap();
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].title(), "Ship it?");
    let choices = questions[0].choices();
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0].0, "yes");
    assert_eq!(choices[0].1.as_deref(), Some("Ship now"));
    assert!(!choices[0].2);
    assert_eq!(choices[1].0, "no");
    assert!(choices[1].2, "requireReason parsed");

    let detail = fetch_workflow_run(&client, &stub.base, token, "run-1").await.unwrap();
    assert_eq!(detail.run.workflow, "nightly");
    assert_eq!(detail.steps.len(), 1);
    assert_eq!(detail.steps[0].name, "build");
    assert_eq!(detail.steps[0].status, "completed");
    assert_eq!(detail.questions.len(), 1);

    let started = start_workflow_run(
        &client,
        &stub.base,
        token,
        "nightly",
        Some(serde_json::json!({ "x": 1 })),
    )
    .await
    .unwrap();
    assert_eq!(started, "run-2");

    answer_workflow_question(&client, &stub.base, token, "run-1", "ship_it", "yes", None)
        .await
        .unwrap();
    resume_workflow_run(&client, &stub.base, token, "run-1").await.unwrap();
    cancel_workflow_run(&client, &stub.base, token, "run-1").await.unwrap();

    let seen = stub.recorded();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    for expected in [
        "/api/v1/workflows/runs",
        "/api/v1/workflows/questions",
        "/api/v1/workflows/runs/run-1",
        "/api/v1/workflows/runs/run-1/answer",
        "/api/v1/workflows/runs/run-1/resume",
        "/api/v1/workflows/runs/run-1/cancel",
    ] {
        assert!(paths.contains(&expected), "missing {expected}; saw {paths:?}");
    }
    for request in &seen {
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer tok_test123"),
            "{}",
            request.path
        );
    }
    let start = seen
        .iter()
        .find(|r| r.path == "/api/v1/workflows/runs" && r.method == "POST")
        .unwrap();
    assert!(start.body.contains("\"nightly\""), "{}", start.body);
    assert!(start.body.contains("\"x\":1"), "{}", start.body);
    let answer = seen
        .iter()
        .find(|r| r.path == "/api/v1/workflows/runs/run-1/answer")
        .unwrap();
    assert!(answer.body.contains("\"ship_it\""), "{}", answer.body);
    assert!(answer.body.contains("\"yes\""), "{}", answer.body);
}

#[tokio::test]
async fn file_previews_fetch_ticketed_bytes_and_decode() {
    let stub = start_stub();
    let client = http_client().unwrap();
    let token = Some("tok_test123");

    // JPEG / WebP / GIF image previews decode through the ticketed
    // workspace-file endpoint.
    for path in ["photo.jpg", "pic.webp", "anim.gif"] {
        let (width, height, rgba) =
            fetch_thread_image(&client, &stub.base, token, 7, path)
                .await
                .unwrap();
        assert_eq!((width, height), (16, 12), "{path}");
        assert_eq!(rgba.len(), 16 * 12 * 4, "{path}");
    }

    // ZIP: raw bytes list + extract (and the extracted JPEG decodes).
    let archive = fetch_file_bytes(&client, &stub.base, token, 7, "archive.zip")
        .await
        .unwrap();
    let entries = parse_zip_entries(&archive).unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[1].name, "docs/readme.txt");
    let readme = extract_zip_entry(&archive, "docs/readme.txt").unwrap();
    assert!(String::from_utf8(readme).unwrap().contains("inside the zip"));
    let photo = extract_zip_entry(&archive, "images/photo.jpg").unwrap();
    assert_eq!(decode_image_rgba(&photo).unwrap().0, 16);

    // EPUB: spine-ordered text chapters.
    let book = fetch_file_bytes(&client, &stub.base, token, 7, "book.epub")
        .await
        .unwrap();
    let chapters = parse_epub(&book).unwrap();
    assert_eq!(chapters.len(), 2);
    assert_eq!(chapters[0].title, "Chapter Two");
    assert!(chapters[1].text.contains("Fish & chips,"));

    // Every preview minted a media ticket first (bearer), then fetched
    // the file with `?ticket=`.
    let seen = stub.recorded();
    let tickets = seen
        .iter()
        .filter(|r| r.path == "/api/auth/websocket-ticket/media")
        .collect::<Vec<_>>();
    assert_eq!(tickets.len(), 5);
    for ticket in &tickets {
        assert_eq!(ticket.method, "POST");
        assert_eq!(ticket.authorization.as_deref(), Some("Bearer tok_test123"));
    }
    for path in ["photo.jpg", "pic.webp", "anim.gif", "archive.zip", "book.epub"] {
        let request = seen
            .iter()
            .find(|r| {
                r.path
                    == format!("/api/v1/threads/7/file?path={path}&ticket=tkt_media_1")
            })
            .unwrap_or_else(|| panic!("missing file fetch for {path}: {:?}", seen.iter().map(|r| &r.path).collect::<Vec<_>>()));
        assert_eq!(request.method, "GET", "{path}");
    }

    stub.shutdown();
}
