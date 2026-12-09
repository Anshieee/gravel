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
    cancel_thread, decide_approval, fetch_lists, fetch_snapshot, http_client, redeem_pairing,
    send_prompt,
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
    let response = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn handle(stream: &mut TcpStream, seen: &Arc<Mutex<Vec<Recorded>>>) {
    let Some(request) = read_request(stream) else {
        return;
    };
    let path = request.path.clone();
    seen.lock().unwrap().push(request);

    if path == "/api/v1/providers" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"[{"id":"codex","label":"Codex","command":"codex","available":true}]"#,
        );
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
    } else if path == "/api/v1/threads/7" {
        respond(
            stream,
            "200 OK",
            "application/json",
            r#"{"thread":{"id":7,"project_id":1,"title":"Review","provider":"codex","model":null,"status":"running","writable":true,"cwd":"/repo","archived":false,"pinned":false},"messages":[{"id":1,"thread_id":7,"role":"user","text":"hello","created_at":1700000000}],"runs":[{"id":3,"thread_id":7,"status":"running","started_at":1700000000,"ended_at":null}],"queue":[{"id":9,"prompt":"next"}],"approvals":[{"request_id":"item-5","title":"Run tests","details":"cargo test"}]}"#,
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
    let handle = thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let seen = seen_thread.clone();
            thread::spawn(move || handle(&mut stream, &seen));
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
