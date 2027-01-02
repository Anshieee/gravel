use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use workbench::{server::Server, store::Store};

fn app(dir: &TempDir, origin: Option<&str>, token: Option<String>) -> Result<Router> {
    let store = Store::open(Path::new(":memory:"))?;
    Ok(Server::new(store, dir.path().join("worktrees"), origin, token)?.router())
}

async fn get(app: &Router, path: &str) -> Result<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::get(path)
                .header(header::HOST, "127.0.0.1:7878")
                .body(Body::empty())?,
        )
        .await?)
}

async fn form(app: &Router, path: &str, body: String) -> Result<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::ORIGIN, "http://127.0.0.1:7878")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))?,
        )
        .await?)
}

async fn json_post(app: &Router, path: &str, value: Value) -> Result<Response> {
    Ok(app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(value.to_string()))?,
        )
        .await?)
}

async fn text(response: Response) -> Result<String> {
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024).await?;
    Ok(String::from_utf8(bytes.to_vec())?)
}

async fn json_body(response: Response) -> Result<Value> {
    Ok(serde_json::from_str(&text(response).await?)?)
}

async fn auth_request(
    app: &Router,
    method: Method,
    path: &str,
    token: Option<&str>,
    value: Option<Value>,
) -> Result<Response> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "127.0.0.1:7878");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match value {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    Ok(app.clone().oneshot(request.body(body)?).await?)
}

/// RFC 9449 test client: holds an ES256 key and builds `DPoP` proof JWTs
/// (fixed header `dpop+jwt`, public JWK, method/URL/iat/jti claims).
struct DpopSigner {
    key: ring::signature::EcdsaKeyPair,
    x: String,
    y: String,
    counter: std::cell::Cell<u64>,
}

impl DpopSigner {
    fn new() -> Self {
        use base64::Engine as _;
        use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .expect("generate key");
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8.as_ref(),
            &rng,
        )
        .expect("load key");
        let public = key.public_key().as_ref().to_vec();
        assert_eq!(public.len(), 65);
        let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        Self {
            key,
            x: encode(&public[1..33]),
            y: encode(&public[33..]),
            counter: std::cell::Cell::new(0),
        }
    }

    fn proof(&self, method: &str, url: &str, access_token: Option<&str>) -> String {
        use base64::Engine as _;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let (x, y) = (&self.x, &self.y);
        let header = serde_json::json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {"kty": "EC", "crv": "P-256", "x": x, "y": y},
        });
        let jti = format!(
            "proof-{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            self.counter.get()
        );
        self.counter.set(self.counter.get() + 1);
        let mut claims = serde_json::json!({
            "jti": jti,
            "htm": method,
            "htu": url,
            "iat": now_epoch_seconds(),
        });
        if let Some(token) = access_token {
            claims["ath"] = json!(
                engine.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
            );
        }
        let message = format!(
            "{}.{}",
            engine.encode(header.to_string().as_bytes()),
            engine.encode(claims.to_string().as_bytes())
        );
        let signature = self
            .key
            .sign(&ring::rand::SystemRandom::new(), message.as_bytes())
            .expect("sign proof");
        format!("{message}.{}", engine.encode(signature.as_ref()))
    }

}

fn now_epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[tokio::test]
async fn source_control_detects_the_current_repository_and_blocks_archived_writes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &[
            "remote",
            "add",
            "origin",
            "git@gitlab.com:team/tools/project.git",
        ],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Test source control".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    let router = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?
    .router();
    let path = format!("/api/v1/threads/{}/forge", thread.id);
    let response = get(&router, &path).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&text(response).await?)?,
        json!({"kind":"gitlab","host":"gitlab.com","repository":"team/tools/project"})
    );
    assert!(store.archive(thread.id, true)?);
    for (route, fields) in [
        ("issues", json!({"title":"Example issue"})),
        ("pull-requests", json!({"title":"Example merge request"})),
    ] {
        let response = json_post(&router, &format!("{path}/{route}"), fields).await?;
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }
    Ok(())
}

#[tokio::test]
async fn environment_descriptor_and_auth_session_match_upstream_contract() -> Result<()> {
    let directory = tempfile::tempdir()?;

    // Open host (no token): descriptor + authenticated session.
    let open = app(&directory, None, None)?;
    let response = get(&open, "/.well-known/t3/environment").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let descriptor: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(descriptor["environmentId"], "local");
    assert!(
        descriptor["label"]
            .as_str()
            .is_some_and(|label| !label.is_empty())
    );
    assert_eq!(descriptor["serverVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(descriptor["orchestrationProtocolVersion"], 2);
    assert_eq!(descriptor["platform"]["machine"], "server");
    let capabilities = descriptor["capabilities"].as_object().expect("capabilities");
    for advertised in [
        "connectionProbe",
        "accessTokenRenewal",
        "attachmentUploads",
        "pullRequests",
        "pullRequestChecks",
        "issues",
        "vcsBranchStatus",
        "storageCleanup",
        "databaseStorage",
        "otlpEndpointCheck",
        "threadForceStop",
        "threadStop",
        "serverBrowser",
        "triage",
        // Links are served here: this host keeps links and hands a linked
        // environment its thread stream, history pages and item detail.
        "peerLinks",
        "linkThreadStream",
    ] {
        assert_eq!(capabilities[advertised], true, "missing {advertised}");
    }
    // Unimplemented subsystems are absent, not claimed.
    for absent in [
        "sideChats",
        "mcpApps",
        "serverSelfUpdate",
        "voiceTranscription",
        "oneTimeSchedules",
    ] {
        assert!(
            capabilities.get(absent).is_none(),
            "must not claim {absent}"
        );
    }
    assert_eq!(
        capabilities["fileAttachments"]["maxUploadBytes"],
        json!(32 * 1024)
    );
    assert!(
        ["darwin", "linux", "windows", "unknown"]
            .contains(&descriptor["platform"]["os"].as_str().unwrap_or_default())
    );
    assert!(
        ["arm64", "x64", "other"]
            .contains(&descriptor["platform"]["arch"].as_str().unwrap_or_default())
    );

    let response = get(&open, "/api/auth/session").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let session: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(session["authenticated"], true);
    assert_eq!(session["auth"]["policy"], "unsafe-no-auth");
    assert_eq!(session["auth"]["bootstrapMethods"], json!([]));
    assert_eq!(session["auth"]["sessionMethods"], json!([]));
    assert_eq!(session["auth"]["sessionCookieName"], "workbench_session");
    let scopes = session["scopes"].as_array().expect("scopes array");
    assert_eq!(scopes.len(), 17, "open host principal is admin: {session}");
    assert!(session.get("sessionMethod").is_none());

    // Token host: unauthenticated session still answers 200 + descriptor.
    let token = "a".repeat(64);
    let secured = app(&directory, None, Some(token.clone()))?;
    for credential in [None, Some("wrong-token")] {
        let response = auth_request(
            &secured,
            Method::GET,
            "/api/auth/session",
            credential,
            None,
        )
        .await?;
        assert_eq!(response.status(), StatusCode::OK);
        let session: Value = serde_json::from_str(&text(response).await?)?;
        assert_eq!(session["authenticated"], false, "{session}");
        assert_eq!(session["auth"]["policy"], "loopback-browser");
        assert_eq!(session["auth"]["bootstrapMethods"], json!(["one-time-token"]));
        assert_eq!(
            session["auth"]["sessionMethods"],
            json!([
                "browser-session-cookie",
                "bearer-access-token",
                "dpop-access-token"
            ])
        );
        assert!(session.get("scopes").is_none());
    }

    let response = auth_request(
        &secured,
        Method::GET,
        "/api/auth/session",
        Some(&token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let session: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(session["authenticated"], true);
    assert_eq!(session["sessionMethod"], "bearer-access-token");
    assert_eq!(session["scopes"].as_array().expect("scopes").len(), 17);
    assert_eq!(session["permissions"], session["scopes"]);

    let response = get(&secured, "/.well-known/t3/environment").await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn device_pairing_narrows_access_persists_and_revokes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(&directory.path().join("state.sqlite"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Test thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    let root = "ef".repeat(32);
    let make_app = || {
        Server::new(
            store.clone(),
            directory.path().join("worktrees"),
            None,
            Some(root.clone()),
        )
        .map(|server| server.router())
    };
    let router = make_app()?;

    let issue = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pairings",
        Some(&root),
        Some(json!({"label":"Tablet","access":"read-only"})),
    )
    .await?;
    assert_eq!(issue.status(), StatusCode::CREATED);
    let invite: Value = serde_json::from_str(&text(issue).await?)?;
    let code = invite["code"].as_str().unwrap();
    let listed = auth_request(
        &router,
        Method::GET,
        "/api/v1/auth/pairings",
        Some(&root),
        None,
    )
    .await?;
    assert!(!text(listed).await?.contains(code));

    let sender = || async {
        auth_request(
            &router,
            Method::POST,
            "/api/v1/auth/pair/redeem",
            None,
            Some(json!({"code": code, "access":"read-only"})),
        )
        .await
    };
    let broadened = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({"code": code, "access":"operator"})),
    )
    .await?;
    assert_eq!(broadened.status(), StatusCode::UNAUTHORIZED);
    let (first, second) = tokio::join!(sender(), sender());
    let (first, second) = (first?, second?);
    let paired = if first.status() == StatusCode::CREATED {
        assert_eq!(second.status(), StatusCode::UNAUTHORIZED);
        first
    } else {
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(second.status(), StatusCode::CREATED);
        second
    };
    let paired: Value = serde_json::from_str(&text(paired).await?)?;
    let device = paired["token"].as_str().unwrap();
    assert_eq!(paired["access"], "read-only");
    drop(router);
    let router = make_app()?;

    let workspace = auth_request(
        &router,
        Method::GET,
        &format!("/?thread={}", thread.id),
        Some(device),
        None,
    )
    .await?;
    assert_eq!(workspace.status(), StatusCode::OK);
    let workspace = text(workspace).await?;
    assert!(workspace.contains("Test thread"));
    assert!(!workspace.contains("Send prompt") && !workspace.contains("Device access"));
    let trackers = auth_request(&router, Method::GET, "/api/v1/issue-trackers", Some(device), None).await?;
    assert_eq!(trackers.status(), StatusCode::OK);
    // Terminal read (`terminal:read`): a read-only device may refresh the
    // snapshot (here `null` — no terminal opened yet) but operating the
    // terminal stays forbidden (asserted in the denied list below).
    let terminal_read = auth_request(
        &router,
        Method::GET,
        &format!("/api/v1/threads/{}/terminal/session", thread.id),
        Some(device),
        None,
    )
    .await?;
    assert_eq!(terminal_read.status(), StatusCode::OK);
    assert_eq!(text(terminal_read).await?.trim(), "null");
    for (method, path) in [
        (
            Method::GET,
            format!("/api/v1/threads/{}/files?path=.", thread.id),
        ),
        (Method::POST, format!("/api/v1/threads/{}/send", thread.id)),
        (
            Method::POST,
            format!("/api/v1/threads/{}/terminal/session", thread.id),
        ),
        (Method::GET, "/issues".into()),
        (Method::POST, "/api/v1/issue-trackers/jira/scopes/ENG/issues".into()),
        (Method::GET, "/api/v1/auth/devices".into()),
        (Method::POST, "/mcp".into()),
    ] {
        let denied = auth_request(&router, method, &path, Some(device), None).await?;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let stream_path = format!("/api/v1/threads/{}/events", thread.id);
    let initial_stream =
        auth_request(&router, Method::GET, &stream_path, Some(device), None).await?;
    assert_eq!(initial_stream.status(), StatusCode::OK);
    let revoke_path = format!(
        "/api/v1/auth/devices/{}/revoke",
        paired["id"].as_i64().unwrap()
    );
    let revocation = auth_request(&router, Method::POST, &revoke_path, Some(&root), None).await?;
    assert_eq!(revocation.status(), StatusCode::NO_CONTENT);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), text(initial_stream))
            .await??
            .is_empty()
    );
    let expired = auth_request(&router, Method::GET, &stream_path, Some(device), None).await?;
    assert_eq!(expired.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn issue_tracker_catalogue_and_panel_are_available_without_a_network_probe() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = app(&dir, None, None)?;
    let page = get(&app, "/issues").await?;
    assert_eq!(page.status(), StatusCode::OK);
    assert!(text(page).await?.contains("Issue trackers"));
    let catalogue = get(&app, "/api/v1/issue-trackers").await?;
    assert_eq!(catalogue.status(), StatusCode::OK);
    let catalogue: Value = serde_json::from_str(&text(catalogue).await?)?;
    assert_eq!(catalogue[0]["tracker"], "linear");
    assert_eq!(catalogue[1]["tracker"], "jira");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn issues_ws_methods_run_over_loopback_linear_and_jira_stubs() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // One-shot HTTP stub: dispatch on (method, target, body), record
    // "METHOD target body" lines, answer with a status + JSON value.
    fn start_http_stub<F>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str, &str) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let recorded = recorded_clone.clone();
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        let mut buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 8192];
                        let header_end = loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(pos) =
                                        buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos;
                                    }
                                    if buf.len() > 1_048_576 {
                                        return;
                                    }
                                }
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.lines();
                        let request_line = lines.next().unwrap_or_default().to_string();
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut content_length: usize = 0;
                        for line in lines {
                            if let Some((key, value)) = line.split_once(':') {
                                if key.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() - (header_end + 4) < content_length {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body =
                            String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
                        recorded
                            .lock()
                            .expect("lock")
                            .push(format!("{method} {target} {body}"));
                        let (status, value) = handler(&method, &target, &body);
                        let payload = if status == 204 {
                            String::new()
                        } else {
                            value.to_string()
                        };
                        let reason = if status == 204 {
                            "No Content"
                        } else if status >= 400 {
                            "Error"
                        } else {
                            "OK"
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(payload.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
        });
        (format!("http://{addr}"), recorded)
    }

    let user = json!({
        "id": "u1", "name": "Ada Lovelace", "displayName": "ada",
        "email": "ada@example.com", "avatarUrl": null
    });
    let linear_issue = json!({
        "id": "issue-uuid-1", "identifier": "ENG-12", "number": 12,
        "title": "Fix the frobnicate",
        "url": "https://linear.app/acme/issue/ENG-12/fix-the-frobnicate",
        "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z",
        "completedAt": null, "canceledAt": null,
        "state": { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
        "team": { "key": "ENG" },
        "creator": user.clone(), "botActor": null, "assignee": user.clone(),
        "labels": { "nodes": [{ "id": "l1", "name": "bug", "color": "#ff0000" }] }
    });

    let (linear_base, linear_recorded) = start_http_stub({
        let user = user.clone();
        let linear_issue = linear_issue.clone();
        move |_method, _target, body| {
            if body.contains("T3IssueCreate") {
                (
                    200,
                    json!({ "data": { "issueCreate": { "success": true, "issue": { "identifier": "ENG-5", "url": "https://linear.app/acme/issue/ENG-5/new" } } } }),
                )
            } else if body.contains("T3CommentCreate") {
                (200, json!({ "data": { "commentCreate": { "success": true } } }))
            } else if body.contains("T3IssueUpdate") {
                (200, json!({ "data": { "issueUpdate": { "success": true } } }))
            } else if body.contains("T3ReactionCreate") {
                (200, json!({ "data": { "reactionCreate": { "success": true } } }))
            } else if body.contains("T3Team") {
                (
                    200,
                    json!({
                        "data": {
                            "teams": { "nodes": [{
                                "id": "t1", "key": "ENG", "name": "Engineering",
                                "states": {
                                    "nodes": [
                                        { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 },
                                        { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 }
                                    ],
                                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                                },
                                "labels": {
                                    "nodes": [{ "id": "l1", "name": "bug", "color": null, "description": "Broken" }],
                                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                                },
                                "members": {
                                    "nodes": [user.clone()],
                                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                                },
                                "templates": { "nodes": [
                                    {
                                        "id": "tpl-1", "name": "Bug report",
                                        "description": "Broken things",
                                        "content": "## What happened",
                                        "type": "issue", "hasFormFields": false,
                                        "templateData": "{\"title\":\"Bug: \",\"labelIds\":[\"l1\"],\"assigneeId\":\"u1\"}"
                                    },
                                    {
                                        "id": "tpl-2", "name": "Intake form",
                                        "description": "Answer the form",
                                        "content": null,
                                        "type": "issue", "hasFormFields": true,
                                        "templateData": {}
                                    }
                                ] }
                            }] },
                            "issueLabels": {
                                "nodes": [{ "id": "l2", "name": "urgent", "color": "#00ff00", "description": null }],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            }
                        }
                    }),
                )
            } else if body.contains("T3Comments") {
                (
                    200,
                    json!({
                        "data": { "issue": { "comments": {
                            "nodes": [{
                                "id": "c0", "body": "Older note", "createdAt": "2026-11-30T12:00:00Z",
                                "url": "https://linear.app/acme/issue/ENG-12#comment-c0",
                                "user": user.clone(), "botActor": null, "reactions": []
                            }],
                            "pageInfo": { "hasNextPage": false, "endCursor": null }
                        } } }
                    }),
                )
            } else if body.contains("T3Issue(") {
                let mut detail = linear_issue.clone();
                detail["description"] = json!("Body text here");
                detail["team"] = json!({
                    "key": "ENG", "id": "t1",
                    "states": { "nodes": [
                        { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
                        { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 }
                    ] }
                });
                detail["allLabels"] = json!({ "nodes": [{ "id": "l1", "name": "bug", "color": null }] });
                detail["comments"] = json!({
                    "nodes": [{
                        "id": "c1", "body": "First comment", "createdAt": "2026-12-01T12:00:00Z",
                        "url": "https://linear.app/acme/issue/ENG-12#comment-c1",
                        "user": user.clone(), "botActor": null, "reactions": []
                    }],
                    "pageInfo": { "hasNextPage": true, "endCursor": "cur-2" }
                });
                detail["reactions"] = json!([]);
                detail["attachments"] = json!({ "nodes": [] });
                detail["history"] = json!({ "nodes": [] });
                (200, json!({ "data": { "issue": detail } }))
            } else {
                (
                    200,
                    json!({
                        "data": {
                            "viewer": user.clone(),
                            "organization": { "urlKey": "acme" },
                            "teams": { "nodes": [{ "id": "t1", "key": "ENG", "name": "Engineering" }] }
                        }
                    }),
                )
            }
        }
    });

    let jira_user = json!({
        "accountId": "u-ada", "displayName": "Ada Lovelace",
        "emailAddress": "ada@example.com", "accountType": "atlassian",
        "avatarUrls": { "48x48": "https://example.invalid/ada.png" }
    });
    let jira_comment = {
        let jira_user = jira_user.clone();
        move |id: &str, text: &str, internal_note: bool| {
            json!({
                "id": id,
                "author": jira_user.clone(),
                "body": { "type": "doc", "version": 1, "content": [
                    { "type": "paragraph", "content": [{ "type": "text", "text": text }] }
                ] },
                "created": "2026-12-01T12:00:00.000+0000",
                "jsdPublic": !internal_note
            })
        }
    };
    let (jira_base, jira_recorded) = start_http_stub({
        let jira_user = jira_user.clone();
        move |method, target, _body| {
            if target.contains("/myself") {
                (200, jira_user.clone())
            } else if target.contains("/mypermissions") {
                (
                    200,
                    json!({
                        "permissions": {
                            "TRANSITION_ISSUES": { "havePermission": true },
                            "ADD_COMMENTS": { "havePermission": true },
                            "EDIT_ISSUES": { "havePermission": true },
                            "ASSIGN_ISSUES": { "havePermission": true }
                        }
                    }),
                )
            } else if target.contains("/issue/createmeta/") {
                (
                    200,
                    json!({
                        "issueTypes": [
                            { "id": "10009", "name": "Bug", "subtask": false },
                            { "id": "10001", "name": "Task", "subtask": false }
                        ]
                    }),
                )
            } else if target.contains("/user/assignable/search") {
                if target.contains("startAt=100") {
                    (200, json!([]))
                } else {
                    (200, json!([jira_user.clone()]))
                }
            } else if target.contains("/rest/api/3/label") {
                (200, json!({ "values": ["bug", "urgent"], "total": 2, "isLast": true }))
            } else if method == "POST" && target == "/rest/api/3/issue" {
                (201, json!({ "id": "10009", "key": "ENG-9" }))
            } else if target.contains("fields=project") {
                (
                    200,
                    json!({
                        "id": "10009", "key": "ENG-9",
                        "fields": { "project": { "key": "ENG", "projectTypeKey": "service_desk" } }
                    }),
                )
            } else if method == "POST" && target.contains("/comment") {
                (201, json!({ "id": "c9" }))
            } else if method == "POST" && target.contains("/transitions") {
                (204, json!(null))
            } else if method == "PUT" && target.contains("/issue/") {
                (204, json!(null))
            } else if method == "GET" && target.contains("/comment") {
                if target.contains("startAt=1") {
                    (200, json!({ "comments": [jira_comment("c2", "Second note", false)], "total": 2 }))
                } else {
                    (200, json!({ "comments": [jira_comment("c1", "First note", true)], "total": 2 }))
                }
            } else if method == "GET" && target.contains("/issue/ENG-12") {
                (
                    200,
                    json!({
                        "id": "10012", "key": "ENG-12",
                        "fields": {
                            "summary": "Fix the frobnicate",
                            "status": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } },
                            "project": { "key": "ENG", "projectTypeKey": "service_desk" },
                            "reporter": jira_user.clone(),
                            "assignee": null,
                            "labels": ["bug"],
                            "created": "2026-12-01T10:00:00.000+0000",
                            "updated": "2026-12-02T11:00:00.000+0000",
                            "resolutiondate": null,
                            "description": { "type": "doc", "version": 1, "content": [
                                { "type": "paragraph", "content": [{ "type": "text", "text": "It broke." }] }
                            ] }
                        },
                        "transitions": [
                            { "id": "31", "name": "Done", "to": { "name": "Done", "statusCategory": { "key": "done" } } }
                        ],
                        "changelog": { "histories": [] }
                    }),
                )
            } else if method == "GET" && target.contains("/issue/ENG-9") {
                (
                    200,
                    json!({
                        "id": "10009", "key": "ENG-9",
                        "fields": {
                            "summary": "New bug",
                            "status": { "name": "In Progress", "statusCategory": { "key": "indeterminate" } },
                            "project": { "key": "ENG", "projectTypeKey": "service_desk" },
                            "created": "2026-12-01T10:00:00.000+0000",
                            "updated": "2026-12-01T10:00:00.000+0000",
                            "description": null
                        },
                        "transitions": [
                            { "id": "31", "name": "Done", "to": { "name": "Done", "statusCategory": { "key": "done" } } }
                        ]
                    }),
                )
            } else {
                (404, json!({ "errorMessages": ["unexpected"] }))
            }
        }
    });

    let _guard = FixtureEnvGuard::set(&[
        ("WORKBENCH_LINEAR_TOKEN", "linear-secret".into()),
        (
            "WORKBENCH_LINEAR_API_URL",
            format!("{linear_base}/graphql").into(),
        ),
        ("WORKBENCH_JIRA_BASE_URL", jira_base.clone().into()),
        ("WORKBENCH_JIRA_EMAIL", "ada@example.com".into()),
        ("WORKBENCH_JIRA_TOKEN", "jira-secret".into()),
    ]);

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        use futures_util::StreamExt as _;
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        use futures_util::SinkExt as _;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        let reply = recv_json(socket).await?;
        assert_eq!(reply["requestId"], id, "{reply}");
        Ok(reply)
    }
    fn success(reply: &Value) -> Result<Value> {
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        Ok(reply["exit"]["value"].clone())
    }
    let project_id = project.id.to_string();

    // --- Linear over WS ---
    let value = success(
        &request(
            &mut socket,
            1,
            "issues.detail",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12" }),
        )
        .await?,
    )?;
    assert_eq!(value["key"], "ENG-12", "{value}");
    assert_eq!(value["title"], "Fix the frobnicate");
    assert_eq!(value["projectId"], project_id);
    assert_eq!(value["writable"], true);
    assert_eq!(value["comments"][0]["body"], "First comment");
    assert_eq!(value["commentsCursor"], "cur-2");

    let value = success(
        &request(
            &mut socket,
            2,
            "issues.comments",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12", "cursor": "cur-2" }),
        )
        .await?,
    )?;
    assert_eq!(value["comments"][0]["body"], "Older note");
    assert_eq!(value["nextCursor"], Value::Null);

    let value = success(
        &request(
            &mut socket,
            3,
            "issues.templates",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG" }),
        )
        .await?,
    )?;
    assert_eq!(value["blankIssuesEnabled"], true);
    assert_eq!(value["templates"][0]["key"], "tpl-1");
    assert_eq!(value["templates"][0]["title"], "Bug: ");
    assert_eq!(value["templates"][0]["labels"][0], "bug");
    assert_eq!(
        value["externalTemplates"][0]["url"],
        "https://linear.app/team/ENG/new?template=tpl-2"
    );

    let value = success(
        &request(
            &mut socket,
            4,
            "issues.candidates",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG" }),
        )
        .await?,
    )?;
    assert_eq!(value["labels"][0]["name"], "bug");
    assert_eq!(value["labels"][1]["name"], "urgent");
    assert_eq!(value["labels"][0]["description"], "Broken");
    assert_eq!(value["assignees"][0]["login"], "ada");
    assert_eq!(value["assignees"][0]["id"], "u1");
    assert_eq!(value["truncated"], false);

    let value = success(
        &request(
            &mut socket,
            5,
            "issues.create",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "title": "New bug", "body": "It broke", "labels": ["bug"], "assignees": ["ada@example.com"] }),
        )
        .await?,
    )?;
    assert_eq!(value["key"], "ENG-5");
    assert_eq!(value["displayKey"], "ENG-5");
    assert_eq!(value["url"], "https://linear.app/acme/issue/ENG-5/new");

    let value = success(
        &request(
            &mut socket,
            6,
            "issues.comment",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12", "body": "Looking into it" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let value = success(
        &request(
            &mut socket,
            7,
            "issues.update",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12", "title": "Renamed frob" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let value = success(
        &request(
            &mut socket,
            8,
            "issues.setState",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12", "state": "Done" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let value = success(
        &request(
            &mut socket,
            9,
            "issues.react",
            json!({ "projectId": project_id, "tracker": "linear", "scope": "ENG", "key": "ENG-12", "content": "heart", "reacted": true }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let linear_requests = linear_recorded.lock().expect("lock").clone();
    let joined = linear_requests.join("\n");
    assert!(joined.contains("T3IssueCreate"), "{joined}");
    assert!(joined.contains("\"teamId\":\"t1\""), "{joined}");
    assert!(joined.contains("T3CommentCreate"), "{joined}");
    assert!(joined.contains("\"issueId\":\"issue-uuid-1\""), "{joined}");
    assert!(joined.contains("\"title\":\"Renamed frob\""), "{joined}");
    assert!(joined.contains("\"stateId\":\"s3\""), "{joined}");
    assert!(joined.contains("T3ReactionCreate"), "{joined}");

    // --- Jira over WS ---
    let value = success(
        &request(
            &mut socket,
            10,
            "issues.detail",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-12" }),
        )
        .await?,
    )?;
    assert_eq!(value["key"], "ENG-12", "{value}");
    assert_eq!(value["tracker"], "jira");
    assert_eq!(value["viewerPermissions"]["setState"], true);
    assert_eq!(value["comments"][0]["body"], "First note");
    assert_eq!(value["commentsCursor"], "1");

    let value = success(
        &request(
            &mut socket,
            11,
            "issues.comments",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-12", "cursor": "1" }),
        )
        .await?,
    )?;
    assert_eq!(value["comments"][0]["body"], "Second note");
    assert_eq!(value["nextCursor"], Value::Null);

    let reply = request(
        &mut socket,
        12,
        "issues.templates",
        json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply.to_string().contains("does not support issue templates"),
        "{reply}"
    );

    let value = success(
        &request(
            &mut socket,
            13,
            "issues.candidates",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG" }),
        )
        .await?,
    )?;
    assert_eq!(value["labels"][0]["name"], "bug");
    assert_eq!(value["labels"][1]["name"], "urgent");
    assert_eq!(value["assignees"][0]["id"], "u-ada");
    assert_eq!(value["assigneeSearch"], true);

    let value = success(
        &request(
            &mut socket,
            14,
            "issues.create",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "title": "New bug", "body": "It broke", "labels": ["bug"], "assignees": ["Ada Lovelace"] }),
        )
        .await?,
    )?;
    assert_eq!(value["key"], "ENG-9");
    assert_eq!(value["url"], format!("{jira_base}/browse/ENG-9"));

    let value = success(
        &request(
            &mut socket,
            15,
            "issues.comment",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-9", "body": "Thanks", "audience": "public" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let value = success(
        &request(
            &mut socket,
            16,
            "issues.update",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-9", "title": "Renamed bug" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let value = success(
        &request(
            &mut socket,
            17,
            "issues.setState",
            json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-9", "state": "Done" }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);

    let reply = request(
        &mut socket,
        18,
        "issues.react",
        json!({ "projectId": project_id, "tracker": "jira", "scope": "ENG", "key": "ENG-9", "content": "heart", "reacted": true }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("unsupported tracker kind: jira"), "{reply}");

    let jira_requests = jira_recorded.lock().expect("lock").clone();
    let joined = jira_requests.join("\n");
    assert!(joined.contains("POST /rest/api/3/issue "), "{joined}");
    assert!(joined.contains("\"summary\":\"Renamed bug\""), "{joined}");
    assert!(joined.contains("sd.public.comment"), "{joined}");
    assert!(joined.contains("\"transition\":{\"id\":\"31\"}"), "{joined}");

    serve.abort();
    Ok(())
}

/// The issues workspace page (`GET /issues`) detail/edit surfaces over
/// a loopback Linear stub: metadata, edit/title+body form, labels and
/// assignees pickers, state move, reaction toggles, activity events,
/// linked threads — all resolved through the stored tracker account
/// (host env token deliberately empty), with every write recorded at
/// the stub.
#[cfg(unix)]
#[tokio::test]
async fn issues_panel_detail_edit_surfaces_over_loopback_linear_stub() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn start_http_stub<F>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str, &str) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let recorded = recorded_clone.clone();
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        let mut buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 8192];
                        let header_end = loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                        break pos;
                                    }
                                    if buf.len() > 1_048_576 {
                                        return;
                                    }
                                }
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.lines();
                        let request_line = lines.next().unwrap_or_default().to_string();
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut content_length: usize = 0;
                        for line in lines {
                            if let Some((key, value)) = line.split_once(':')
                                && key.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                        while buf.len() - (header_end + 4) < content_length {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body = String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
                        recorded.lock().expect("lock").push(format!("{method} {target} {body}"));
                        let (status, value) = handler(&method, &target, &body);
                        let payload = if status == 204 { String::new() } else { value.to_string() };
                        let reason = if status == 204 {
                            "No Content"
                        } else if status >= 400 {
                            "Error"
                        } else {
                            "OK"
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(payload.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
        });
        (format!("http://{addr}"), recorded)
    }

    let user = json!({
        "id": "u1", "name": "Ada Lovelace", "displayName": "ada",
        "email": "ada@example.com", "avatarUrl": null
    });
    let other = json!({
        "id": "u2", "name": "Grace Hopper", "displayName": "grace",
        "email": "grace@example.com", "avatarUrl": null
    });
    let states = json!([
        { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
        { "id": "s2", "name": "In Progress", "type": "started", "position": 2.0 },
        { "id": "s3", "name": "Done", "type": "completed", "position": 3.0 }
    ]);
    let linear_issue = json!({
        "id": "issue-uuid-1", "identifier": "ENG-12", "number": 12,
        "title": "Fix the frobnicate",
        "url": "https://linear.app/acme/issue/ENG-12/fix-the-frobnicate",
        "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z",
        "completedAt": null, "canceledAt": null,
        "state": { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
        "team": { "key": "ENG" },
        "creator": user.clone(), "botActor": null, "assignee": user.clone(),
        "labels": { "nodes": [{ "id": "l1", "name": "bug", "color": "#ff0000" }] }
    });

    let (linear_base, linear_recorded) = start_http_stub({
        let user = user.clone();
        let other = other.clone();
        let linear_issue = linear_issue.clone();
        let states = states.clone();
        move |_method, _target, body| {
            if body.contains("T3IssueCreate") {
                (200, json!({ "data": { "issueCreate": { "success": true, "issue": { "identifier": "ENG-5", "url": "https://linear.app/acme/issue/ENG-5/new" } } } }))
            } else if body.contains("T3CommentCreate") {
                (200, json!({ "data": { "commentCreate": { "success": true } } }))
            } else if body.contains("T3IssueUpdate") {
                (200, json!({ "data": { "issueUpdate": { "success": true } } }))
            } else if body.contains("T3ReactionCreate") {
                (200, json!({ "data": { "reactionCreate": { "success": true } } }))
            } else if body.contains("T3ReactionDelete") {
                (200, json!({ "data": { "reactionDelete": { "success": true } } }))
            } else if body.contains("T3CommentReactions") {
                (200, json!({ "data": { "comment": { "issue": { "id": "issue-uuid-1" }, "reactions": [{ "id": "r1", "emoji": "🚀", "user": other.clone() }] } } }))
            } else if body.contains("T3IssueReactions") {
                (200, json!({ "data": { "issue": { "reactions": [{ "id": "r0", "emoji": "👍", "user": other.clone() }] } } }))
            } else if body.contains("T3Team") {
                (200, json!({
                    "data": {
                        "teams": { "nodes": [{
                            "id": "t1", "key": "ENG", "name": "Engineering",
                            "states": { "nodes": states.clone(), "pageInfo": { "hasNextPage": false, "endCursor": null } },
                            "labels": { "nodes": [
                                { "id": "l1", "name": "bug", "color": null, "description": "Broken" },
                                { "id": "l2", "name": "urgent", "color": "#00ff00", "description": null }
                            ], "pageInfo": { "hasNextPage": false, "endCursor": null } },
                            "members": { "nodes": [user.clone(), other.clone()] },
                            "templates": { "nodes": [] }
                        }] },
                        "issueLabels": { "nodes": [], "pageInfo": { "hasNextPage": false, "endCursor": null } }
                    }
                }))
            } else if body.contains("T3Issues") {
                (200, json!({ "data": { "issues": {
                    "nodes": [linear_issue.clone()],
                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                } } }))
            } else if body.contains("T3Comments") {
                (200, json!({ "data": { "issue": { "comments": {
                    "nodes": [{ "id": "c0", "body": "Older note", "createdAt": "2026-11-30T12:00:00Z", "url": "https://linear.app/acme/issue/ENG-12#comment-c0", "user": user.clone(), "botActor": null, "reactions": [] }],
                    "pageInfo": { "hasNextPage": false, "endCursor": null }
                } } } }))
            } else if body.contains("T3Issue(") {
                let mut detail = linear_issue.clone();
                detail["description"] = json!("Body text here");
                detail["team"] = json!({ "key": "ENG", "id": "t1", "states": { "nodes": states.clone() } });
                detail["allLabels"] = json!({ "nodes": [{ "id": "l1", "name": "bug", "color": null }] });
                detail["comments"] = json!({
                    "nodes": [{ "id": "c1", "body": "First comment", "createdAt": "2026-12-01T12:00:00Z", "url": "https://linear.app/acme/issue/ENG-12#comment-c1", "user": user.clone(), "botActor": null, "reactions": [{ "id": "r1", "emoji": "🚀", "user": other.clone() }] }],
                    "pageInfo": { "hasNextPage": true, "endCursor": "cur-2" }
                });
                detail["reactions"] = json!([{ "id": "r0", "emoji": "👍", "user": other.clone() }]);
                detail["attachments"] = json!({ "nodes": [] });
                detail["history"] = json!({ "nodes": [{
                    "id": "h1", "createdAt": "2026-12-02T09:00:00Z",
                    "actor": user.clone(), "botActor": null,
                    "fromState": { "id": "s2", "name": "In Progress", "type": "started" },
                    "toState": { "id": "s3", "name": "Done", "type": "completed" }
                }] });
                (200, json!({ "data": { "issue": detail } }))
            } else {
                (200, json!({ "data": { "viewer": user.clone(), "organization": { "urlKey": "acme" }, "teams": { "nodes": [{ "id": "t1", "key": "ENG", "name": "Engineering" }] } } }))
            }
        }
    });

    // Host-env token deliberately empty: the panel must resolve the
    // stored account instead, exactly like the WS methods.
    let _guard = FixtureEnvGuard::set(&[
        ("WORKBENCH_LINEAR_TOKEN", "".into()),
        ("WORKBENCH_LINEAR_API_URL", format!("{linear_base}/graphql").into()),
    ]);

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Linked worker".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.link_issue_with_host(thread.id, "linear", "linear.app", "ENG", "ENG-12", "Fix the frobnicate")?;
    let mut patch = serde_json::Map::new();
    patch.insert(
        "__issue_tracker_accounts".to_string(),
        json!({ "linear": [{ "token": "stored-secret" }] }),
    );
    store.patch_server_settings(&patch)?;
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    async fn panel(router: &axum::Router, path: &str) -> Result<String> {
        text(get(router, path).await?).await
    }

    // Detail renders through the stored account with metadata, edit
    // controls, state move, reactions, events and linked threads.
    let page = panel(&router, "/issues?kind=linear&scope=ENG&key=ENG-12").await?;
    for needle in [
        "ENG-12",
        "Fix the frobnicate",
        "Body text here",
        "Ada Lovelace (@ada)",
        "First comment",
        "comments_cursor=cur-2",
        "closed",
        "Linked worker",
        "Move to state",
        "thumbs-up",
        "rocket",
        "name=\"label\" value=\"urgent\"",
        "value=\"u2\"",
        "name=\"title\"",
    ] {
        assert!(page.contains(needle), "detail missing {needle}: {page}");
    }
    assert!(page.contains("Load older comments"), "{page}");

    let recorded_text = |recorded: &Arc<Mutex<Vec<String>>>| {
        recorded.lock().expect("lock").join("\n")
    };
    let clear = |recorded: &Arc<Mutex<Vec<String>>>| recorded.lock().expect("lock").clear();

    // Edit title+body.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/update",
        "kind=linear&scope=ENG&key=ENG-12&title=Renamed+bug&body=New+body".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3IssueUpdate"), "{joined}");
    assert!(joined.contains("Renamed bug"), "{joined}");
    assert!(joined.contains("New body"), "{joined}");

    // Labels whole-set replace (bug kept, urgent added) resolves ids.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/update",
        "kind=linear&scope=ENG&key=ENG-12&labels_form=1&label=bug&label=urgent".to_string(),
    )
    .await?;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "body: {} recorded: {}",
        text(response).await?,
        recorded_text(&linear_recorded)
    );
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3IssueUpdate"), "{joined}");
    assert!(joined.contains("\"l1\"") && joined.contains("\"l2\""), "{joined}");

    // Assignees whole-set replace resolves the candidate id.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/update",
        "kind=linear&scope=ENG&key=ENG-12&assignees_form=1&assignee=u2".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("\"assigneeId\":\"u2\""), "{joined}");

    // State move resolves the workflow state name to its id.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/state",
        "kind=linear&scope=ENG&key=ENG-12&state=Done".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3IssueUpdate"), "{joined}");
    assert!(joined.contains("\"stateId\":\"s3\""), "{joined}");

    // Reaction add on a comment proves belonging then creates.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/reaction",
        "kind=linear&scope=ENG&key=ENG-12&subject_id=c1&content=heart&reacted=true".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3CommentReactions"), "{joined}");
    assert!(joined.contains("T3ReactionCreate"), "{joined}");
    assert!(joined.contains("\"commentId\":\"c1\""), "{joined}");

    // Comment still posts through the panel form route.
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/comment",
        "kind=linear&scope=ENG&key=ENG-12&body=Panel+note".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3CommentCreate") && joined.contains("Panel note"), "{joined}");

    // Create form carries label/assignee pickers and forwards them.
    let page = panel(&router, "/issues?kind=linear&scope=ENG").await?;
    assert!(page.contains("name=\"label\""), "create pickers render: {page}");
    assert!(page.contains("name=\"assignee\""), "create pickers render: {page}");
    clear(&linear_recorded);
    let response = form(
        &router,
        "/issues/create",
        "kind=linear&scope=ENG&title=New+ticket&body=Details&label=bug&assignee=u1".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let joined = recorded_text(&linear_recorded);
    assert!(joined.contains("T3IssueCreate"), "{joined}");
    assert!(joined.contains("\"labelIds\":[\"l1\"]"), "{joined}");
    assert!(joined.contains("\"assigneeId\":\"u1\""), "{joined}");
    assert!(
        response.headers()[header::LOCATION].to_str()?.contains("key=ENG-5"),
        "{response:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn issues_bindings_connect_bind_and_list_over_loopback_stubs() -> Result<()> {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn start_http_stub<F>(handler: F) -> (String, Arc<Mutex<Vec<String>>>)
    where
        F: Fn(&str, &str, &str) -> (u16, Value) + Send + Sync + 'static,
    {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stub");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let recorded: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_clone = recorded.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::from_std(listener).expect("tokio listener");
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        continue;
                    };
                    let recorded = recorded_clone.clone();
                    let handler = handler.clone();
                    tokio::spawn(async move {
                        let mut buf: Vec<u8> = Vec::new();
                        let mut chunk = [0u8; 8192];
                        let header_end = loop {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    buf.extend_from_slice(&chunk[..n]);
                                    if let Some(pos) =
                                        buf.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        break pos;
                                    }
                                    if buf.len() > 1_048_576 {
                                        return;
                                    }
                                }
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                        let mut lines = head.lines();
                        let request_line = lines.next().unwrap_or_default().to_string();
                        let mut parts = request_line.split_whitespace();
                        let method = parts.next().unwrap_or_default().to_string();
                        let target = parts.next().unwrap_or_default().to_string();
                        let mut content_length: usize = 0;
                        for line in lines {
                            if let Some((key, value)) = line.split_once(':') {
                                if key.trim().eq_ignore_ascii_case("content-length") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        while buf.len() - (header_end + 4) < content_length {
                            match stream.read(&mut chunk).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let body =
                            String::from_utf8_lossy(&buf[header_end + 4..]).to_string();
                        recorded
                            .lock()
                            .expect("lock")
                            .push(format!("{method} {target} {body}"));
                        let (status, value) = handler(&method, &target, &body);
                        let payload = if status == 204 {
                            String::new()
                        } else {
                            value.to_string()
                        };
                        let reason = if status == 204 {
                            "No Content"
                        } else if status >= 400 {
                            "Error"
                        } else {
                            "OK"
                        };
                        let head = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(payload.as_bytes()).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
        });
        (format!("http://{addr}"), recorded)
    }

    let user = json!({
        "id": "u1", "name": "Ada Lovelace", "displayName": "ada",
        "email": "ada@example.com", "avatarUrl": null
    });
    let linear_issue = json!({
        "id": "issue-uuid-1", "identifier": "ENG-12", "number": 12,
        "title": "Fix the frobnicate",
        "url": "https://linear.app/acme/issue/ENG-12/fix-the-frobnicate",
        "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z",
        "completedAt": null, "canceledAt": null,
        "state": { "id": "s1", "name": "Todo", "type": "unstarted", "position": 1.0 },
        "team": { "key": "ENG" },
        "creator": user.clone(), "botActor": null, "assignee": user.clone(),
        "labels": { "nodes": [{ "id": "l1", "name": "bug", "color": "#ff0000" }] }
    });
    let (linear_base, _linear_recorded) = start_http_stub({
        let user = user.clone();
        let linear_issue = linear_issue.clone();
        move |_method, _target, body| {
            if body.contains("T3Issues") {
                if body.contains("\"after\":\"cur-2\"") || body.contains("\"after\": \"cur-2\"") {
                    (
                        200,
                        json!({
                            "data": { "issues": {
                                "nodes": [],
                                "pageInfo": { "hasNextPage": false, "endCursor": null }
                            } }
                        }),
                    )
                } else {
                    (
                        200,
                        json!({
                            "data": { "issues": {
                                "nodes": [linear_issue.clone()],
                                "pageInfo": { "hasNextPage": true, "endCursor": "cur-2" }
                            } }
                        }),
                    )
                }
            } else {
                (
                    200,
                    json!({
                        "data": {
                            "viewer": user.clone(),
                            "organization": { "urlKey": "acme" },
                            "teams": { "nodes": [{ "id": "t1", "key": "ENG", "name": "Engineering" }] }
                        }
                    }),
                )
            }
        }
    });
    let jira_user = json!({
        "accountId": "u-ada", "displayName": "Ada Lovelace",
        "emailAddress": "ada@example.com", "accountType": "atlassian",
        "avatarUrls": { "48x48": "https://example.invalid/ada.png" }
    });
    let (jira_base, _jira_recorded) = start_http_stub({
        let jira_user = jira_user.clone();
        move |_method, target, _body| {
            if target.contains("/myself") {
                (200, jira_user.clone())
            } else if target.contains("/project") {
                (
                    200,
                    json!({
                        "values": [{ "key": "ENG", "name": "Engineering" }],
                        "total": 1
                    }),
                )
            } else {
                (404, json!({ "errorMessages": ["unexpected"] }))
            }
        }
    });

    // No Linear token in env: connect supplies (and stores) it. The API
    // URL env still points the driver at the loopback stub.
    let _guard = FixtureEnvGuard::set(&[(
        "WORKBENCH_LINEAR_API_URL",
        format!("{linear_base}/graphql").into(),
    )]);

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        use futures_util::StreamExt as _;
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        use futures_util::SinkExt as _;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        let reply = recv_json(socket).await?;
        assert_eq!(reply["requestId"], id, "{reply}");
        Ok(reply)
    }
    fn success(reply: &Value) -> Result<Value> {
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        Ok(reply["exit"]["value"].clone())
    }
    fn failure(reply: &Value) -> String {
        assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
        reply.to_string()
    }
    let project_id = project.id.to_string();

    // Nothing connected yet.
    let value = success(&request(&mut socket, 1, "issueTrackers.list", json!({})).await?)?;
    assert_eq!(value["trackers"][0]["tracker"], "linear");
    assert_eq!(value["trackers"][0]["connected"], false);
    assert_eq!(value["accounts"], json!([]));
    assert_eq!(value["bindings"], json!({}));

    // Connect stores the credential after probing it.
    let value = success(
        &request(
            &mut socket,
            2,
            "issueTrackers.connect",
            json!({ "tracker": "linear", "token": "lin-token-1" }),
        )
        .await?,
    )?;
    assert_eq!(value["connected"], true, "{value}");
    assert_eq!(value["scopes"][0]["key"], "ENG");
    assert_eq!(value["credential"]["label"], "Personal API key");
    // Reconnecting the first account with the same credential is fine;
    // adding it as a second account is refused.
    let value = success(
        &request(
            &mut socket,
            3,
            "issueTrackers.connect",
            json!({ "tracker": "linear", "token": "lin-token-1" }),
        )
        .await?,
    )?;
    assert_eq!(value["connected"], true);
    let refused = failure(
        &request(
            &mut socket,
            4,
            "issueTrackers.connect",
            json!({ "tracker": "linear", "token": "lin-token-1", "addAccount": true }),
        )
        .await?,
    );
    assert!(refused.contains("already connected as another account"), "{refused}");
    let value = success(
        &request(
            &mut socket,
            5,
            "issueTrackers.connect",
            json!({ "tracker": "linear", "token": "lin-token-2", "addAccount": true }),
        )
        .await?,
    )?;
    assert_eq!(value["connected"], true);
    assert!(value["accountId"].as_str().is_some_and(|id| !id.is_empty()), "{value}");

    // Jira requires its site + email fields before probing.
    let refused = failure(
        &request(
            &mut socket,
            6,
            "issueTrackers.connect",
            json!({ "tracker": "jira", "token": "jir-token" }),
        )
        .await?,
    );
    assert!(refused.contains("needs its site too"), "{refused}");
    let value = success(
        &request(
            &mut socket,
            7,
            "issueTrackers.connect",
            json!({ "tracker": "jira", "token": "jir-token", "fields": { "site": jira_base, "email": "ada@example.com" } }),
        )
        .await?,
    )?;
    assert_eq!(value["connected"], true, "{value}");
    assert_eq!(value["account"], "Ada Lovelace");
    assert_eq!(value["scopes"][0]["key"], "ENG");

    // Bind the project, then list through the binding.
    let value = success(
        &request(
            &mut socket,
            8,
            "issueTrackers.bindProject",
            json!({ "projectId": project_id, "binding": { "tracker": "linear", "scope": "ENG" } }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);
    let refused = failure(
        &request(
            &mut socket,
            9,
            "issueTrackers.bindProject",
            json!({ "projectId": project_id, "binding": { "tracker": "linear", "accountId": "nope", "scope": "ENG" } }),
        )
        .await?,
    );
    assert!(refused.contains("not saved on the server"), "{refused}");
    let refused = failure(
        &request(
            &mut socket,
            10,
            "issueTrackers.bindProject",
            json!({ "projectId": project_id, "binding": { "tracker": "trello", "scope": "ENG" } }),
        )
        .await?,
    );
    assert!(refused.contains("no such issue tracker"), "{refused}");

    let value = success(
        &request(
            &mut socket,
            11,
            "issues.list",
            json!({ "state": "open" }),
        )
        .await?,
    )?;
    assert_eq!(value["entries"].as_array().expect("entries").len(), 1, "{value}");
    assert_eq!(value["entries"][0]["key"], "ENG-12");
    assert_eq!(value["entries"][0]["projectId"], project_id);
    assert_eq!(value["entries"][0]["projectTitle"], "Demo");
    assert_eq!(value["entries"][0]["scope"], "ENG");
    assert_eq!(value["trackers"][0]["host"], "linear.app");
    assert_eq!(value["trackers"][0]["projectCount"], 1);
    assert_eq!(value["trackers"][0]["configured"], true);
    assert_eq!(value["scopes"][0]["scope"], "ENG");
    assert_eq!(value["nextCursors"]["linear.app eng"], "cur-2", "{value}");
    assert_eq!(value["viewers"], json!({}));

    // Continuation reads only the named scope, past its cursor.
    let value = success(
        &request(
            &mut socket,
            12,
            "issues.list",
            json!({ "state": "open", "cursors": { "linear.app eng": "cur-2" } }),
        )
        .await?,
    )?;
    assert_eq!(value["entries"], json!([]), "{value}");
    assert_eq!(value["nextCursors"], json!({}));

    // Narrowed involvement resolves the signed-in viewer per host.
    let value = success(
        &request(
            &mut socket,
            13,
            "issues.list",
            json!({ "state": "open", "involvement": "assigned" }),
        )
        .await?,
    )?;
    assert_eq!(value["viewers"], json!({ "linear.app": "ada" }), "{value}");
    assert_eq!(value["entries"].as_array().expect("entries").len(), 1);

    // Connection list reflects stored accounts + the binding; stored
    // credentials never appear in it.
    let value = success(&request(&mut socket, 14, "issueTrackers.list", json!({})).await?)?;
    assert_eq!(value["trackers"][0]["connected"], true, "{value}");
    assert_eq!(value["accounts"].as_array().expect("accounts").len(), 1);
    assert_eq!(
        value["bindings"][project_id.clone()]["scope"],
        "ENG"
    );
    assert!(!value.to_string().contains("lin-token"), "{value}");

    // Additional scopes read alongside the binding scope.
    let value = success(
        &request(
            &mut socket,
            15,
            "issueTrackers.bindProject",
            json!({ "projectId": project_id, "binding": { "tracker": "linear", "scope": "ENG", "additionalScopes": ["OPS"] } }),
        )
        .await?,
    )?;
    assert_eq!(value, Value::Null);
    let value = success(
        &request(
            &mut socket,
            16,
            "issues.list",
            json!({ "state": "open" }),
        )
        .await?,
    )?;
    assert_eq!(value["entries"].as_array().expect("entries").len(), 2, "{value}");
    assert_eq!(value["scopes"].as_array().expect("scopes").len(), 2);

    // Disconnecting the first account clears its credential + bindings;
    // the added account survives.
    let value = success(
        &request(
            &mut socket,
            17,
            "issueTrackers.connect",
            json!({ "tracker": "linear", "token": Value::Null }),
        )
        .await?,
    )?;
    assert_eq!(value["connected"], false, "{value}");
    let value = success(&request(&mut socket, 18, "issueTrackers.list", json!({})).await?)?;
    assert_eq!(value["trackers"][0]["connected"], false, "{value}");
    assert_eq!(value["bindings"], json!({}), "{value}");
    assert_eq!(value["accounts"].as_array().expect("accounts").len(), 1);
    assert!(!value.to_string().contains("lin-token"), "{value}");

    serve.abort();
    Ok(())
}

#[tokio::test]
async fn appearance_preference_changes_the_workspace_theme_cookie() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let router = app(&directory, None, None)?;
    let changed = form(&router, "/settings/appearance", "theme=dark".into()).await?;
    assert_eq!(changed.status(), StatusCode::SEE_OTHER);
    let cookie = changed.headers()[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap();
    assert_eq!(cookie, "workbench_theme=dark");
    let response = router
        .oneshot(
            Request::get("/")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert!(
        text(response)
            .await?
            .contains(r#"data-appearance-mode="dark""#)
    );
    Ok(())
}

#[tokio::test]
async fn appearance_width_and_glass_preferences_persist_and_about_rows_render() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let router = app(&directory, None, None)?;

    let page = text(get(&router, "/settings/appearance").await?).await?;
    assert!(page.contains("Chat width"), "{page}");
    assert!(page.contains("Glass opacity"), "{page}");
    assert!(
        page.contains("src=\"/workbench-appearance.js\""),
        "appearance script tag: {page}"
    );
    let appearance_js = text(get(&router, "/workbench-appearance.js").await?).await?;
    assert!(
        appearance_js.contains("workbench_chat_width")
            && appearance_js.contains("workbench_theme_halves"),
        "{appearance_js}"
    );
    assert!(page.contains("<option value=\"wide\""), "{page}");

    let changed = form(&router, "/settings/appearance", "chat_width=wide".into()).await?;
    assert_eq!(changed.status(), StatusCode::SEE_OTHER, "{changed:?}");
    let cookie = changed.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.contains("workbench_chat_width=wide"), "{cookie}");

    let changed = form(&router, "/settings/appearance", "glass_opacity=95".into()).await?;
    assert_eq!(changed.status(), StatusCode::SEE_OTHER, "{changed:?}");
    let cookie = changed.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.contains("workbench_glass_opacity=95"), "{cookie}");

    // The saved prefs prefill the form on the next render.
    let response = router
        .clone()
        .oneshot(
            Request::get("/settings/appearance")
                .header(header::HOST, "127.0.0.1:7878")
                .header(
                    header::COOKIE,
                    "workbench_chat_width=wide; workbench_glass_opacity=95",
                )
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(page.contains("<option value=\"wide\" selected>"), "{page}");
    assert!(page.contains("value=\"95\""), "{page}");

    // Invalid values are refused with the page, not persisted.
    for body in ["chat_width=huge", "glass_opacity=10", "glass_opacity=abc"] {
        let rejected = form(&router, "/settings/appearance", body.into()).await?;
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{body}");
    }

    // About: version, welcome and legal rows.
    let page = text(get(&router, "/settings/about").await?).await?;
    assert!(page.contains("Welcome page"), "{page}");
    assert!(page.contains("Privacy policy"), "{page}");
    assert!(page.contains("View licenses"), "{page}");
    assert!(page.contains(env!("CARGO_PKG_VERSION")), "{page}");
    Ok(())
}

#[tokio::test]
async fn appearance_remainder_preferences_persist_and_apply() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let router = app(&directory, None, None)?;

    let page = text(get(&router, "/settings/appearance").await?).await?;
    for needle in [
        "Contrast",
        "HTML preview width",
        "Match chat (default)",
        "Effort display",
        "Math rendering",
        "Panel animation duration",
        "Environment identification",
        "Composer context",
        "Typography",
        "Interface font",
        "Prompt font",
        "Code font",
        "Terminal font",
        "Font smoothing",
        "<option value=\"full\"",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    // The appearance script is external (the shells' CSP refuses
    // inline scripts); its consumers ride the served asset.
    let appearance_js = text(get(&router, "/workbench-appearance.js").await?).await?;
    for needle in [
        "workbench_appearance_contrast",
        "workbench_font_size_interface",
        "envIdentification",
    ] {
        assert!(appearance_js.contains(needle), "missing {needle}: {appearance_js}");
    }

    let post = |body: String| {
        let router = router.clone();
        async move { form(&router, "/settings/appearance", body).await }
    };
    let cookie_of = |response: &axum::response::Response, needle: &str| -> bool {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|cookie| cookie.contains(needle))
    };

    // Chat width takes upstream's full literal now.
    let response = post("chat_width=full".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(cookie_of(&response, "workbench_chat_width=full"));

    let response = post("appearance_contrast=150".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(cookie_of(&response, "workbench_appearance_contrast=150"));
    let response = post("appearance_contrast=10".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("html_preview_width=wide".into()).await?;
    assert!(cookie_of(&response, "workbench_html_preview_width=wide"));
    let response = post("html_preview_width=huge".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("effort_display=bars".into()).await?;
    assert!(cookie_of(&response, "workbench_effort_display=bars"));
    let response = post("effort_display=stars".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("appearance_row=math&math_rendering=on".into()).await?;
    assert!(cookie_of(&response, "workbench_math_rendering=1"));
    let response = post("appearance_row=math".into()).await?;
    assert!(cookie_of(&response, "workbench_math_rendering=0"));
    let response = post("panel_animation_ms=250".into()).await?;
    assert!(cookie_of(&response, "workbench_panel_animation_ms=250"));
    let response = post("panel_animation_ms=999".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("env_identification=pill".into()).await?;
    assert!(cookie_of(&response, "workbench_env_identification=pill"));
    let response = post("env_identification=logo".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("appearance_row=composer&composer_context=on".into()).await?;
    assert!(cookie_of(&response, "workbench_composer_context=1"));

    // Typography: size ranges validate; families are percent-encoded
    // (comma kept, space encoded) and capped at 200 chars upstream.
    let response =
        post("font_size_interface=18&font_family_sans=Georgia, serif".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(cookie_of(&response, "workbench_font_size_interface=18"));
    assert!(cookie_of(&response, "Georgia,%20serif"));
    let response = post("font_size_code=99&font_family_code=".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let long_family = "x".repeat(201);
    let response = post(format!("font_size_code=13&font_family_code={long_family}")).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("appearance_row=smoothing".into()).await?;
    assert!(cookie_of(&response, "workbench_font_smoothing=0"));

    // Prefilled values round-trip through cookies on the next render.
    let response = router
        .clone()
        .oneshot(
            Request::get("/settings/appearance")
                .header(header::HOST, "127.0.0.1:7878")
                .header(
                    header::COOKIE,
                    "workbench_appearance_contrast=150; workbench_font_size_interface=18; workbench_env_identification=pill",
                )
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(page.contains("value=\"150\""), "{page}");
    assert!(page.contains("value=\"18\""), "{page}");
    assert!(page.contains("<option value=\"pill\" selected>"), "{page}");

    // The stylesheet carries the pill + contrast consumers the script drives.
    let css = text(get(&router, "/workbench.css").await?).await?;
    assert!(css.contains("env-version-pill"), "{css}");
    assert!(css.contains("--appearance-contrast-border-boost"), "{css}");
    assert!(css.contains("--html-preview-max-width"), "{css}");
    Ok(())
}

#[tokio::test]
async fn appearance_theme_library_sidebar_layout_effort_and_math() -> Result<()> {
    fn pct(value: &str) -> String {
        let mut out = String::new();
        for byte in value.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
                out.push(byte as char);
            } else {
                out.push_str(&format!("%{byte:02X}"));
            }
        }
        out
    }
    fn cookie_pair(response: &Response, name: &str) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .filter_map(|cookie| cookie.split(';').next())
            .find(|pair| pair.starts_with(&format!("{name}=")))
            .map(str::to_string)
    }
    async fn get_cookies(router: &Router, path: &str, cookies: &[String]) -> Result<Response> {
        Ok(router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookies.join("; "))
                    .body(Body::empty())?,
            )
            .await?)
    }
    async fn post_cookies(
        router: &Router,
        path: &str,
        body: String,
        cookies: &[String],
    ) -> Result<Response> {
        Ok(router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::ORIGIN, "http://127.0.0.1:7878")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, cookies.join("; "))
                    .body(Body::from(body))?,
            )
            .await?)
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Theme thread".into(),
            provider: "codex".into(),
            model: Some("gpt-test".into()),
            writable: true,
        },
    )?;
    store.link_pull_request_with_url(
        thread.id,
        "github.com",
        "o/r",
        42,
        "https://example.com/pr/42",
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    // --- Theme library renders with upstream's cards -------------------
    let page = text(get(&router, "/settings/appearance").await?).await?;
    for needle in [
        "Themes",
        "Create theme",
        "Add theme",
        "Gravel",
        "T3 Chat",
        "Grove",
        "Ocean",
        "Ember",
        "Iris",
        "data-theme-library-card",
        "Sidebar thread rows",
        "Customize",
        "Fit each thread",
        "Same height",
        "Add dynamic workflows to mobile",
        "Search community themes",
        "OR IMPORT A FILE",
        "Drop Gravel or VS Code .json files",
        "Theme JSON",
        "Dracula",
        "Catppuccin",
        "Tokyo Night",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    assert_eq!(page.matches("data-theme-library-card").count(), 6, "{page}");
    let appearance_js = text(get(&router, "/workbench-appearance.js").await?).await?;
    assert!(appearance_js.contains("workbench_theme_halves"), "{appearance_js}");
    assert!(appearance_js.contains("workbench_custom_themes"), "{appearance_js}");
    assert!(appearance_js.contains("\"grove\""), "{appearance_js}");

    // --- Selecting a built-in half persists ---------------------------
    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-half&theme_id=grove&theme_half=dark".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert_eq!(
        cookie_pair(&response, "workbench_theme_halves").as_deref(),
        Some("workbench_theme_halves=light:default,dark:grove")
    );
    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-half&theme_id=nope&theme_half=dark".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // --- Create a custom theme -----------------------------------------
    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-create&theme_name=Rosewood&theme_appearance=light&theme_background=%23fcfcfc&theme_accent=%231b4ed8"
            .into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie = cookie_pair(&response, "workbench_custom_themes")
        .expect("custom themes cookie");
    assert!(customs_cookie.contains("rosewood"), "{customs_cookie}");
    assert!(customs_cookie.contains("Rosewood"), "{customs_cookie}");
    assert_eq!(
        cookie_pair(&response, "workbench_theme_halves").as_deref(),
        Some("workbench_theme_halves=light:rosewood,dark:default")
    );
    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-create&theme_name=&theme_appearance=light&theme_background=%23ffffff&theme_accent=%23000000"
            .into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = text(response).await?;
    assert!(body.contains("Name your theme first."), "{body}");
    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-create&theme_name=Bad&theme_appearance=light&theme_background=url(x)&theme_accent=%23000000"
            .into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // The new card renders, with an edit link that prefills the form.
    let page = text(
        get_cookies(&router, "/settings/appearance", &[customs_cookie.clone()]).await?,
    )
    .await?;
    assert!(page.contains("data-theme-id=\"rosewood\""), "{page}");
    assert!(page.contains("?edit=rosewood"), "{page}");
    let page = text(
        get_cookies(&router, "/settings/appearance?edit=rosewood", &[customs_cookie.clone()])
            .await?,
    )
    .await?;
    assert!(page.contains("Update theme"), "{page}");
    assert!(page.contains("value=\"Rosewood\""), "{page}");

    // --- Import T3 and VS Code theme files ------------------------------
    let t3_json = r##"{"version":1,"name":"Imported Pine","appearance":"dark","colors":{"background":"#101418","accent":"#22c55e","foreground":"#e2e8f0"}}"##;
    let response = post_cookies(
        &router,
        "/settings/appearance",
        format!("appearance_row=theme-import&theme_json={}", pct(t3_json)),
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie =
        cookie_pair(&response, "workbench_custom_themes").expect("custom themes cookie");
    assert!(customs_cookie.contains("imported-pine"), "{customs_cookie}");

    let vscode_json = r##"{"name":"night-owl-theme","type":"dark","colors":{"editor.background":"#0b1220","editor.foreground":"#d6deeb","sideBar.background":"#0d1526","button.background":"#7fdbca"}}"##;
    let response = post_cookies(
        &router,
        "/settings/appearance",
        format!("appearance_row=theme-import&theme_json={}", pct(vscode_json)),
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie =
        cookie_pair(&response, "workbench_custom_themes").expect("custom themes cookie");
    assert!(customs_cookie.contains("night-owl-theme-vscode"), "{customs_cookie}");
    assert!(customs_cookie.contains("Night%20Owl%20Theme"), "{customs_cookie}");

    for (json, needle) in [
        ("not json", "That theme file is not valid JSON."),
        ("[1,2]", "Theme files must contain a JSON object."),
        (
            r##"{"name":"x","colors":{"editor.foreground":"#ffffff"}}"##,
            "editor.background",
        ),
    ] {
        let response = post_cookies(
            &router,
            "/settings/appearance",
            format!("appearance_row=theme-import&theme_json={}", pct(json)),
            &[customs_cookie.clone()],
        )
        .await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{json}");
        let body = text(response).await?;
        assert!(body.contains(needle), "{needle}: {body}");
    }

    // --- Duplicate, update, export, remove -------------------------------
    let response = post_cookies(
        &router,
        "/settings/appearance",
        "appearance_row=theme-duplicate&theme_id=ocean".into(),
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie =
        cookie_pair(&response, "workbench_custom_themes").expect("custom themes cookie");
    assert!(customs_cookie.contains("ocean-1"), "{customs_cookie}");

    let response = get_cookies(
        &router,
        "/settings/appearance/theme-export?id=grove",
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()[header::CONTENT_DISPOSITION]
        .to_str()?
        .contains("grove.json"));
    let exported = text(response).await?;
    assert!(exported.contains("\"Grove\""), "{exported}");
    assert!(exported.contains("oklch"), "{exported}");

    let response = post_cookies(
        &router,
        "/settings/appearance",
        "appearance_row=theme-update&theme_edit_id=rosewood&theme_name=Rosewood%20Two&theme_appearance=dark&theme_background=%23111111&theme_accent=%23ff0000".into(),
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie =
        cookie_pair(&response, "workbench_custom_themes").expect("custom themes cookie");
    assert!(customs_cookie.contains("Rosewood%20Two"), "{customs_cookie}");

    let response = post_cookies(
        &router,
        "/settings/appearance",
        "appearance_row=theme-remove&theme_id=rosewood".into(),
        &[customs_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let customs_cookie =
        cookie_pair(&response, "workbench_custom_themes").expect("custom themes cookie");
    assert!(!customs_cookie.contains("rosewood"), "{customs_cookie}");

    // --- Sidebar layout: move branch visible, title wrap, same height ----
    let sidebar_body = concat!(
        "appearance_row=sidebar-layout&sidebar_row_height=same",
        "&sbl_project_icon=top&sbp_project_icon=1",
        "&sbl_project_name=top&sbp_project_name=2",
        "&sbl_time_status=top&sbp_time_status=3",
        "&sbl_title=middle&sbf_title=wrap&sbp_title=1",
        "&sbl_environment=bottom&sbf_environment=compact&sbp_environment=1",
        "&sbl_terminals=bottom&sbp_terminals=2",
        "&sbl_subagents=bottom&sbp_subagents=3",
        "&sbl_pull_request=bottom&sbp_pull_request=4",
        "&sbl_issues=bottom&sbp_issues=5",
        "&sbl_provider=bottom&sbp_provider=6",
        "&sbl_branch=bottom&sbf_branch=wide&sbp_branch=7",
    );
    let response = form(&router, "/settings/appearance", sidebar_body.into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let layout_cookie =
        cookie_pair(&response, "workbench_sidebar_row_layout").expect("layout cookie");
    let thread_page = text(
        get_cookies(&router, &format!("/?thread={}", thread.id), &[layout_cookie.clone()])
            .await?,
    )
    .await?;
    assert!(thread_page.contains("sidebar-rows-same"), "{thread_page}");
    assert!(thread_page.contains("thread-item-title is-wrap"), "{thread_page}");
    assert!(thread_page.contains("data-sidebar-token=\"pullRequest\""), "{thread_page}");
    assert!(thread_page.contains(">42<") || thread_page.contains("42"), "{thread_page}");
    assert!(thread_page.contains("data-sidebar-token=\"environment\""), "{thread_page}");

    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=sidebar-layout&sbl_title=sideways".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = post_cookies(
        &router,
        "/settings/appearance",
        "appearance_row=sidebar-reset".into(),
        &[layout_cookie.clone()],
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        cookie_pair(&response, "workbench_sidebar_row_layout").as_deref(),
        Some("workbench_sidebar_row_layout=")
    );

    // --- Effort picker + bars consumer ----------------------------------
    let response = form(
        &router,
        &format!("/thread/{}/settings", thread.id),
        "title=Theme+thread&provider=codex&model=gpt-test&effort=high".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let thread_page = text(get(&router, &format!("/?thread={}", thread.id)).await?).await?;
    assert!(thread_page.contains("data-effort-level=\"high\""), "{thread_page}");
    assert!(thread_page.contains("value=\"gpt-test\""), "{thread_page}");
    assert!(thread_page.contains("<option value=\"high\" selected>"), "{thread_page}");
    let css = text(get(&router, "/workbench.css").await?).await?;
    assert!(css.contains("[data-effort-level=\"high\"]"), "{css}");
    assert!(css.contains("data-effort-display=\"bars\""), "{css}");
    let response = form(
        &router,
        &format!("/thread/{}/settings", thread.id),
        "title=Theme+thread&provider=codex&model=gpt-test&effort=turbo".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    // --- Thread-details sections follow the toggles ----------------------
    let page = text(
        get_cookies(
            &router,
            &format!("/?thread={}", thread.id),
            &["workbench_thread_details=environment,tasks,machineLoad".to_string()],
        )
        .await?,
    )
    .await?;
    assert!(page.contains("data-thread-detail=\"tasks\""), "{page}");
    assert!(page.contains("data-thread-detail=\"machineLoad\""), "{page}");
    assert!(!page.contains("data-thread-detail=\"servers\""), "{page}");
    let page = text(
        get_cookies(
            &router,
            &format!("/?thread={}", thread.id),
            &["workbench_thread_details=environment".to_string()],
        )
        .await?,
    )
    .await?;
    assert!(!page.contains("data-thread-detail=\"tasks\""), "{page}");

    Ok(())
}

#[tokio::test]
async fn appearance_vsx_search_and_import_over_loopback_stub() -> Result<()> {
    fn crc32(data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (index, entry) in table.iter_mut().enumerate() {
            let mut crc = index as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { 0xedb8_8320 ^ (crc >> 1) } else { crc >> 1 };
            }
            *entry = crc;
        }
        let mut crc = 0xffff_ffffu32;
        for byte in data {
            crc = table[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
        }
        crc ^ 0xffff_ffff
    }
    fn stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out: Vec<u8> = Vec::new();
        let mut central: Vec<u8> = Vec::new();
        for (name, data) in entries {
            let crc = crc32(data);
            let offset = out.len() as u32;
            let push_u16 = |buffer: &mut Vec<u8>, value: u16| buffer.extend_from_slice(&value.to_le_bytes());
            let push_u32 = |buffer: &mut Vec<u8>, value: u32| buffer.extend_from_slice(&value.to_le_bytes());
            push_u32(&mut out, 0x0403_4b50);
            push_u16(&mut out, 20);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u16(&mut out, 0);
            push_u32(&mut out, crc);
            push_u32(&mut out, data.len() as u32);
            push_u32(&mut out, data.len() as u32);
            push_u16(&mut out, name.len() as u16);
            push_u16(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            push_u32(&mut central, 0x0201_4b50);
            push_u16(&mut central, 20);
            push_u16(&mut central, 20);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, crc);
            push_u32(&mut central, data.len() as u32);
            push_u32(&mut central, data.len() as u32);
            push_u16(&mut central, name.len() as u16);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u16(&mut central, 0);
            push_u32(&mut central, 0);
            push_u32(&mut central, offset);
            central.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&central);
        let push_u16 = |buffer: &mut Vec<u8>, value: u16| buffer.extend_from_slice(&value.to_le_bytes());
        let push_u32 = |buffer: &mut Vec<u8>, value: u32| buffer.extend_from_slice(&value.to_le_bytes());
        push_u32(&mut out, 0x0605_4b50);
        push_u16(&mut out, 0);
        push_u16(&mut out, 0);
        push_u16(&mut out, entries.len() as u16);
        push_u16(&mut out, entries.len() as u16);
        push_u32(&mut out, central.len() as u32);
        push_u32(&mut out, cd_offset);
        push_u16(&mut out, 0);
        out
    }

    let manifest = br#"{"contributes":{"themes":[{"label":"Dracula X","path":"./themes/dracula.json"}]}}"#;
    let dracula = br##"{"include":"./base.json","colors":{"editor.background":"#282a36","editor.foreground":"#f8f8f2","button.background":"#bd93f9"}}"##;
    let base = br##"{"colors":{"sideBar.background":"#21222c","editorWidget.background":"#21222c"}}"##;
    let vsix = stored_zip(&[
        ("extension/package.json", manifest.as_slice()),
        ("extension/themes/dracula.json", dracula.as_slice()),
        ("extension/themes/base.json", base.as_slice()),
    ]);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base_url = format!("http://{}", listener.local_addr()?);
    let stub = Router::new()
        .route(
            "/api/-/search",
            axum::routing::get(axum::Json(json!({
                "extensions": [{
                    "namespace": "acme",
                    "name": "dracula-x",
                    "displayName": "Dracula X",
                    "downloadCount": 5
                }]
            }))),
        )
        .route(
            "/api/acme/dracula-x",
            axum::routing::get({
                let base_url = base_url.clone();
                move || {
                    let base_url = base_url.clone();
                    async move {
                        axum::Json(json!({
                            "license": "MIT",
                            "files": { "download": format!("{base_url}/dl/theme.vsix") }
                        }))
                    }
                }
            }),
        )
        .route(
            "/dl/theme.vsix",
            axum::routing::get({
                let vsix = vsix.clone();
                move || async move { vsix }
            }),
        );
    tokio::spawn(async move {
        let _ = axum::serve(listener, stub).await;
    });

    // SAFETY: this test is the only writer of this variable, and it
    // removes it again before returning.
    unsafe {
        std::env::set_var("WORKBENCH_OPENVSX_BASE_URL", &base_url);
    }
    let directory = tempfile::tempdir()?;
    let router = app(&directory, None, None)?;

    let response = get(&router, "/settings/appearance/vsx-search?q=Dracula").await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let found = text(response).await?;
    assert!(found.contains("acme.dracula-x"), "{found}");
    assert!(found.contains("Dracula X"), "{found}");

    let response = form(
        &router,
        "/settings/appearance",
        "appearance_row=theme-import-vsx&theme_vsx_id=acme.dracula-x".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let cookies: Vec<String> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|cookie| cookie.split(';').next().map(str::to_string))
        .collect();
    assert!(cookies.iter().any(|cookie| cookie.contains("Dracula%20X")), "{cookies:?}");
    assert!(
        cookies.iter().any(|cookie| cookie.contains("%2321222c")),
        "include-resolved sidebar color missing: {cookies:?}"
    );
    // SAFETY: see the set_var above; no other thread reads the
    // variable concurrently in this suite.
    unsafe {
        std::env::remove_var("WORKBENCH_OPENVSX_BASE_URL");
    }
    Ok(())
}

#[tokio::test]
async fn settings_search_scope_thread_details_and_project_filter() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let demo_dir = directory.path().join("demo");
    let other_dir = directory.path().join("other");
    std::fs::create_dir_all(&demo_dir)?;
    std::fs::create_dir_all(&other_dir)?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(demo_dir.to_str().unwrap(), "Demo")?;
    let other = store.add_project(other_dir.to_str().unwrap(), "Other")?;
    assert_ne!(project.id, other.id);
    let make_thread = |project_id: i64, cwd: &str, title: &str| -> Result<()> {
        let _thread = store.add_thread(
            project_id,
            cwd,
            &workbench::store::ThreadSettings {
                title: title.to_string(),
                provider: "codex".to_string(),
                model: None,
                writable: true,
            },
        )?;
        Ok(())
    };
    let _thread_a = make_thread(project.id, demo_dir.to_str().unwrap(), "Alpha thread")?;
    let _thread_b = make_thread(other.id, other_dir.to_str().unwrap(), "Beta thread")?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    // Shell: cross-page search index + scope form on every page.
    let page = text(get(&router, "/settings/general").await?).await?;
    assert!(page.contains("id=\"settings-search-index\""), "{page}");
    assert!(page.contains("\"href\":\"/settings/appearance\""), "{page}");
    assert!(page.contains("\"title\":\"Contrast\""), "{page}");
    assert!(page.contains("class=\"settings-scope\""), "{page}");
    assert!(page.contains("name=\"environment\""), "{page}");
    assert!(page.contains("name=\"project\""), "{page}");
    assert!(page.contains(">Demo</option>"), "{page}");

    let script = text(get(&router, "/workbench-settings.js").await?).await?;
    assert!(script.contains("settings-search-index"), "{script}");
    assert!(script.contains("Other settings pages"), "{script}");
    assert!(script.contains("initialQuery"), "{script}");

    // Project scope narrows the Threads page rows.
    let page = text(
        get(
            &router,
            &format!("/settings/threads?project={}", other.id),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("Beta thread"), "{page}");
    assert!(!page.contains("Alpha thread"), "{page}");
    let page = text(get(&router, "/settings/threads").await?).await?;
    assert!(page.contains("Alpha thread") && page.contains("Beta thread"), "{page}");

    // Thread-details visibility persists as a cookie (enabled ids only).
    let changed = form(
        &router,
        "/settings/appearance",
        "appearance_row=thread-details&td_environment=on&td_changes=on".into(),
    )
    .await?;
    assert_eq!(changed.status(), StatusCode::SEE_OTHER, "{changed:?}");
    let cookie = changed.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(
        cookie.contains("workbench_thread_details=environment,changes"),
        "{cookie}"
    );
    let changed = form(&router, "/settings/appearance", "appearance_row=thread-details".into()).await?;
    assert_eq!(changed.status(), StatusCode::SEE_OTHER, "{changed:?}");
    let cookie = changed.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.contains("workbench_thread_details=;"), "{cookie}");

    // The draft inspector honours it: scripts hidden, environment shown.
    let draft = get(&router, &format!("/new?project={}", project.id)).await?;
    assert_eq!(draft.status(), StatusCode::SEE_OTHER, "{draft:?}");
    let location = draft.headers()[header::LOCATION].to_str()?.to_string();
    let response = router
        .clone()
        .oneshot(
            Request::get(&location)
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, "workbench_thread_details=environment")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(!page.contains("Add project script"), "{page}");
    assert!(page.contains("inspector-path"), "{page}");
    let response = router
        .clone()
        .oneshot(
            Request::get(&location)
                .header(header::HOST, "127.0.0.1:7878")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(page.contains("Add project script"), "{page}");
    Ok(())
}

#[tokio::test]
async fn browser_settings_search_engine_agent_access_and_desktop_rows() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/browser").await?).await?;
    for needle in [
        "Agent browser access",
        "Allow agents to use the shared browser. Projects can override it.",
        "Search engine",
        "DuckDuckGo",
        "Brave Search",
        "Only available in the desktop app.",
        "Browser profiles",
        "Open links in",
        "Auto-show floating preview",
        "Default browser viewport",
        "Default browser zoom",
        "Default browser appearance",
        "Browser recording frame rate",
        "Show key presses in recordings",
        "Headless browser capture",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    // The stale "interactive sessions do not exist" copy is gone.
    assert!(!page.contains("do not exist in the Rust build"), "{page}");

    let post = |body: String| {
        let router = router.clone();
        async move { form(&router, "/settings/browser", body).await }
    };
    let cookie_of = |response: &axum::response::Response, needle: &str| -> bool {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|cookie| cookie.contains(needle))
    };

    // Agent access persists the server setting (default on).
    let response = post("section=agent".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.unwrap_or_default();
    assert!(saved.contains("\"enableAgentBrowserAccess\":false"), "{saved}");
    let response = post("section=agent&agent_access=on".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.unwrap_or_default();
    assert!(saved.contains("\"enableAgentBrowserAccess\":true"), "{saved}");

    // Search engine cookie + validation.
    let response = post("section=search&browser_search_engine=google".into()).await?;
    assert!(cookie_of(&response, "workbench_browser_search_engine=google"));
    let response = post("section=search&browser_search_engine=bingx".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("section=search&browser_search_engine=custom".into()).await?;
    assert!(cookie_of(&response, "workbench_browser_search_engine=custom"));

    // Custom URL row appears for the custom engine; an empty template
    // shows upstream's DuckDuckGo-fallback note.
    let page = router
        .clone()
        .oneshot(
            Request::get("/settings/browser")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, "workbench_browser_search_engine=custom")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(page).await?;
    assert!(page.contains("Custom search URL"), "{page}");
    assert!(page.contains("Searches use DuckDuckGo until then"), "{page}");

    let response = post(
        "section=custom&browser_custom_search_url=https%3A%2F%2Fexample.com%2Fsearch%3Fq%3D%25s"
            .into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(cookie_of(&response, "example.com/search?q=%s"));
    let page = router
        .clone()
        .oneshot(
            Request::get("/settings/browser")
                .header(header::HOST, "127.0.0.1:7878")
                .header(
                    header::COOKIE,
                    "workbench_browser_search_engine=custom; workbench_browser_custom_search_url=https://example.com/search?q=%s",
                )
                .body(Body::empty())?,
        )
        .await?;
    let page = text(page).await?;
    assert!(!page.contains("Searches use DuckDuckGo until then"), "{page}");

    let long_url = format!("https://example.com/{}?q=%25s", "x".repeat(2050));
    let response = post(format!("section=custom&browser_custom_search_url={long_url}")).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("section=nope".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    // The browser address bar resolves the configured engine client-side.
    let script = text(get(&router, "/workbench-browser.js").await?).await?;
    assert!(script.contains("duckduckgo: \"https://duckduckgo.com/?q=%s\""), "{script}");
    assert!(script.contains("validSearchTemplate"), "{script}");
    assert!(script.contains("brave: \"https://search.brave.com/search?q=%s\""), "{script}");
    Ok(())
}

#[tokio::test]
async fn cli_imports_t3_backup_idempotently() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let backup = dir.path().join("state.sqlite");
    let source = rusqlite::Connection::open(&backup)?;
    source.execute_batch(
        "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT,
            default_model TEXT, scripts_json TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
        CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, model TEXT,
            branch TEXT, worktree_path TEXT, latest_turn_id TEXT, created_at TEXT, updated_at TEXT, deleted_at TEXT);
        CREATE TABLE projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, turn_id TEXT,
            role TEXT, text TEXT, is_streaming INTEGER, created_at TEXT, updated_at TEXT);
        INSERT INTO projection_projects (project_id, title, workspace_root) VALUES
            ('p1', 'Imported project', '/imported/workspace');
        INSERT INTO projection_threads (thread_id, project_id, title, model, created_at, updated_at)
            VALUES ('t1', 'p1', 'Imported conversation', 'gpt-5.4', '1970-01-01T00:00:01Z', '1970-01-01T00:00:12Z');
        INSERT INTO projection_thread_messages (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
            VALUES ('m1', 't1', 'user', 'Imported user text', 0, '1970-01-01T00:00:11Z', '1970-01-01T00:00:11Z');"
    )?;
    drop(source);
    let data = dir.path().join("data");
    for expected in [1, 0] {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_workbench"))
            .arg("--data-dir")
            .arg(&data)
            .arg("import-t3")
            .arg(&backup)
            .output()
            .await?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let summary: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(summary["threads"], expected);
        assert_eq!(summary["messages"], expected);
    }
    let store = Store::open(&data.join("workbench.sqlite"))?;
    let thread = store.threads(false)?.pop().unwrap();
    let snapshot = store.snapshot(thread.id)?.unwrap();
    assert_eq!(snapshot.messages[0].text, "Imported user text");
    assert_eq!(snapshot.messages[0].created_at, 11);
    assert!(thread.session_id.is_none());
    Ok(())
}

#[tokio::test]
async fn browser_forms_round_trip_to_json_and_escape_workspace_content() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo & docs");
    std::fs::create_dir(&repo)?;
    std::fs::write(
        repo.join("chart.html"),
        "<h1>Local chart</h1><script>1+1</script>",
    )?;
    std::fs::write(
        repo.join("A # notes.txt"),
        "<script>this is a note</script>",
    )?;
    let app = app(&dir, None, None)?;
    let origin = get(&app, "/").await?;
    assert_eq!(origin.status(), StatusCode::OK);

    let mut url = reqwest::Url::parse("http://localhost")?;
    url.query_pairs_mut()
        .append_pair("path", repo.to_str().unwrap())
        .append_pair("name", "<My Project>");
    let response = form(&app, "/project", url.query().unwrap().into()).await?;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        text(response).await?
    );

    let projects: Value =
        serde_json::from_str(&text(get(&app, "/api/v1/projects").await?).await?)?;
    assert_eq!(projects[0]["id"], 1);
    assert_eq!(projects[0]["name"], "<My Project>");
    assert_eq!(projects[0]["path"], repo.to_str().unwrap());

    let response = form(
        &app,
        "/thread",
        "project_id=1&title=Build+Rust&provider=codex&writable=true".into(),
    )
    .await?;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        text(response).await?
    );
    assert_eq!(response.headers()[header::LOCATION], "/?thread=1");
    let page = text(get(&app, "/?thread=1").await?).await?;
    assert!(page.contains("&lt;My Project&gt;"));
    assert!(page.contains("Build Rust"));

    let snapshot: Value =
        serde_json::from_str(&text(get(&app, "/api/v1/threads/1").await?).await?)?;
    assert_eq!(snapshot["thread"]["writable"], true);
    assert!(snapshot["thread"].get("session_id").is_none());
    let status = get(&app, "/thread/1/files?path=A+%23+notes.txt&file=true").await?;
    let file_page = text(status).await?;
    assert!(file_page.contains("&lt;script&gt;this is a note&lt;/script&gt;"));
    assert!(!file_page.contains("<script>"));
    let before = get(
        &app,
        "/api/v1/threads/1/files?path=A+%23+notes.txt&file=true",
    )
    .await?;
    let before: Value = serde_json::from_str(&text(before).await?)?;
    let save = json!({
        "path": "A # notes.txt", "revision": before["revision"], "text": "Edited contents\n"
    });
    let saved = json_post(&app, "/api/v1/threads/1/files", save.clone()).await?;
    assert_eq!(saved.status(), StatusCode::OK, "{}", text(saved).await?);
    let stale = json_post(&app, "/api/v1/threads/1/files", save).await?;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(
        std::fs::read_to_string(repo.join("A # notes.txt"))?,
        "Edited contents\n"
    );
    let traversal = get(&app, "/api/v1/threads/1/files?path=..").await?;
    assert_eq!(traversal.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let frame = text(get(&app, "/thread/1/preview?path=chart.html").await?).await?;
    assert!(frame.contains("sandbox=\"allow-scripts\""));
    assert!(!frame.contains("allow-same-origin"));
    let chart = get(&app, "/thread/1/preview-content?path=chart.html").await?;
    let csp = chart.headers()[header::CONTENT_SECURITY_POLICY].to_str()?;
    assert!(csp.contains("sandbox allow-scripts") && csp.contains("default-src 'none'"));
    assert!(text(chart).await?.contains("<h1>Local chart</h1>"));

    let response = form(&app, "/thread/1/archive", String::new()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let archived = text(get(&app, "/?archived=true").await?).await?;
    assert!(archived.contains("Build Rust"));
    let hits = text(get(&app, "/api/v1/search?q=build+rust").await?).await?;
    assert!(hits.contains("Build Rust"));
    let response = json_post(
        &app,
        "/api/v1/threads/1/archive",
        json!({ "archived": false }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = json_post(&app, "/api/v1/threads", json!({
        "project_id": 1, "title": "Created using JSON", "provider": "opencode", "writable": false
    })).await?;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        text(response).await?
    );
    Ok(())
}

#[tokio::test]
async fn mcp_exposes_discovery_and_keeps_delegation_opt_in() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = app(&dir, None, None)?;
    let response = json_post(
        &app,
        "/mcp",
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25"}
        }),
    )
    .await?;
    let payload: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(payload["result"]["protocolVersion"], "2025-11-25");
    let response = json_post(
        &app,
        "/mcp",
        json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/list"
        }),
    )
    .await?;
    let payload = text(response).await?;
    assert!(payload.contains("read_thread"));
    assert!(!payload.contains("delegate_task"));
    let response = json_post(
        &app,
        "/mcp",
        json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "list_projects"}
        }),
    )
    .await?;
    let payload: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(payload["result"]["content"][0]["text"], "[]");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_keeps_the_same_shell_between_browser_requests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = app(&dir, None, None)?;
    assert_eq!(
        json_post(&app, "/api/v1/projects", json!({ "path": dir.path() }))
            .await?
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        json_post(
            &app,
            "/api/v1/threads",
            json!({
                "project_id": 1, "title": "Terminal", "provider": "codex"
            })
        )
        .await?
        .status(),
        StatusCode::CREATED
    );
    let route = "/api/v1/threads/1/terminal/session";
    assert_eq!(
        json_post(&app, route, json!({"operation": "open"}))
            .await?
            .status(),
        StatusCode::OK
    );
    for input in [
        "export WORKBENCH_TEST_VALUE=pty",
        "printf 'SESSION_ACTIVE=%s\\n' \"$WORKBENCH_TEST_VALUE\"",
    ] {
        let response =
            json_post(&app, route, json!({"operation": "input", "input": input})).await?;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{}",
            text(response).await?
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let output = text(get(&app, route).await?).await?;
            if output.contains("SESSION_ACTIVE=pty") {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await??;
    let page = text(get(&app, "/thread/1/terminal/output").await?).await?;
    assert!(page.contains("SESSION_ACTIVE=pty"));
    let result = json_post(&app, route, json!({"operation": "close"})).await?;
    assert_eq!(result.status(), StatusCode::OK);
    assert_eq!(text(result).await?, "null");
    Ok(())
}

#[tokio::test]
async fn terminal_http_multiple_ids_resize_list_and_close_isolation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = app(&dir, None, None)?;
    assert_eq!(
        json_post(&app, "/api/v1/projects", json!({ "path": dir.path() }))
            .await?
            .status(),
        StatusCode::CREATED
    );
    assert_eq!(
        json_post(
            &app,
            "/api/v1/threads",
            json!({ "project_id": 1, "title": "Terminal multi", "provider": "codex" })
        )
        .await?
        .status(),
        StatusCode::CREATED
    );
    let route = "/api/v1/threads/1/terminal/session";
    // Default terminal (no terminal_id — the web panel's shape).
    assert_eq!(
        json_post(&app, route, json!({"operation": "open"})).await?.status(),
        StatusCode::OK
    );
    json_post(
        &app,
        route,
        json!({"operation": "input", "input": "printf 'DEFAULT_SHELL_A\\n'\n"}),
    )
    .await?;
    // A second, isolated terminal on the same thread.
    assert_eq!(
        json_post(
            &app,
            route,
            json!({"operation": "open", "terminal_id": "work-2"})
        )
        .await?
        .status(),
        StatusCode::OK
    );
    json_post(
        &app,
        route,
        json!({
            "operation": "input",
            "terminal_id": "work-2",
            "input": "printf 'SECOND_SHELL_B\\n'\n"
        }),
    )
    .await?;
    let wait_for = |needle: &'static str, url: String| {
        let app = app.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(10), async move {
                loop {
                    let output = text(get(&app, &url).await?).await?;
                    if output.contains(needle) {
                        return Ok::<_, anyhow::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await?
        }
    };
    wait_for("DEFAULT_SHELL_A", route.to_string()).await?;
    wait_for(
        "SECOND_SHELL_B",
        format!("{route}?terminal_id=work-2"),
    )
    .await?;
    // Isolation: each snapshot carries only its own shell's marker.
    let second: Value =
        serde_json::from_str(&text(get(&app, &format!("{route}?terminal_id=work-2")).await?).await?)?;
    assert_eq!(second["terminal_id"], "work-2");
    assert!(second["text"].as_str().unwrap().contains("SECOND_SHELL_B"));
    assert!(!second["text"].as_str().unwrap().contains("DEFAULT_SHELL_A"));

    // Listing returns both sessions for the thread.
    let listed: Value =
        serde_json::from_str(&text(get(&app, &format!("{route}?list=1")).await?).await?)?;
    let mut ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["terminal_id"].as_str().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, ["default", "work-2"]);

    // Resize targets one terminal only and is range-checked.
    let resized = json_post(
        &app,
        route,
        json!({
            "operation": "resize",
            "terminal_id": "work-2",
            "rows": 33,
            "columns": 111
        }),
    )
    .await?;
    assert_eq!(resized.status(), StatusCode::OK);
    let resized: Value = serde_json::from_str(&text(resized).await?)?;
    assert_eq!((resized["rows"].as_u64(), resized["cols"].as_u64()), (Some(33), Some(111)));
    let rejected = json_post(
        &app,
        route,
        json!({"operation": "resize", "terminal_id": "work-2", "rows": 0, "columns": 80}),
    )
    .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected = json_post(
        &app,
        route,
        json!({"operation": "open", "terminal_id": "x".repeat(200)}),
    )
    .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);

    // Closing one terminal leaves the other running.
    let closed = json_post(
        &app,
        route,
        json!({"operation": "close", "terminal_id": "work-2"}),
    )
    .await?;
    assert_eq!(closed.status(), StatusCode::OK);
    assert_eq!(text(closed).await?, "null");
    let listed: Value =
        serde_json::from_str(&text(get(&app, &format!("{route}?list=1")).await?).await?)?;
    let ids: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["terminal_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["default"]);
    Ok(())
}

#[tokio::test]
async fn remote_api_and_browser_login_require_token_and_correct_origin() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let token = "ab".repeat(32);
    let app = app(&dir, Some("https://workbench.example"), Some(token.clone()))?;
    let missing = app
        .clone()
        .oneshot(
            Request::get("/api/v1/projects")
                .header(header::HOST, "workbench.example")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let rebinding = app
        .clone()
        .oneshot(
            Request::get("/api/v1/projects")
                .header(header::HOST, "other.example")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(rebinding.status(), StatusCode::MISDIRECTED_REQUEST);
    let forged = app
        .clone()
        .oneshot(
            Request::post("/login")
                .header(header::HOST, "workbench.example")
                .header(header::ORIGIN, "https://other.example")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}")))?,
        )
        .await?;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let login = app
        .clone()
        .oneshot(
            Request::post("/login")
                .header(header::HOST, "workbench.example")
                .header(header::ORIGIN, "https://workbench.example")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}")))?,
        )
        .await?;
    assert_eq!(login.status(), StatusCode::SEE_OTHER);
    let cookie = login.headers()[header::SET_COOKIE].to_str()?;
    assert!(!cookie.contains(&token));
    assert!(
        cookie.contains("HttpOnly")
            && cookie.contains("SameSite=Strict")
            && cookie.contains("Secure")
    );
    let page = app
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "workbench.example")
                .header(header::COOKIE, cookie.split(';').next().unwrap())
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(page.status(), StatusCode::OK);
    let api = app
        .oneshot(
            Request::get("/api/v1/projects")
                .header(header::HOST, "workbench.example")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(api.status(), StatusCode::OK);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn provider_run_streams_and_resumes_through_real_server_and_cli() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::Command,
    };

    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("fake-codex");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
prompt=$(cat)
if [ "$prompt" = 'Wait before completing' ]; then
  while [ ! -f .release-turn ]; do
    sleep 0.05
  done
fi
echo '{"type":"thread.started","thread_id":"fake-session"}'
if [ "$2" = "resume" ]; then
  printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Session resumed"}}'
else
  printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"First response"}}'
fi
echo '{"type":"turn.completed"}'
"#,
    )?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))?;
    let opencode = dir.path().join("fake-opencode");
    std::fs::write(
        &opencode,
        r#"#!/bin/sh
if [ "$1" != run ] || [ "$4" != --model ] || [ "$5" != opencode/muse-ember-1.1-free ]; then
    exit 3
fi
printf '%s\n' '{"type":"text","sessionID":"muse-test","part":{"type":"text","text":"Muse delegation finished"}}'
"#,
    )?;
    std::fs::set_permissions(&opencode, std::fs::Permissions::from_mode(0o700))?;
    let mut server = Command::new(env!("CARGO_BIN_EXE_workbench"))
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("T3_CODEX_BIN", &bin)
        .env("T3_OPENCODE_BIN", &opencode)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = BufReader::new(server.stdout.take().unwrap()).lines();
    let banner = tokio::time::timeout(Duration::from_secs(10), out.next_line())
        .await??
        .unwrap();
    let url = banner.split_ascii_whitespace().last().unwrap();
    let base = format!("{url}/api/v1");
    let client = reqwest::Client::new();
    let project: Value = client
        .post(format!("{base}/projects"))
        .json(&json!({"path": dir.path()}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let thread: Value = client
        .post(format!("{base}/threads"))
        .json(&json!({"project_id": project["id"], "title": "Integration", "provider": "codex"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let resource = format!("{base}/threads/{}", thread["id"]);
    let mut events = client
        .get(format!("{resource}/events"))
        .send()
        .await?
        .error_for_status()?;

    for expected in ["First response", "Session resumed"] {
        client
            .post(format!("{resource}/send"))
            .json(&json!({"prompt": "Work on the test repository"}))
            .send()
            .await?
            .error_for_status()?;
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut received = String::new();
            loop {
                let chunk = events.chunk().await?.expect("Event stream ended");
                received.push_str(&String::from_utf8_lossy(&chunk));
                if received.lines().any(|line| {
                    line.contains(expected) && line.contains("\"status\":\"completed\"")
                }) {
                    break;
                }
            }
            Ok::<_, reqwest::Error>(())
        })
        .await??;
    }
    client
        .post(format!("{resource}/send"))
        .json(&json!({"prompt": "Wait before completing"}))
        .send()
        .await?
        .error_for_status()?;
    let accepted: Value = client
        .post(format!("{resource}/send"))
        .json(&json!({"prompt": "Follow-up in queue"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(accepted["run_id"].is_null());
    assert!(accepted["queued_id"].is_number());
    client
        .post(format!("{resource}/schedules"))
        .json(&json!({"prompt": "Scheduled follow-up", "delay_seconds": 0}))
        .send()
        .await?
        .error_for_status()?;
    std::fs::write(dir.path().join(".release-turn"), "")?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot: Value = client
                .get(&resource)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if snapshot["runs"]
                .as_array()
                .is_some_and(|runs| runs.len() == 5)
                && snapshot["thread"]["status"] == "completed"
            {
                let prompts: Vec<_> = snapshot["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .map(|message| message["text"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    prompts[2..],
                    [
                        "Wait before completing",
                        "Follow-up in queue",
                        "Scheduled follow-up"
                    ]
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Ok::<_, reqwest::Error>(())
    })
    .await??;
    let delegation: Value = client
        .post(format!("{resource}/delegate"))
        .json(&json!({"title": "Child", "prompt": "A delegated test"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let child_id = delegation["thread"]["id"].as_i64().unwrap();
    let child: Value = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let child: Value = client
                .get(format!("{base}/threads/{child_id}"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if child["thread"]["status"] != "running" {
                break Ok::<_, reqwest::Error>(child);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await??;
    assert_eq!(child["parent_id"], thread["id"]);
    assert_eq!(child["thread"]["model"], "opencode/muse-ember-1.1-free");
    assert_eq!(child["thread"]["status"], "completed", "{child}");
    assert!(
        child["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["text"] == "Muse delegation finished")
    );
    let draft = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let body = format!(
        "--draft-form\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{}\r\n\
         --draft-form\r\nContent-Disposition: form-data; name=\"provider\"\r\n\r\ncodex\r\n\
         --draft-form\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nRead the attached notes\r\n\
         --draft-form\r\nContent-Disposition: form-data; name=\"attachments\"; filename=\"notes.txt\"\r\n\
         Content-Type: text/plain\r\n\r\nWorkspace fixture\r\n--draft-form--\r\n",
        project["id"],
    );
    let created = draft
        .post(format!("{url}/thread/draft"))
        .header(
            header::CONTENT_TYPE,
            "multipart/form-data; boundary=draft-form",
        )
        .body(body)
        .send()
        .await?;
    assert_eq!(
        created.status(),
        StatusCode::SEE_OTHER,
        "{}",
        created.text().await?
    );
    let location = created.headers()[header::LOCATION].to_str()?;
    let draft_id = location.strip_prefix("/?thread=").unwrap();
    let snapshot: Value = client
        .get(format!("{base}/threads/{draft_id}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(snapshot["thread"]["title"], "Read the attached notes");
    assert!(
        snapshot["messages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Workspace fixture")
    );
    assert!(dir.path().join("data/workbench.sqlite").exists());
    let cli = Command::new(env!("CARGO_BIN_EXE_workbench"))
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .args(["--url", url, "show", &thread["id"].to_string()])
        .output()
        .await?;
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let output: Value = serde_json::from_slice(&cli.stdout)?;
    assert_eq!(output["children"][0], child_id);
    drop(events);
    let pid = server.id().unwrap().try_into()?;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    assert!(
        tokio::time::timeout(Duration::from_secs(10), server.wait())
            .await??
            .success()
    );
    Ok(())
}

#[tokio::test]
async fn orchestration_http_transcript_bounded_and_history_page_over_store() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Fix the login bug".into(),
            provider: "codex".into(),
            model: Some("openai/gpt-5-codex#high".into()),
            writable: true,
        },
    )?;
    // 60 user/assistant messages so bounded (50) windows and history pages bite.
    let mut first_user_id = 0;
    for index in 0..60 {
        let (role, text) = if index % 2 == 0 {
            ("user", format!("question {index}"))
        } else {
            ("assistant", format!("answer {index}"))
        };
        let id = store.add_message(thread.id, role, &text)?;
        if index == 0 {
            first_user_id = id;
        }
    }
    store.add_message(thread.id, "tool", "$ cargo test")?;
    let router = Server::new(
        store,
        directory.path().join("worktrees"),
        None,
        None,
    )?
    .router();

    async fn orch_get(
        router: &Router,
        path: &str,
        protocol: Option<&str>,
    ) -> Result<Response> {
        let mut request = Request::get(path).header(header::HOST, "127.0.0.1:7878");
        if let Some(value) = protocol {
            request = request.header("x-t3-orchestration-protocol", value);
        }
        Ok(router.clone().oneshot(request.body(Body::empty())?).await?)
    }

    let tid = thread.id;
    // Protocol header is required upstream (x-t3-orchestration-protocol: 2).
    let response = orch_get(&router, &format!("/api/orchestration/threads/{tid}/transcript"), None).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Transcript: projected items for every stored message.
    let response = orch_get(&router, &format!("/api/orchestration/threads/{tid}/transcript"), Some("2")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let transcript: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(transcript["threadId"], tid.to_string());
    assert_eq!(transcript["title"], "Fix the login bug");
    let items = transcript["items"].as_array().expect("items");
    assert_eq!(items.len(), 61);
    assert_eq!(items[0]["position"], 0);
    assert_eq!(items[0]["visibility"], "local");
    assert_eq!(items[0]["sourceThreadId"], tid.to_string());
    assert_eq!(items[0]["item"]["type"], "user_message");
    assert_eq!(items[0]["item"]["text"], "question 0");
    assert_eq!(items[0]["item"]["inputIntent"], "turn_start");
    assert_eq!(items[1]["item"]["type"], "assistant_message");
    assert_eq!(items[60]["item"]["type"], "notification");
    assert_eq!(items[60]["item"]["source"]["kind"], "system");
    assert!(transcript["updatedAt"].as_str().unwrap().ends_with('Z'));

    // Bounded: latest 50 of 61, cursor at the oldest included message.
    let response = orch_get(&router, &format!("/api/orchestration/threads/{tid}/bounded"), Some("2")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bounded: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(bounded["hasMoreHistory"], true);
    assert_eq!(bounded["latestLocalTurnOrdinal"], Value::Null);
    let projection = &bounded["projection"];
    assert_eq!(projection["messages"].as_array().unwrap().len(), 50);
    assert_eq!(projection["turnItems"].as_array().unwrap().len(), 50);
    assert_eq!(projection["visibleTurnItems"].as_array().unwrap().len(), 50);
    assert_eq!(projection["visibleTurnItems"][0]["position"], 11);
    assert_eq!(projection["messages"][0]["text"], "answer 11");
    let cursor = bounded["historyCursor"].as_str().expect("cursor").to_string();
    // Thread projection mapping: model split + variant option, runtime mode.
    assert_eq!(projection["thread"]["providerInstanceId"], "codex");
    assert_eq!(projection["thread"]["modelSelection"]["model"], "gpt-5-codex");
    assert_eq!(
        projection["thread"]["modelSelection"]["options"],
        json!([{ "id": "reasoningEffort", "value": "high" }])
    );
    assert_eq!(projection["thread"]["runtimeMode"], "auto-accept-edits");
    assert_eq!(projection["thread"]["worktreePath"], Value::Null);
    assert_eq!(projection["thread"]["lineage"]["rootThreadId"], tid.to_string());

    // History: page older than the bounded cursor.
    let response = orch_get(
        &router,
        &format!("/api/orchestration/threads/{tid}/history?cursor={cursor}&limit=5"),
        Some("2"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(page["hasMoreHistory"], true);
    let page_items = page["items"].as_array().expect("page items");
    assert_eq!(page_items.len(), 5);
    assert_eq!(page_items[0]["position"], 6);
    assert_eq!(page_items[4]["position"], 10);
    assert!(page["nextCursor"].as_str().is_some());
    assert_eq!(page["messages"].as_array().unwrap().len(), 5);

    // Final history page reaches the first message.
    let response = orch_get(
        &router,
        &format!("/api/orchestration/threads/{tid}/history?cursor={}&limit=50", page["nextCursor"].as_str().unwrap()),
        Some("2"),
    )
    .await?;
    let page: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(page["hasMoreHistory"], false);
    assert_eq!(page["nextCursor"], Value::Null);
    assert_eq!(page["items"][0]["item"]["id"], first_user_id.to_string());

    // Missing cursor is a request error upstream; unknown thread is 404.
    let response = orch_get(&router, &format!("/api/orchestration/threads/{tid}/history"), Some("2")).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response = orch_get(&router, "/api/orchestration/threads/9999/transcript", Some("2")).await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Full thread snapshot carries the same projection without a window.
    let response = orch_get(&router, &format!("/api/orchestration/threads/{tid}"), Some("2")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let snap: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(snap["projection"]["messages"].as_array().unwrap().len(), 61);
    assert_eq!(snap["projection"]["runs"], json!([]));
    Ok(())
}

#[tokio::test]
async fn orchestration_shell_snapshot_lists_threads_projects_and_runs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let active = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Active thread".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    let archived = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Old thread".into(),
            provider: "claude".into(),
            model: Some("claude-sonnet".into()),
            writable: true,
        },
    )?;
    store.add_message(active.id, "user", "hello shell")?;
    let (_thread, run_id) = store
        .start_run(active.id, "go")?
        .expect("run starts on idle thread");
    store.add_message(active.id, "assistant", "shell answer")?;
    store.finish_run(active.id, run_id, "completed", None)?;
    store.add_message(archived.id, "user", "old question")?;
    assert!(store.archive(archived.id, true)?);

    let router = Server::new(
        store,
        directory.path().join("worktrees"),
        None,
        None,
    )?
    .router();
    let request = Request::get("/api/orchestration/shell")
        .header(header::HOST, "127.0.0.1:7878")
        .header("x-t3-orchestration-protocol", "2");
    let response = router
        .clone()
        .oneshot(request.body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let shell: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(shell["schemaVersion"], 1);
    assert!(shell["snapshotSequence"].as_i64().unwrap() > 0);
    let projects = shell["projects"].as_array().expect("projects");
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["id"], project.id.to_string());
    assert_eq!(projects[0]["title"], "Demo");
    assert_eq!(projects[0]["workspaceRoot"], project.path);
    assert_eq!(projects[0]["defaultModelSelection"], Value::Null);

    let threads = shell["threads"].as_array().expect("threads");
    assert_eq!(threads.len(), 1);
    let row = &threads[0];
    assert_eq!(row["id"], active.id.to_string());
    assert_eq!(row["title"], "Active thread");
    assert_eq!(row["providerInstanceId"], "codex");
    assert_eq!(row["runtimeMode"], "approval-required");
    assert_eq!(row["interactionMode"], "default");
    // finish_run leaves the thread status at the run's "completed".
    assert_eq!(row["status"], "completed");
    assert_eq!(row["latestRunId"], run_id.to_string());
    assert_eq!(row["activeRunId"], Value::Null);
    assert!(row["latestRunStartedAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(row["latestVisibleMessage"]["text"], "shell answer");
    assert_eq!(row["latestVisibleMessage"]["role"], "assistant");
    assert!(row["latestUserMessageAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(row["hasActionableProposedPlan"], false);
    assert!(row["itemCount"].as_i64().unwrap() >= 3);
    assert_eq!(row["archivedAt"], Value::Null);
    assert_eq!(row["worktreePath"], Value::Null);

    let archived_rows = shell["archivedThreads"].as_array().expect("archived");
    assert_eq!(archived_rows.len(), 1);
    assert_eq!(archived_rows[0]["id"], archived.id.to_string());
    assert!(archived_rows[0]["archivedAt"].as_str().unwrap().ends_with('Z'));

    // Protocol header still required on the shell route.
    let response = get(&router, "/api/orchestration/shell").await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
async fn websocket_rpc_probe_projection_subscribe_and_launch() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "WS thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "user", "hello ws")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    // Missing orchestrationProtocol=2 is a 426, like upstream — even on a
    // plain GET without upgrade headers.
    let response = get(&router, "/ws").await?;
    assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["code"], "orchestration_protocol_incompatible");
    assert_eq!(body["orchestrationProtocolVersion"], 2);
    let refused =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws")).await;
    assert!(refused.is_err(), "upgrade without protocol must fail");

    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2"
    ))
    .await?;

    type ClientSocket =
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await?
            .expect("frame")?;
        let text = message.into_text()?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    // server.probe
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 1, "tag": "server.probe", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["_tag"], "Exit");
    assert_eq!(reply["requestId"], 1);
    assert_eq!(reply["exit"]["_tag"], "Success");
    assert!(reply["exit"]["value"]["serverTime"].as_str().unwrap().ends_with('Z'));

    // orchestration.getThreadProjection
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": "p1", "tag": "orchestration.getThreadProjection", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success");
    assert_eq!(reply["exit"]["value"]["thread"]["id"], thread.id.to_string());
    assert_eq!(reply["exit"]["value"]["messages"][0]["text"], "hello ws");

    // Unknown tag is a terminal Die defect, upstream-style.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 9, "tag": "nope.nope", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("Unknown request tag: nope.nope"));

    // Ping -> Pong.
    send_json(&mut socket, json!({"_tag": "Ping"})).await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["_tag"], "Pong");

    // subscribeThread: initial snapshot chunk, then Interrupt stops it.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 3, "tag": "orchestration.subscribeThread", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["requestId"], 3);
    assert_eq!(frame["values"][0]["kind"], "snapshot");
    assert_eq!(frame["values"][0]["projection"]["thread"]["id"], thread.id.to_string());

    // subscribeShell: snapshot chunk with thread rows.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 4, "tag": "orchestration.subscribeShell", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0]["kind"], "snapshot");
    assert_eq!(frame["values"][0]["snapshot"]["schemaVersion"], 1);
    assert_eq!(frame["values"][0]["snapshot"]["threads"][0]["title"], "WS thread");

    // A store update (via the App pin action, which broadcasts) re-snapshots
    // the thread stream (id 3 still live).
    let pin_path = format!("/api/v1/threads/{}/pin", thread.id);
    let response = json_post(&router, &pin_path, json!({"pinned": true})).await?;
    assert_eq!(response.status(), StatusCode::OK);
    // Both live streams re-snapshot; collect until the thread chunk (id 3).
    let mut saw_thread_chunk = false;
    for _ in 0..4 {
        let frame = recv_json(&mut socket).await?;
        assert_eq!(frame["_tag"], "Chunk");
        if frame["requestId"] == 3 {
            assert_eq!(
                frame["values"][0]["projection"]["messages"][0]["text"],
                "hello ws"
            );
            saw_thread_chunk = true;
            break;
        }
    }
    assert!(saw_thread_chunk, "thread stream must re-snapshot on update");

    // Drain any queued re-snapshot chunks before interrupting.
    while tokio::time::timeout(Duration::from_millis(150), socket.next())
        .await
        .is_ok()
    {}

    // Interrupt the thread stream; later updates produce no chunk for id 3.
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 3})).await?;
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 4})).await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let response = json_post(&router, &pin_path, json!({"pinned": false})).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let silent = tokio::time::timeout(Duration::from_millis(300), socket.next()).await;
    assert!(silent.is_err(), "interrupted streams must stay silent");

    // launchThread creates a thread and returns its projection.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 5, "tag": "orchestration.launchThread", "payload": {
            "commandId": "cmd-1",
            "projectId": project.id.to_string(),
            "title": "Launched over WS",
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "auto-accept-edits",
            "interactionMode": "default",
            "workspaceStrategy": {"type": "root"}
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let launched_id = reply["exit"]["value"]["threadId"].as_str().unwrap().to_string();
    assert_ne!(launched_id, thread.id.to_string());
    assert_eq!(reply["exit"]["value"]["resumed"], false);
    assert_eq!(reply["exit"]["value"]["projection"]["thread"]["title"], "Launched over WS");

    // Relaunch with the returned threadId resumes instead of duplicating.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 6, "tag": "orchestration.launchThread", "payload": {
            "commandId": "cmd-2",
            "threadId": launched_id,
            "projectId": project.id.to_string(),
            "title": "Ignored on resume",
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "auto-accept-edits",
            "interactionMode": "default",
            "workspaceStrategy": {"type": "root"}
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["resumed"], true);
    assert_eq!(reply["exit"]["value"]["threadId"], launched_id);

    // dispatchCommand: pin + metadata + runtime-mode apply to the store.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 7, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.pin", "commandId": "dc-1", "threadId": thread.id.to_string()
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["sequence"].as_i64().unwrap() >= 0);
    assert!(store.thread(thread.id)?.expect("thread").pinned);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 8, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.metadata.update", "commandId": "dc-2",
            "threadId": thread.id.to_string(), "title": "Renamed over WS"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(store.thread(thread.id)?.expect("thread").title, "Renamed over WS");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 9, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.runtime-mode.set", "commandId": "dc-3",
            "threadId": thread.id.to_string(), "runtimeMode": "approval-required"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(!store.thread(thread.id)?.expect("thread").writable);

    // All three runtime modes round-trip: full access stays distinguishable
    // from auto-accept edits after a thread has left it.
    for mode in ["full-access", "auto-accept-edits", "approval-required"] {
        send_json(
            &mut socket,
            json!({"_tag": "Request", "id": 9, "tag": "orchestration.dispatchCommand", "payload": {
                "type": "thread.runtime-mode.set", "commandId": "dc-3",
                "threadId": thread.id.to_string(), "runtimeMode": mode
            }, "headers": []}),
        )
        .await?;
        let reply = recv_json(&mut socket).await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{mode}: {reply}");
        let stored = store.thread(thread.id)?.expect("thread");
        assert_eq!(stored.runtime_mode(), mode, "stored runtime mode");
    }
    // An unknown mode is a defect, not a silent downgrade.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 9, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.runtime-mode.set", "commandId": "dc-3",
            "threadId": thread.id.to_string(), "runtimeMode": "whatever"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert_ne!(
        store.thread(thread.id)?.expect("thread").runtime_mode(),
        "full-access"
    );

    // thread.create mints a store thread (client ids are ignored).
    let before = store.threads(false)?.len();
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 10, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.create", "commandId": "dc-4", "threadId": "client-minted",
            "projectId": project.id.to_string(), "title": "Created by dispatch",
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": null, "worktreePath": null
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(store.threads(false)?.len(), before + 1);

    // Malformed snooze (missing snoozedUntil) and archived sends are
    // defects, not fake success. (thread.snooze itself is implemented:
    // see sidebar_snooze_unread_drag_order_and_instance_avatars.)
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 11, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "thread.snooze", "commandId": "dc-5", "threadId": thread.id.to_string()
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("snoozedUntil required"));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 12, "tag": "orchestration.dispatchCommand", "payload": {
            "type": "message.dispatch", "commandId": "dc-6",
            "threadId": thread.id.to_string(), "messageId": "m-1", "text": "hi",
            "attachments": [], "dispatchMode": {"type": "defer_start"}
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("unsupported dispatchMode: defer_start"));

    // server.refreshProviders + tools.list
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 13, "tag": "server.refreshProviders", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let providers = reply["exit"]["value"]["providers"].as_array().expect("providers");
    assert!(providers.iter().any(|p| p["instanceId"] == "codex"));
    assert_eq!(providers[0]["models"], json!([]));
    assert!(reply["exit"]["value"]["providers"][0]["checkedAt"]
        .as_str()
        .unwrap()
        .ends_with('Z'));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 14, "tag": "tools.list", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["mcpServers"], json!([]), "{reply}");
    // Skills are discovered from the host's provider dirs (contents
    // vary by machine; the shape is stable).
    assert!(reply["exit"]["value"]["skills"].is_array(), "{reply}");

    // projects.* over the temp workspace.
    std::fs::create_dir(directory.path().join("notes"))?;
    std::fs::write(
        directory.path().join("notes/todo.txt"),
        "first line\nfind the needle here\nthird\n",
    )?;
    std::fs::write(directory.path().join("top.txt"), "top level\n")?;
    let cwd = directory.path().to_str().unwrap().to_string();

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 15, "tag": "projects.listEntries", "payload": {"cwd": cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let entries = reply["exit"]["value"]["entries"].as_array().expect("entries");
    assert!(entries.iter().any(|e| e["path"] == "top.txt" && e["kind"] == "file"));
    assert!(entries.iter().any(|e| e["path"] == "notes" && e["kind"] == "directory"));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 16, "tag": "projects.readFile", "payload": {"cwd": cwd, "relativePath": "notes/todo.txt"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["contents"]
        .as_str()
        .unwrap()
        .contains("needle"));
    assert_eq!(reply["exit"]["value"]["exists"], true);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 17, "tag": "projects.writeFile", "payload": {"cwd": cwd, "relativePath": "notes/new.txt", "contents": "written over ws"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(
        std::fs::read_to_string(directory.path().join("notes/new.txt"))?,
        "written over ws"
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 18, "tag": "projects.searchContents", "payload": {"cwd": cwd, "query": "needle", "limit": 10, "caseSensitive": true, "wholeWord": false, "useRegex": false}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let matches = reply["exit"]["value"]["matches"].as_array().expect("matches");
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["path"], "notes/todo.txt");
    assert_eq!(matches[0]["lineNumber"], 2);
    assert_eq!(reply["exit"]["value"]["truncated"], false);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 19, "tag": "projects.readFile", "payload": {"cwd": cwd, "relativePath": "notes/missing.txt", "allowMissing": true}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["exists"], false);
    assert_eq!(reply["exit"]["value"]["contents"], "");

    // VCS over a real git repo + terminal over a real PTY shell.
    let repo = directory.path().join("repo");
    std::fs::create_dir(&repo)?;
    for args in [
        ["init", "--quiet", "-b", "main"].as_slice(),
        &["config", "user.email", "ws@test.dev"][..],
        &["config", "user.name", "WS Test"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()?
                .success()
        );
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [
        ["add", "a.txt"].as_slice(),
        &["commit", "--quiet", "-m", "init"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()?
                .success()
        );
    }
    std::fs::write(repo.join("a.txt"), "one\ntwo\n")?;
    let repo_cwd = repo.to_str().unwrap().to_string();

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 20, "tag": "vcs.refreshStatus", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["isRepo"], true);
    assert_eq!(reply["exit"]["value"]["refName"], "main");
    assert_eq!(reply["exit"]["value"]["hasWorkingTreeChanges"], true);
    assert_eq!(reply["exit"]["value"]["pr"], Value::Null);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 21, "tag": "vcs.listRefs", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let refs = reply["exit"]["value"]["refs"].as_array().expect("refs");
    assert!(refs.iter().any(|r| r["name"] == "main" && r["current"] == true));
    assert_eq!(reply["exit"]["value"]["isRepo"], true);

    // Pull with no remote configured is an honest defect.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 22, "tag": "vcs.pull", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 23, "tag": "terminal.open", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1", "cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["terminalId"], "term-1");
    assert_eq!(reply["exit"]["value"]["status"], "running");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 24, "tag": "terminal.attach", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1"}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0]["type"], "snapshot");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 25, "tag": "terminal.write", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1", "data": "echo ws-hello\n"}, "headers": []}),
    )
    .await?;
    // Attach output may land before the write Exit; collect both.
    let mut output = String::new();
    let mut wrote = false;
    for _ in 0..20 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(25)) {
            assert_eq!(frame["exit"]["_tag"], "Success", "{frame}");
            wrote = true;
        }
        if frame["requestId"] == 24 && frame["values"][0]["type"] == "output" {
            output.push_str(frame["values"][0]["data"].as_str().unwrap_or_default());
        }
        if wrote && output.contains("ws-hello") {
            break;
        }
    }
    assert!(wrote, "terminal.write must answer");
    assert!(output.contains("ws-hello"), "terminal output was: {output:?}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 26, "tag": "terminal.resize", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1", "cols": 100, "rows": 30}, "headers": []}),
    )
    .await?;
    let mut resized = false;
    for _ in 0..10 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(26)) {
            assert_eq!(frame["exit"]["_tag"], "Success", "{frame}");
            resized = true;
            break;
        }
    }
    assert!(resized, "terminal.resize must answer");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 27, "tag": "terminal.clear", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1"}, "headers": []}),
    )
    .await?;
    let mut cleared = false;
    for _ in 0..10 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(27)) {
            assert_eq!(frame["exit"]["_tag"], "Success", "{frame}");
            cleared = true;
            break;
        }
    }
    assert!(cleared, "terminal.clear must answer");

    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 24})).await?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 28, "tag": "terminal.close", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    // Interrupt may race a queued attach Exit; drain until id 28 answers.
    let mut closed = false;
    for _ in 0..6 {
        let reply = recv_json(&mut socket).await?;
        if reply.get("requestId") == Some(&json!(28)) {
            assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
            closed = true;
            break;
        }
    }
    assert!(closed, "terminal.close must answer");

    // Observe on a closed terminal is a terminal defect Exit.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 29, "tag": "terminal.observe", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // §5h batch: titles, link metadata, family, worktree ids, archived
    // shell, older settled, search, turn item, force-stop.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 30, "tag": "orchestration.getThreadTitles", "payload": {"threadIds": [thread.id.to_string(), launched_id.clone(), "9999"]}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(
        reply["exit"]["value"][thread.id.to_string()],
        "Renamed over WS"
    );
    assert!(reply["exit"]["value"].get("9999").is_none());

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 31, "tag": "orchestration.getThreadLinkMetadata", "payload": {"threadIds": [thread.id.to_string()]}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(
        reply["exit"]["value"][thread.id.to_string()]["projectId"],
        project.id.to_string()
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 32, "tag": "orchestration.getWorktreeThreadIds", "payload": {"worktreePath": directory.path().to_str().unwrap()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["threadIds"]
        .as_array()
        .unwrap()
        .iter()
        .any(|id| id == &json!(thread.id.to_string())));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 33, "tag": "orchestration.getArchivedShellSnapshot", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["schemaVersion"], 1);
    assert_eq!(reply["exit"]["value"]["threads"], json!([]));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 34, "tag": "orchestration.getOlderSettledThreads", "payload": {"before": {"settledAt": "9999-12-31T23:59:59Z"}, "limit": 50}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(thread.id.to_string())));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 35, "tag": "orchestration.searchThreads", "payload": {"query": "hello"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["matches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["threadId"] == json!(thread.id.to_string())));

    let first_message_id = store.snapshot(thread.id)?.expect("snapshot").messages[0].id;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 36, "tag": "orchestration.searchThread", "payload": {"threadId": thread.id.to_string(), "query": "hello"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["totalMatches"], 1, "{reply}");
    assert_eq!(
        reply["exit"]["value"]["match"]["entryId"],
        first_message_id.to_string()
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 37, "tag": "orchestration.getTurnItem", "payload": {"threadId": thread.id.to_string(), "itemId": first_message_id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["item"]["type"], "user_message");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 38, "tag": "orchestration.getThreadFamily", "payload": {"threadId": launched_id.clone()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(launched_id)));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 39, "tag": "orchestration.forceStopThread", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("No run is active"));

    // subscribeVcsStatus: snapshot chunk, then localUpdated after a write.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 40, "tag": "subscribeVcsStatus", "payload": {"cwd": repo_cwd, "includeRemote": true}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0]["_tag"], "snapshot", "{frame}");
    assert_eq!(frame["values"][0]["local"]["refName"], "main");
    assert_eq!(frame["values"][0]["remote"]["aheadCount"], 0);

    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n")?;
    let mut saw_update = false;
    for _ in 0..8 {
        let frame = recv_json(&mut socket).await?;
        if frame["values"][0]["_tag"] == "localUpdated" {
            assert_eq!(
                frame["values"][0]["local"]["workingTree"]["insertions"],
                2
            );
            saw_update = true;
            break;
        }
    }
    assert!(saw_update, "vcs stream must emit localUpdated after a write");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 40})).await?;

    // Turn diffs from stored per-run diffs.
    let (_t, run_id) = store.start_run(thread.id, "diff prompt")?.expect("run starts");
    store.finish_run(thread.id, run_id, "completed", None)?;
    store.store_run_diff(run_id, Some("before"), Some("+added line"))?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 41, "tag": "orchestration.getTurnDiff", "payload": {"threadId": thread.id.to_string(), "fromTurnCount": 0, "toTurnCount": 1}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["diff"], "+added line");
    assert_eq!(reply["exit"]["value"]["fromTurnCount"], 0);
    assert_eq!(reply["exit"]["value"]["toTurnCount"], 1);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 42, "tag": "orchestration.getFullThreadDiff", "payload": {"threadId": thread.id.to_string(), "toTurnCount": 1}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["diff"], "+added line");
    assert_eq!(reply["exit"]["value"]["fromTurnCount"], 0);

    // issues.* — no bindings configured on this host: list is honestly
    // empty (unbound projects are simply not covered); detail fails at
    // connection setup. Binding-driven listing is exercised by the
    // loopback issues-bindings test.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 43, "tag": "issues.list", "payload": {"state": "open", "projectId": project.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["entries"], json!([]));
    assert_eq!(reply["exit"]["value"]["errors"], json!([]));
    assert_eq!(reply["exit"]["value"]["trackers"], json!([]));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 44, "tag": "issues.detail", "payload": {"projectId": project.id.to_string(), "tracker": "linear", "scope": "ENG", "key": "ENG-1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 45, "tag": "issues.templates", "payload": {"projectId": project.id.to_string(), "tracker": "linear", "scope": "ENG"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    // No Linear credential on this host: templates fail like detail above
    // (the happy path is exercised by the loopback-stub issues test).
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    assert!(store.link_issue(thread.id, "linear", "ENG", "ENG-1", "Linked title")?);
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 46, "tag": "issues.linkedThreads", "payload": {"tracker": "linear", "host": "linear.app", "scope": "ENG", "key": "ENG-1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["threads"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(thread.id.to_string())));

    // A non-public host does not match the public-host link.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 461, "tag": "issues.linkedThreads", "payload": {"tracker": "linear", "host": "other.example", "scope": "ENG", "key": "ENG-1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["threads"], json!([]), "{reply}");

    // Discovery / usage / lookup (no network, no bindings).
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 47, "tag": "server.discoverSourceControl", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(
        reply["exit"]["value"]["versionControlSystems"][0]["kind"],
        "git"
    );
    assert_eq!(
        reply["exit"]["value"]["versionControlSystems"][0]["status"],
        "available"
    );
    assert!(reply["exit"]["value"]["sourceControlProviders"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["kind"] == "github"));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 48, "tag": "server.getUsageSummary", "payload": {"sinceDay": "2026-01-01", "untilDay": "2026-12-31", "timeZone": "UTC"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["contractVersion"], 6);
    assert_eq!(reply["exit"]["value"]["buckets"], json!([]));
    assert_eq!(reply["exit"]["value"]["pricing"]["status"], "unavailable");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 49, "tag": "tools.agentMcpServers", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"], json!({ "servers": [] }));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 50, "tag": "sourceControl.lookupRepository", "payload": {"provider": "github", "repository": "pingdotgg/t3code"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["url"], "https://github.com/pingdotgg/t3code");
    assert_eq!(reply["exit"]["value"]["sshUrl"], "git@github.com:pingdotgg/t3code.git");

    // VCS ref lifecycle + branch commits on the repo.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 51, "tag": "vcs.createRef", "payload": {"cwd": repo_cwd, "refName": "ws-test-branch", "switchRef": true}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["refName"], "ws-test-branch", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 52, "tag": "review.getBranchCommits", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    // No baseRef means the default branch; this checkout is on main.
    assert_eq!(reply["exit"]["value"]["commits"], json!([]), "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 53, "tag": "vcs.switchRef", "payload": {"cwd": repo_cwd, "refName": "main"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["refName"], "main", "{reply}");

    // projects.searchEntries + listIgnoredFiles.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 54, "tag": "projects.searchEntries", "payload": {"cwd": repo_cwd, "query": "a.txt"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["path"] == "a.txt"), "{reply}");

    std::fs::write(repo.join(".gitignore"), "ignored.log\n")?;
    std::fs::write(repo.join("ignored.log"), "junk\n")?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 55, "tag": "projects.listIgnoredFiles", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(reply["exit"]["value"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["path"] == "ignored.log"), "{reply}");

    // projects.mutate create/update/delete + createNew.
    let mutate_root = directory.path().join("mutate-proj");
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 56, "tag": "projects.mutate", "payload": {
            "type": "project.create", "commandId": "pm-1", "projectId": "client-id",
            "title": "Mutated", "workspaceRoot": mutate_root.to_str().unwrap(),
            "createWorkspaceRootIfMissing": true
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["title"], "Mutated");
    let mutated_id = reply["exit"]["value"]["id"].as_str().unwrap().to_string();

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 57, "tag": "projects.mutate", "payload": {
            "type": "project.update", "commandId": "pm-2", "projectId": mutated_id,
            "title": "Renamed Project"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["title"], "Renamed Project", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 58, "tag": "projects.createNew", "payload": {"name": "Fresh WS Project"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let fresh_root = reply["exit"]["value"]["workspaceRoot"].as_str().unwrap().to_string();
    assert!(std::path::Path::new(&fresh_root).join("README.md").exists());

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 59, "tag": "projects.mutate", "payload": {
            "type": "project.delete", "commandId": "pm-3", "projectId": mutated_id
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(store
        .project(mutated_id.parse().unwrap())?
        .is_none());

    // scheduledTasks.* over the store-backed per-thread schedules.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 60, "tag": "scheduledTasks.upsert", "payload": {
            "title": "Hourly ping", "prompt": "ping the thing", "enabled": true,
            "schedule": {"type": "interval", "everyMs": 3600000},
            "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
            "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "full-access", "interactionMode": "default"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let task_id = reply["exit"]["value"]["task"]["id"].as_str().unwrap().to_string();
    assert_eq!(reply["exit"]["value"]["task"]["enabled"], true);
    assert_eq!(
        reply["exit"]["value"]["task"]["schedule"],
        json!({ "type": "interval", "everyMs": 3600000 })
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 61, "tag": "scheduledTasks.setEnabled", "payload": {"id": task_id, "enabled": false}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["task"]["enabled"], false, "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 62, "tag": "scheduledTasks.subscribe", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert!(frame["values"][0]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["id"] == json!(task_id)));
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 62})).await?;

    // runNow on an archived thread's schedule refuses deterministically.
    let launched_numeric: i64 = launched_id.parse().unwrap();
    assert!(store.archive(launched_numeric, true)?);
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 63, "tag": "scheduledTasks.upsert", "payload": {
            "title": "Archived ping", "prompt": "ping archived", "enabled": true,
            "schedule": {"type": "interval", "everyMs": 3600000},
            "projectId": project.id.to_string(), "threadId": launched_numeric.to_string(),
            "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "full-access", "interactionMode": "default"
        }, "headers": []}),
    )
    .await?;
    let mut reply = None;
    for _ in 0..10 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(63)) {
            reply = Some(frame);
            break;
        }
    }
    let reply = reply.expect("archived upsert answers");
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let archived_task = reply["exit"]["value"]["task"]["id"].as_str().unwrap().to_string();
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 64, "tag": "scheduledTasks.runNow", "payload": {"id": archived_task}, "headers": []}),
    )
    .await?;
    // The subscribe stream may interleave; collect until id 64 answers.
    let mut run_now_reply = None;
    for _ in 0..10 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(64)) {
            run_now_reply = Some(frame);
            break;
        }
    }
    let reply = run_now_reply.expect("runNow answers");
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("Restore"));

    // Drain any subscribe chunks before the next unary assertions.
    while tokio::time::timeout(Duration::from_millis(150), socket.next())
        .await
        .is_ok()
    {}

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 65, "tag": "scheduledTasks.delete", "payload": {"id": task_id}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["id"], task_id, "{reply}");

    // review diffs against the dirty repo.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 66, "tag": "review.getDiffPreview", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let diff_text = reply["exit"]["value"]["sources"][0]["diff"].as_str().unwrap();
    assert!(diff_text.contains("+two"), "diff was: {diff_text}");
    assert_eq!(reply["exit"]["value"]["sources"][0]["truncated"], false);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 67, "tag": "review.getDiffFileContents", "payload": {"cwd": repo_cwd, "sourceKind": "working-tree", "changeType": "modified", "baseRef": null, "headRef": null, "oldPath": "a.txt", "newPath": "a.txt"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["oldContents"], "one\n", "{reply}");
    assert!(reply["exit"]["value"]["newContents"]
        .as_str()
        .unwrap()
        .contains("three"));

    // filesystem browse/metadata (host paths).
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 68, "tag": "filesystem.browse", "payload": {"partialPath": format!("{repo_cwd}/a")}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    // The folder picker offers directories only, never files.
    assert!(reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["name"] != "a.txt"));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 69, "tag": "filesystem.getMetadata", "payload": {"paths": [format!("{repo_cwd}/a.txt"), format!("{repo_cwd}/missing.txt")]}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["entries"][0]["kind"], "file", "{reply}");
    assert!(reply["exit"]["value"]["entries"][0]["byteLength"].as_u64().unwrap() > 0);
    assert_eq!(
        reply["exit"]["value"]["entries"][0]["mimeType"], "text/plain",
        "{reply}"
    );
    assert_eq!(reply["exit"]["value"]["entries"][1], Value::Null);

    // Reopen the terminal, then subscribeTerminalMetadata sees it.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 70, "tag": "terminal.open", "payload": {"threadId": thread.id.to_string(), "terminalId": "term-1", "cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 71, "tag": "subscribeTerminalMetadata", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["type"], "snapshot", "{frame}");
    assert!(frame["values"][0]["terminals"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["threadId"] == json!(thread.id.to_string())));
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 71})).await?;

    // Workspace folders + runtime limits + secret source + clone.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 72, "tag": "workspace.listFolders", "payload": {"projectId": project.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let folders = reply["exit"]["value"]["folders"].as_array().unwrap();
    assert!(
        folders.iter().all(|f| f["path"] != json!(project.path)),
        "project root itself is not a folder entry: {reply}"
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 73, "tag": "workspace.scanFolders", "payload": {"workspaceRoot": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["isGitRepository"], true, "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 74, "tag": "workspace.taskFolder", "payload": {"worktreePath": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["taskFolder"], Value::Null);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 75, "tag": "server.getProviderRuntimeModeLimits", "payload": {"instanceId": "codex", "cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["limits"][0]["mode"], "auto", "{reply}");
    assert!(
        reply["exit"]["value"]["limits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|limit| limit["mode"] != "full-access"),
        "codex supports full access: {reply}"
    );
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 175, "tag": "server.getProviderRuntimeModeLimits", "payload": {"instanceId": "opencode", "cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(
        reply["exit"]["value"]["limits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|limit| limit["mode"] == "full-access"),
        "{reply}"
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 76, "tag": "server.checkSecretSource", "payload": {"source": {"provider": "environment", "reference": "WORKBENCH_DEFINITELY_UNSET_XYZ"}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["_tag"], "Failed", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 77, "tag": "server.checkSecretSource", "payload": {"source": {"provider": "environment", "reference": "PATH"}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["_tag"], "Resolved", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 78, "tag": "server.reportClientActivity", "payload": {"clientId": "c1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    let clone_dest = directory.path().join("cloned");
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 79, "tag": "sourceControl.cloneRepository", "payload": {"remoteUrl": repo_cwd, "destinationPath": clone_dest.to_str().unwrap()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["cwd"], clone_dest.to_str().unwrap());
    assert!(clone_dest.join("a.txt").exists());

    // ensureScratch is idempotent; createFromThread reuses the cwd project.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 80, "tag": "projects.ensureScratch", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let scratch_id = reply["exit"]["value"]["projectId"].as_str().unwrap().to_string();
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 81, "tag": "projects.ensureScratch", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["projectId"], scratch_id);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 82, "tag": "projects.createFromThread", "payload": {"threadId": launched_id.clone()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["projectId"], project.id.to_string(), "{reply}");

    // Native child work lists delegate children with their steps.
    let child = store.add_related_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Child task".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
        Some(thread.id),
    )?;
    store.add_message(child.id, "user", "child prompt")?;
    store.add_message(child.id, "assistant", "child answer")?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 83, "tag": "orchestration.getNativeChildWork", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let children = reply["exit"]["value"]["children"].as_array().expect("children");
    assert_eq!(children.len(), 1);
    assert_eq!(children[0]["prompt"], "child prompt");
    assert_eq!(children[0]["steps"][1]["text"], "child answer");

    // Command output stream: replace frame from the item's message.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 84, "tag": "orchestration.subscribeCommandOutput", "payload": {"threadId": thread.id.to_string(), "itemId": first_message_id.to_string()}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0]["kind"], "replace");
    assert_eq!(frame["values"][0]["text"], "hello ws");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 84})).await?;

    // Workflows: no engine, so counts/snapshot streams are honestly empty.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 85, "tag": "workflows.counts", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0], json!({ "needsYou": 0, "active": 0, "total": 0 }));
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 85})).await?;

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 86, "tag": "workflows.subscribe", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["runs"], json!([]));
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 86})).await?;

    // Server settings: defaults, patch persistence, favorite/hidden commands.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 90, "tag": "server.getSettings", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["enablePreviewTunnel"], true);
    assert_eq!(reply["exit"]["value"]["defaultRuntimeMode"], "full-access");
    assert_eq!(reply["exit"]["value"]["environmentName"], "");
    assert_eq!(
        reply["exit"]["value"]["storageCleanup"]["worktreeKeepWhen"],
        "uncommitted-changes"
    );
    assert_eq!(
        reply["exit"]["value"]["textGenerationModelSelection"]["model"],
        "gpt-6-luna"
    );
    assert_eq!(reply["exit"]["value"]["favorites"], Value::Null);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 91, "tag": "server.updateSettings", "payload": {"patch": {
            "environmentName": "My Machine",
            "defaultAutoPull": true,
            "setModelFavorites": [{"provider": "codex", "model": "gpt-5-codex", "favorite": true}],
            "setModelsHidden": [{"provider": "codex", "model": "old-model", "hidden": true}]
        }}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["environmentName"], "My Machine");
    assert_eq!(reply["exit"]["value"]["defaultAutoPull"], true);
    assert_eq!(
        reply["exit"]["value"]["favorites"],
        json!([{ "provider": "codex", "model": "gpt-5-codex" }])
    );
    assert_eq!(
        reply["exit"]["value"]["providerModelPreferences"]["codex"]["hiddenModels"],
        json!(["old-model"])
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 92, "tag": "server.getSettings", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["environmentName"], "My Machine");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 93, "tag": "server.updateSettings", "payload": {"patch": {
            "setModelFavorites": [{"provider": "codex", "model": "gpt-5-codex", "favorite": false}]
        }}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["favorites"], json!([]), "{reply}");

    // server.getConfig + subscribeServerConfig snapshot.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 94, "tag": "server.getConfig", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let config = &reply["exit"]["value"];
    assert!(
        config["environment"]["label"]
            .as_str()
            .is_some_and(|label| !label.is_empty())
    );
    assert_eq!(config["auth"]["policy"], "unsafe-no-auth");
    assert!(config["providers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["instanceId"] == "codex"));
    assert_eq!(config["settings"]["environmentName"], "My Machine");
    assert_eq!(config["keybindings"], json!([]));
    assert_eq!(config["availableEditors"], json!([]));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 95, "tag": "subscribeServerConfig", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert_eq!(frame["values"][0]["type"], "snapshot", "{frame}");
    assert_eq!(
        frame["values"][0]["config"]["settings"]["environmentName"],
        "My Machine"
    );
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 95})).await?;

    // pullRequests.* against a repo with no usable forge remote: honest
    // per-project errors / defects, never fabricated rows.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 96, "tag": "pullRequests.list", "payload": {"state": "open", "projectId": project.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["entries"], json!([]));
    assert!(!reply["exit"]["value"]["errors"].as_array().unwrap().is_empty());

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 97, "tag": "pullRequests.filterOptions", "payload": {"kind": "labels", "projectId": project.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["labels"], json!([]));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 98, "tag": "pullRequests.detail", "payload": {"projectId": project.id.to_string(), "repository": "x/y", "number": 1}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 99, "tag": "pullRequests.checks", "payload": {"projectId": project.id.to_string(), "repository": "x/y", "number": 1}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Database storage stream + reclaim + cleanup report.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 100, "tag": "server.getDatabaseStorage", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk");
    assert!(frame["values"][0]["databaseBytes"].as_i64().unwrap() > 0, "{frame}");
    assert_eq!(frame["values"][0]["canReclaim"], true);
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 100})).await?;

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 101, "tag": "server.getStorageCleanupReport", "payload": {}, "headers": []}),
    )
    .await?;
    let mut report_frame = None;
    for _ in 0..6 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(101)) {
            report_frame = Some(frame);
            break;
        }
    }
    let frame = report_frame.expect("cleanup report chunk");
    assert_eq!(frame["values"], json!([null]), "{frame}");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 101})).await?;

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 102, "tag": "server.reclaimDatabaseSpace", "payload": {}, "headers": []}),
    )
    .await?;
    let mut reclaimed = false;
    for _ in 0..6 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(102)) {
            assert_eq!(frame["exit"]["_tag"], "Success", "{frame}");
            reclaimed = true;
            break;
        }
    }
    assert!(reclaimed);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 103, "tag": "server.runStorageCleanup", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["trigger"], "manual");
    assert!(reply["exit"]["value"]["counts"]["kept"].as_i64().is_some());

    // The report is persisted and the subscription now starts from it.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 1035, "tag": "server.getStorageCleanupReport", "payload": {}, "headers": []}),
    )
    .await?;
    let mut report_frame = None;
    for _ in 0..6 {
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId") == Some(&json!(1035)) {
            report_frame = Some(frame);
            break;
        }
    }
    let frame = report_frame.expect("cleanup report chunk");
    assert_eq!(frame["values"][0]["trigger"], "manual", "{frame}");
    assert!(frame["values"][0]["finishedAt"].as_str().is_some(), "{frame}");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 1035})).await?;

    // Lifecycle stream: welcome + ready.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 104, "tag": "subscribeServerLifecycle", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["type"], "welcome", "{frame}");
    assert_eq!(frame["values"][1]["type"], "ready");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 104})).await?;

    // moveWorkspace to another project, then back via directory target.
    let other_dir = directory.path().join("other-proj");
    std::fs::create_dir(&other_dir)?;
    let other = store.add_project(other_dir.to_str().unwrap(), "Other")?;
    let launched_numeric: i64 = launched_id.parse().unwrap();
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 105, "tag": "threads.moveWorkspace", "payload": {"threadId": launched_id.clone(), "target": {"type": "project", "projectId": other.id.to_string()}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["projectId"], other.id.to_string());
    assert_eq!(
        store.thread(launched_numeric)?.expect("thread").project_id,
        other.id
    );

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 106, "tag": "threads.moveWorkspace", "payload": {"threadId": launched_id.clone(), "target": {"type": "directory", "path": other_dir.to_str().unwrap()}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // preparePullRequestThread on a remote-less repo is an honest defect.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 107, "tag": "git.preparePullRequestThread", "payload": {"cwd": repo_cwd, "reference": "1", "mode": "local"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Diagnostics + text-generator models + MCP gateway + OTLP check.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 110, "tag": "server.getTraceDiagnostics", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(
        reply["exit"]["value"]["recordCount"].as_u64().is_some_and(|n| n > 0),
        "live RPC spans were emitted and aggregated: {reply}"
    );
    assert_eq!(reply["exit"]["value"]["error"], Value::Null);

    #[cfg(target_os = "linux")]
    let mut diagnostic_child = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()?;

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 111, "tag": "server.getProcessDiagnostics", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    let process_diagnostics = &reply["exit"]["value"];
    assert!(process_diagnostics["serverPid"].as_u64().unwrap() > 0, "{reply}");
    let child_rows = process_diagnostics["processes"].as_array().unwrap();
    assert_eq!(process_diagnostics["processCount"], child_rows.len());
    assert!(child_rows.iter().all(|row| row["pid"] != process_diagnostics["serverPid"]));

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::ExitStatusExt;

        let pid = diagnostic_child.id().expect("scratch child PID");
        let start_time_ms = child_rows
            .iter()
            .find(|row| row["pid"] == pid)
            .expect("scratch child in diagnostics")["startTimeMs"]
            .as_u64()
            .unwrap();
        for (target, start, expect_signaled) in [
            (process_diagnostics["serverPid"].as_u64().unwrap(), 0, false),
            (u64::from(pid), start_time_ms - 1, false),
            (u64::from(pid), start_time_ms, true),
        ] {
            send_json(
                &mut socket,
                json!({"_tag": "Request", "id": "process-signal", "tag": "server.signalProcess", "payload": {
                    "pid": target, "startTimeMs": start, "signal": "SIGKILL"
                }, "headers": []}),
            )
            .await?;
            let reply = recv_json(&mut socket).await?;
            assert_eq!(reply["exit"]["value"]["signaled"], expect_signaled, "{reply}");
            assert_eq!(reply["exit"]["value"]["message"]["_tag"], if expect_signaled { "None" } else { "Some" });
            if !expect_signaled {
                assert!(diagnostic_child.try_wait()?.is_none());
            }
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), diagnostic_child.wait()).await??.signal(),
            Some(libc::SIGKILL)
        );
    }

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 112, "tag": "server.getHostResources", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(reply["exit"]["value"]["totalMemoryBytes"].as_i64().unwrap() > 0, "{reply}");
    assert!(reply["exit"]["value"]["cpuCount"].as_i64().unwrap() >= 1);
    if let Some(utilization) = reply["exit"]["value"]["cpuUtilization"].as_f64() {
        assert!((0.0..=1.0).contains(&utilization), "{reply}");
    }

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 113, "tag": "server.getProcessResourceHistory", "payload": {"windowMs": 60000, "bucketMs": 1000}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(
        reply["exit"]["value"]["buckets"].as_array().is_some_and(|b| !b.is_empty()),
        "retained sampler buckets: {reply}"
    );
    assert_eq!(reply["exit"]["value"]["windowMs"], 60000);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 114, "tag": "server.getResourceTelemetryHistory", "payload": {"windowMs": 60000, "bucketMs": 1000}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["health"]["native"]["status"], "unavailable", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 115, "tag": "server.listTextGeneratorModels", "payload": {"id": "codex"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["models"], json!([]), "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 116, "tag": "mcpGateway.servers", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"], json!({ "enabled": false, "servers": [] }), "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 117, "tag": "server.checkOtlpEndpoint", "payload": {"signal": "traces", "url": "http://127.0.0.1:1/"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["_tag"], "Unreachable", "{reply}");

    // Keybindings round-trip through getConfig.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 118, "tag": "server.upsertKeybinding", "payload": {"key": "mod+shift+k", "command": "sidebar.toggle"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["keybindings"][0]["shortcut"]["key"], "k");
    assert_eq!(reply["exit"]["value"]["keybindings"][0]["shortcut"]["shiftKey"], true);
    assert_eq!(reply["exit"]["value"]["keybindings"][0]["shortcut"]["modKey"], true);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 119, "tag": "server.getConfig", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["keybindings"].as_array().unwrap().len(), 1, "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 120, "tag": "server.removeKeybinding", "payload": {"key": "mod+shift+k", "command": "sidebar.toggle"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["keybindings"], json!([]), "{reply}");

    // openInEditor resolves against PATH (no editor guaranteed here).
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 120, "tag": "shell.openInEditor", "payload": {"cwd": repo_cwd, "editor": "vscode"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    if reply["exit"]["_tag"] == "Failure" {
        assert!(reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("not available"), "{reply}");
    }

    // agentSessions.scan answers with the candidate shape.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 121, "tag": "agentSessions.scan", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["candidates"].is_array());
    assert!(reply["exit"]["value"]["scannedAt"].as_str().unwrap().ends_with('Z'));

    // Publish is GitHub-only today.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 122, "tag": "sourceControl.publishRepository", "payload": {"cwd": repo_cwd, "provider": "gitlab", "repository": "x/y", "visibility": "private"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply["exit"]["cause"][0]["defect"]
        .as_str()
        .unwrap()
        .contains("unsupported provider"));

    // Webhook schedule upsert mints a path; rotate replaces the token.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 108, "tag": "scheduledTasks.upsert", "payload": {
            "title": "Hooked", "prompt": "hook prompt", "enabled": true,
            "schedule": {"type": "webhook", "signature": null},
            "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
            "workspaceStrategy": {"type": "root"},
            "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
            "runtimeMode": "full-access", "interactionMode": "default"
        }, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["task"]["schedule"]["type"], "webhook");
    let hook_path = reply["exit"]["value"]["task"]["webhook"]["path"]
        .as_str()
        .unwrap()
        .to_string();
    let hook_task_id = reply["exit"]["value"]["task"]["id"].as_str().unwrap().to_string();
    assert!(hook_path.starts_with("/api/hooks/"), "{hook_path}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 109, "tag": "scheduledTasks.rotateWebhookToken", "payload": {"id": hook_task_id}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let rotated_path = reply["exit"]["value"]["task"]["webhook"]["path"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(rotated_path, hook_path);

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 110, "tag": "scheduledTasks.listWebhookDeliveries", "payload": {"id": hook_task_id}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["deliveries"], json!([]), "{reply}");

    // npm release check (network may or may not answer; either is honest).
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 123, "tag": "server.getNpmRelease", "payload": {"spec": "latest"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 124, "tag": "server.prepareTriage", "payload": {"client": {"clientKind": "web"}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["prompt"]
        .as_str()
        .unwrap()
        .contains("Workbench"));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 125, "tag": "preview.list", "payload": {"threadId": thread.id.to_string()}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["sessions"], json!([]), "{reply}");
    assert!(reply["exit"]["value"]["serverEpoch"].as_str().unwrap().contains('-'));

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 126, "tag": "preview.clearProfile", "payload": {"profileId": "p1"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 127, "tag": "subscribeAuthAccess", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["type"], "snapshot", "{frame}");
    assert!(frame["values"][0]["payload"]["pairingLinks"].is_array());
    assert!(frame["values"][0]["payload"]["clientSessions"].is_array());
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 127})).await?;

    // PR write actions fail honestly without a forge remote.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 128, "tag": "pullRequests.comment", "payload": {"projectId": project.id.to_string(), "repository": "x/y", "number": 1, "body": "hello"}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 129, "tag": "pullRequests.setLabels", "payload": {"projectId": project.id.to_string(), "repository": "x/y", "number": 1, "labels": ["bug"], "applied": true}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 130, "tag": "mcpGateway.serverIcons", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"], json!({ "icons": {} }), "{reply}");

    // subscribeVcsBranch: initial branch snapshot.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 131, "tag": "subscribeVcsBranch", "payload": {"cwd": repo_cwd}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["refName"], "main", "{frame}");
    assert_eq!(frame["values"][0]["isRepo"], true);
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 131})).await?;

    drop(socket);
    serve.abort();
    Ok(())
}

/// Serializes every test in this binary that mutates process env
/// (`WORKBENCH_GH_BIN`, fixture HOME, ACP overrides): the guards below
/// hold this lock for their whole lifetime, so parallel tests can no
/// longer rewrite each other's fixture environment. Reentrant per
/// thread because several tests set two variables at once.
#[cfg(unix)]
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(unix)]
thread_local! {
    static ENV_LOCK_STATE: std::cell::RefCell<Option<std::sync::MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
    static ENV_LOCK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(unix)]
struct EnvLockGuard;

#[cfg(unix)]
impl EnvLockGuard {
    fn acquire() -> Self {
        ENV_LOCK_DEPTH.with(|depth| {
            if depth.get() == 0 {
                let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                ENV_LOCK_STATE.with(|state| *state.borrow_mut() = Some(guard));
            }
            depth.set(depth.get() + 1);
        });
        Self
    }
}

#[cfg(unix)]
impl Drop for EnvLockGuard {
    fn drop(&mut self) {
        ENV_LOCK_DEPTH.with(|depth| {
            let next = depth.get().saturating_sub(1);
            depth.set(next);
            if next == 0 {
                ENV_LOCK_STATE.with(|state| {
                    let _ = state.borrow_mut().take();
                });
            }
        });
    }
}

#[cfg(unix)]
struct GhBinGuard {
    _lock: EnvLockGuard,
    previous: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl GhBinGuard {
    fn set(path: &Path) -> Self {
        let lock = EnvLockGuard::acquire();
        let previous = std::env::var_os("WORKBENCH_GH_BIN");
        // SAFETY: the env lock above serializes every env mutation in
        // this binary; the guard restores the previous value on drop
        // before releasing it.
        unsafe { std::env::set_var("WORKBENCH_GH_BIN", path) };
        Self {
            _lock: lock,
            previous,
        }
    }
}

#[cfg(unix)]
impl Drop for GhBinGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var("WORKBENCH_GH_BIN", value) },
            None => unsafe { std::env::remove_var("WORKBENCH_GH_BIN") },
        }
    }
}

/// `pullRequests.summary` / `pullRequests.listStats` over a real local
/// websocket against a scratch git repo, with `gh` replaced by a fixture
/// script via `WORKBENCH_GH_BIN` (the driver's documented test override).
/// No real forge is touched: the fixture answers only `pr view` for two
/// canned pull requests and fails everything else, so concurrent tests in
/// this binary that expect honest forge failures keep theirs.
#[cfg(unix)]
#[tokio::test]
async fn diagnostics_methods_follow_paired_device_tiers() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let root = "ab".repeat(32);
    let server = Server::new(
        store,
        directory.path().join("worktrees"),
        None,
        Some(root.clone()),
    )?;
    let router = server.router();

    // Mint + redeem one pairing per tier through the normal HTTP path.
    let paired = |access: &'static str| {
        let router = router.clone();
        let root = root.clone();
        async move {
            let issue = auth_request(
                &router,
                Method::POST,
                "/api/v1/auth/pairings",
                Some(&root),
                Some(json!({"label": "Phone", "access": access})),
            )
            .await?;
            assert_eq!(issue.status(), StatusCode::CREATED);
            let invite: Value = serde_json::from_str(&text(issue).await?)?;
            let code = invite["code"].as_str().unwrap().to_string();
            let redeem = auth_request(
                &router,
                Method::POST,
                "/api/v1/auth/pair/redeem",
                None,
                Some(json!({"code": code, "access": access})),
            )
            .await?;
            assert_eq!(redeem.status(), StatusCode::CREATED);
            let body: Value = serde_json::from_str(&text(redeem).await?)?;
            assert_eq!(body["access"], access);
            Ok::<String, anyhow::Error>(body["token"].as_str().unwrap().to_string())
        }
    };
    let read_only = paired("read-only").await?;
    let operator = paired("operator").await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    type ClientSocket =
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }

    async fn call(socket: &mut ClientSocket, id: u32, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        Ok(recv_json(socket).await?)
    }

    async fn connect(addr: std::net::SocketAddr, token: Option<&str>) -> Result<ClientSocket> {
        let mut request = format!("ws://{addr}/ws?orchestrationProtocol=2").into_client_request()?;
        if let Some(token) = token {
            request.headers_mut().insert(
                header::AUTHORIZATION,
                axum::http::HeaderValue::from_str(&format!("Bearer {token}"))?,
            );
        }
        Ok(tokio_tungstenite::connect_async(request).await?.0)
    }

    fn assert_scope_refused(reply: &Value) {
        assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
        assert_eq!(
            reply["exit"]["cause"][0]["defect"], "insufficient scopes",
            "{reply}"
        );
    }

    // No credential at all: the handshake itself is refused on a secured host.
    assert!(connect(addr, None).await.is_err());

    // Read-only paired phone: both diagnostics reads now sit at the READ
    // tier (same as server.getHostResources), so the Diagnostics screen
    // loads; signaling is a mutation and stays refused at this tier.
    let mut ro = connect(addr, Some(&read_only)).await?;
    let reply = call(&mut ro, 1, "server.getProcessDiagnostics", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = call(
        &mut ro,
        2,
        "server.getResourceTelemetryHistory",
        json!({"windowMs": 60000, "bucketMs": 5000}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = call(
        &mut ro,
        3,
        "server.signalProcess",
        json!({"pid": 999_999, "startTimeMs": 0, "signal": "SIGTERM"}),
    )
    .await?;
    assert_scope_refused(&reply);

    // Operator paired phone: signaling is admitted (the handler itself
    // refuses the bogus target and answers signaled:false — tier admission,
    // not a scope refusal). Trace diagnostics stay administrator-only.
    let mut op = connect(addr, Some(&operator)).await?;
    let reply = call(
        &mut op,
        1,
        "server.signalProcess",
        json!({"pid": 999_999, "startTimeMs": 0, "signal": "SIGTERM"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["signaled"], false, "{reply}");
    let reply = call(&mut op, 2, "server.getTraceDiagnostics", json!({})).await?;
    assert_scope_refused(&reply);

    serve.abort();
    Ok(())
}

#[tokio::test]
async fn pull_requests_summary_and_list_stats_over_websocket_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/repo.git",
        ],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  case "$3" in
    42)
      cat <<'JSON'
{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [{"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "SUCCESS"}, {"__typename": "CheckRun", "status": "COMPLETED", "conclusion": "FAILURE"}], "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null}
JSON
      exit 0 ;;
    7)
      cat <<'JSON'
{"number": 7, "title": "Merged cleanup", "url": "https://github.com/example/repo/pull/7", "state": "CLOSED", "isDraft": false, "author": {"login": "hubot", "name": null}, "headRefName": "cleanup", "baseRefName": "main", "headRefOid": "def789", "additions": 5, "deletions": 2, "changedFiles": 1, "reviewDecision": "APPROVED", "mergeable": "MERGEABLE", "statusCheckRollup": [], "updatedAt": "2026-12-03T10:00:00Z", "closedAt": "2026-12-03T10:00:00Z", "mergedAt": "2026-12-03T10:00:00Z"}
JSON
      exit 0 ;;
  esac
  echo "Pull request $3 not found" >&2
  exit 1
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        let text = message.into_text()?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        let reply = recv_json(socket).await?;
        assert_eq!(reply["requestId"], id, "{reply}");
        Ok(reply)
    }

    // Summary of an open PR: real fixture-gh fields, upstream vocabulary.
    let reply = request(
        &mut socket,
        201,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "repository": "example/repo", "host": "github.com", "number": 42}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let summary = &reply["exit"]["value"];
    assert_eq!(summary["provider"], "github");
    assert_eq!(summary["projectId"], project.id.to_string());
    assert_eq!(summary["repository"], "example/repo");
    assert_eq!(summary["number"], 42);
    assert_eq!(summary["title"], "Fix the frobnicate");
    assert_eq!(summary["url"], "https://github.com/example/repo/pull/42");
    assert_eq!(summary["state"], "open");
    assert_eq!(summary["isDraft"], false);
    assert_eq!(summary["headBranch"], "fix/frob");
    assert_eq!(summary["baseBranch"], "main");
    assert_eq!(summary["closedAt"], Value::Null);
    assert_eq!(summary["mergedAt"], Value::Null);
    assert_eq!(summary["updatedAt"], "2026-12-02T11:00:00Z");
    assert!(summary["observedAt"].as_i64().unwrap() > 0, "{summary}");
    assert_eq!(summary["author"]["login"], "octocat");
    assert_eq!(summary["author"]["name"], "The Octocat");
    assert_eq!(
        summary["author"]["avatarUrl"],
        "https://avatars.example/octocat.png"
    );
    assert_eq!(summary["additions"], 120);
    assert_eq!(summary["deletions"], 30);
    assert_eq!(summary["changedFiles"], 4);
    assert_eq!(summary["reviewDecision"], "review-required");
    assert_eq!(summary["checksState"], "failing");
    assert_eq!(summary["mergeability"], "mergeable");
    assert_eq!(summary["headSha"], "abc123def456");

    // Summary of a merged PR: `mergedAt` settles the state upstream-style.
    let reply = request(
        &mut socket,
        202,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "repository": "example/repo", "number": 7}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let summary = &reply["exit"]["value"];
    assert_eq!(summary["state"], "merged");
    assert_eq!(summary["mergedAt"], "2026-12-03T10:00:00Z");
    assert_eq!(summary["reviewDecision"], "approved");
    assert_eq!(summary["checksState"], Value::Null);
    assert_eq!(summary["additions"], 5);

    // A repository the selected project is not on is a resolve defect.
    let reply = request(
        &mut socket,
        203,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "repository": "other/repo", "number": 42}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("does not belong to the selected project"),
        "{reply}"
    );

    // Missing repository and unknown number are defects, never guesses.
    let reply = request(
        &mut socket,
        204,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "number": 42}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    let reply = request(
        &mut socket,
        205,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "repository": "example/repo", "number": 999}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // listStats: duplicates collapse, unknown numbers/projects and
    // mismatched repositories are skipped, rows keep input order.
    let reply = request(
        &mut socket,
        206,
        "pullRequests.listStats",
        json!({"refs": [
            {"projectId": project.id.to_string(), "repository": "example/repo", "host": "github.com", "number": 42},
            {"projectId": project.id.to_string(), "repository": "example/repo", "number": 7},
            {"projectId": project.id.to_string(), "repository": "example/repo", "number": 42},
            {"projectId": project.id.to_string(), "repository": "example/repo", "number": 999},
            {"projectId": project.id.to_string(), "repository": "other/repo", "number": 42},
            {"projectId": "9999", "repository": "example/repo", "number": 42}
        ]}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stats = reply["exit"]["value"]["stats"].as_array().expect("stats");
    assert_eq!(stats.len(), 2, "{reply}");
    assert_eq!(stats[0]["projectId"], project.id.to_string());
    assert_eq!(stats[0]["host"], "github.com");
    assert_eq!(stats[0]["repository"], "example/repo");
    assert_eq!(stats[0]["number"], 42);
    assert_eq!(stats[0]["additions"], 120);
    assert_eq!(stats[0]["deletions"], 30);
    assert_eq!(stats[1]["number"], 7);
    assert_eq!(stats[1]["additions"], 5);
    assert_eq!(stats[1]["deletions"], 2);

    // Empty refs are an empty result, not an error.
    let reply = request(
        &mut socket,
        207,
        "pullRequests.listStats",
        json!({"refs": []}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], json!({"stats": []}));

    drop(socket);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn webhook_delivery_verifies_token_records_and_dedupes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    // Claude is not installed on this host, so dispatch fails deterministically.
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Hook target".into(),
            provider: "claude".into(),
            model: None,
            writable: false,
        },
    )?;
    let schedule = store.add_schedule(thread.id, "hook prompt {{body}}", 3600, None)?;
    assert!(store.set_schedule_webhook_token(thread.id, schedule.id, Some("sekrit"))?);
    let router = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?
    .router();

    async fn hook_post(
        router: &Router,
        path: &str,
        delivery: &str,
        body: &'static str,
    ) -> Result<Response> {
        Ok(router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header("x-delivery-id", delivery)
                    .body(Body::from(body))?,
            )
            .await?)
    }

    let hook_path = format!("/api/hooks/{}/sekrit", schedule.id);
    let response = hook_post(&router, &hook_path, "d1", "payload-1").await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.headers().get("x-t3-hook-outcome").unwrap(),
        "dispatch_failed"
    );
    let deliveries = store.webhook_deliveries(schedule.id)?;
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].outcome, "dispatch_failed");
    assert_eq!(
        deliveries[0].rendered_prompt.as_deref(),
        Some("hook prompt payload-1")
    );
    assert!(deliveries[0].error.as_deref().unwrap_or_default().contains("unavailable"));

    // Wrong token: 404, no new row.
    let response = hook_post(
        &router,
        &format!("/api/hooks/{}/wrong", schedule.id),
        "d2",
        "payload-2",
    )
    .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(store.webhook_deliveries(schedule.id)?.len(), 1);

    // Dedupe only applies after an accepted delivery (none here), so the
    // same delivery id dispatches (and fails) again.
    let response = hook_post(&router, &hook_path, "d1", "payload-1").await?;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(store.webhook_deliveries(schedule.id)?.len(), 2);

    // Disabled schedule records a disabled outcome with 409.
    assert!(store.set_schedule_enabled(thread.id, schedule.id, false)?);
    let response = hook_post(&router, &hook_path, "d3", "payload-3").await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.headers().get("x-t3-hook-outcome").unwrap(),
        "disabled"
    );
    let deliveries = store.webhook_deliveries(schedule.id)?;
    assert_eq!(deliveries.len(), 3);
    assert_eq!(deliveries[0].outcome, "disabled");

    // Oversized body is capped before dispatch.
    let big = "x".repeat(1024 * 1024 + 1);
    let response = router
        .clone()
        .oneshot(
            Request::post(&hook_path)
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::CONTENT_LENGTH, big.len().to_string())
                .body(Body::from(big))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    Ok(())
}

#[tokio::test]
async fn browser_session_and_websocket_tickets() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let token = "b".repeat(64);
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt2"), None, Some(token.clone()))?;
    let secured = server.router();

    // Wrong credential is refused; the host token mints a session cookie.
    let response = json_post(
        &secured,
        "/api/auth/browser-session",
        json!({ "credential": "wrong" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = json_post(
        &secured,
        "/api/auth/browser-session",
        json!({ "credential": token }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .expect("session cookie")
        .to_str()?
        .to_string();
    assert!(cookie.contains("workbench_session="), "{cookie}");
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["sessionMethod"], "browser-session-cookie");
    assert!(body["expiresAt"].as_str().unwrap().ends_with('Z'));
    assert_eq!(body["scopes"].as_array().unwrap().len(), 17);

    // Mint an rpc ticket with the bearer token, then connect with it.
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/websocket-ticket",
        Some(&token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let ticket = minted["ticket"].as_str().expect("ticket").to_string();
    assert!(minted["expiresAt"].as_str().unwrap().ends_with('Z'));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = secured.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2&ticket={ticket}"
    ))
    .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "server.probe", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    drop(socket);

    // Tickets are single-use.
    let reused = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2&ticket={ticket}"
    ))
    .await;
    assert!(reused.is_err(), "reused ticket must not upgrade");

    // A DPoP-bound session's rpc ticket is itself proof-bound: minting it
    // needs a proof for the mint request, and upgrading needs a fresh proof
    // whose `ath` hashes the ticket.
    let signer = DpopSigner::new();
    let token_url = "http://127.0.0.1:7878/oauth/token";
    let bootstrap = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange\
         &subject_token={token}\
         &subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap\
         &requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let response = secured
        .clone()
        .oneshot(
            Request::post("/oauth/token")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::ORIGIN, "http://127.0.0.1:7878")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header("dpop", signer.proof("POST", token_url, None))
                .body(Body::from(bootstrap))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let bound: Value = serde_json::from_str(&text(response).await?)?;
    let bound_token = bound["access_token"].as_str().unwrap().to_string();

    let mint_url = "http://127.0.0.1:7878/api/auth/websocket-ticket";
    let mint = |proof: Option<String>| {
        let mut request = Request::post("/api/auth/websocket-ticket")
            .header(header::HOST, "127.0.0.1:7878")
            .header(header::ORIGIN, "http://127.0.0.1:7878")
            .header(header::AUTHORIZATION, format!("DPoP {bound_token}"));
        if let Some(proof) = proof {
            request = request.header("dpop", proof);
        }
        request.body(Body::empty()).unwrap()
    };
    let response = secured.clone().oneshot(mint(None)).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = secured
        .clone()
        .oneshot(mint(Some(signer.proof("POST", mint_url, Some(&bound_token)))))
        .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let bound_ticket = minted["ticket"].as_str().unwrap().to_string();

    let ws_url = format!("http://{addr}/ws");
    let upgrade = |dpop: Option<&str>| {
        let path = match dpop {
            Some(proof) => format!(
                "ws://{addr}/ws?orchestrationProtocol=2&ticket={bound_ticket}&dpop={proof}"
            ),
            None => format!("ws://{addr}/ws?orchestrationProtocol=2&ticket={bound_ticket}"),
        };
        tokio_tungstenite::connect_async(path)
    };
    let refused = upgrade(None).await;
    assert!(refused.is_err(), "bound ticket without proof must fail");
    let wrong_key = DpopSigner::new();
    let refused = upgrade(Some(&wrong_key.proof("GET", &ws_url, Some(&bound_ticket)))).await;
    assert!(refused.is_err(), "bound ticket with another key must fail");
    let proof = signer.proof("GET", &ws_url, Some(&bound_ticket));
    let (mut bound_socket, _) = upgrade(Some(&proof)).await?;
    bound_socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 2, "tag": "server.probe", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = bound_socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    drop(bound_socket);

    // A media ticket does not validate for rpc.
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/websocket-ticket/media",
        Some(&token),
        None,
    )
    .await?;
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let media_ticket = minted["ticket"].as_str().unwrap().to_string();
    let refused = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2&ticket={media_ticket}"
    ))
    .await;
    assert!(refused.is_err(), "media ticket must not upgrade rpc");
    // (oauth flow test follows in its own fn below)

    // OAuth discovery documents are public and upstream-shaped.
    let response = get(&secured, "/.well-known/oauth-protected-resource").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["resource"], "http://127.0.0.1:7878");
    assert_eq!(body["bearer_methods_supported"], json!(["header"]));
    assert_eq!(body["scopes_supported"].as_array().unwrap().len(), 18);

    let response = get(&secured, "/.well-known/oauth-protected-resource/mcp").await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["resource"], "http://127.0.0.1:7878/mcp");

    let response = get(&secured, "/.well-known/oauth-authorization-server").await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["issuer"], "http://127.0.0.1:7878");
    assert_eq!(
        body["token_endpoint"],
        "http://127.0.0.1:7878/oauth/mcp/token"
    );
    assert_eq!(body["grant_types_supported"], json!(["authorization_code"]));
    assert_eq!(
        body["revocation_endpoint"],
        "http://127.0.0.1:7878/oauth/mcp/revoke"
    );
    assert!(!body["scopes_supported"].as_array().unwrap().is_empty());

    // Pairing credential mint → redeem → revoke lifecycle.
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/pairing-token",
        Some(&token),
        Some(json!({ "label": "Phone", "access": "read-only" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let pairing_id = minted["id"].as_str().unwrap().to_string();
    let pairing_code = minted["credential"].as_str().unwrap().to_string();
    assert_eq!(minted["access"], "read-only");

    let response = auth_request(
        &secured,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": pairing_code })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let paired: Value = serde_json::from_str(&text(response).await?)?;
    let device_session_id = paired["id"].as_i64().unwrap();
    let device_token = paired["token"].as_str().unwrap();

    let response = auth_request(
        &secured, Method::POST, "/api/auth/websocket-ticket/media", Some(device_token), None,
    ).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let media_ticket = minted["ticket"].as_str().unwrap();
    let stream_url = format!("ws://{addr}/api/preview-stream/ws?threadId=1&tabId=missing&ticket={media_ticket}");
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut cross_origin = stream_url.as_str().into_client_request()?;
        cross_origin.headers_mut().insert(header::ORIGIN, "https://example.test".parse()?);
        assert!(tokio_tungstenite::connect_async(cross_origin).await.is_err());
    }
    let (mut viewer, _) = tokio_tungstenite::connect_async(&stream_url).await?;
    let closed = viewer.next().await.expect("close frame")?;
    assert!(matches!(closed, tokio_tungstenite::tungstenite::Message::Close(Some(close))
        if u16::from(close.code) == 4404));
    let response = auth_request(
        &secured, Method::POST, "/api/auth/websocket-ticket/media", Some(device_token), None,
    ).await?;
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let revoked_ticket = minted["ticket"].as_str().unwrap();

    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/clients/revoke-others",
        Some(&token),
        None,
    )
    .await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert!(body["revokedCount"].as_u64().unwrap() >= 1, "{body}");
    assert!(tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/preview-stream/ws?threadId=1&tabId=missing&ticket={revoked_ticket}"
    )).await.is_err(), "a revoked device cannot use its pending media ticket");

    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/clients/revoke",
        Some(&token),
        Some(json!({ "sessionId": device_session_id.to_string() })),
    )
    .await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["revoked"], false, "{body}");

    // Mint another, revoke the link itself, then redeeming fails.
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/pairing-token",
        Some(&token),
        Some(json!({ "label": "Tablet" })),
    )
    .await?;
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let second_id = minted["id"].as_str().unwrap().to_string();
    let second_code = minted["credential"].as_str().unwrap().to_string();
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/auth/pairing-links/revoke",
        Some(&token),
        Some(json!({ "id": second_id })),
    )
    .await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["revoked"], true, "{body}");
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": second_code })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let _ = pairing_id;

    serve.abort();
    Ok(())
}

#[tokio::test]
async fn oauth_flow_register_authorize_decide_token_revoke() -> Result<()> {
    // RFC 7636 Appendix B verifier/challenge pair.
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let directory = tempfile::tempdir()?;
    let token = "c".repeat(64);
    let secured = app(&directory, None, Some(token.clone()))?;

    let response = json_post(
        &secured,
        "/oauth/mcp/register",
        json!({
            "client_name": "Test MCP",
            "redirect_uris": ["http://localhost:51234/callback"]
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let registered: Value = serde_json::from_str(&text(response).await?)?;
    let client_id = registered["client_id"].as_str().expect("client_id").to_string();

    let authorize_url = format!(
        "/oauth/mcp/authorize?response_type=code&client_id={client_id}&redirect_uri=http%3A%2F%2Flocalhost%3A51234%2Fcallback&code_challenge={CHALLENGE}&code_challenge_method=S256&state=xyz"
    );
    let response = get(&secured, &authorize_url).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers().get(header::LOCATION).unwrap().to_str()?;
    assert!(location.starts_with("/connect-agent?"), "{location}");

    let authorization = json!({
        "response_type": "code",
        "client_id": client_id,
        "redirect_uri": "http://localhost:51234/callback",
        "code_challenge": CHALLENGE,
        "code_challenge_method": "S256",
        "state": "xyz",
    });
    let response = auth_request(
        &secured,
        Method::POST,
        "/oauth/mcp/approval",
        Some(&token),
        Some(authorization.clone()),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let approval: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(approval["clientName"], "Test MCP");
    let csrf = approval["csrfToken"].as_str().expect("csrf").to_string();
    assert!(approval["oneClickAccess"]
        .as_array()
        .unwrap()
        .iter()
        .any(|level| level == "full-access"));

    let response = auth_request(
        &secured,
        Method::POST,
        "/oauth/mcp/decision",
        Some(&token),
        Some(json!({
            "authorization": authorization,
            "decision": { "_tag": "browser-session", "access": "read-only", "csrfToken": csrf }
        })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let decided: Value = serde_json::from_str(&text(response).await?)?;
    let redirect_to = decided["redirectTo"].as_str().unwrap().to_string();
    let code = redirect_to
        .split("code=")
        .nth(1)
        .expect("code in redirect")
        .split('&')
        .next()
        .unwrap()
        .to_string();
    assert!(redirect_to.contains("state=xyz"), "{redirect_to}");

    async fn form_post(
        router: &Router,
        path: &str,
        body: String,
        bearer: Option<&str>,
    ) -> Result<Response> {
        let mut request = Request::post(path)
            .header(header::HOST, "127.0.0.1:7878")
            .header(header::ORIGIN, "http://127.0.0.1:7878")
            .header(
                header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            );
        if let Some(token) = bearer {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        Ok(router.clone().oneshot(request.body(Body::from(body))?).await?)
    }

    let response = form_post(
        &secured,
        "/oauth/mcp/token",
        format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2Flocalhost%3A51234%2Fcallback&client_id={client_id}&code_verifier={VERIFIER}"
        ),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let granted: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(granted["token_type"], "Bearer");
    assert_eq!(granted["scope"], "orchestration:read");
    let access_token = granted["access_token"].as_str().unwrap().to_string();

    let response = auth_request(
        &secured,
        Method::GET,
        "/api/v1/projects",
        Some(&access_token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = auth_request(
        &secured,
        Method::POST,
        "/api/v1/projects",
        Some(&access_token),
        Some(json!({ "path": "/tmp", "name": "Nope" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = form_post(
        &secured,
        "/oauth/mcp/token",
        format!(
            "grant_type=authorization_code&code={code}&redirect_uri=http%3A%2F%2Flocalhost%3A51234%2Fcallback&client_id={client_id}&code_verifier={VERIFIER}"
        ),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = form_post(
        &secured,
        "/oauth/mcp/revoke",
        format!("token={access_token}"),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let response = auth_request(
        &secured,
        Method::GET,
        "/api/v1/projects",
        Some(&access_token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}
#[tokio::test]
async fn workflow_definitions_persist_validate_and_render_over_scratch_files() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    const RELEASE: &str = r#"const { workflow, step } = T3;

workflow(
  "release",
  {
    version: 1,
    payload: Schema.Struct({}),
    triggers: [every("1 hour"), webhook("push")],
    asks: { feature: "Feature wanted?" },
  },
  Effect.fn(function* () {
    yield* step("one", { returns: Schema.String }, Effect.succeed("x"));
  }),
);
"#;
    const NIGHTLY: &str = r#"T3.workflow("nightly", { version: 1, payload: T3.Tick }, () => Effect.void);
"#;

    fn urlenc(value: &str) -> String {
        value
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect()
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await?
            .expect("frame")?;
        let text = message.into_text()?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        Ok(recv_json(socket).await?)
    }

    let definitions_dir = directory.path().join("workflows");

    // Off by default: reads report the gate, writes change nothing.
    let reply = request(&mut socket, 1, "workflows.getDefinition", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["files"], json!([]));
    assert_eq!(reply["exit"]["value"]["revision"], 0);
    assert!(
        reply["exit"]["value"]["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Workflows are off"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        2,
        "workflows.saveDefinition",
        json!({ "name": "release.ts", "source": RELEASE }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["changed"], false, "{reply}");
    assert!(!definitions_dir.join("release.ts").exists());

    let reply = request(
        &mut socket,
        3,
        "server.updateSettings",
        json!({ "patch": { "workflowsEnabled": true } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["workflowsEnabled"], true);

    let reply = request(&mut socket, 4, "workflows.getDefinition", json!({})).await?;
    let value = &reply["exit"]["value"];
    assert_eq!(value["_tag"], Value::Null);
    assert!(
        value["directory"].as_str().unwrap().ends_with("workflows"),
        "{value}"
    );
    assert_eq!(value["single"], false);
    assert_eq!(value["files"], json!([]));
    assert_eq!(value["problems"], json!([]));
    assert_eq!(value["problem"], Value::Null);

    // A valid save writes the real file and is listed back.
    let reply = request(
        &mut socket,
        5,
        "workflows.saveDefinition",
        json!({ "name": "release.ts", "source": RELEASE }),
    )
    .await?;
    assert_eq!(
        reply["exit"]["value"],
        json!({ "changed": true, "problems": [] }),
        "{reply}"
    );
    assert_eq!(
        std::fs::read_to_string(definitions_dir.join("release.ts"))?,
        RELEASE
    );

    let reply = request(&mut socket, 6, "workflows.getDefinition", json!({})).await?;
    let value = &reply["exit"]["value"];
    assert_eq!(value["files"][0]["name"], "release.ts");
    assert_eq!(value["files"][0]["workflows"], json!(["release@1"]));
    assert_eq!(value["files"][0]["source"], RELEASE);
    assert_eq!(value["files"][0]["problems"], json!([]));

    // An invalid save is refused before anything is written.
    let invalid = RELEASE.replace("webhook(\"push\")", "daily(\"9am\")");
    let reply = request(
        &mut socket,
        7,
        "workflows.saveDefinition",
        json!({ "name": "release.ts", "source": invalid }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["changed"], false, "{reply}");
    let problem = &reply["exit"]["value"]["problems"][0];
    assert!(
        problem["message"]
            .as_str()
            .unwrap()
            .contains("needs a 24-hour time"),
        "{problem}"
    );
    assert_eq!(problem["file"], "release.ts");
    assert_eq!(
        std::fs::read_to_string(definitions_dir.join("release.ts"))?,
        RELEASE
    );

    // A second file defining the same name@version is refused, unwritten.
    let reply = request(
        &mut socket,
        8,
        "workflows.saveDefinition",
        json!({ "name": "other.ts", "source": RELEASE }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["changed"], false, "{reply}");
    assert!(
        reply["exit"]["value"]["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("release@1 is defined twice"),
        "{reply}"
    );
    assert!(!definitions_dir.join("other.ts").exists());

    // Names outside the upstream file-name rule are refused.
    let reply = request(
        &mut socket,
        9,
        "workflows.saveDefinition",
        json!({ "name": "../evil.ts", "source": RELEASE }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["changed"], false, "{reply}");
    assert!(
        reply["exit"]["value"]["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Name the file with letters"),
        "{reply}"
    );

    // Subscribe/counts carry the summaries of what is defined; runs stay empty.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 10, "tag": "workflows.subscribe", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(
        frame["values"][0]["workflows"],
        json!([{
            "name": "release",
            "version": 1,
            "triggers": ["every 1 hour", "webhook push"],
            "asks": [{ "kind": "feature", "label": "Feature wanted?" }],
        }]),
        "{frame}"
    );
    assert_eq!(frame["values"][0]["runs"], json!([]));
    assert_eq!(frame["values"][0]["questions"], json!([]));
    assert!(
        frame["values"][0]["definition"]["revision"]
            .as_i64()
            .unwrap()
            >= 1
    );
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 10})).await?;

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 11, "tag": "workflows.counts", "payload": {}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(
        frame["values"][0],
        json!({ "needsYou": 0, "active": 0, "total": 0 })
    );
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 11})).await?;

    // Run-scoped methods are honest defects: no engine, no runs.
    let reply = request(&mut socket, 12, "workflows.get", json!({ "runId": "nope" })).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("was not found"),
        "{reply}"
    );
    // Answering a wait that is not open is upstream's silent no-op.
    let reply = request(
        &mut socket,
        13,
        "workflows.answer",
        json!({ "runId": "nope", "name": "q", "choice": "yes" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], Value::Null, "{reply}");
    let reply = request(
        &mut socket,
        14,
        "workflows.about",
        json!({ "subject": "https://example.com/item" }),
    )
    .await?;
    assert_eq!(
        reply["exit"]["value"],
        json!({ "runs": [], "questions": [] }),
        "{reply}"
    );

    // The web workspace reads the same files.
    let page = text(get(&router, "/workflows").await?).await?;
    assert!(page.contains("release@1"), "{page}");
    assert!(page.contains("every 1 hour"));
    assert!(page.contains("Asks: Feature wanted?"));
    assert!(page.contains("Has not run yet."));

    let page = text(get(&router, "/workflows?view=queue").await?).await?;
    assert!(page.contains("Nothing waits on you."), "{page}");

    let page = text(get(&router, "/workflows?run=nope").await?).await?;
    assert!(page.contains("This run is not here"), "{page}");

    let page = text(get(&router, "/workflows?definitions=true").await?).await?;
    assert!(page.contains("Every file in"), "{page}");
    assert!(page.contains("release.ts"), "{page}");

    let page = text(get(&router, "/workflows?definitions=true&file=release.ts").await?).await?;
    assert!(page.contains("Schema.Struct"), "{page}");

    // Saving through the form writes the same file the wire reads.
    let response = form(
        &router,
        "/workflows/definitions/save",
        format!("name=second.ts&source={}", urlenc(NIGHTLY)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert_eq!(
        std::fs::read_to_string(definitions_dir.join("second.ts"))?,
        NIGHTLY
    );
    let reply = request(&mut socket, 15, "workflows.getDefinition", json!({})).await?;
    let names: Vec<String> = reply["exit"]["value"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["release.ts", "second.ts"], "{reply}");

    // A refused form save re-renders with the problems and keeps the draft.
    let bad_source =
        NIGHTLY.replace("payload: T3.Tick", "payload: T3.Tick, triggers: [daily(\"9am\")]");
    let response = form(
        &router,
        "/workflows/definitions/save",
        format!("name=second.ts&source={}", urlenc(&bad_source)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let page = text(response).await?;
    assert!(
        page.contains("Not saved. Nothing changed on the server."),
        "{page}"
    );
    assert!(page.contains("needs a 24-hour time"), "{page}");
    assert_eq!(
        std::fs::read_to_string(definitions_dir.join("second.ts"))?,
        NIGHTLY
    );

    // Deleting through the form removes the file from both surfaces.
    let response = form(
        &router,
        "/workflows/definitions/delete",
        "name=second.ts".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(!definitions_dir.join("second.ts").exists());
    let page = text(get(&router, "/workflows?definitions=true").await?).await?;
    assert!(!page.contains("second.ts"), "{page}");

    // Turning off returns every surface to the gated shape.
    let response = form(&router, "/workflows/enable", "enabled=false".to_string()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(get(&router, "/workflows").await?).await?;
    assert!(page.contains("Workflows are off"), "{page}");
    assert!(page.contains("Workflows are off") && page.contains("href=\"/settings/labs\""), "{page}");
    let reply = request(&mut socket, 16, "workflows.getDefinition", json!({})).await?;
    assert!(
        reply["exit"]["value"]["problems"][0]["message"]
            .as_str()
            .unwrap()
            .contains("Workflows are off"),
        "{reply}"
    );
    assert_eq!(reply["exit"]["value"]["files"], json!([]));

    drop(socket);
    serve.abort();
    Ok(())
}

#[cfg(unix)]
struct EnvGuard {
    _lock: EnvLockGuard,
    name: &'static str,
    previous: Option<std::ffi::OsString>,
}

#[cfg(unix)]
impl EnvGuard {
    fn set(name: &'static str, value: &str) -> Self {
        let lock = EnvLockGuard::acquire();
        let previous = std::env::var_os(name);
        // SAFETY: the env lock serializes every env mutation in this
        // binary; the guard restores the previous value on drop before
        // releasing it.
        unsafe { std::env::set_var(name, value) };
        Self {
            _lock: lock,
            name,
            previous,
        }
    }
}

#[cfg(unix)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => unsafe { std::env::set_var(self.name, value) },
            None => unsafe { std::env::remove_var(self.name) },
        }
    }
}

/// `server.searchAcpRegistry` over a real websocket against a fixture
/// registry index served on loopback (via `WORKBENCH_ACP_REGISTRY_URL`),
/// plus the Settings → Providers registry dialog backed by the same
/// catalog. No real CDN fetch happens in the test.
#[cfg(unix)]
#[tokio::test]
async fn acp_registry_search_over_websocket_and_settings_dialog() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => anyhow::bail!("fixture target unsupported on arch {other}"),
    };
    let target = format!("{}-{arch}", std::env::consts::OS.replace("macos", "darwin"));
    let sha = "ab".repeat(32);
    let body = json!({
        "version": "1.0.0",
        "agents": [
            {
                "id": "bad-link-acp", "name": "Bad Link Agent", "version": "1.2.3",
                "description": "Dropped whole: non-HTTPS website",
                "website": "javascript:alert(1)",
                "distribution": {"npx": {"package": "@owner/bad@1.2.3"}}
            },
            {
                "id": "test-acp", "name": "Test Agent", "version": "1.2.3",
                "description": "Reads fixtures", "authors": ["Example Team"],
                "distribution": {"binary": {target: {
                    "archive": "https://example.invalid/agent.tar.gz",
                    "cmd": "./agent",
                    "sha256": sha
                }}}
            }
        ]
    })
    .to_string();

    // Fixture index server: one fixed response per connection.
    let index = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let index_addr = index.local_addr()?;
    let index_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = index.accept().await else {
                continue;
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            tokio::spawn(async move {
                let mut sink = [0u8; 1024];
                let _ = stream.read(&mut sink).await;
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let _url_guard = EnvGuard::set(
        "WORKBENCH_ACP_REGISTRY_URL",
        &format!("http://{index_addr}/registry.json"),
    );

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("worktrees"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 41, "tag": "server.searchAcpRegistry", "payload": {"query": "test", "limit": 5}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let agents = reply["exit"]["value"]["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 1, "{reply}");
    let agent = &agents[0];
    assert_eq!(agent["id"], "test-acp");
    assert_eq!(agent["name"], "Test Agent");
    assert_eq!(agent["version"], "1.2.3");
    assert_eq!(agent["authors"], json!(["Example Team"]));
    assert_eq!(agent["license"], Value::Null);
    assert_eq!(agent["website"], Value::Null);
    assert_eq!(agent["distribution"], "binary");
    assert_eq!(agent["integrity"], "sha256");

    // An over-long query is refused before any fetch.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 42, "tag": "server.searchAcpRegistry", "payload": {"query": "x".repeat(121)}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("120 characters"),
        "{reply}"
    );

    // The settings dialog renders the same catalog search.
    let response = get(&router, "/settings/providers?registry=true&query=test").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    assert!(page.contains("ACP Registry"), "{page}");
    assert!(page.contains("Test Agent"), "{page}");
    assert!(!page.contains("Bad Link Agent"), "{page}");

    drop(socket);
    serve.abort();
    index_server.abort();
    Ok(())
}

/// `pullRequests.preview/routing/stacking/changeBreakdown/filesViewed/
/// reviewerCandidates/labelCandidates` over a real websocket with `gh`
/// replaced by a fixture script (`WORKBENCH_GH_BIN`): `pr view` answers
/// summaries, `api graphql` answers file-stats/viewed/node-id/reviewer
/// reads and captures mutation inputs, `api` answers routing identity and
/// stacks, `label list` answers label candidates. No real forge is
/// touched; unhandled commands fail like a missing `gh` would.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_read_depth_over_websocket_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let capture_dir = directory.path().join("capture");
    std::fs::create_dir_all(&capture_dir)?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in --input=*) f=${{a#--input=}}; cp "$f" "{cap}/last-input.json" 2>/dev/null || true ;; esac
done
case "$1" in
  api)
    case "$2" in
      user) printf '{{"id":12345,"login":"octocat"}}\n'; exit 0 ;;
      graphql)
        q=$(cat "$f")
        case "$q" in
          *markFileAsViewed*) printf '{{"data":{{}}}}\n'; exit 0 ;;
          *PullRequestNodeId*) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}}}}}}\n'; exit 0 ;;
          *"additions deletions"*) printf '{{"data":{{"repository":{{"pullRequest":{{"files":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"path":"src/main.rs","additions":10,"deletions":2}},{{"path":"src/main.test.ts","additions":5,"deletions":1}},{{"path":"__fixtures__/seed.json","additions":3,"deletions":0}},{{"path":"package-lock.json","additions":100,"deletions":0}},{{"path":"README.md","additions":7,"deletions":3}},{{"path":"MockClock.ts","additions":4,"deletions":4}}]}}}}}}}}}}\n'; exit 0 ;;
          *viewerViewedState*) printf '{{"data":{{"repository":{{"pullRequest":{{"files":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"path":"src/main.rs","viewerViewedState":"VIEWED"}},{{"path":"README.md","viewerViewedState":"UNVIEWED"}},{{"path":"src/old.rs","viewerViewedState":"DISMISSED"}}]}}}}}}}}}}\n'; exit 0 ;;
          *ReviewerCandidates*) printf '{{"data":{{"repository":{{"assignableUsers":{{"pageInfo":{{"hasNextPage":false}},"nodes":[{{"login":"octocat","name":"The Octocat","avatarUrl":null}},{{"login":"hubot","name":null,"avatarUrl":"https://avatars.example/hubot.png"}}]}},"pullRequest":{{"author":{{"login":"octocat"}},"reviewRequests":{{"nodes":[{{"requestedReviewer":{{"combinedSlug":"example/platform","slug":"platform","teamName":"Platform","teamAvatarUrl":null}}}},{{"requestedReviewer":{{"login":"mona","name":"Mona","avatarUrl":null}}}}]}}}}}}}}}}\n'; exit 0 ;;
        esac
        echo "fixture gh: unhandled graphql" >&2; exit 1 ;;
      "repos/example/repo/stacks?pull_request=42") printf '[{{"number":9,"html_url":"https://github.com/example/repo/stacks/9","base":"main","pull_requests":[]}}]\n'; exit 0 ;;
      "repos/example/repo/stacks/9") printf '{{"id":9,"number":9,"html_url":"https://github.com/example/repo/stacks/9","base":{{"ref":"main"}},"pull_requests":[{{"number":42,"title":"Fix the frobnicate","draft":false,"state":"open","merged_at":null,"head":{{"ref":"fix/frob","sha":"abc123def456"}}}},{{"number":43,"title":"Follow-up","draft":true,"state":"open","merged_at":null,"head":{{"ref":"follow-up","sha":"def999"}}}}]}}\n'; exit 0 ;;
      "repos/example/repo/stacks?pull_request=7") echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
    esac ;;
  pr)
    if [ "$2" = "view" ]; then
      case "$3" in
        42) cat <<'JSON'
{{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {{"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null, "labels": [{{"name": "bug"}}, {{"name": "applied-missing"}}]}}
JSON
          exit 0 ;;
        7) cat <<'JSON'
{{"number": 7, "title": "Merged cleanup", "url": "https://github.com/example/repo/pull/7", "state": "CLOSED", "isDraft": false, "author": {{"login": "hubot"}}, "headRefName": "cleanup", "baseRefName": "main", "additions": 5, "deletions": 2, "changedFiles": 1, "statusCheckRollup": [], "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-12-03T10:00:00Z", "mergedAt": "2026-12-03T10:00:00Z", "labels": []}}
JSON
          exit 0 ;;
      esac
    fi ;;
  label)
    printf '[{{"name":"bug","description":"Something broke","color":"d73a4a"}},{{"name":"enhancement","description":null,"color":"a2eeef"}}]\n'; exit 0 ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
            cap = capture_dir.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_json(socket).await
    }

    let reference = |number: i64| {
        json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": number,
        })
    };

    // preview: subset only, no updatedAt/observedAt.
    let reply = request(&mut socket, 1, "pullRequests.preview", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let preview = &reply["exit"]["value"];
    assert_eq!(preview["number"], 42);
    assert_eq!(preview["title"], "Fix the frobnicate");
    assert_eq!(preview["state"], "open");
    assert_eq!(preview["createdAt"], "2026-12-01T10:00:00Z");
    assert_eq!(preview["author"]["login"], "octocat");
    assert!(preview.get("updatedAt").is_none(), "{preview}");
    assert!(preview.get("observedAt").is_none(), "{preview}");

    // A reference for another repository is refused for this project.
    let mut wrong = reference(42);
    wrong["repository"] = json!("example/other");
    let reply = request(&mut socket, 2, "pullRequests.preview", wrong).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("does not belong to the selected project"),
        "{reply}"
    );

    // routing identity by host, and routing for a full reference.
    let reply = request(
        &mut socket,
        3,
        "pullRequests.routingIdentity",
        json!({ "host": "github.com" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["accountId"], "12345");
    assert_eq!(reply["exit"]["value"]["viewer"], "octocat");
    assert_eq!(reply["exit"]["value"]["provider"], "github");
    let reply = request(
        &mut socket,
        4,
        "pullRequests.routingIdentity",
        json!({ "host": "nope.example" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("provider-unsupported"),
        "{reply}"
    );
    let reply = request(&mut socket, 5, "pullRequests.routing", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["projectTitle"], "Demo");
    assert_eq!(
        reply["exit"]["value"]["workspaceRoot"],
        directory.path().to_str().unwrap()
    );

    // stack: layers from the detail read; a 404 host answers null.
    let reply = request(&mut socket, 6, "pullRequests.stack", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stack = &reply["exit"]["value"];
    assert_eq!(stack["number"], 9);
    assert_eq!(stack["base"], "main");
    assert_eq!(stack["layers"][0]["number"], 42);
    assert_eq!(stack["layers"][0]["headSha"], "abc123def456");
    assert_eq!(stack["layers"][1]["isDraft"], true);
    let reply = request(&mut socket, 7, "pullRequests.stack", reference(7)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], Value::Null);

    // change breakdown from the paged file-stats read.
    let reply = request(&mut socket, 8, "pullRequests.changeBreakdown", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let breakdown = &reply["exit"]["value"];
    assert_eq!(breakdown["code"], json!({ "additions": 10, "deletions": 2 }));
    assert_eq!(breakdown["tests"], json!({ "additions": 5, "deletions": 1 }));
    assert_eq!(breakdown["mocks"], json!({ "additions": 7, "deletions": 4 }));
    assert_eq!(breakdown["generated"], json!({ "additions": 100, "deletions": 0 }));
    assert_eq!(breakdown["docs"], json!({ "additions": 7, "deletions": 3 }));

    // files viewed read + write (write captures its GraphQL document).
    let reply = request(&mut socket, 9, "pullRequests.filesViewed", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let files = reply["exit"]["value"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{reply}");
    assert_eq!(files[0], json!({ "path": "src/main.rs", "state": "viewed" }));
    assert_eq!(files[1], json!({ "path": "README.md", "state": "unviewed" }));
    assert_eq!(files[2], json!({ "path": "src/old.rs", "state": "dismissed" }));
    assert_eq!(reply["exit"]["value"]["truncated"], false);
    let mut set_payload = reference(42);
    set_payload["files"] = json!([
        { "path": "src/main.rs", "viewed": true },
        { "path": "README.md", "viewed": false },
    ]);
    let reply = request(&mut socket, 10, "pullRequests.setFilesViewed", set_payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let captured = std::fs::read_to_string(capture_dir.join("last-input.json"))?;
    assert!(captured.contains("markFileAsViewed"), "{captured}");
    assert!(captured.contains("PR_node42"), "{captured}");
    assert!(captured.contains("src/main.rs"), "{captured}");

    // reviewer candidates: requested team + user first, author excluded,
    // assignable hubot added; a query narrows to host matches.
    let reply = request(&mut socket, 11, "pullRequests.reviewerCandidates", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let candidates = reply["exit"]["value"]["candidates"].as_array().unwrap();
    let rendered: Vec<String> = candidates
        .iter()
        .map(|c| {
            format!(
                "{}:{}:{}",
                c["kind"].as_str().unwrap(),
                c["id"].as_str().unwrap(),
                c["isRequested"]
            )
        })
        .collect();
    assert_eq!(
        rendered,
        ["team:platform:true", "user:mona:true", "user:hubot:false"],
        "{reply}"
    );
    assert_eq!(candidates[0]["login"], "example/platform");
    let mut queried = reference(42);
    queried["query"] = json!("hub");
    let reply = request(&mut socket, 12, "pullRequests.reviewerCandidates", queried).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let candidates = reply["exit"]["value"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1, "{reply}");
    assert_eq!(candidates[0]["id"], "hubot");

    // label candidates: applied-but-missing label first, repo labels after.
    let reply = request(&mut socket, 13, "pullRequests.labelCandidates", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let candidates = reply["exit"]["value"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 3, "{reply}");
    assert_eq!(
        candidates[0],
        json!({ "name": "applied-missing", "color": null, "description": null, "isApplied": true })
    );
    assert_eq!(candidates[1]["name"], "bug");
    assert_eq!(candidates[1]["color"], "d73a4a");
    assert_eq!(candidates[1]["isApplied"], true);
    assert_eq!(candidates[2]["name"], "enhancement");
    assert_eq!(candidates[2]["isApplied"], false);

    drop(socket);
    serve.abort();
    Ok(())
}

/// `pullRequests.invalidate/reportState/subscribeRefreshes/
/// subscribeLinkedThreadRefreshes/linkedThreads/activity/threadComments`
/// over a real websocket with a fixture `gh` (activity via `pr view`,
/// thread comments via GraphQL, PR creation via `pr create` for the
/// linked-thread writer in the panels route).
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_detail_checks_and_diff_file_contents_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
for a in "$@"; do
  case "$a" in --input=*) f=${a#--input=} ;; esac
done
case "$1" in
  api)
    case "$2" in
      user) printf '{"id":12345,"login":"octocat"}\n'; exit 0 ;;
      graphql)
        q=$(cat "$f")
        case "$q" in
          *mergeCommitAllowed*)
            printf '{"data":{"repository":{"mergeCommitAllowed":true,"squashMergeAllowed":false,"rebaseMergeAllowed":true,"autoMergeAllowed":true,"viewerPermission":"WRITE","pullRequest":{"viewerCanUpdate":true,"viewerDidAuthor":false,"viewerCanUpdateBranch":true,"maintainerCanModify":true,"mergeStateStatus":"CLEAN","isCrossRepository":false,"autoMergeRequest":null,"baseRef":{"compare":{"behindBy":3}},"headRef":{"name":"fix/frob"},"headRepository":{"nameWithOwner":"example/repo","viewerPermission":"WRITE"},"headRepositoryOwner":{"__typename":"User"},"mergedBy":null,"mergeCommit":null,"reviewRequests":{"nodes":[{"requestedReviewer":{"__typename":"User","login":"mona"}},{"requestedReviewer":{"__typename":"Bot","login":"dependabot"}},{"requestedReviewer":{"__typename":"Team","slug":"platform","name":"Platform","organization":{"login":"example"}}}]}}}}}\n'
            exit 0 ;;
        esac
        echo "fixture gh: unhandled graphql" >&2; exit 1 ;;
      "repos/example/repo/pulls/42/files"*)
        printf '[{"filename":"src/main.rs","previous_filename":"src/old.rs","status":"renamed","additions":10,"deletions":2,"patch":"@@ -1 +1 @@\\n-old line\\n+new line\\n"},{"filename":"notes.txt","status":"modified","additions":1,"deletions":1,"patch":"@@ -1 +1 @@\\n-a\\n+b\\n"},{"filename":"img.png","status":"added","additions":0,"deletions":0}]\n'
        exit 0 ;;
      "repos/example/repo/pulls/42")
        printf '{"number":42,"base":{"sha":"base123"},"head":{"sha":"head456"}}\n'; exit 0 ;;
      "repos/example/repo/compare/"*)
        printf '{"merge_base_commit":{"sha":"merge789"}}\n'; exit 0 ;;
      "repos/example/repo/contents/src/main.rs"*)
        case "$2" in *ref=merge789*) printf 'old main contents\n' ;; *) printf 'new main contents\n' ;; esac
        exit 0 ;;
      "repos/example/repo/contents/src/old.rs"*)
        printf 'old main contents\n'; exit 0 ;;
      "repos/example/repo/contents/notes.txt"*)
        printf 'note contents\n'; exit 0 ;;
      "repos/example/repo/contents/img.png"*)
        printf 'PNG\000binary'; exit 0 ;;
    esac ;;
  pr)
    if [ "$2" = "view" ]; then
      case "$3" in
        42) cat <<'JSON'
{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "https://example.com/ci/1"}, {"__typename": "StatusContext", "name": "lint", "state": "FAILURE", "targetUrl": "https://example.com/lint"}], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null, "body": "PR body text", "labels": [{"name": "bug", "color": "d73a4a", "description": "Something broke"}]}
JSON
          exit 0 ;;
        7) cat <<'JSON'
{"number": 7, "title": "Merged cleanup", "url": "https://github.com/example/repo/pull/7", "state": "CLOSED", "isDraft": false, "author": {"login": "hubot"}, "headRefName": "cleanup", "baseRefName": "main", "additions": 5, "deletions": 2, "changedFiles": 1, "statusCheckRollup": [], "createdAt": "2026-11-01T10:00:00Z", "updatedAt": "2026-12-03T10:00:00Z", "mergedAt": "2026-12-03T10:00:00Z", "body": "", "labels": []}
JSON
          exit 0 ;;
      esac
    fi ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store.clone(), directory.path().join("worktrees"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let http_router = serve_router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }

    let reference = |number: i64| {
        json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": number,
        })
    };

    // Detail: real counts, capabilities, permissions, reviewers, checks.
    let reply = request(&mut socket, 1, "pullRequests.detail", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["additions"], 120);
    assert_eq!(detail["deletions"], 30);
    assert_eq!(detail["changedFiles"], 4);
    assert_eq!(detail["body"], "PR body text");
    assert_eq!(detail["headSha"], "abc123def456");
    assert_eq!(detail["capabilities"]["diff"], true);
    assert_eq!(detail["capabilities"]["mergeMethods"], json!(["merge", "squash", "rebase"]));
    assert_eq!(detail["capabilities"]["review"]["verdicts"], json!(["comment", "approve", "request-changes"]));
    assert_eq!(detail["capabilities"]["reviewers"]["searchCandidates"], true);
    assert_eq!(detail["capabilities"]["viewedFiles"], "host");
    let permissions = &detail["viewerPermissions"];
    assert_eq!(permissions["comment"], true);
    assert_eq!(permissions["resolve"], true);
    assert_eq!(permissions["requestReviewers"], true);
    assert_eq!(permissions["labels"], true);
    assert_eq!(permissions["verdicts"], json!(["comment", "approve", "request-changes"]));
    let actions = permissions["actions"].as_array().unwrap();
    assert!(actions.contains(&json!("merge")), "{actions:?}");
    assert!(actions.contains(&json!("delete-branch")), "{actions:?}");
    assert!(actions.contains(&json!("update-branch")), "{actions:?}");
    assert!(!actions.contains(&json!("enable-auto-merge")), "{actions:?}");
    assert_eq!(detail["mergeCapabilities"]["merge"], true);
    assert_eq!(detail["mergeCapabilities"]["squash"], false);
    assert_eq!(detail["mergeCapabilities"]["rebase"], true);
    let reviewers = detail["reviewers"].as_array().unwrap();
    assert_eq!(reviewers.len(), 3, "{reviewers:?}");
    assert!(reviewers.iter().any(|r| r["login"] == "mona"));
    assert!(reviewers.iter().any(|r| r["login"] == "dependabot" && r["isBot"] == true));
    assert!(reviewers.iter().any(|r| r["login"] == "example/platform"));
    assert_eq!(detail["labels"][0]["name"], "bug");
    assert_eq!(detail["labels"][0]["color"], "d73a4a");
    assert_eq!(detail["labels"][0]["description"], "Something broke");
    let checks = detail["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2, "{checks:?}");
    assert!(checks.iter().any(|c| c["name"] == "ci" && c["status"] == "success" && c["url"] == "https://example.com/ci/1"));
    assert!(checks.iter().any(|c| c["name"] == "lint" && c["status"] == "failure"));
    assert_eq!(detail["behindBy"], 3);
    assert_eq!(detail["baseComparison"], "behind");
    assert_eq!(detail["maintainerCanModify"], true);
    assert_eq!(detail["autoMergeEnabled"], false);

    // Checks RPC carries the same per-check rows.
    let reply = request(&mut socket, 2, "pullRequests.checks", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "failing");
    assert_eq!(reply["exit"]["value"]["checks"].as_array().unwrap().len(), 2);

    // Merged PR detail resolves through the any-state read.
    let reply = request(&mut socket, 3, "pullRequests.detail", reference(7)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "merged");
    assert_eq!(reply["exit"]["value"]["mergedAt"], "2026-12-03T10:00:00Z");
    assert_eq!(reply["exit"]["value"]["additions"], 5);

    // diffFileContents: renamed file expands at merge-base and head.
    let mut renamed = reference(42);
    renamed["changeType"] = json!("rename-changed");
    renamed["oldPath"] = json!("src/old.rs");
    renamed["newPath"] = json!("src/main.rs");
    let reply = request(&mut socket, 4, "pullRequests.diffFileContents", renamed).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["oldContents"], "old main contents\n");
    assert_eq!(reply["exit"]["value"]["newContents"], "new main contents\n");

    // Unchanged paths are refused (no arbitrary repo reads through a PR).
    let mut unchanged = reference(42);
    unchanged["changeType"] = json!("change");
    unchanged["oldPath"] = json!("README.md");
    unchanged["newPath"] = json!("README.md");
    let reply = request(&mut socket, 5, "pullRequests.diffFileContents", unchanged).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("not part of the change request"), "{reply}");

    // Binary contents are refused.
    let mut binary = reference(42);
    binary["changeType"] = json!("new");
    binary["oldPath"] = json!("img.png");
    binary["newPath"] = json!("img.png");
    let reply = request(&mut socket, 6, "pullRequests.diffFileContents", binary).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // HTTP POST /api/pull-requests/diff serves the assembled patch page.
    let response = json_post(
        &http_router,
        "/api/pull-requests/diff",
        reference(42),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let diff: Value = serde_json::from_str(&text(response).await?)?;
    assert!(diff["patch"].as_str().unwrap().contains("new line"), "{diff}");
    assert!(diff["patch"].as_str().unwrap().contains("+b"), "{diff}");
    assert_eq!(diff["nextCursor"], Value::Null);
    // img.png has no patch upstream either, so the page reports truncated.
    assert_eq!(diff["truncated"], true);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn pull_requests_refresh_linked_activity_and_thread_comments_with_fixture_gh(
) -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let git = |args: &[&str]| -> Result<()> {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(directory.path())
                .status()?
                .success(),
            "git {args:?} failed"
        );
        Ok(())
    };
    git(&["init", "--quiet"])?;
    git(&["checkout", "--quiet", "-b", "fix/frob"])?;
    std::fs::write(directory.path().join("README.md"), "# Fixture\n")?;
    git(&["add", "."])?;
    git(&[
        "-c",
        "user.email=t@example.com",
        "-c",
        "user.name=T",
        "commit",
        "--quiet",
        "-m",
        "seed",
    ])?;
    git(&["remote", "add", "origin", "https://github.com/example/repo.git"])?;
    git(&["update-ref", "refs/remotes/origin/fix/frob", "HEAD"])?;

    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
case "$1" in
  api)
    if [ "$2" = "graphql" ]; then
      for a in "$@"; do case "$a" in --input=*) f=${a#--input=} ;; esac; done
      q=$(cat "$f")
      case "$q" in
        *ReviewThreadsActivity*) printf '{"data":{"viewer":{"login":"octocat"},"repository":{"pullRequest":{"id":"PR_node42","reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{"id":"PRRT_thread1","path":"src/main.rs","line":12,"side":"RIGHT","isResolved":false,"isOutdated":false,"comments":{"pageInfo":{"hasNextPage":false},"nodes":[{"id":"tc1","isMinimized":false,"author":{"login":"mona","name":"Mona","avatarUrl":null},"body":"Please rename this","createdAt":"2026-12-01T12:00:00Z","lastEditedAt":null,"url":"https://github.com/example/repo/pull/42#discussion_r9","pullRequestReview":{"url":"https://github.com/example/repo/pull/42#pullrequestreview-9"},"reactions":{"nodes":[{"content":"THUMBS_UP","actor":{"login":"hubot"}},{"content":"THUMBS_UP","actor":{"login":"octocat"}}]}},{"id":"tc2","isMinimized":true,"author":{"login":"mona"},"body":"Hidden","createdAt":"2026-12-01T12:01:00Z","lastEditedAt":null,"url":null,"pullRequestReview":null,"reactions":{"nodes":[]}}]}}]},"reviewRequests":{"nodes":[{"requestedReviewer":{"__typename":"User","login":"mona","name":"Mona","avatarUrl":"https://avatars.example/mona.png"}},{"requestedReviewer":{"__typename":"Team","slug":"platform","name":"Platform","organization":{"login":"example"}}}]}}}}}\n'; exit 0 ;;
        *PRRT_other*) printf '{"data":{"viewer":{"login":"octocat"},"repository":{"pullRequest":{"id":"PR_node42"}},"node":{"pullRequest":{"id":"PR_other"},"comments":{"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}\n'; exit 0 ;;
        *ReviewThreadComments*) printf '{"data":{"viewer":{"login":"octocat"},"repository":{"pullRequest":{"id":"PR_node42"}},"node":{"pullRequest":{"id":"PR_node42"},"comments":{"pageInfo":{"hasNextPage":true,"endCursor":"cur1"},"nodes":[{"id":"c1","isMinimized":false,"author":{"login":"octocat","name":"The Octocat","avatarUrl":null},"body":"First","createdAt":"2026-12-01T11:00:00Z","lastEditedAt":null,"url":"https://github.com/example/repo/pull/42#discussion_r1","pullRequestReview":{"url":"https://github.com/example/repo/pull/42#pullrequestreview-1"},"reactions":{"nodes":[{"content":"THUMBS_UP","actor":{"login":"hubot"}},{"content":"THUMBS_UP","actor":{"login":"octocat"}},{"content":"HEART","actor":{"login":"hubot"}}]}},{"id":"c2","isMinimized":true,"author":{"login":"hubot"},"body":"Hidden","createdAt":"2026-12-01T11:30:00Z","lastEditedAt":null,"url":null,"pullRequestReview":null,"reactions":{"nodes":[]}},{"id":"c3","isMinimized":false,"author":{"login":"hubot"},"body":"Third","createdAt":"2026-12-01T12:00:00Z","lastEditedAt":"2026-12-01T12:30:00Z","url":null,"pullRequestReview":null,"reactions":{"nodes":[]}}]}}}}\n'; exit 0 ;;
      esac
    fi ;;
  pr)
    case "$2" in
      create) printf 'https://github.com/example/repo/pull/99\n'; exit 0 ;;
      view)
        case "$4" in
          *comments*)
            cat <<'JSON'
{"author": {"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}, "comments": [{"id": "ic1", "author": {"login": "hubot", "name": null}, "body": "Looks good", "createdAt": "2026-12-01T11:00:00Z", "url": "https://github.com/example/repo/pull/42#issuecomment-1"}, {"id": "ic2", "author": {"login": "mona"}, "body": "Second", "createdAt": "2026-12-01T10:00:00Z", "url": null}], "reviews": [{"author": {"login": "hubot"}, "body": "LGTM", "submittedAt": "2026-12-01T12:00:00Z", "state": "APPROVED"}], "commits": [{"oid": "abc123def456", "messageHeadline": "Fix the frobnicate", "committedDate": "2026-12-01T09:00:00Z", "authors": [{"name": "Octo Cat", "email": "o@example.com", "login": "octocat"}]}]}
JSON
            exit 0 ;;
        esac ;;
    esac ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "PR thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    anyhow::ensure!(
        store.link_pull_request(thread.id, "github.com", "example/repo", 42)?,
        "link seed failed"
    );
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_json(socket).await
    }
    let reference = |number: i64| {
        json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": number,
        })
    };

    // linkedThreads: seeded link found, other numbers and unknown
    // projects answer an empty success (upstream canonicalisation rule).
    let reply = request(&mut socket, 1, "pullRequests.linkedThreads", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let threads = reply["exit"]["value"]["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{reply}");
    assert_eq!(threads[0]["id"], thread.id.to_string());
    assert_eq!(threads[0]["title"], "PR thread");
    assert_eq!(threads[0]["archivedAt"], Value::Null);
    let reply = request(&mut socket, 2, "pullRequests.linkedThreads", reference(43)).await?;
    assert_eq!(reply["exit"]["value"], json!({ "threads": [] }), "{reply}");
    let reply = request(
        &mut socket,
        3,
        "pullRequests.linkedThreads",
        json!({ "projectId": "9999", "repository": "example/repo", "number": 42 }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], json!({ "threads": [] }), "{reply}");

    // Unscoped refresh subscription receives bare revisions; a global
    // invalidate bumps revision 1. Frames may interleave with the Exit.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 50, "tag": "pullRequests.subscribeRefreshes", "payload": {}, "headers": []}),
    )
    .await?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 51, "tag": "pullRequests.invalidate", "payload": {}, "headers": []}),
    )
    .await?;
    let mut saw_revision_one = false;
    let mut saw_exit = false;
    for _ in 0..4 {
        let frame = recv_json(&mut socket).await?;
        if frame["_tag"] == "Chunk" && frame["values"][0] == 1 {
            saw_revision_one = true;
        }
        if frame["_tag"] == "Exit" && frame["requestId"] == 51 {
            assert_eq!(frame["exit"]["_tag"], "Success", "{frame}");
            assert_eq!(frame["exit"]["value"], Value::Null, "{frame}");
            saw_exit = true;
        }
        if saw_revision_one && saw_exit {
            break;
        }
    }
    assert!(saw_revision_one, "expected a revision-1 chunk");
    assert!(saw_exit, "expected the invalidate Exit");
    // filesViewedOnly is a successful no-op with no refresh event behind
    // it on this server (no epoch modelled); reportState accepts and
    // dedupes identical reports inside the window.
    let reply = request(
        &mut socket,
        52,
        "pullRequests.invalidate",
        json!({ "filesViewedOnly": true }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    // reportState takes the reference nested, not flattened.
    let nested = json!({ "reference": reference(42), "state": "closed", "isDraft": false });
    for id in [53, 54] {
        let reply = request(&mut socket, id, "pullRequests.reportState", nested.clone()).await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    }
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 50})).await?;

    // Scoped subscription replays the latest event on connect.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 55, "tag": "pullRequests.subscribeRefreshes", "payload": {"scoped": true}, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(frame["values"][0]["revision"], 1, "{frame}");
    assert_eq!(frame["values"][0]["reason"], "invalidate", "{frame}");
    assert!(frame["values"][0]["streamId"].as_str().is_some_and(|s| !s.is_empty()), "{frame}");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 55})).await?;

    // Linked-thread refreshes fire when the panels writer links a newly
    // created pull request to this thread.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 56, "tag": "pullRequests.subscribeLinkedThreadRefreshes", "payload": {}, "headers": []}),
    )
    .await?;
    let response = json_post(
        &router,
        &format!("/api/v1/threads/{}/forge/pull-requests", thread.id),
        json!({ "title": "New thing", "body": "details" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let created: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(created["url"], "https://github.com/example/repo/pull/99", "{created}");
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(frame["values"][0], 1, "{frame}");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 56})).await?;
    let reply = request(&mut socket, 57, "pullRequests.linkedThreads", reference(99)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let threads = reply["exit"]["value"]["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{reply}");
    assert_eq!(threads[0]["id"], thread.id.to_string());

    // Activity (step-1 gh read): comments sorted, review kind/state,
    // commits, empty threads reported truncated.
    let reply = request(&mut socket, 60, "pullRequests.activity", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let activity = &reply["exit"]["value"];
    assert_eq!(activity["author"]["login"], "octocat");
    // Step-1 comments (3) plus the one visible step-2 thread comment
    // (the minimized one is skipped, like threadComments hiding).
    assert_eq!(activity["commentCount"], 4, "{activity}");
    assert_eq!(activity["commentsTruncated"], false);
    assert_eq!(activity["reviewThreadsTruncated"], false);
    let threads = activity["reviewThreads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{activity}");
    assert_eq!(threads[0]["id"], "PRRT_thread1");
    assert_eq!(threads[0]["path"], "src/main.rs");
    assert_eq!(threads[0]["line"], 12);
    assert_eq!(threads[0]["side"], "right");
    assert_eq!(threads[0]["isResolved"], false);
    assert_eq!(threads[0]["isOutdated"], false);
    let thread_comments = threads[0]["comments"].as_array().unwrap();
    assert_eq!(thread_comments.len(), 1, "{threads:?}");
    assert_eq!(thread_comments[0]["body"], "Please rename this");
    assert_eq!(thread_comments[0]["author"]["login"], "mona");
    assert_eq!(thread_comments[0]["reactions"][0]["content"], "thumbs-up");
    assert_eq!(thread_comments[0]["reactions"][0]["count"], 2);
    let activity_reviewers = activity["reviewers"].as_array().unwrap();
    assert_eq!(activity_reviewers.len(), 2, "{activity}");
    assert_eq!(activity_reviewers[0]["login"], "mona");
    assert_eq!(activity_reviewers[0]["avatarUrl"], "https://avatars.example/mona.png");
    assert_eq!(activity_reviewers[1]["login"], "example/platform");
    let kinds: Vec<&str> = activity["comments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|comment| comment["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["issue-comment", "issue-comment", "review"]);
    assert_eq!(activity["comments"][2]["reviewState"], "approved");
    assert_eq!(activity["comments"][0]["id"], "ic2");
    assert_eq!(activity["commits"][0]["oid"], "abc123def456");
    assert_eq!(activity["commits"][0]["authors"][0]["login"], "octocat");

    // Thread comments: minimized hidden + counted, reactions grouped,
    // canEdit from the viewer, nextCursor passthrough; a thread from
    // another pull request is refused.
    let mut payload = reference(42);
    payload["threadId"] = json!("PRRT_thread1");
    payload["cursor"] = json!("");
    let reply = request(&mut socket, 61, "pullRequests.threadComments", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["nextCursor"], "cur1");
    assert_eq!(value["hiddenCount"], 1);
    let comments = value["comments"].as_array().unwrap();
    assert_eq!(comments.len(), 2, "{value}");
    assert_eq!(comments[0]["id"], "c1");
    assert_eq!(comments[0]["canEdit"], true);
    assert_eq!(comments[0]["reviewUrl"], "https://github.com/example/repo/pull/42#pullrequestreview-1");
    let reactions = comments[0]["reactions"].as_array().unwrap();
    assert_eq!(reactions.len(), 2, "{reactions:?}");
    assert_eq!(reactions[0]["content"], "thumbs-up");
    assert_eq!(reactions[0]["count"], 2);
    assert_eq!(comments[1]["canEdit"], false);
    assert_eq!(comments[1]["editedAt"], "2026-12-01T12:30:00Z");
    let mut payload = reference(42);
    payload["threadId"] = json!("PRRT_other");
    payload["cursor"] = json!("");
    let reply = request(&mut socket, 62, "pullRequests.threadComments", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("does not belong to this pull request"),
        "{reply}"
    );

    drop(socket);
    serve.abort();
    Ok(())
}

/// `pullRequests.reportState` consumer: a non-deduped report (valid
/// from a read-only device, upstream's read scope) publishes a state
/// change and syncs the linked threads' snapshots from a fresh provider
/// summary read — the reported state itself never overlays detail or
/// summary reads. The fixture `gh` counts `pr view` calls in a file.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_report_state_syncs_linked_snapshot_without_overriding_reads(
) -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let counter = directory.path().join("pr-view-count");
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
case "$1" in
  api)
    case "$2" in
      graphql)
        for a in "$@"; do case "$a" in --input=*) f=${{a#--input=}} ;; esac; done
        q=$(cat "$f")
        case "$q" in
          *mergeCommitAllowed*)
            printf '{{"data":{{"repository":{{"mergeCommitAllowed":true,"squashMergeAllowed":true,"rebaseMergeAllowed":true,"autoMergeAllowed":true,"viewerPermission":"WRITE","pullRequest":{{"viewerCanUpdate":true,"viewerDidAuthor":false,"viewerCanUpdateBranch":true,"maintainerCanModify":true,"mergeStateStatus":"CLEAN","isCrossRepository":false,"autoMergeRequest":null,"baseRef":{{"compare":{{"behindBy":0}}}},"headRef":{{"name":"fix/frob"}},"headRepository":{{"nameWithOwner":"example/repo","viewerPermission":"WRITE"}},"headRepositoryOwner":{{"__typename":"User"}},"mergedBy":null,"mergeCommit":null,"reviewRequests":{{"nodes":[]}}}}}}}}}}\n'
            exit 0 ;;
        esac ;;
    esac ;;
  pr)
    if [ "$2" = "view" ]; then
      COUNTER="{counter}"
      c=$(cat "$COUNTER" 2>/dev/null || echo 0)
      c=$((c + 1)); printf %s "$c" > "$COUNTER"
      case "$3" in
        42) cat <<'JSON'
{{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {{"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null, "body": "PR body text", "labels": []}}
JSON
          exit 0 ;;
      esac
    fi ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
            counter = counter.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);
    let views = || {
        std::fs::read_to_string(&counter)
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok())
            .unwrap_or(0)
    };

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "PR thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    anyhow::ensure!(
        store.link_pull_request_with_url(
            thread.id,
            "github.com",
            "example/repo",
            42,
            "https://github.com/example/repo/pull/42",
        )?,
        "link seed failed"
    );
    let host_token = "a".repeat(64);
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        Some(host_token.clone()),
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    // A read-only device pairing for the reportState calls.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/pairing-token",
        Some(&host_token),
        Some(json!({ "label": "Phone", "access": "read-only" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let code = minted["credential"].as_str().unwrap().to_string();
    let response = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": code })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let paired: Value = serde_json::from_str(&text(response).await?)?;
    let read_token = paired["token"].as_str().unwrap().to_string();

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn connect(addr: std::net::SocketAddr, token: &str) -> Result<ClientSocket> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
        let mut request = format!("ws://{addr}/ws?orchestrationProtocol=2")
            .into_client_request()?;
        request.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse()?,
        );
        Ok(tokio_tungstenite::connect_async(request).await?.0)
    }
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let mut admin = connect(addr, &host_token).await?;
    let mut reader = connect(addr, &read_token).await?;

    let reference = json!({
        "projectId": project.id.to_string(),
        "repository": "example/repo",
        "number": 42,
    });
    // Before any report the link is present with a null snapshot.
    let reply = request(
        &mut admin,
        1,
        "orchestration.getThreadProjection",
        json!({ "threadId": thread.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let links = &reply["exit"]["value"]["thread"]["pullRequests"];
    assert_eq!(links.as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(links[0]["url"], "https://github.com/example/repo/pull/42");
    assert_eq!(links[0]["source"], "created");
    assert_eq!(links[0]["snapshot"], Value::Null);

    // A read-only device reports `merged`; the provider still says open.
    // The sync consumer re-reads the summary (one `pr view`) and stores
    // the provider snapshot — the report does not outrank the read.
    let reply = request(
        &mut reader,
        1,
        "pullRequests.reportState",
        json!({ "reference": reference, "state": "merged", "isDraft": false }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(views(), 1, "one summary re-read for the sync");
    let reply = request(
        &mut admin,
        2,
        "orchestration.getThreadProjection",
        json!({ "threadId": thread.id.to_string() }),
    )
    .await?;
    let snapshot = &reply["exit"]["value"]["thread"]["pullRequests"][0]["snapshot"];
    assert_eq!(snapshot["state"], "open", "{reply}");
    assert_eq!(snapshot["title"], "Fix the frobnicate");
    assert_eq!(snapshot["headBranch"], "fix/frob");
    assert_eq!(snapshot["baseBranch"], "main");
    assert_eq!(snapshot["additions"], 120);
    assert_eq!(snapshot["reviewDecision"], "review-required");
    let synced_at = snapshot["syncedAt"].clone();
    assert!(synced_at.as_str().is_some_and(|text| !text.is_empty()));

    // Detail reads stay provider-fresh: no overlay from the report.
    let reply = request(&mut admin, 3, "pullRequests.detail", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "open", "{reply}");
    assert_eq!(views(), 2);

    // An identical report inside the dedupe window re-reads nothing and
    // leaves the synced snapshot untouched.
    let reply = request(
        &mut reader,
        2,
        "pullRequests.reportState",
        json!({ "reference": reference, "state": "merged", "isDraft": false }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(views(), 2, "deduped report must not re-read");
    let reply = request(
        &mut admin,
        4,
        "orchestration.getThreadProjection",
        json!({ "threadId": thread.id.to_string() }),
    )
    .await?;
    assert_eq!(
        reply["exit"]["value"]["thread"]["pullRequests"][0]["snapshot"]["syncedAt"],
        synced_at,
        "{reply}"
    );

    // A draft change is not deduped (upstream's dedupe sequence), so it
    // syncs again; an invalid state literal is refused.
    let reply = request(
        &mut reader,
        3,
        "pullRequests.reportState",
        json!({ "reference": reference, "state": "merged", "isDraft": true }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(views(), 3, "draft change must re-read");
    let reply = request(
        &mut reader,
        4,
        "pullRequests.reportState",
        json!({ "reference": reference, "state": "banana" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    drop(admin);
    drop(reader);
    serve.abort();
    Ok(())
}

/// `pullRequests.updateComment/submitReview/replyToThread/
/// setThreadResolution/setReaction/reviewGuide/generateReviewGuide`
/// over a real websocket against a fixture `gh`: GraphQL mutations are
/// captured via their `--input` files, the review submission via the
/// REST reviews call, and guide generation runs the honest stage-A
/// Running→Failed path (no text-generation backend exists yet).
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_mutations_and_review_guide_over_websocket_with_fixture_gh(
) -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let capture_dir = directory.path().join("capture");
    std::fs::create_dir_all(&capture_dir)?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in --input=*) f=${{a#--input=}}; cp "$f" "{cap}/last-input.json" 2>/dev/null || true ;; esac
done
case "$1" in
  api)
    case "$2" in
      graphql)
        q=$(cat "$f")
        case "$q" in
          *PullRequestSubject*)
            case "$q" in
              *PRRT_other*) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}},"node":{{"id":"PRRT_other","pullRequest":{{"id":"PR_other"}}}}}}}}\n' ;;
              *IC_wrong*) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}},"node":{{"id":"IC_wrong","issue":{{"number":7}}}}}}}}\n' ;;
              *) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}},"node":{{"id":"subject-1","pullRequest":{{"id":"PR_node42"}}}}}}}}\n' ;;
            esac
            exit 0 ;;
          *PullRequestNodeId*) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}}}}}}\n'; exit 0 ;;
          *) printf '{{"data":{{}}}}\n'; exit 0 ;;
        esac ;;
      "repos/example/repo/pulls/42/reviews") printf '{{"id":555}}\n'; exit 0 ;;
    esac ;;
  pr)
    if [ "$2" = "view" ] && [ "$3" = "42" ]; then
      cat <<'JSON'
{{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {{"login": "octocat"}}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "statusCheckRollup": [], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null, "labels": []}}
JSON
      exit 0
    fi ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
            cap = capture_dir.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_json(socket).await
    }
    let last_input = |name: &str| -> Result<String> {
        std::fs::read_to_string(capture_dir.join("last-input.json"))
            .map_err(|_| anyhow::anyhow!("no captured input for {name}"))
    };
    let reference = |extra: Value| {
        let mut payload = json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": 42,
        });
        payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        payload
    };

    // updateComment: both kinds route to their own mutation; a subject
    // from another pull request is refused before any mutation.
    let reply = request(
        &mut socket,
        1,
        "pullRequests.updateComment",
        reference(json!({ "commentId": "IC_1", "kind": "issue-comment", "body": "Edited" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(last_input("issue")?.contains("UpdateIssueComment"));
    let reply = request(
        &mut socket,
        2,
        "pullRequests.updateComment",
        reference(json!({ "commentId": "RC_1", "kind": "review-comment", "body": "Edited too" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(last_input("review")?.contains("UpdateReviewComment"));
    let reply = request(
        &mut socket,
        3,
        "pullRequests.updateComment",
        reference(json!({ "commentId": "IC_wrong", "kind": "issue-comment", "body": "Nope" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("does not belong to this pull request"),
        "{reply}"
    );

    // submitReview: event/commit mapping, one-line range collapse, and
    // the pinned-head refusal.
    let reply = request(
        &mut socket,
        4,
        "pullRequests.submitReview",
        reference(json!({
            "verdict": "approve",
            "body": "Ship it",
            "expectedHeadSha": "abc123def456",
            "comments": [
                { "path": "src/main.rs", "position": { "kind": "added", "newLine": 10 }, "startPosition": { "kind": "added", "newLine": 10 }, "body": "Nice" },
                { "path": "src/old.rs", "position": { "kind": "context", "oldLine": 3, "newLine": 4, "side": "left" }, "body": "Hmm" }
            ]
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let submission: Value = serde_json::from_str(&last_input("review")?)?;
    assert_eq!(submission["event"], "APPROVE");
    assert_eq!(submission["commit_id"], "abc123def456");
    assert_eq!(submission["comments"][0]["line"], 10);
    assert_eq!(submission["comments"][0]["side"], "RIGHT");
    assert!(submission["comments"][0].get("start_line").is_none(), "{submission}");
    assert_eq!(submission["comments"][1]["line"], 3);
    assert_eq!(submission["comments"][1]["side"], "LEFT");
    let reply = request(
        &mut socket,
        5,
        "pullRequests.submitReview",
        reference(json!({
            "verdict": "comment", "body": "Stale", "expectedHeadSha": "deadbeef", "comments": []
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("The head is now abc123def456, not deadbeef"),
        "{reply}"
    );

    // reply + resolution mutations.
    let reply = request(
        &mut socket,
        6,
        "pullRequests.replyToThread",
        reference(json!({ "threadId": "PRRT_thread1", "body": "Reply text" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(last_input("reply")?.contains("addPullRequestReviewThreadReply"));
    let reply = request(
        &mut socket,
        7,
        "pullRequests.setThreadResolution",
        reference(json!({ "threadId": "PRRT_thread1", "resolved": true })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(last_input("resolve")?.contains("mutation ResolveReviewThread"));
    let reply = request(
        &mut socket,
        8,
        "pullRequests.setThreadResolution",
        reference(json!({ "threadId": "PRRT_thread1", "resolved": false })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(last_input("unresolve")?.contains("mutation UnresolveReviewThread"));

    // Reactions: PR subject resolves through the node-id read; an
    // explicit subject goes through the belongs check first.
    let reply = request(
        &mut socket,
        9,
        "pullRequests.setReaction",
        reference(json!({ "content": "thumbs-up", "reacted": true })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let captured = last_input("reaction")?;
    assert!(captured.contains("addReaction"), "{captured}");
    assert!(captured.contains("THUMBS_UP"), "{captured}");
    assert!(captured.contains("PR_node42"), "{captured}");
    let reply = request(
        &mut socket,
        10,
        "pullRequests.setReaction",
        reference(json!({ "subjectId": "PRRT_thread1", "content": "heart", "reacted": false })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let captured = last_input("unreaction")?;
    assert!(captured.contains("removeReaction"), "{captured}");
    assert!(captured.contains("HEART"), "{captured}");

    // Review guide stage A: get shows the live head with no guide/run;
    // generate refuses while guides are off (upstream's exact detail),
    // then claims a Running run that finishes Failed (no text-gen
    // backend on this server) without fabricating a guide.
    let reply = request(&mut socket, 11, "pullRequests.reviewGuide", reference(json!({}))).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["guide"], Value::Null);
    assert_eq!(reply["exit"]["value"]["run"], Value::Null);
    assert_eq!(reply["exit"]["value"]["currentHeadSha"], "abc123def456");
    let reply = request(
        &mut socket,
        12,
        "pullRequests.generateReviewGuide",
        reference(json!({})),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("Review guides are off"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        13,
        "server.updateSettings",
        json!({ "patch": { "reviewGuidesEnabled": true } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        14,
        "pullRequests.generateReviewGuide",
        reference(json!({})),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["run"]["_tag"], "Running");
    assert_eq!(reply["exit"]["value"]["run"]["headSha"], "abc123def456");
    let mut final_run = Value::Null;
    for id in 15..25 {
        let reply = request(
            &mut socket,
            id,
            "pullRequests.reviewGuide",
            reference(json!({})),
        )
        .await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        assert_eq!(reply["exit"]["value"]["guide"], Value::Null, "{reply}");
        final_run = reply["exit"]["value"]["run"].clone();
        if final_run["_tag"] == "Failed" {
            break;
        }
    }
    assert_eq!(final_run["_tag"], "Failed", "{final_run}");
    assert!(
        final_run["detail"].as_str().unwrap().contains("not available on this server"),
        "{final_run}"
    );

    drop(socket);
    serve.abort();
    Ok(())
}

/// The new settings sections render real store data and their forms
/// mutate it: beta redirects to Labs, scheduled tasks list/toggle/
/// create/delete, projects rename/delete (refused with threads),
/// worktree retention persists into server settings, connections shows
/// the environment descriptor, keybindings round-trip through the
/// shared rule store.
#[tokio::test]
async fn settings_pages_render_real_data_and_mutations_apply() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let other = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let empty_project = store.add_project(other.path().to_str().unwrap(), "Empty")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Settings thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let schedule = store.add_schedule(thread.id, "Nightly check", 300, Some(3600))?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let router = server.router();

    // /settings/beta is upstream's renamed Labs route.
    let response = get(&router, "/settings/beta").await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/settings/labs"
    );

    // Scheduled tasks: list, toggle, create, delete.
    let page = text(get(&router, "/settings/scheduled-tasks").await?).await?;
    assert!(page.contains("Nightly check"), "{page}");
    assert!(page.contains("Settings thread"), "{page}");
    assert!(page.contains("Every 3600 seconds"), "{page}");
    let response = form(
        &router,
        "/settings/scheduled-tasks/toggle",
        format!(
            "schedule_id={}&thread_id={}&enabled=false",
            schedule.id, thread.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(!store.schedules(thread.id)?[0].enabled);
    let response = form(
        &router,
        "/settings/scheduled-tasks/create",
        format!(
            "thread_id={}&prompt=Second+job&delay_seconds=60&interval_seconds=0",
            thread.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert_eq!(store.schedules(thread.id)?.len(), 2);
    let response = form(
        &router,
        "/settings/scheduled-tasks/delete",
        format!("schedule_id={}&thread_id={}", schedule.id, thread.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let remaining = store.schedules(thread.id)?;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].prompt, "Second job");

    // Projects: counts, rename, delete refusal with threads, delete empty.
    let page = text(get(&router, "/settings/projects").await?).await?;
    assert!(page.contains("Demo"), "{page}");
    assert!(page.contains("1 thread"), "{page}");
    let response = form(
        &router,
        "/settings/projects/rename",
        format!("project_id={}&name=Renamed", project.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert_eq!(
        store.project(project.id)?.unwrap().name,
        "Renamed"
    );
    let response = form(
        &router,
        "/settings/projects/delete",
        format!("project_id={}", project.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let page = text(response).await?;
    assert!(page.contains("project still has threads"), "{page}");
    let response = form(
        &router,
        "/settings/projects/delete",
        format!("project_id={}", empty_project.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(store.project(empty_project.id)?.is_none());

    // Source control scan renders (no network): git + providers + projects.
    let page = text(get(&router, "/settings/source-control").await?).await?;
    assert!(page.contains("This environment"), "{page}");
    assert!(page.contains("GitHub"), "{page}");
    assert!(page.contains("Renamed"), "{page}");

    // Worktrees: retention form persists into the settings store.
    let page = text(get(&router, "/settings/worktrees").await?).await?;
    assert!(page.contains("Worktrees directory"), "{page}");
    let response = form(
        &router,
        "/settings/worktrees",
        "worktree_after_days=30&worktree_keep_when=tracked-changes".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let stored: Value =
        serde_json::from_str(&store.server_settings_json()?.unwrap()).unwrap();
    assert_eq!(stored["storageCleanup"]["worktreeKeepWhen"], "tracked-changes");
    assert_eq!(stored["storageCleanup"]["worktreeAfterDays"], 30);
    let page = text(get(&router, "/settings/worktrees").await?).await?;
    assert!(page.contains("tracked-changes"), "{page}");

    // Connections shows the single local environment descriptor.
    let page = text(get(&router, "/settings/connections").await?).await?;
    assert!(page.contains("<code>local</code>"), "{page}");

    // Keybindings round-trip through the shared rule store.
    let page = text(get(&router, "/settings/keybindings").await?).await?;
    assert!(page.contains("No keybindings"), "{page}");
    let response = form(
        &router,
        "/settings/keybindings/add",
        "key=mod%2Bshift%2Bk&command=sidebar.toggle&when=".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(get(&router, "/settings/keybindings").await?).await?;
    assert!(page.contains("sidebar.toggle"), "{page}");
    assert!(page.contains("mod+shift+k"), "{page}");
    let response = form(
        &router,
        "/settings/keybindings/remove",
        "key=mod%2Bshift%2Bk&command=sidebar.toggle&when=".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(get(&router, "/settings/keybindings").await?).await?;
    assert!(page.contains("No keybindings"), "{page}");
    Ok(())
}

/// The §5 sweep: worktree-setup subscription/cancel, layout-command
/// approvals over `t3.json`, preview report/resize/adjust/close/stop,
/// device-state + telemetry subscriptions, prompt suggestions,
/// workflow-script reads, stopWorkflow, resolvePullRequest, and the
/// stacked commit→push→PR stream against a local bare remote with a
/// fixture `gh` for PR creation.
#[cfg(unix)]
#[tokio::test]
async fn ws_sweep_setup_layout_preview_stacked_action_and_streams() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let bare = directory.path().join("remote.git");
    let run_git = |args: &[&str]| -> Result<()> {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(directory.path())
                .status()?
                .success(),
            "git {args:?} failed"
        );
        Ok(())
    };
    run_git(&["init", "--quiet", "-b", "main"])?;
    run_git(&["config", "user.email", "t@example.com"])?;
    run_git(&["config", "user.name", "T"])?;
    std::fs::write(directory.path().join("README.md"), "# Fixture\n")?;
    run_git(&["add", "."])?;
    run_git(&["commit", "--quiet", "-m", "seed"])?;
    anyhow::ensure!(
        std::process::Command::new("git")
            .args(["init", "--quiet", "--bare", bare.to_str().unwrap()])
            .status()?
            .success(),
        "bare init failed"
    );
    run_git(&["remote", "add", "origin", bare.to_str().unwrap()])?;
    run_git(&["push", "--quiet", "-u", "origin", "main"])?;

    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
case "$1" in
  pr)
    case "$2" in
      view)
        cat <<'JSON'
{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat", "name": "The Octocat", "avatarUrl": "https://avatars.example/octocat.png"}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123def456", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null}
JSON
        exit 0 ;;
      list)
        cat <<'JSON'
[{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat"}, "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "headRefName": "fix/frob", "baseRefName": "main", "labels": [], "mergeable": "MERGEABLE", "reviewDecision": null, "statusCheckRollup": [], "body": ""}]
JSON
        exit 0 ;;
      create) printf 'https://github.com/example/repo/pull/77\n'; exit 0 ;;
    esac ;;
esac
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    // A fake HOME holding a Claude workflow script for getWorkflowScript.
    let home = directory.path().join("home");
    let scripts = home.join(".claude/projects/wf");
    std::fs::create_dir_all(&scripts)?;
    std::fs::write(scripts.join("daily.js"), "// daily workflow\n")?;
    let _home_guard = EnvGuard::set("HOME", home.to_str().unwrap());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Sweep thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "user", "hello needle world")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    // Frame attribution must match on requestId: subscription streams
    // on this socket (resource telemetry above all) push Chunk frames
    // asynchronously, and a late chunk landing where a unary Exit was
    // expected reads as garbage — under parallel load this test once
    // consumed a live process-scan chunk (complete with other tests'
    // `sleep` children) as the `server.retryResourceTelemetry` reply
    // and failed on `exit._tag == null`. Matching by requestId makes
    // the assertion depend only on this server's replies, never on
    // whatever else the shared socket or the host process table sees.
    async fn recv_matching(socket: &mut ClientSocket, id: i64, want_exit: bool) -> Result<Value> {
        for _ in 0..128 {
            let frame = recv_json(socket).await?;
            let matched = frame.get("requestId").and_then(Value::as_i64) == Some(id)
                || frame.get("requestId").and_then(Value::as_str) == Some(id.to_string().as_str());
            if matched && (!want_exit || frame.get("exit").is_some()) {
                return Ok(frame);
            }
        }
        anyhow::bail!("no frame for request {id} after 128 frames");
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_matching(socket, id, true).await
    }
    async fn subscribe_first(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_matching(socket, id, false).await
    }
    async fn interrupt(socket: &mut ClientSocket, id: i64) -> Result<()> {
        send_json(socket, json!({"_tag": "Interrupt", "requestId": id})).await
    }
    let thread_ref = thread.id.to_string();

    // Worktree setup: null snapshot (nothing running), cancel reports false.
    let frame = subscribe_first(
        &mut socket,
        1,
        "subscribeWorktreeSetup",
        json!({ "threadId": thread_ref }),
    )
    .await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(frame["values"][0], Value::Null, "{frame}");
    interrupt(&mut socket, 1).await?;
    let reply = request(
        &mut socket,
        2,
        "worktreeSetup.cancel",
        json!({ "threadId": thread_ref }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], json!({ "cancelled": false }), "{reply}");

    // Prompt suggestion: null stream value.
    let frame = subscribe_first(
        &mut socket,
        3,
        "orchestration.subscribePromptSuggestion",
        json!({ "threadId": thread_ref }),
    )
    .await?;
    assert_eq!(frame["values"][0], Value::Null, "{frame}");
    interrupt(&mut socket, 3).await?;

    // Search thread stream: one result chunk, then the stream ends.
    let frame = subscribe_first(
        &mut socket,
        4,
        "orchestration.searchThreadStream",
        json!({ "threadId": thread_ref, "query": "needle" }),
    )
    .await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    assert_eq!(frame["values"][0]["totalMatches"], 1, "{frame}");

    // Device state: local host present, support disabled by default.
    let frame = subscribe_first(&mut socket, 5, "subscribeDeviceState", json!({})).await?;
    assert_eq!(frame["values"][0]["hostStatus"], "disabled", "{frame}");
    assert_eq!(frame["values"][0]["hosts"][0]["id"], "local", "{frame}");
    assert_eq!(frame["values"][0]["hosts"][0]["kind"], "local", "{frame}");
    assert_eq!(frame["values"][0]["devices"], json!([]), "{frame}");
    interrupt(&mut socket, 5).await?;

    // HTML preview theme: accepted with a true chunk.
    let frame = subscribe_first(
        &mut socket,
        6,
        "subscribeHtmlPreviewTheme",
        json!({ "threadId": thread_ref, "theme": { "appearance": "dark", "colors": { "--bg": "#111111" } } }),
    )
    .await?;
    assert_eq!(frame["values"][0], true, "{frame}");
    interrupt(&mut socket, 6).await?;

    // Resource telemetry: first snapshot reports degraded on-demand health.
    let frame = subscribe_first(&mut socket, 7, "subscribeResourceTelemetry", json!({})).await?;
    assert_eq!(frame["values"][0]["health"]["native"]["status"], "degraded", "{frame}");
    assert!(frame["values"][0]["processes"].is_array(), "{frame}");
    interrupt(&mut socket, 7).await?;
    let reply = request(&mut socket, 8, "server.retryResourceTelemetry", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("no collector to retry"),
        "{reply}"
    );

    // Preview events subscription can coexist with unary requests.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 9, "tag": "subscribePreviewEvents", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = request(&mut socket, 10, "server.probe", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    // The desktop-runtime session exercises the shared registry without an
    // installed Chromium dependency in the default test suite.
    send_json(&mut socket, json!({
        "_tag":"Request", "id":91, "tag":"preview.open", "headers":[],
        "payload":{"threadId":thread_ref, "url":"localhost:3000", "runtime":"desktop"}
    })).await?;
    // Collect the id-9 Chunk and the id-91 Exit in either order,
    // skipping any unrelated in-flight frames (see recv_matching).
    let mut event = Value::Null;
    let mut reply = Value::Null;
    for _ in 0..128 {
        if !event.is_null() && !reply.is_null() {
            break;
        }
        let frame = recv_json(&mut socket).await?;
        if frame.get("requestId").and_then(Value::as_i64) == Some(9) {
            event = frame;
        } else if frame.get("requestId").and_then(Value::as_i64) == Some(91)
            && frame.get("exit").is_some()
        {
            reply = frame;
        }
    }
    assert!(!event.is_null() && !reply.is_null(), "missing preview.open frames");
    assert_eq!(event["requestId"], 9, "{event}");
    assert_eq!(event["values"][0]["type"], "opened", "{event}");
    let snapshot = &reply["exit"]["value"];
    assert_eq!(snapshot["navStatus"]["url"], "http://localhost:3000/", "{reply}");
    assert_eq!(event["values"][0]["snapshot"], *snapshot, "{event}");
    let tab = snapshot["tabId"].as_str().unwrap();
    let reply = request(
        &mut socket,
        92,
        "preview.list",
        json!({"threadId":thread_ref}),
    ).await?;
    assert_eq!(reply["exit"]["value"]["sessions"][0]["tabId"], tab, "{reply}");
    interrupt(&mut socket, 9).await?;

    // Preview report/resize/adjust/close/stop.
    let reply = request(
        &mut socket,
        11,
        "preview.reportStatus",
        json!({ "threadId": thread_ref, "tabId": tab,
            "navStatus": {"_tag":"Success", "url":"http://localhost:3000/", "title":"Local server"},
            "canGoBack": true, "canGoForward": false }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        12,
        "preview.resize",
        json!({ "threadId": thread_ref, "tabId": "tab-1", "viewport": { "width": 800, "height": 600 } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("No interactive preview session"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        13,
        "preview.resize",
        json!({ "threadId": thread_ref, "tabId": "tab-1", "viewport": { "width": 10, "height": 600 } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("between 240 and 3840"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        14,
        "preview.adjust",
        json!({ "threadId": thread_ref, "tabId": "tab-1", "zoomFactor": -1 }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("zoomFactor"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        15,
        "preview.close",
        json!({ "threadId": thread_ref, "tabId": tab }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        16,
        "preview.stopLocalServer",
        json!({ "pid": 999999, "port": 3000 }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not-found"),
        "{reply}"
    );

    // Workflow script reads: contained .js under ~/.claude/projects only.
    let script_path = scripts.join("daily.js").to_string_lossy().into_owned();
    let reply = request(
        &mut socket,
        17,
        "orchestration.getWorkflowScript",
        json!({ "threadId": thread_ref, "scriptPath": script_path }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["contents"], "// daily workflow\n");
    assert_eq!(reply["exit"]["value"]["truncated"], false);
    let outside = directory.path().join("outside.js");
    std::fs::write(&outside, "// outside\n")?;
    let reply = request(
        &mut socket,
        18,
        "orchestration.getWorkflowScript",
        json!({ "threadId": thread_ref, "scriptPath": outside.to_string_lossy() }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("outside-root"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        19,
        "orchestration.getWorkflowScript",
        json!({ "threadId": thread_ref, "scriptPath": "relative.js" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("invalid-path"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        20,
        "orchestration.stopWorkflow",
        json!({ "threadId": thread_ref, "subagentId": "sub-1" }),
    )
    .await?;
    assert!(reply["exit"]["_tag"] == "Failure", "{reply}");

    // Layout commands from t3.json + hash approvals.
    let reply = request(
        &mut socket,
        21,
        "workspace.layoutCommands",
        json!({ "projectId": project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], json!({ "commands": [] }), "{reply}");
    std::fs::write(
        directory.path().join("t3.json"),
        r#"{"worktreeLayout":{"create":"node layout.cjs","remove":"rm -rf old"}}"#,
    )?;
    let reply = request(
        &mut socket,
        22,
        "workspace.layoutCommands",
        json!({ "projectId": project.id.to_string() }),
    )
    .await?;
    let commands = reply["exit"]["value"]["commands"].as_array().unwrap().clone();
    assert_eq!(commands.len(), 2, "{reply}");
    assert_eq!(commands[0], json!({ "kind": "create", "command": "node layout.cjs", "approved": false }));
    let reply = request(
        &mut socket,
        23,
        "workspace.approveLayoutCommands",
        json!({ "projectId": project.id.to_string(), "approvals": [{ "kind": "create", "command": "node layout.cjs" }] }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["commands"][0]["approved"], true, "{reply}");
    // Changing the text invalidates the approval (hash of exact text).
    std::fs::write(
        directory.path().join("t3.json"),
        r#"{"worktreeLayout":{"create":"node other.cjs","remove":"rm -rf old"}}"#,
    )?;
    let reply = request(
        &mut socket,
        24,
        "workspace.layoutCommands",
        json!({ "projectId": project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["commands"][0]["approved"], false, "{reply}");
    let reply = request(
        &mut socket,
        25,
        "workspace.approveLayoutCommands",
        json!({ "projectId": project.id.to_string(), "approvals": [{ "kind": "create", "command": null }] }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // resolvePullRequest by number and by head branch.
    let cwd = directory.path().to_str().unwrap();
    let reply = request(
        &mut socket,
        26,
        "git.resolvePullRequest",
        json!({ "cwd": cwd, "reference": "42" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["pullRequest"]["number"], 42, "{reply}");
    assert_eq!(reply["exit"]["value"]["pullRequest"]["headBranch"], "fix/frob", "{reply}");
    let reply = request(
        &mut socket,
        27,
        "git.resolvePullRequest",
        json!({ "cwd": cwd, "reference": "fix/frob" }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["pullRequest"]["number"], 42, "{reply}");

    // Stacked action: commit → push → PR over the local bare remote.
    std::fs::write(directory.path().join("README.md"), "# Fixture\nmore\n")?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 30, "tag": "git.runStackedAction", "payload": {
            "actionId": "act-1", "cwd": cwd, "action": "commit_push_pr",
            "commitMessage": "Add readme line", "expectedBranch": "main"
        }, "headers": []}),
    )
    .await?;
    let mut kinds: Vec<String> = Vec::new();
    let mut finished: Option<Value> = None;
    for _ in 0..12 {
        let frame = recv_json(&mut socket).await?;
        if frame["_tag"] != "Chunk" {
            continue;
        }
        for event in frame["values"].as_array().unwrap() {
            kinds.push(event["kind"].as_str().unwrap_or_default().to_string());
            if event["kind"] == "action_finished" {
                finished = Some(event.clone());
            }
            if event["kind"] == "action_failed" {
                panic!("stacked action failed: {event}");
            }
        }
        if finished.is_some() {
            break;
        }
    }
    let finished = finished.expect("action_finished event");
    assert_eq!(
        kinds,
        ["action_started", "phase_started", "phase_started", "phase_started", "action_finished"],
        "{kinds:?}"
    );
    let result = &finished["result"];
    assert_eq!(result["commit"]["status"], "created", "{result}");
    assert!(
        result["commit"]["commitSha"].as_str().is_some_and(|sha| sha.len() >= 7),
        "{result}"
    );
    assert_eq!(result["push"]["status"], "pushed", "{result}");
    assert_eq!(result["pr"]["status"], "created", "{result}");
    assert_eq!(result["pr"]["number"], 77, "{result}");
    assert_eq!(result["toast"]["cta"]["kind"], "open_pr", "{result}");
    let subject = std::process::Command::new("git")
        .args(["log", "-1", "--format=%s"])
        .current_dir(directory.path())
        .output()?;
    assert_eq!(String::from_utf8_lossy(&subject.stdout).trim(), "Add readme line");

    drop(socket);
    serve.abort();
    Ok(())
}

/// Signed asset URLs end to end over a real socket + the HTTP router:
/// mint → serve → tamper refused; upload URL → PUT → attachment asset →
/// delete; persisted chat images land on disk with descriptors.
#[tokio::test]
async fn assets_signed_urls_uploads_and_persisted_chat_images() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("pic.png"), b"\x89PNG\r\n\x1a\nfake")?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Assets thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let message_id = store.add_message(thread.id, "user", "look at this")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                .to_string()
                .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let thread_ref = thread.id.to_string();

    let reply = request(
        &mut socket,
        1,
        "assets.createUrl",
        json!({ "resource": { "_tag": "workspace-file", "threadId": thread_ref, "path": "pic.png" } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let relative_url = reply["exit"]["value"]["relativeUrl"].as_str().unwrap().to_string();
    assert!(relative_url.starts_with("/api/assets/"), "{relative_url}");
    assert_eq!(reply["exit"]["value"]["fileRevision"].as_str().unwrap().len(), 64);
    let response = get(&router, &relative_url).await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let served = to_bytes(response.into_body(), 1024 * 1024).await?;
    assert_eq!(&served[..], b"\x89PNG\r\n\x1a\nfake");
    // A tampered signature is refused.
    let mut tampered = relative_url.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    let response = get(&router, &tampered).await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{response:?}");

    // Traversal and unsupported resource kinds are refused at mint time.
    let reply = request(
        &mut socket,
        2,
        "assets.createUrl",
        json!({ "resource": { "_tag": "workspace-file", "threadId": thread_ref, "path": "../outside.png" } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("relative to the project root"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        3,
        "assets.createUrl",
        json!({ "resource": { "_tag": "tool-output-image", "threadId": thread_ref, "itemId": "x", "index": 0 } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not supported"),
        "{reply}"
    );

    // Upload URL minting validates mime/size per kind.
    let reply = request(
        &mut socket,
        4,
        "attachments.createUploadUrl",
        json!({ "name": "note.txt", "mimeType": "text/plain", "sizeBytes": 5 }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("unsupported image mimeType"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        5,
        "attachments.createUploadUrl",
        json!({ "type": "file", "name": "note.txt", "mimeType": "text/plain", "sizeBytes": 5 }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let attachment_id = reply["exit"]["value"]["attachmentId"].as_str().unwrap().to_string();
    let upload_url = reply["exit"]["value"]["relativeUrl"].as_str().unwrap().to_string();
    assert!(upload_url.starts_with("/api/attachments/upload/"), "{upload_url}");
    let response = router
        .clone()
        .oneshot(
            Request::put(&upload_url)
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::ORIGIN, "http://127.0.0.1:7878")
                .body(Body::from("hello"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let stored: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(stored["attachmentId"], attachment_id);
    assert_eq!(stored["sizeBytes"], 5);

    let reply = request(
        &mut socket,
        6,
        "assets.createUrl",
        json!({ "resource": { "_tag": "attachment", "attachmentId": attachment_id } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let asset_url = reply["exit"]["value"]["relativeUrl"].as_str().unwrap().to_string();
    let response = get(&router, &asset_url).await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    assert_eq!(text(response).await?, "hello");

    let reply = request(
        &mut socket,
        7,
        "attachments.delete",
        json!({ "attachmentId": attachment_id }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        8,
        "assets.createUrl",
        json!({ "resource": { "_tag": "attachment", "attachmentId": attachment_id } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("Attachment was not found"),
        "{reply}"
    );

    // Persisted chat images: decoded, stored under the data dir, described.
    let reply = request(
        &mut socket,
        9,
        "assets.persistChatAttachments",
        json!({
            "threadId": thread_ref,
            "messageId": message_id.to_string(),
            "attachments": [{
                "type": "image", "name": "shot.png", "mimeType": "image/png",
                "sizeBytes": 4, "dataUrl": "data:image/png;base64,iVBORw=="
            }]
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let persisted = &reply["exit"]["value"]["attachments"][0];
    assert_eq!(persisted["type"], "image");
    assert_eq!(persisted["name"], "shot.png");
    assert_eq!(persisted["sizeBytes"], 4);
    let stored_dir = directory.path().join("chat-attachments");
    let mut found = Vec::new();
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
    }
    walk(&stored_dir, &mut found);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(std::fs::read(&found[0])?, b"\x89PNG".to_vec());
    let chat_attachment_id = persisted["id"].as_str().unwrap().to_string();
    let reply = request(
        &mut socket,
        9,
        "attachments.delete",
        json!({ "attachmentId": chat_attachment_id }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut remaining = Vec::new();
    walk(&stored_dir, &mut remaining);
    assert!(remaining.is_empty(), "{remaining:?}");
    let reply = request(
        &mut socket,
        10,
        "assets.persistChatAttachments",
        json!({
            "threadId": thread_ref,
            "messageId": "9999",
            "attachments": []
        }),
    )
    .await?;
    assert!(reply["exit"]["_tag"] == "Failure", "{reply}");

    drop(socket);
    serve.abort();
    Ok(())
}

/// Settings batch 2: cookie-backed preferences with real consumers
/// (timestamp format in the transcript, diff whitespace in the Git
/// panel), honest read-only tools/browser/secrets pages, the devices
/// note on an open host, and the Cargo.lock license inventory.
#[tokio::test]
async fn settings_pages_batch2_preferences_and_readonly_pages() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet", "-b", "main"].as_slice(),
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "T"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "git {arguments:?} failed"
        );
    }
    std::fs::write(directory.path().join("a.txt"), "hello  world\n")?;
    for arguments in [["add", "."].as_slice(), &["commit", "--quiet", "-m", "seed"]] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "git {arguments:?} failed"
        );
    }
    // Whitespace-only change: invisible under `git diff -w`.
    std::fs::write(directory.path().join("a.txt"), "hello world\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Prefs thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "user", "timed message")?;
    let created_at = store.snapshot(thread.id)?.unwrap().messages[0].created_at;
    let secs = created_at.rem_euclid(86_400);
    let hour24 = secs / 3600;
    let hour12 = match hour24 % 12 {
        0 => 12,
        h => h,
    };
    let meridiem = if hour24 < 12 { "AM" } else { "PM" };
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let router = server.router();

    async fn get_with_cookie(app: &Router, path: &str, cookie: &str) -> Result<Response> {
        Ok(app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    }

    // Timestamp preference persists as a cookie and changes rendering.
    let page = text(get(&router, "/settings/general").await?).await?;
    assert!(page.contains("Timestamp format"), "{page}");
    let response = form(
        &router,
        "/settings/general",
        "timestamp_format=12-hour".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("workbench_timestamp_format=12-hour"), "{cookie}");
    let page = text(
        get_with_cookie(
            &router,
            &format!("/?thread={}", thread.id),
            "workbench_timestamp_format=12-hour",
        )
        .await?,
    )
    .await?;
    assert!(
        page.contains(&format!("{hour12:02}:")) && page.contains(&format!("{meridiem} UTC")),
        "{page}"
    );

    // Chat send-shortcut and diffs preferences persist as cookies.
    let response = form(
        &router,
        "/settings/chat",
        "send_shortcut=mod-enter".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(
        response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("workbench_send_shortcut=mod-enter")
    );
    let response = form(
        &router,
        "/settings/diffs",
        "diff_ignore_whitespace=false".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(
        response
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("workbench_diff_ignore_ws=0")
    );

    // The diff preference has a real consumer: whitespace-only change
    // hidden by default/-w cookie, shown with =0.
    let shown: Value = serde_json::from_str(
        &text(
            get_with_cookie(
                &router,
                &format!("/api/v1/threads/{}/git", thread.id),
                "workbench_diff_ignore_ws=0",
            )
            .await?,
        )
        .await?,
    )?;
    assert!(shown["diff"].as_str().unwrap().contains("hello"), "{shown}");
    let hidden: Value = serde_json::from_str(
        &text(
            get_with_cookie(
                &router,
                &format!("/api/v1/threads/{}/git", thread.id),
                "workbench_diff_ignore_ws=1",
            )
            .await?,
        )
        .await?,
    )?;
    assert!(!hidden["diff"].as_str().unwrap().contains("hello"), "{hidden}");

    // Read-only honest pages.
    let page = text(get(&router, "/settings/tools").await?).await?;
    assert!(page.contains("MCP gateway"), "{page}");
    let page = text(get(&router, "/settings/browser").await?).await?;
    assert!(page.contains("Headless browser capture"), "{page}");
    let page = text(get(&router, "/settings/secrets").await?).await?;
    assert!(page.contains("WORKBENCH_LINEAR_TOKEN"), "{page}");
    assert!(page.contains("Configured secret-provider entries: 0"), "{page}");
    let page = text(get(&router, "/settings/devices").await?).await?;
    assert!(page.contains("requires token authentication"), "{page}");
    let page = text(get(&router, "/settings/open-source-licenses").await?).await?;
    assert!(page.contains("packages in Cargo.lock"), "{page}");
    assert!(page.contains(">serde<"), "{page}");
    Ok(())
}

#[cfg(unix)]
/// Guest shares end to end: Labs gate, create, redeem the link
/// credential for a session cookie, propose a message, watch the SSE
/// stream's opening view, then the owner dismisses one proposal and
/// sends another from the thread view.
#[tokio::test]
async fn guest_share_redeem_propose_stream_and_owner_answers() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Shared thread".into(),
            provider: "acp".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "user", "shared hello")?;
    // The owner-send step goes through App::send, whose provider must
    // be "available" on this host: the ACP provider with a stub
    // command (the run itself fails async, send acceptance is what
    // the guest flow records).
    let _acp_guard = EnvGuard::set("WORKBENCH_ACP_COMMAND", "/bin/true");
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let router = server.router();
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    async fn get_with_cookie(app: &Router, path: &str, cookie: &str) -> Result<Response> {
        Ok(app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())?,
            )
            .await?)
    }
    async fn form_with_cookie(
        app: &Router,
        path: &str,
        cookie: &str,
        body: String,
    ) -> Result<Response> {
        Ok(app
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::ORIGIN, "http://127.0.0.1:7878")
                    .header(header::COOKIE, cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?)
    }
    let thread_ref = thread.id.to_string();

    // Labs gate first.
    let reply = request(
        &mut socket,
        1,
        "guestShare.create",
        json!({ "threadId": thread_ref }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("Guest links are off"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        2,
        "server.updateSettings",
        json!({ "patch": { "guestSharingEnabled": true } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        3,
        "guestShare.create",
        json!({ "threadId": thread_ref }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let url = reply["exit"]["value"]["url"].as_str().unwrap().to_string();
    let share_id = reply["exit"]["value"]["share"]["id"].as_str().unwrap().to_string();
    assert!(url.contains(&format!("/guest?share={share_id}")), "{url}");
    assert!(url.contains("credential="), "{url}");
    assert_eq!(reply["exit"]["value"]["share"]["guestName"], Value::Null);
    let credential = url
        .split("credential=")
        .nth(1)
        .expect("credential in url")
        .to_string();

    // First visit renders the redeem form (no session yet).
    let page = text(get(&router, &url).await?).await?;
    assert!(page.contains("Display name"), "{page}");
    let response = form(
        &router,
        "/api/guest/redeem",
        format!("share_id={share_id}&credential={credential}&name=Guest+One"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let set_cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(set_cookie.starts_with(&format!("t3_guest_{share_id}=")), "{set_cookie}");
    let session_cookie = set_cookie.split(';').next().unwrap().to_string();

    // Redeemed page shows the thread and the submit form.
    let page = text(
        get_with_cookie(&router, &format!("/guest?share={share_id}"), &session_cookie).await?,
    )
    .await?;
    assert!(page.contains("Shared thread"), "{page}");
    assert!(page.contains("Guest One"), "{page}");
    assert!(page.contains("shared hello"), "{page}");

    // Propose a message; it lands pending.
    let response = form_with_cookie(
        &router,
        "/api/guest/submit",
        &session_cookie,
        format!("share_id={share_id}&text=Please+try+X"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let messages = store.guest_messages(&share_id)?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].status, "pending");
    assert_eq!(messages[0].text, "Please try X");
    let first_gid = messages[0].id.clone();

    // SSE stream opens with the view event (raw socket read).
    let mut stream = tokio::net::TcpStream::connect(addr).await?;
    stream
        .write_all(
            format!(
                "GET /api/guest/stream?share={share_id} HTTP/1.1\r\nhost: {addr}\r\ncookie: {session_cookie}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await?;
    let mut buf = [0u8; 8192];
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await;
    let chunk = match read {
        Ok(Ok(n)) => String::from_utf8_lossy(&buf[..n]).into_owned(),
        other => anyhow::bail!("stream read failed: {other:?}"),
    };
    assert!(chunk.contains("\"type\":\"view\""), "{chunk}");
    assert!(chunk.contains("Guest One"), "{chunk}");
    drop(stream);

    // Owner sees the proposal in the thread view and dismisses it.
    let page = text(get(&router, &format!("/?thread={thread_ref}")).await?).await?;
    assert!(page.contains("Guest proposals"), "{page}");
    assert!(page.contains("Please try X"), "{page}");
    let response = form(
        &router,
        &format!("/thread/{thread_ref}/guest-messages/{first_gid}/dismiss"),
        String::new(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let messages = store.guest_messages(&share_id)?;
    assert_eq!(messages[0].status, "dismissed");

    // A second proposal can be sent by the owner (marks sent; the
    // provider run itself is async and may fail on this host).
    let response = form_with_cookie(
        &router,
        "/api/guest/submit",
        &session_cookie,
        format!("share_id={share_id}&text=Second+idea"),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let pending = store.pending_guest_messages_for_thread(thread.id)?;
    assert_eq!(pending.len(), 1);
    let second_gid = pending[0].id.clone();
    let response = form(
        &router,
        &format!("/thread/{thread_ref}/guest-messages/{second_gid}/send"),
        String::new(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let messages = store.guest_messages(&share_id)?;
    let sent = messages.iter().find(|m| m.id == second_gid).unwrap();
    assert_eq!(sent.status, "sent");

    drop(socket);
    serve.abort();
    Ok(())
}

/// `/oauth/token` exchange (bootstrap + renewal + scope narrowing) and
/// the honest Connect surface: link state/preferences persistence,
/// reachability, relay refusals, and connect-device approve/revoke.
#[tokio::test]
async fn oauth_token_exchange_and_connect_endpoints() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let host_token = "a".repeat(64);
    let router = app(&directory, None, Some(host_token.clone()))?;
    async fn form_post(
        router: Router,
        path: &'static str,
        body: String,
        token: Option<&'static str>,
        dpop: Option<&str>,
    ) -> Result<Response> {
        let mut request = Request::post(path)
            .header(header::HOST, "127.0.0.1:7878")
            .header(header::ORIGIN, "http://127.0.0.1:7878")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(dpop) = dpop {
            request = request.header("dpop", dpop);
        }
        Ok(router.clone().oneshot(request.body(Body::from(body))?).await?)
    }

    // Exchange the host token (bootstrap) for a device session token.
    let exchange = |subject: &str, scope: Option<&str>| {
        let mut body = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange\
             &subject_token={subject}\
             &subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap\
             &requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        );
        if let Some(scope) = scope {
            body.push_str(&format!("&scope={scope}"));
        }
        form_post(router.clone(), "/oauth/token", body, None, None)
    };
    let response = exchange(&host_token, None).await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let exchanged: Value = serde_json::from_str(&text(response).await?)?;
    let access_token = exchanged["access_token"].as_str().unwrap().to_string();
    assert!(access_token.starts_with("wbd_"), "{exchanged}");
    assert_eq!(exchanged["token_type"], "Bearer");
    assert_eq!(exchanged["expires_in"], 2_592_000);
    assert!(exchanged["scope"].as_str().unwrap().contains("orchestration:read"));

    // The minted token authenticates API calls.
    let response = auth_request(
        &router,
        Method::GET,
        "/api/v1/threads",
        Some(&access_token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");

    // A bearer access token cannot renew itself without a DPoP proof.
    let renewal_body = |subject: &str| {
        format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange\
             &subject_token={subject}\
             &subject_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token\
             &requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
        )
    };
    let response = form_post(
        router.clone(),
        "/oauth/token",
        renewal_body(&access_token),
        None,
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");
    assert_eq!(
        response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "DPoP algs=\"ES256\""
    );

    // Bootstrap with a proof binds the issued token to that key.
    let signer = DpopSigner::new();
    let someone_else = DpopSigner::new();
    let token_url = "http://127.0.0.1:7878/oauth/token";
    let bootstrap_body = format!(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange\
         &subject_token={host_token}\
         &subject_token_type=urn%3At3%3Aparams%3Aoauth%3Atoken-type%3Aenvironment-bootstrap\
         &requested_token_type=urn%3Aietf%3Aparams%3Aoauth%3Atoken-type%3Aaccess_token"
    );
    let response = form_post(
        router.clone(),
        "/oauth/token",
        bootstrap_body.clone(),
        None,
        Some(&signer.proof("POST", token_url, None)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let bound: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(bound["token_type"], "DPoP", "{bound}");
    let bound_token = bound["access_token"].as_str().unwrap().to_string();

    // A proof-bound token with a plain bearer header is refused.
    let response = auth_request(
        &router,
        Method::GET,
        "/api/v1/threads",
        Some(&bound_token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");

    // The matching key authenticates; a proof signed by another key does not.
    let threads_url = "http://127.0.0.1:7878/api/v1/threads";
    let dpop_get = |proof: String| {
        Request::get("/api/v1/threads")
            .header(header::HOST, "127.0.0.1:7878")
            .header(header::AUTHORIZATION, format!("DPoP {bound_token}"))
            .header("dpop", proof)
            .body(Body::empty())
            .unwrap()
    };
    let response = router
        .clone()
        .oneshot(dpop_get(someone_else.proof("GET", threads_url, Some(&bound_token))))
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");
    let proof = signer.proof("GET", threads_url, Some(&bound_token));
    let response = router.clone().oneshot(dpop_get(proof.clone())).await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    // Each proof is single-use.
    let response = router.clone().oneshot(dpop_get(proof)).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");

    // Renewal from a proof-bound token: requires the same key, keeps scopes.
    let response = form_post(
        router.clone(),
        "/oauth/token",
        renewal_body(&bound_token),
        None,
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");
    let response = form_post(
        router.clone(),
        "/oauth/token",
        renewal_body(&bound_token),
        None,
        Some(&someone_else.proof("POST", token_url, None)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");
    let response = form_post(
        router.clone(),
        "/oauth/token",
        renewal_body(&bound_token),
        None,
        Some(&signer.proof("POST", token_url, None)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let renewed: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(renewed["token_type"], "DPoP");
    assert_eq!(renewed["scope"], bound["scope"]);
    let renewed_token = renewed["access_token"].as_str().unwrap().to_string();
    let response = router
        .clone()
        .oneshot(
            Request::get("/api/v1/threads")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("DPoP {renewed_token}"))
                .header("dpop", signer.proof("GET", threads_url, Some(&renewed_token)))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");

    // Renewal cannot narrow scope, and bad subjects/over-broad bootstrap
    // scopes are refused.
    let response = form_post(
        router.clone(),
        "/oauth/token",
        format!(
            "{}&scope=orchestration%3Aread",
            renewal_body(&bound_token)
        ),
        None,
        Some(&signer.proof("POST", token_url, None)),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = exchange("wrong-token", None).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{response:?}");
    let response = exchange(&host_token, Some("bogus%3Ascope")).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let body = text(response).await.unwrap_or_default();
    assert!(body.contains("invalid_scope"), "{body}");

    // Connect link state + preferences round-trip.
    let response = auth_request(
        &router,
        Method::GET,
        "/api/connect/link-state",
        Some(host_token.as_str()),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let state: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(state["linked"], false);
    assert_eq!(state["publishAgentActivity"], false);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/preferences",
        Some(host_token.as_str()),
        Some(json!({ "publishAgentActivity": true, "holdWebhooksWhileOffline": true })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let state: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(state["publishAgentActivity"], true);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/live-activity-preference",
        Some(host_token.as_str()),
        Some(json!({ "liveActivitiesEnabled": true })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");

    // Reachability reports not-linked and is remembered on link state.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/reachability",
        Some(host_token.as_str()),
        Some(json!({})),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let reach: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(reach["status"], "unreachable");
    assert_eq!(reach["cause"], "not_linked");
    let response = auth_request(
        &router,
        Method::GET,
        "/api/connect/link-state",
        Some(host_token.as_str()),
        None,
    )
    .await?;
    let state: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(state["reachability"]["cause"], "not_linked", "{state}");

    // Relay config/link-proof/health honestly refuse (no hosted relay).
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/relay-config",
        Some(host_token.as_str()),
        Some(json!({})),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let config: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(config["ok"], false);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/link-proof",
        Some(host_token.as_str()),
        Some(json!({})),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{response:?}");
    let response = auth_request(
        &router,
        Method::POST,
        "/api/t3-connect/health",
        None,
        Some(json!({ "proof": "x" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{response:?}");
    let response = auth_request(
        &router,
        Method::POST,
        "/api/connect/unlink",
        Some(host_token.as_str()),
        Some(json!({})),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let unlinked: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(unlinked["ok"], true);

    // Connect-device approve: existing pairing approves, unknown does not.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/pairing-token",
        Some(host_token.as_str()),
        Some(json!({ "label": "Phone" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let pairing_id = minted["id"].as_str().unwrap().to_string();
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/connect-devices/approve",
        Some(host_token.as_str()),
        Some(json!({ "pairingLinkId": pairing_id })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let approved: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(approved["approved"], true);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/connect-devices/approve",
        Some(host_token.as_str()),
        Some(json!({ "pairingLinkId": "9999" })),
    )
    .await?;
    let approved: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(approved["approved"], false);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/connect-devices/revoke",
        Some(host_token.as_str()),
        Some(json!({ "proofKeyThumbprint": "abc" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let revoked: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(revoked["revoked"], false);
    Ok(())
}

/// The voice surface reports unsupported/empty honestly: status and
/// catalogs are shaped like upstream's empty states, cloud keys
/// persist presence (never values), and engine-needing actions refuse.
#[tokio::test]
async fn voice_endpoints_report_unsupported_and_store_keys() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let router = app(&directory, None, None)?;

    let response = get(&router, "/api/voice/status").await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let status: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(status["supported"], false);
    assert!(status["reason"].as_str().unwrap().contains("not available"), "{status}");

    let response = get(&router, "/api/voice/models").await?;
    let models: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(models, json!({ "models": [] }));
    let response = get(&router, "/api/voice/synthesis/local/models").await?;
    let catalog: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(catalog["defaultModel"], "");
    assert_eq!(catalog["models"], json!([]));
    let response = get(&router, "/api/voice/synthesis/bogus/models").await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/synthesis/timings",
        None,
        Some(json!({ "token": "nope", "after": 0 })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let timings: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(timings, json!({ "words": [], "done": true }));

    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/synthesis/math",
        None,
        Some(json!({ "formulas": [{ "tex": "x^2", "display": false }], "language": "en" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let math: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(math, json!({ "words": [null] }));

    // Cloud keys: presence only, set then clear.
    let response = get(&router, "/api/voice/cloud/keys").await?;
    let keys: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(keys["openai"], false);
    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/cloud/openai/key",
        None,
        Some(json!({ "key": "sk-test-value" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT, "{response:?}");
    let response = get(&router, "/api/voice/cloud/keys").await?;
    let keys: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(keys["openai"], true, "{keys}");
    // The stored value never appears in responses.
    assert!(!keys.to_string().contains("sk-test-value"));
    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/cloud/openai/key",
        None,
        Some(json!({ "key": null })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT, "{response:?}");
    let response = get(&router, "/api/voice/cloud/keys").await?;
    let keys: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(keys["openai"], false);

    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/cloud/openrouter/sign-in/status",
        None,
        Some(json!({ "state": "s" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let signin: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(signin, json!({ "status": "unavailable" }));

    // Engine-needing actions refuse with 501.
    for (path, body) in [
        ("/api/voice/models/download", json!({ "modelId": "m" })),
        ("/api/voice/models/prepare", json!({})),
        (
            "/api/voice/post-process",
            json!({ "options": { "mode": "default", "customInstructions": "" }, "transcript": "hi", "draft": { "text": "hi", "selection": { "start": 0, "end": 2 } } }),
        ),
    ] {
        let response = auth_request(&router, Method::POST, path, None, Some(body)).await?;
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED, "{path}: {response:?}");
    }
    let response = router
        .clone()
        .oneshot(
            Request::post("/api/voice/transcribe")
                .header(header::HOST, "127.0.0.1:7878")
                .body(Body::from("fake-audio"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED, "{response:?}");
    // Unload is a truthful no-op; acceleration validates + persists.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/models/unload",
        None,
        Some(json!({})),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/acceleration",
        None,
        Some(json!({ "acceleration": "bogus" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = auth_request(
        &router,
        Method::POST,
        "/api/voice/acceleration",
        None,
        Some(json!({ "acceleration": "cpu" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{response:?}");
    let status: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(status["supported"], false);

    // The settings page mirrors the same honest state.
    let page = text(get(&router, "/settings/voice").await?).await?;
    assert!(page.contains("Speech engine"), "{page}");
    assert!(page.contains("OpenAI key"), "{page}");
    Ok(())
}

/// Provider install/auth honest states, feedback persistence, MCP
/// sign-in refusals, and ACP registry prepare/uninstall against a
/// loopback fixture index + archive (tar.gz built in-test).
#[cfg(unix)]
#[tokio::test]
async fn provider_setup_states_feedback_and_acp_prepare_uninstall() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // Build a tiny registry binary archive fixture.
    let directory = tempfile::tempdir()?;
    let src = directory.path().join("pkg-src");
    std::fs::create_dir_all(src.join("pkg"))?;
    std::fs::write(src.join("pkg/agent"), "#!/bin/sh\necho fixture-agent\n")?;
    {
        let mut perms = std::fs::metadata(src.join("pkg/agent"))?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(src.join("pkg/agent"), perms)?;
    }
    let archive_path = directory.path().join("agent.tar.gz");
    anyhow::ensure!(
        std::process::Command::new("tar")
            .args(["-czf", archive_path.to_str().unwrap(), "-C", src.to_str().unwrap(), "pkg"])
            .status()?
            .success(),
        "tar fixture failed"
    );
    let archive_bytes = std::fs::read(&archive_path)?;
    let sha_out = std::process::Command::new("sha256sum")
        .arg(&archive_path)
        .output()?;
    let sha256 = String::from_utf8_lossy(&sha_out.stdout)
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        other => anyhow::bail!("unsupported test arch {other}"),
    };
    let target = format!("{}-{arch}", std::env::consts::OS.replace("macos", "darwin"));

    // Fixture registry+archive HTTP server.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let fixture_addr = listener.local_addr()?;
    let registry_body = json!({
        "version": "1.0.0",
        "agents": [{
            "id": "test-acp", "name": "Test Agent", "version": "1.2.3",
            "description": "Fixture agent",
            "distribution": { "binary": { target.as_str(): {
                "archive": format!("http://{fixture_addr}/agent.tar.gz"),
                "cmd": "pkg/agent",
                "sha256": sha256,
            } } },
        }],
    })
    .to_string();
    let fixture_server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                continue;
            };
            let registry_body = registry_body.clone();
            let archive_bytes = archive_bytes.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf).await;
                let request = String::from_utf8_lossy(&buf);
                let (content_type, body): (&str, Vec<u8>) = if request.contains("agent.tar.gz") {
                    ("application/gzip", archive_bytes)
                } else {
                    ("application/json", registry_body.into_bytes())
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    let _url_guard = EnvGuard::set(
        "WORKBENCH_ACP_REGISTRY_URL",
        &format!("http://{fixture_addr}/registry.json"),
    );
    let fake_home = directory.path().join("home");
    std::fs::create_dir_all(&fake_home)?;
    let _home_guard = EnvGuard::set("HOME", fake_home.to_str().unwrap());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Provider thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = ws_listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(ws_listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_json(socket).await
    }

    // ACP prepare installs the fixture binary; uninstall removes it.
    let reply = request(
        &mut socket,
        1,
        "server.prepareAcpRegistryAgent",
        json!({ "agentId": "test-acp" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["prepared"], true);
    assert_eq!(reply["exit"]["value"]["distribution"], "binary");
    assert_eq!(reply["exit"]["value"]["version"], "1.2.3");
    let exe = directory
        .path()
        .join("acp-tools/test-acp/1.2.3")
        .join(&target)
        .join("pkg/agent");
    assert!(exe.is_file(), "prepared executable missing at {exe:?}");
    assert_eq!(std::fs::read_to_string(&exe)?, "#!/bin/sh\necho fixture-agent\n");
    #[cfg(unix)]
    assert_ne!(
        std::fs::metadata(&exe)?.permissions().mode() & 0o111,
        0,
        "prepared executable must be executable"
    );
    let reply = request(
        &mut socket,
        2,
        "server.prepareAcpRegistryAgent",
        json!({ "agentId": "test-acp" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        3,
        "server.prepareAcpRegistryAgent",
        json!({ "agentId": "nope-acp" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("agent_not_found"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        4,
        "server.uninstallAcpRegistryManagedBinary",
        json!({ "agentId": "test-acp" }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["removed"], true, "{reply}");
    assert!(!exe.exists());
    let reply = request(
        &mut socket,
        5,
        "server.uninstallAcpRegistryManagedBinary",
        json!({ "agentId": "test-acp" }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["removed"], false, "{reply}");

    // Install subscribe: catalog state for a known driver; bogus dies.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 6, "tag": "provider.install.subscribe", "payload": { "instanceId": "codex" }, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["driver"], "codex", "{frame}");
    assert_eq!(frame["values"][0]["phase"], "idle", "{frame}");
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 6})).await?;
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 7, "tag": "provider.install.subscribe", "payload": { "instanceId": "nope" }, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["exit"]["_tag"], "Failure", "{frame}");
    assert!(
        frame["exit"]["cause"][0]["defect"].as_str().unwrap().contains("unknown provider instance"),
        "{frame}"
    );

    // Auth subscribe reports detection state; flows refuse honestly.
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 8, "tag": "provider.auth.subscribe", "payload": { "instanceId": "codex" }, "headers": []}),
    )
    .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["values"][0]["phase"], "idle", "{frame}");
    // The methods are the provider's own, the way T3's CodexCliAuth names them,
    // not a single "use the CLI" row: this build runs the CLI itself.
    assert_eq!(frame["values"][0]["methods"][0]["id"], "chatgpt", "{frame}");
    assert_eq!(frame["values"][0]["methods"][1]["id"], "apiKey", "{frame}");
    assert_eq!(frame["values"][0]["methods"][0]["type"], "agent", "{frame}");
    assert!(
        frame["values"][0]["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{frame}"
    );
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 8})).await?;
    // A method the provider does not offer is refused, and the refusal names it;
    // starting a real flow would run the host's own CLI, so the guard is what
    // this test drives.
    let reply = request(
        &mut socket,
        9,
        "provider.auth.start",
        json!({ "instanceId": "codex", "methodId": "nope" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not a sign-in method"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        10,
        "provider.auth.logout",
        json!({ "instanceId": "codex" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    let reply = request(
        &mut socket,
        11,
        "provider.consumeResetCredit",
        json!({ "instanceId": "codex" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not available"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        12,
        "provider.chatgpt.reconnect-profile",
        json!({ "instanceId": "codex", "methodId": "m1" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], Value::Null, "{reply}");

    // Feedback persists locally with a returned id.
    let reply = request(
        &mut socket,
        13,
        "provider.uploadFeedback",
        json!({ "threadId": thread.id.to_string(), "reason": "wrong answer" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let feedback_id = reply["exit"]["value"]["feedbackId"].as_str().unwrap().to_string();
    assert!(feedback_id.starts_with("fb_"), "{feedback_id}");
    let stored: Value = serde_json::from_str(
        &std::fs::read_to_string(directory.path().join(format!("feedback/{feedback_id}.json")))?,
    )?;
    assert_eq!(stored["threadId"], thread.id);
    assert_eq!(stored["reason"], "wrong answer");

    // MCP sign-in/gateway: sign-out no-ops, sign-in refuses.
    let reply = request(
        &mut socket,
        14,
        "mcpGateway.signOut",
        json!({ "server": "srv" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        15,
        "mcpGateway.signIn.start",
        json!({ "server": "srv" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not supported"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        16,
        "provider.mcpSignIn.start",
        json!({ "threadId": thread.id.to_string(), "providerThreadId": "pt-1", "server": "srv" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not supported"),
        "{reply}"
    );

    drop(socket);
    serve.abort();
    fixture_server.abort();
    Ok(())
}

/// §5e/§5f sweep: peer links (empty/honest), handoff (no destinations),
/// secret/feedback answers, MCP-app refusals, relay client status,
/// forge star/appAccess, tracked project clones, and JSONL session
/// import for Claude + Codex histories under a fixture HOME.
#[cfg(unix)]
#[tokio::test]
async fn ws_sweep_peer_handoff_relay_clone_and_session_import() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    // Source repo + bare remote for the clone tracker.
    let source = directory.path().join("source");
    std::fs::create_dir_all(&source)?;
    for arguments in [
        ["init", "--quiet", "-b", "main"].as_slice(),
        &["config", "user.email", "t@example.com"],
        &["config", "user.name", "T"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(&source)
                .status()?
                .success(),
            "git {arguments:?} failed"
        );
    }
    std::fs::write(source.join("README.md"), "# Clone me\n")?;
    for arguments in [["add", "."].as_slice(), &["commit", "--quiet", "-m", "seed"]] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(&source)
                .status()?
                .success(),
            "git {arguments:?} failed"
        );
    }
    let bare = directory.path().join("remote.git");
    anyhow::ensure!(
        std::process::Command::new("git")
            .args(["init", "--quiet", "--bare", "-b", "main", bare.to_str().unwrap()])
            .status()?
            .success()
    );
    anyhow::ensure!(
        std::process::Command::new("git")
            .args(["push", "--quiet", bare.to_str().unwrap(), "main"])
            .current_dir(&source)
            .status()?
            .success()
    );

    // Fixture HOME with Claude + Codex histories for the project path.
    let home = directory.path().join("home");
    let claude_dir = home.join(".claude/projects/-tmp-proj");
    std::fs::create_dir_all(&claude_dir)?;
    let project_path = directory.path().join("imported-project");
    std::fs::create_dir_all(&project_path)?;
    let project_path_text = project_path.to_str().unwrap().to_string();
    std::fs::write(
        claude_dir.join("claude-sess-1.jsonl"),
        format!(
            "{{\"type\":\"user\",\"cwd\":\"{project_path_text}\",\"message\":{{\"role\":\"user\",\"content\":\"hello from claude\"}}}}\n\
             {{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"hi from claude\"}}]}}}}\n"
        ),
    )?;
    let codex_dir = home.join(".codex/sessions/2026/01/01");
    std::fs::create_dir_all(&codex_dir)?;
    std::fs::write(
        codex_dir.join("rollout-codex-sess-1.jsonl"),
        format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-sess-1\",\"cwd\":\"{project_path_text}\"}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"hello from codex\"}}]}}}}\n\
             {{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"hi from codex\"}}]}}}}\n"
        ),
    )?;
    let _home_guard = EnvGuard::set("HOME", home.to_str().unwrap());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let import_project = store.add_project(&project_path_text, "Imported")?;
    let clone_dest = directory.path().join("clone-dest");
    let clone_project =
        store.add_project(clone_dest.to_str().unwrap(), "CloneTarget")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Sweep thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        recv_json(socket).await
    }
    let thread_ref = thread.id.to_string();

    for (id, tag, payload, expect) in [
        (1, "peerLinks.list", json!({}), json!({ "links": [] })),
        (2, "peerLinks.names", json!({}), json!({ "links": [] })),
        (
            3,
            "peerLinks.unlink",
            json!({ "environmentId": "env-1" }),
            json!({ "removed": false }),
        ),
        (
            4,
            "threadHandoff.options",
            json!({ "threadId": thread_ref }),
            json!({ "options": [] }),
        ),
        (5, "threadHandoff.cancel", json!({ "threadId": thread_ref }), json!({})),
        (6, "threadHandoff.adopt", json!({ "threadId": thread_ref }), json!({})),
        (
            7,
            "sourceControl.appAccess",
            json!({ "provider": "github", "host": "github.com", "repository": "example/repo" }),
            json!({ "status": "signed-out" }),
        ),
    ] {
        let reply = request(&mut socket, id, tag, payload).await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{tag}: {reply}");
        assert_eq!(reply["exit"]["value"], expect, "{tag}: {reply}");
    }
    let reply = request(
        &mut socket,
        8,
        "peerLinks.link",
        json!({ "url": "https://peer.example", "pairingCode": "code123", "access": "operator" }),
    )
    .await?;
    assert!(reply["exit"]["_tag"] == "Failure", "{reply}");
    let reply = request(
        &mut socket,
        9,
        "threadHandoff.start",
        json!({ "threadId": thread_ref, "environmentId": "env-1" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("That environment is not linked."),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        10,
        "secrets.answerRequest",
        json!({ "threadId": thread_ref, "turnItemId": "item-1", "answer": { "type": "decline" } }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("No secret request is pending"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        11,
        "agentFeedback.answerRequest",
        json!({ "threadId": thread_ref, "turnItemId": "item-1", "answer": "decline" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("No agent feedback report"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        12,
        "mcpApps.callTool",
        json!({ "threadId": thread_ref, "itemId": "item-1", "name": "tool", "arguments": {} }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("not hosted"),
        "{reply}"
    );
    let reply = request(&mut socket, 13, "cloud.getRelayClientStatus", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(
        ["available", "missing", "unsupported"].contains(
            &reply["exit"]["value"]["status"].as_str().unwrap_or_default()
        ),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        14,
        "sourceControl.starred",
        json!({ "provider": "github", "host": "github.com", "repository": "example/repo" }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], false, "{reply}");

    // Project clone tracking: start → subscribe until done.
    let reply = request(
        &mut socket,
        15,
        "projectClone.start",
        json!({
            "projectId": clone_project.id.to_string(),
            "title": "Clone",
            "createdAt": "2026-12-09T00:00:00Z",
            "remoteUrl": bare.to_str().unwrap(),
            "destinationPath": clone_dest.to_str().unwrap(),
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["cwd"], clone_dest.to_str().unwrap());
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 16, "tag": "subscribeProjectClones", "payload": {}, "headers": []}),
    )
    .await?;
    let mut saw_done = false;
    for _ in 0..30 {
        let frame = recv_json(&mut socket).await?;
        if frame["_tag"] != "Chunk" {
            continue;
        }
        let Some(list) = frame["values"][0].as_array() else {
            continue;
        };
        if list.iter().any(|snap| {
            snap["phase"] == "done"
                && snap["projectId"] == clone_project.id.to_string()
        }) {
            saw_done = true;
            break;
        }
    }
    assert!(saw_done, "clone never reported done");
    assert!(clone_dest.join("README.md").is_file());
    send_json(&mut socket, json!({"_tag": "Interrupt", "requestId": 16})).await?;
    let reply = request(
        &mut socket,
        17,
        "projectClone.cancel",
        json!({ "projectId": clone_project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], json!({ "applied": false }), "{reply}");
    let reply = request(
        &mut socket,
        18,
        "projectClone.retry",
        json!({ "projectId": clone_project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], json!({ "applied": false }), "{reply}");

    // Session import: Claude + Codex histories for the imported project.
    let reply = request(
        &mut socket,
        19,
        "agentSessions.import",
        json!({ "projectId": import_project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["importedCount"], 2, "{reply}");
    assert_eq!(reply["exit"]["value"]["skippedCount"], 0, "{reply}");
    let imported_threads: Vec<_> = store
        .threads(false)?
        .into_iter()
        .filter(|t| t.project_id == import_project.id)
        .collect();
    assert_eq!(imported_threads.len(), 2);
    let claude_thread = imported_threads
        .iter()
        .find(|t| t.provider == "claude")
        .expect("claude thread");
    let snapshot = store.snapshot(claude_thread.id)?.unwrap();
    let texts: Vec<&str> = snapshot.messages.iter().map(|m| m.text.as_str()).collect();
    assert!(texts.contains(&"hello from claude"), "{texts:?}");
    assert!(texts.contains(&"hi from claude"), "{texts:?}");
    assert_eq!(claude_thread.session_id.as_deref(), Some("claude-sess-1"));
    let codex_thread = imported_threads
        .iter()
        .find(|t| t.provider == "codex")
        .expect("codex thread");
    assert_eq!(codex_thread.session_id.as_deref(), Some("codex-sess-1"));

    // Re-import skips everything already imported.
    let reply = request(
        &mut socket,
        20,
        "agentSessions.import",
        json!({ "projectId": import_project.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["importedCount"], 0, "{reply}");
    assert_eq!(reply["exit"]["value"]["skippedCount"], 2, "{reply}");

    // Workspace-root mismatch and unknown project are refused.
    let reply = request(
        &mut socket,
        21,
        "agentSessions.import",
        json!({ "projectId": import_project.id.to_string(), "expectedWorkspaceRoot": "/elsewhere" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("changed directories"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        22,
        "agentSessions.import",
        json!({ "projectId": "9999" }),
    )
    .await?;
    assert!(
        reply["exit"]["cause"][0]["defect"].as_str().unwrap().contains("does not exist"),
        "{reply}"
    );

    drop(socket);
    serve.abort();
    Ok(())
}

#[cfg(unix)]
struct CursorOriginEnvGuard {
    _lock: EnvLockGuard,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(unix)]
impl CursorOriginEnvGuard {
    fn set(bin: &Path, api_base: &str) -> Self {
        let lock = EnvLockGuard::acquire();
        let mut previous = Vec::new();
        for (name, value) in [
            ("WORKBENCH_ORIGIN_BIN", bin.to_string_lossy().into_owned()),
            ("WORKBENCH_CURSOR_ORIGIN_API_BASE_URL", api_base.to_string()),
        ] {
            previous.push((name, std::env::var_os(name)));
            // SAFETY: the env lock serializes every env mutation in this
            // binary; the guard restores prior values on drop.
            unsafe { std::env::set_var(name, value) };
        }
        Self {
            _lock: lock,
            previous,
        }
    }
}

#[cfg(unix)]
impl Drop for CursorOriginEnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.previous {
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

/// Cursor Origin over a real websocket: a loopback stub stands in for
/// `api.cursor.com` and a fixture script for the `origin` CLI (token,
/// auth status, avatars). No real Cursor service or credential is used.
#[cfg(unix)]
#[tokio::test]
async fn cursor_origin_pull_requests_over_websocket_with_loopback_fixture() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::{Arc, Mutex as StdMutex};

    const PULL: &str = r##"{
      "number": 7, "state": "open", "draft": true, "title": "Fix the frobnicate",
      "body": "Details", "head": {"ref": "fix/frob", "sha": "abc123"},
      "base": {"ref": "main", "sha": "def456"},
      "author": {"user": {"id": "u1", "email": "ada@example.com", "displayName": "Ada L", "handle": "ada"}},
      "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z",
      "additions": 120, "deletions": 30, "changedFiles": 4,
      "labels": [{"name": "bug", "color": "#d73a4a"}],
      "webUrl": "https://cursor.com/codebase/acme/web/pull/7",
      "version": {"headSha": "abc123", "baseSha": "def456", "potentialMergeCommit": {"state": "prepared", "baseSha": "def456"}}
    }"##;

    // Loopback stub for api.cursor.com, recording every request line.
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let api_base = format!("http://{}", listener.local_addr()?);
    let recorded: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
    let recorded_clone = recorded.clone();
    let stub = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 16384];
            let Ok(n) = stream.read(&mut buf) else { continue };
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let mut lines = head.lines();
            let request_line = lines.next().unwrap_or_default().to_string();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let target = parts.next().unwrap_or_default().to_string();
            let authorization = lines
                .filter_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    (key.trim().eq_ignore_ascii_case("authorization")).then(|| value.trim().to_string())
                })
                .next()
                .unwrap_or_default();
            // Body follows the header terminator inside the same read (small calls).
            let body = head
                .split("\r\n\r\n")
                .nth(1)
                .unwrap_or_default()
                .to_string();
            recorded_clone
                .lock()
                .expect("record lock")
                .push(format!("{method} {target} auth=[{authorization}] body=[{body}]"));
            let (status, response_body): (u16, String) = match (method.as_str(), target.as_str()) {
                ("GET", "/v1/origin/repos/acme/web/pulls?state=open&pageSize=50&sortBy=updated") => {
                    (200, format!(r#"{{"pullRequests":[{PULL}]}}"#))
                }
                ("GET", "/v1/origin/repos/acme/web/pulls/7") => (200, PULL.to_string()),
                ("GET", t) if t.starts_with("/v1/origin/repos/acme/web/commits/abc123/check-runs") => {
                    (200, r#"{"checkRuns":[{"name":"ci","status":"completed","conclusion":"success"},{"name":"lint","status":"completed","conclusion":"failure","output":{"title":"2 errors"}}]}"#.to_string())
                }
                ("GET", "/v1/origin/repos/acme/web/git/ref/heads%2Fmain") => {
                    (200, r#"{"object":{"sha":"def456"}}"#.to_string())
                }
                ("GET", "/v1/origin/repos/acme/web") => (
                    200,
                    r#"{"name":"web","owner":{"slug":"acme"},"allowMergeCommit":true,"allowSquashMerge":false}"#.to_string(),
                ),
                ("POST", "/v1/origin/repos/acme/web/pulls/7/comments") => (200, "{}".to_string()),
                ("PATCH", "/v1/origin/repos/acme/web/pulls/7") => (200, "{}".to_string()),
                _ => (404, format!(r#"{{"message":"stub miss"}}"#)),
            };
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                _ => "Status",
            };
            let out = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(out.as_bytes());
            let _ = stream.flush();
        }
    });

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "git@origin.cursor.com:acme/web.git"],
    ] {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .status()?
                .success(),
            "could not prepare test Git repository"
        );
    }
    let fixture = directory.path().join("fixture-origin");
    std::fs::write(
        &fixture,
        "#!/bin/sh\n\
         if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"token\" ]; then printf 'fixture-token-123\\n'; exit 0; fi\n\
         if [ \"$1\" = \"auth\" ] && [ \"$2\" = \"status\" ]; then printf '{\"authenticated\":true,\"tokenValid\":true,\"account\":{\"email\":\"ada@example.com\"}}\\n'; exit 0; fi\n\
         if [ \"$1\" = \"pr\" ]; then printf '[{\"author\":{\"id\":\"u1\",\"avatarUrl\":\"https://avatars.example/ada.png\"}}]\\n'; exit 0; fi\n\
         echo \"fixture origin: unsupported: $*\" >&2; exit 1\n",
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _env_guard = CursorOriginEnvGuard::set(&fixture, &api_base);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        let text = message.into_text()?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        let reply = recv_json(socket).await?;
        assert_eq!(reply["requestId"], id, "{reply}");
        Ok(reply)
    }

    // Discovery offers Cursor Origin when the CLI (or its fixture override) is present.
    let reply = request(&mut socket, 301, "server.discoverSourceControl", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let providers = reply["exit"]["value"]["sourceControlProviders"]
        .as_array()
        .expect("providers");
    let cursor = providers
        .iter()
        .find(|item| item["kind"] == "cursor-origin")
        .expect("cursor-origin discovery entry");
    assert_eq!(cursor["label"], "Cursor Origin");
    assert_eq!(cursor["status"], "available");

    // The open list comes from the loopback Origin API.
    let reply = request(
        &mut socket,
        302,
        "pullRequests.list",
        json!({"state": "open", "projectId": project.id.to_string()}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let entries = reply["exit"]["value"]["entries"].as_array().expect("entries");
    assert_eq!(entries.len(), 1, "{reply}");
    assert_eq!(entries[0]["provider"], "cursor-origin");
    assert_eq!(entries[0]["number"], 7);

    // Summary: one REST read with counts, actor avatar, prepared mergeability.
    let reply = request(
        &mut socket,
        303,
        "pullRequests.summary",
        json!({"projectId": project.id.to_string(), "repository": "acme/web", "host": "origin.cursor.com", "number": 7}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let summary = &reply["exit"]["value"];
    assert_eq!(summary["provider"], "cursor-origin");
    assert_eq!(summary["additions"], 120);
    assert_eq!(summary["deletions"], 30);
    assert_eq!(summary["mergeability"], "mergeable");
    assert_eq!(summary["headSha"], "abc123");
    assert_eq!(summary["author"]["login"], "ada");
    assert_eq!(summary["author"]["avatarUrl"], "https://avatars.example/ada.png");

    // Detail: real checks and repo merge settings (no squash offered).
    let reply = request(
        &mut socket,
        304,
        "pullRequests.detail",
        json!({"projectId": project.id.to_string(), "number": 7}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["provider"], "cursor-origin");
    assert_eq!(detail["checks"].as_array().expect("checks").len(), 2);
    assert_eq!(detail["checksState"], "failing");
    assert_eq!(detail["mergeCapabilities"]["merge"], true);
    assert_eq!(detail["mergeCapabilities"]["squash"], false);
    assert_eq!(detail["additions"], 120);

    // Comment + draft action reach the stub with the fixture CLI's token.
    let reply = request(
        &mut socket,
        305,
        "pullRequests.comment",
        json!({"projectId": project.id.to_string(), "number": 7, "body": "hello origin"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        306,
        "pullRequests.runAction",
        json!({"projectId": project.id.to_string(), "repository": "acme/web", "number": 7, "action": "draft"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // Repository lookup is API-backed, never synthesized.
    let reply = request(
        &mut socket,
        307,
        "sourceControl.lookupRepository",
        json!({"provider": "cursor-origin", "repository": "acme/web"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["url"], "https://origin.cursor.com/acme/web.git");
    assert_eq!(reply["exit"]["value"]["sshUrl"], "https://origin.cursor.com/acme/web.git");

    // Reactions are an explicit upstream refusal for this driver.
    let reply = request(
        &mut socket,
        308,
        "pullRequests.setReaction",
        json!({"projectId": project.id.to_string(), "repository": "acme/web", "number": 7, "content": "heart", "reacted": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("Reactions are not supported for Cursor Origin"),
        "{reply}"
    );

    drop(socket);
    serve.abort();
    drop(stub);
    let sent = recorded.lock().expect("record lock").clone();
    assert!(
        sent.iter().any(|line| line.contains("POST /v1/origin/repos/acme/web/pulls/7/comments")
            && line.contains("auth=[Bearer fixture-token-123]")
            && line.contains("hello origin")),
        "{sent:?}"
    );
    assert!(
        sent.iter().any(|line| line.contains("PATCH /v1/origin/repos/acme/web/pulls/7")
            && line.contains("\"draft\":true")),
        "{sent:?}"
    );
    Ok(())
}

/// Instrumented fake adb/emulator install for the device-host test:
/// records every invocation to a log and answers from state files, so
/// discovery, screenshots, input, actions, and AVD boot are exercised
/// end to end without Android hardware, an SDK, or /dev/kvm.
#[cfg(unix)]
fn fake_png_bytes() -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        crc ^ 0xFFFF_FFFF
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut crc_data = kind.to_vec();
        crc_data.extend_from_slice(data);
        out.extend_from_slice(&crc32(&crc_data).to_be_bytes());
    }
    // 4x3 RGB image, one stored (uncompressed) zlib block.
    let raw: Vec<u8> = (0..3)
        .flat_map(|_| [0u8, 255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0].iter().copied())
        .collect();
    let mut zlib = vec![0x78, 0x01, 0x01];
    let len = raw.len() as u16;
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend_from_slice(&((b << 16) | a).to_be_bytes());
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&4u32.to_be_bytes());
    ihdr.extend_from_slice(&3u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(unix)]
struct FixtureEnvGuard {
    _lock: EnvLockGuard,
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(unix)]
impl FixtureEnvGuard {
    fn set(entries: &[(&'static str, std::ffi::OsString)]) -> Self {
        let lock = EnvLockGuard::acquire();
        let previous = entries
            .iter()
            .map(|(key, _)| (*key, std::env::var_os(key)))
            .collect::<Vec<_>>();
        for (key, value) in entries {
            // SAFETY: the env lock serializes env mutation in this binary
            // (see EnvLockGuard); previous values are restored on drop.
            unsafe { std::env::set_var(key, value) };
        }
        Self {
            _lock: lock,
            previous,
        }
    }
}

#[cfg(unix)]
impl Drop for FixtureEnvGuard {
    fn drop(&mut self) {
        for (key, previous) in &self.previous {
            // SAFETY: see set().
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn device_host_android_discovery_screenshot_input_and_ws_lifecycle() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("bin");
    let state = dir.path().join("state");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&state)?;
    let adb_log = dir.path().join("adb.log");
    let emulator_log = dir.path().join("emulator.log");

    std::fs::write(
        state.join("devices.txt"),
        "List of devices attached\n\
         R9XYZ123\tdevice product:panther model:Pixel_8 device:panther\n\
         emulator-5554\tdevice product:sdk model:sdk_gphone64 device:emu64a\n\
         NEWONE\tunauthorized\n\n",
    )?;
    std::fs::write(
        state.join("getprop-phone.txt"),
        "[ro.product.model]: [Pixel 8]\n[ro.product.manufacturer]: [Google]\n[ro.build.version.release]: [14]\n",
    )?;
    std::fs::write(
        state.join("getprop-emu.txt"),
        "[ro.kernel.qemu]: [1]\n[ro.product.model]: [sdk_gphone64]\n[ro.build.version.release]: [14]\n",
    )?;
    std::fs::write(state.join("avd_name-emulator-5554.txt"), "TestAVD\n")?;
    std::fs::write(state.join("uimode.txt"), "Night mode: yes\n")?;
    std::fs::write(state.join("font_scale.txt"), "1.15\n")?;
    std::fs::write(state.join("animator.txt"), "0\n")?;
    std::fs::write(
        state.join("dumpsys.txt"),
        "mCurrentFocus=Window{abc u0 com.example.app/com.example.app.MainActivity}\n",
    )?;
    std::fs::write(state.join("wm_size.txt"), "Physical size: 1080x2400\n")?;
    let png = fake_png_bytes();
    std::fs::write(state.join("screen.png"), &png)?;

    let adb_script = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_ADB_LOG"
S="$FAKE_ADB_STATE"
serial=""
if [ "$1" = "-s" ]; then serial="$2"; shift 2; fi
last=""
for a in "$@"; do last="$a"; done
case "$*" in
  "devices -l") cat "$S/devices.txt";;
  "devices") cat "$S/devices.txt";;
  "shell getprop") case "$serial" in emulator-*) cat "$S/getprop-emu.txt";; *) cat "$S/getprop-phone.txt";; esac;;
  "shell getprop sys.boot_completed") echo 1;;
  "emu avd name") if [ -f "$S/avd_name-$serial.txt" ]; then cat "$S/avd_name-$serial.txt"; else printf 'Unknown\n'; fi; printf 'OK\n';;
  "emu kill") exit 0;;
  "emu geo fix "*) exit 0;;
  "emu sensor set "*) exit 0;;
  "exec-out screencap -p") cat "$S/screen.png";;
  "shell cmd uimode night") cat "$S/uimode.txt";;
  "shell cmd uimode night yes") printf 'Night mode: yes\n' > "$S/uimode.txt";;
  "shell cmd uimode night no") printf 'Night mode: no\n' > "$S/uimode.txt";;
  "shell settings get system font_scale") cat "$S/font_scale.txt";;
  "shell settings put system font_scale "*) printf '%s\n' "$last" > "$S/font_scale.txt";;
  "shell settings get global animator_duration_scale") cat "$S/animator.txt";;
  "shell settings put global "*) printf '%s\n' "$last" > "$S/animator.txt";;
  "shell settings get global wifi_on") echo 1;;
  "shell dumpsys window") cat "$S/dumpsys.txt";;
  "shell wm size") cat "$S/wm_size.txt";;
  *) exit 0;;
esac
exit 0
"#;
    let emulator_script = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_EMULATOR_LOG"
S="$FAKE_ADB_STATE"
case "$*" in
  "-list-avds") printf 'TestAVD\nPixel_API\n';;
  "-avd "*)
    printf '%s\n' "$2" > "$S/avd_name-emulator-5555.txt"
    grep -q 'emulator-5555' "$S/devices.txt" || printf 'emulator-5555\tdevice product:sdk model:sdk_gphone64 device:emu64a\n' >> "$S/devices.txt"
    ;;
esac
exit 0
"#;
    for (name, script) in [("adb", adb_script), ("emulator", emulator_script)] {
        let path = bin.join(name);
        std::fs::write(&path, script)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    let _guard = FixtureEnvGuard::set(&[
        ("FAKE_ADB_STATE", state.clone().into_os_string()),
        ("FAKE_ADB_LOG", adb_log.clone().into_os_string()),
        ("FAKE_EMULATOR_LOG", emulator_log.clone().into_os_string()),
        ("WORKBENCH_ADB_BIN", bin.join("adb").into_os_string()),
        ("WORKBENCH_EMULATOR_BIN", bin.join("emulator").into_os_string()),
        ("WORKBENCH_DEVICE_BOOT_TIMEOUT_MS", "5000".into()),
        ("WORKBENCH_DEVICE_BOOT_POLL_MS", "50".into()),
    ]);
    let adb_log_text = || std::fs::read_to_string(&adb_log).unwrap_or_default();

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(dir.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Device host check".into(),
            provider: "codex".into(),
            model: None,
            writable: false,
        },
    )?;
    let server = Server::new(
        store.clone(),
        dir.path().join("worktrees"),
        None,
        None,
    )?;
    let router = server.router();
    let thread_ref = thread.id.to_string();

    // --- HTTP: disabled by default, then enabled through Settings. ---
    let response = get(&router, "/api/v1/devices").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["hostStatus"], "disabled", "{body}");
    assert_eq!(body["devices"], json!([]), "{body}");
    assert_eq!(body["hosts"][0]["id"], "local", "{body}");
    assert_eq!(body["hubBasePath"], "/api/v1/devices", "{body}");
    let android = body["hosts"][0]["platforms"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["platform"] == "android")
        .unwrap();
    assert_eq!(android["available"], true, "{body}");

    for path in [
        "/api/v1/devices/R9XYZ123/screenshot",
        "/api/v1/devices/R9XYZ123/stream.mjpeg",
    ] {
        assert_eq!(get(&router, path).await?.status(), StatusCode::FORBIDDEN);
    }
    let disabled_input = json_post(
        &router,
        "/api/v1/devices/R9XYZ123/input",
        json!({"type":"key","key":"home"}),
    ).await?;
    assert_eq!(disabled_input.status(), StatusCode::FORBIDDEN);
    assert!(adb_log_text().is_empty());

    let response = form(
        &router,
        "/settings/devices/host-configure",
        "enabled=true&agent_access_enabled=true".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");

    let response = get(&router, "/api/v1/devices").await?;
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["hostStatus"], "ready", "{body}");
    let devices = body["devices"].as_array().unwrap();
    let phone = devices.iter().find(|d| d["id"] == "R9XYZ123").expect("phone");
    assert_eq!(phone["name"], "Google Pixel 8", "{body}");
    assert_eq!(phone["version"], "Android 14.0", "{body}");
    assert_eq!(phone["physical"], true, "{body}");
    assert_eq!(phone["booted"], true, "{body}");
    let emu = devices.iter().find(|d| d["id"] == "emulator-5554").expect("emu");
    assert_eq!(emu["name"], "TestAVD", "{body}");
    assert_eq!(emu["physical"], false, "{body}");
    let avd = devices.iter().find(|d| d["id"] == "Pixel_API").expect("avd");
    assert_eq!(avd["booted"], false, "{body}");
    assert!(
        !devices.iter().any(|d| d["id"] == "NEWONE"),
        "unauthorized device must not be listed as usable: {body}"
    );

    // Settings page: real device rows, live screenshot, nav controls.
    let page = text(get(&router, "/settings/devices").await?).await?;
    assert!(page.contains("Google Pixel 8"), "{page}");
    assert!(page.contains("/api/v1/devices/R9XYZ123/screenshot"), "{page}");
    assert!(page.contains("workbench-device.js"), "{page}");
    assert!(page.contains("Local device hosts"), "{page}");

    // The thread header opens the embedded device surface. Its forms
    // reuse device.open and device.close, with a stream scoped to the chosen tab.
    let workspace = text(get(&router, &format!("/?thread={thread_ref}&devices=true")).await?).await?;
    assert!(workspace.contains(&format!("/thread/{thread_ref}/devices")), "{workspace}");
    let panel_path = format!("/thread/{thread_ref}/devices");
    let panel = text(get(&router, &panel_path).await?).await?;
    assert!(panel.contains("Google Pixel 8"), "{panel}");
    let opened = form(&router, &format!("{panel_path}/open"), "device_id=R9XYZ123".into()).await?;
    assert_eq!(opened.status(), StatusCode::SEE_OTHER);
    assert_eq!(opened.headers()[header::LOCATION], format!("{panel_path}?device=R9XYZ123"));
    let panel = get(&router, &panel_path).await?;
    assert!(panel.headers()[header::CONTENT_SECURITY_POLICY].to_str()?.contains("connect-src 'self'"));
    let panel = text(panel).await?;
    assert!(panel.contains("/api/v1/devices/R9XYZ123/stream.mjpeg"), "{panel}");
    assert!(panel.contains("data-device-text"), "{panel}");
    let closed = form(&router, &format!("{panel_path}/close"), "device_id=R9XYZ123".into()).await?;
    assert_eq!(closed.status(), StatusCode::SEE_OTHER);
    let panel = text(get(&router, &panel_path).await?).await?;
    assert!(!panel.contains("/stream.mjpeg"), "{panel}");

    // Screenshot: exact PNG bytes from the fake device.
    let response = get(&router, "/api/v1/devices/R9XYZ123/screenshot").await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap(),
        "image/png"
    );
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
    assert_eq!(&bytes[..], &png[..]);
    let response = get(&router, "/api/v1/devices/nope-device/screenshot").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // Input: tap, key, text reach adb verbatim; bad input is refused
    // before any command runs.
    let response = json_post(
        &router,
        "/api/v1/devices/R9XYZ123/input",
        json!({"type": "tap", "x": 10, "y": 20}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(body["ok"], true, "{body}");
    assert!(adb_log_text().contains("-s R9XYZ123 shell input tap 10 20"), "{}", adb_log_text());

    let response = json_post(
        &router,
        "/api/v1/devices/R9XYZ123/input",
        json!({"type": "key", "key": "home"}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(adb_log_text().contains("input keyevent 3"), "{}", adb_log_text());

    let response = json_post(
        &router,
        "/api/v1/devices/R9XYZ123/input",
        json!({"type": "text", "text": "hello world"}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(adb_log_text().contains("input text"), "{}", adb_log_text());

    let response = json_post(
        &router,
        "/api/v1/devices/R9XYZ123/input",
        json!({"type": "tap", "x": -1, "y": 20}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // Settings-page navigation form sends the Android back keycode.
    let response = form(
        &router,
        "/settings/devices/input",
        "device_id=R9XYZ123&key=back".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(adb_log_text().contains("input keyevent 4"), "{}", adb_log_text());

    // MJPEG stream: two PNG frames under the multipart boundary.
    let response = get(&router, "/api/v1/devices/R9XYZ123/stream.mjpeg?frames=2&ms=100").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(content_type.contains("multipart/x-mixed-replace"), "{content_type}");
    let stream_body = to_bytes(response.into_body(), 1024 * 1024).await?;
    let png_count = stream_body
        .windows(8)
        .filter(|window| *window == b"\x89PNG\r\n\x1a\n")
        .count();
    assert_eq!(png_count, 2, "expected two screencap frames");

    // Token-host: screenshot requires authentication.
    let host_token = "a".repeat(64);
    let token_router = {
        Server::new(
            store.clone(),
            dir.path().join("worktrees"),
            None,
            Some(host_token.clone()),
        )?
        .router()
    };
    let denied = get(&token_router, "/api/v1/devices/R9XYZ123/screenshot").await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let allowed = auth_request(
        &token_router,
        Method::GET,
        "/api/v1/devices/R9XYZ123/screenshot",
        Some(&host_token),
        None,
    )
    .await?;
    assert_eq!(allowed.status(), StatusCode::OK);

    // --- WS device.* lifecycle over a real socket. ---
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        use futures_util::SinkExt as _;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        use futures_util::StreamExt as _;
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: u32,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        send_json(
            socket,
            json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []}),
        )
        .await?;
        let reply = recv_json(socket).await?;
        assert_eq!(reply["requestId"], id, "{reply}");
        Ok(reply)
    }

    let reply = request(&mut socket, 1, "device.list", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let state = &reply["exit"]["value"];
    assert_eq!(state["hostStatus"], "ready", "{state}");
    assert!(
        state["devices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == "R9XYZ123"),
        "{state}"
    );

    // Open the booted physical phone for the thread.
    let reply = request(
        &mut socket,
        2,
        "device.open",
        json!({"threadId": thread_ref, "deviceId": "R9XYZ123", "platform": "android"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let session = &reply["exit"]["value"];
    assert_eq!(session["deviceId"], "R9XYZ123", "{reply}");
    assert_eq!(session["threadId"], thread_ref, "{reply}");
    assert_eq!(session["platform"], "android", "{reply}");

    // Unknown device and unknown thread are refused.
    let reply = request(
        &mut socket,
        3,
        "device.open",
        json!({"threadId": thread_ref, "deviceId": "ghost", "platform": "android"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("was not found"),
        "{reply}"
    );
    let reply = request(
        &mut socket,
        4,
        "device.open",
        json!({"threadId": "9999", "deviceId": "R9XYZ123", "platform": "android"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("Thread 9999 was not found"),
        "{reply}"
    );

    // Opening an off AVD boots it through the emulator binary; the
    // session names the requested AVD as openedAs.
    let reply = request(
        &mut socket,
        5,
        "device.open",
        json!({"threadId": thread_ref, "deviceId": "Pixel_API", "platform": "android"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let session = &reply["exit"]["value"];
    assert_eq!(session["deviceId"], "emulator-5555", "{reply}");
    assert_eq!(session["openedAs"], "Pixel_API", "{reply}");
    let emulator_log = std::fs::read_to_string(&emulator_log).unwrap_or_default();
    assert!(emulator_log.contains("-avd Pixel_API"), "{emulator_log}");

    // Detail reads the fake device's real settings state.
    let reply = request(
        &mut socket,
        6,
        "device.detail",
        json!({"deviceId": "R9XYZ123"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["settings"]["appearance"], "dark", "{detail}");
    assert_eq!(detail["settings"]["textSize"], "large", "{detail}");
    assert_eq!(detail["settings"]["reduceMotion"], true, "{detail}");
    assert_eq!(detail["settings"]["networkEnabled"], true, "{detail}");
    assert_eq!(detail["foregroundApp"]["id"], "com.example.app", "{detail}");

    // Actions mutate device state and re-read the detail.
    let reply = request(
        &mut socket,
        7,
        "device.action",
        json!({"deviceId": "R9XYZ123", "type": "setTextSize", "value": "small"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["settings"]["textSize"], "small", "{reply}");
    assert!(
        adb_log_text().contains("settings put system font_scale 0.85"),
        "{}",
        adb_log_text()
    );

    let reply = request(
        &mut socket,
        8,
        "device.action",
        json!({"deviceId": "R9XYZ123", "type": "setAppearance", "value": "light"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["settings"]["appearance"], "light", "{reply}");

    // Unsupported-for-Android actions and unknown types are defects.
    let reply = request(
        &mut socket,
        9,
        "device.action",
        json!({"deviceId": "R9XYZ123", "type": "shake"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("not supported on android"),
        "{reply}"
    );

    // Close only the phone session; the emulator session remains.
    let reply = request(
        &mut socket,
        10,
        "device.close",
        json!({"threadId": thread_ref, "deviceId": "R9XYZ123"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(&mut socket, 11, "device.list", json!({})).await?;
    let sessions = reply["exit"]["value"]["sessions"].as_array().unwrap().clone();
    assert!(
        !sessions.iter().any(|s| s["deviceId"] == "R9XYZ123"),
        "{sessions:?}"
    );
    assert!(
        sessions.iter().any(|s| s["deviceId"] == "emulator-5555"),
        "{sessions:?}"
    );

    // Shutdown resolves the AVD name to its serial and emu-kills it.
    let reply = request(
        &mut socket,
        12,
        "device.shutdown",
        json!({"deviceId": "Pixel_API", "platform": "android"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(
        adb_log_text().contains("-s emulator-5555 emu kill"),
        "{}",
        adb_log_text()
    );

    // testHost: local id resolves; EAS stays an honest gap.
    let reply = request(
        &mut socket,
        13,
        "device.testHost",
        json!({"id": "local", "label": "This machine", "target": "local"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["id"], "local", "{reply}");
    let reply = request(&mut socket, 14, "device.easAccount", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply["exit"]["cause"][0]["defect"]
            .as_str()
            .unwrap()
            .contains("paid Expo"),
        "{reply}"
    );

    // Disabling support clears sessions and stops discovery.
    let reply = request(
        &mut socket,
        15,
        "device.configure",
        json!({"enabled": false}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["hostStatus"], "disabled", "{reply}");
    assert_eq!(reply["exit"]["value"]["sessions"], json!([]), "{reply}");

    drop(socket);
    serve.abort();
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn tanstack_source_discovery_lookup_reviews_and_merge_use_the_source_api() -> Result<()> {
    use axum::{Json, extract::Request, response::IntoResponse};
    use futures_util::{SinkExt, StreamExt};

    async fn source(request: Request) -> axum::response::Response {
        let method = request.method().clone();
        let uri = request.uri().clone();
        if request.headers().get("authorization").and_then(|value| value.to_str().ok())
            != Some("Bearer fixture-source-token")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let row = json!({
            "number": 4, "title": "A Source change", "state": "open", "draft": true,
            "author": "ada", "labels": ["fix"], "head": "feature", "createdAt": 1796814000000_i64
        });
        match (method.as_str(), uri.path(), uri.query()) {
            ("GET", "/api/v1/repos/acme/demo", None) => Json(json!({
                "owner": "acme", "name": "demo", "defaultBranch": "main",
                "cloneUrl": "https://source.tanstack.com/@acme/demo.git"
            })).into_response(),
            ("GET", "/api/v1/repos/acme/demo/pulls", Some("state=open")) => {
                Json(json!({"items": [row], "next": "more+rows&"})).into_response()
            }
            ("GET", "/api/v1/repos/acme/demo/pulls", Some("state=open&cursor=more%2Brows%26")) |
            ("GET", "/api/v1/repos/acme/demo/pulls", Some("state=closed")) => {
                Json(json!({"items": [], "next": null})).into_response()
            }
            ("GET", "/api/v1/repos/acme/demo/pulls/4", None) => {
                let mut detail = row;
                detail["body"] = json!("Review body");
                detail["base"] = json!("main");
                detail["headSha"] = json!("fixture-head");
                detail["mergeable"] = json!(true);
                Json(detail).into_response()
            }
            ("PUT", "/api/v1/repos/acme/demo/pulls/4/merge", None) => {
                let body = axum::body::to_bytes(request.into_body(), 1024).await;
                match body.ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()) {
                    Some(value) if value == json!({"merge_method":"squash","sha":"fixture-head"}) =>
                        StatusCode::NO_CONTENT.into_response(),
                    _ => StatusCode::CONFLICT.into_response(),
                }
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        }
    }

    let fixture = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let fixture_url = format!("http://{}", fixture.local_addr()?);
    let fixture_task = tokio::spawn(async move {
        axum::serve(fixture, axum::Router::new().fallback(source)).await
    });
    let _guard = FixtureEnvGuard::set(&[
        ("T3CODE_FEATURE_FLAGS", "tanstack_source=true".into()),
        ("SRC_TOKEN", "fixture-source-token".into()),
        ("SRC_HOST", "source.tanstack.com".into()),
        ("WORKBENCH_TANSTACK_SOURCE_API_ORIGIN", fixture_url.into()),
    ]);
    let directory = tempfile::tempdir()?;
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "upstream", "https://source.tanstack.com/%40acme/demo.git"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Source")?;
    let server = Server::new(store, directory.path().join("worktrees"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server_task = tokio::spawn(async move { axum::serve(listener, server.router()).await });
    let (mut socket, _) = tokio_tungstenite::connect_async(
        format!("ws://{address}/ws?orchestrationProtocol=2")
    ).await?;

    let reference = json!({
        "projectId":project.id.to_string(), "repository":"acme/demo",
        "host":"source.tanstack.com", "number":4
    });
    let mut merge = reference.clone();
    merge["action"] = json!("merge");
    merge["mergeMethod"] = json!("squash");
    let expected = [
        ("server.getConfig", json!({}), "/featureFlags/tanstackSource", json!(true)),
        ("server.discoverSourceControl", json!({}), "/sourceControlProviders/7/kind",
            json!("tanstack-source")),
        ("sourceControl.lookupRepository", json!({"provider":"tanstack-source","repository":"acme/demo"}),
            "/sshUrl", json!("https://source.tanstack.com/@acme/demo.git")),
        ("pullRequests.list", json!({"projectId":project.id.to_string(),"state":"open"}),
            "/entries/0/provider", json!("tanstack-source")),
        ("pullRequests.detail", reference.clone(), "/body", json!("Review body")),
        ("pullRequests.summary", reference, "/headBranch", json!("feature")),
        ("pullRequests.runAction", merge, "", Value::Null),
    ];
    for (id, (tag, payload, pointer, result)) in expected.into_iter().enumerate() {
        socket.send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag":"Request","id":id,"tag":tag,"payload":payload,"headers":[]})
                .to_string().into()
        )).await?;
        let reply = tokio::time::timeout(Duration::from_secs(15), socket.next()).await?
            .expect("RPC reply")?.into_text()?;
        let reply: Value = serde_json::from_str(&reply)?;
        assert_eq!(reply["requestId"], id, "{reply}");
        assert_eq!(reply["exit"]["_tag"], "Success", "{tag}: {reply}");
        assert_eq!(reply["exit"]["value"].pointer(pointer), Some(&result), "{tag}: {reply}");
    }
    server_task.abort();
    fixture_task.abort();
    Ok(())
}


#[tokio::test]
async fn language_preference_negotiates_persists_and_localizes_web_and_ws_settings() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let router = server.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    async fn get_with(
        app: &Router,
        path: &str,
        accept_language: Option<&str>,
        cookie: Option<&str>,
    ) -> Result<Response> {
        let mut request = Request::get(path).header(header::HOST, "127.0.0.1:7878");
        if let Some(value) = accept_language {
            request = request.header(header::ACCEPT_LANGUAGE, value);
        }
        if let Some(value) = cookie {
            request = request.header(header::COOKIE, value);
        }
        Ok(app.clone().oneshot(request.body(Body::empty())?).await?)
    }

    // Locale negotiation: no saved setting, Accept-Language wins.
    let page = text(get_with(&router, "/", Some("de-DE,de;q=0.9,en;q=0.8"), None).await?).await?;
    assert!(page.contains("<html lang=\"de\""), "{page}");
    assert!(page.contains("Einstellungen"), "{page}");
    assert!(page.contains("Threads durchsuchen"), "{page}");

    // Traditional Chinese tags do not match the Simplified `zh` catalog.
    let page = text(get_with(&router, "/", Some("zh-TW,zh-Hant;q=0.9"), None).await?).await?;
    assert!(page.contains("<html lang=\"en\""), "{page}");

    // General settings offers System + every supported locale by native name.
    let page = text(get_with(&router, "/settings/general", None, None).await?).await?;
    assert!(page.contains("Language"), "{page}");
    assert!(page.contains("Deutsch"), "{page}");
    assert!(page.contains("Português (Brasil)"), "{page}");
    assert!(page.contains("value=\"pt-BR\""), "{page}");
    assert!(page.contains("System default"), "{page}");

    // Switching language: cookie set, page re-renders localized, and the
    // choice is mirrored into the shared server-settings store.
    let response = form(&router, "/settings/general", "language=es".to_string()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(cookie.starts_with("workbench_language=es"), "{cookie}");

    let page = text(
        get_with(&router, "/settings/general", None, Some("workbench_language=es")).await?,
    )
    .await?;
    assert!(page.contains("<html lang=\"es\""), "{page}");
    assert!(page.contains("Idioma"), "{page}");
    assert!(page.contains("value=\"es\" selected"), "{page}");

    // Without a cookie, the stored server setting localizes the workspace.
    let page = text(get_with(&router, "/", None, None).await?).await?;
    assert!(page.contains("<html lang=\"es\""), "{page}");
    assert!(page.contains("Ajustes"), "{page}");

    // Unknown language values are refused like other preference forms.
    let response = form(&router, "/settings/general", "language=xx".to_string()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    // The existing WS settings contract carries the same choice:
    // getSettings reads it, updateSettings moves it, web follows.
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        let text = message.into_text()?;
        Ok(serde_json::from_str(&text)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 1, "tag": "server.getSettings", "payload": {}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["language"], "es", "{reply}");

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 2, "tag": "server.updateSettings", "payload": {"patch": {"language": "fr"}}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["value"]["language"], "fr", "{reply}");
    drop(socket);

    let page = text(get_with(&router, "/", None, None).await?).await?;
    assert!(page.contains("<html lang=\"fr\""), "{page}");
    assert!(page.contains("Paramètres"), "{page}");

    serve.abort();
    Ok(())
}

#[tokio::test]
async fn command_palette_asset_is_served_to_workspace_and_settings_shells() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Palette thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let response = get(&router, "/").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    assert!(page.contains("/workbench-palette.js"), "{page}");

    let response = get(&router, "/settings/general").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    assert!(page.contains("/workbench-palette.js"), "{page}");

    let response = get(&router, "/workbench-palette.js").await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/javascript; charset=utf-8"
    );
    let script = text(response).await?;
    assert!(script.contains("wb-command-palette"), "{script}");
    assert!(script.contains("\"k\""), "{script}");
    assert!(script.contains("\"n\""), "{script}");
    assert!(script.contains("New thread"), "{script}");
    assert!(script.contains("/settings/general"), "{script}");
    // The dispatcher also executes the chat/preview catalogue commands
    // (upstream defaults: mod+shift+n, mod+alt+n, mod+shift+j).
    for needle in [
        "\"chat.newLocal\"",
        "\"chat.newWithoutProject\"",
        "\"preview.toggle\"",
        "goNewLocal",
        "/new?scratch=true",
        "inTerminalFocus",
    ] {
        assert!(script.contains(needle), "{script}");
    }
    let bindings: Value =
        serde_json::from_str(&text(get(&router, "/api/v1/keybindings").await?).await?)?;
    let by_command = |command: &str| {
        bindings
            .as_array()
            .unwrap()
            .iter()
            .filter(|binding| binding["command"] == command)
            .map(|binding| {
                (
                    binding["shortcut"]["key"].as_str().unwrap_or("").to_string(),
                    binding["shortcut"]["shiftKey"].as_bool().unwrap_or(false),
                    binding["shortcut"]["altKey"].as_bool().unwrap_or(false),
                )
            })
            .collect::<Vec<_>>()
    };
    assert!(
        by_command("chat.newLocal").contains(&("n".into(), true, false)),
        "{bindings}"
    );
    assert!(
        by_command("chat.newWithoutProject")
            .contains(&("n".into(), false, true)),
        "{bindings}"
    );
    assert!(
        by_command("preview.toggle").contains(&("j".into(), true, false)),
        "{bindings}"
    );

    let composer = text(get(&router, "/workbench-composer.js").await?).await?;
    assert!(composer.contains("getElementById(\"composer\")"), "{composer}");
    assert!(composer.contains("workbench_send_shortcut"), "{composer}");
    Ok(())
}
async fn poll_workflow_run(
    router: &Router,
    run_id: &str,
    what: &str,
    mut done: impl FnMut(&Value) -> bool,
) -> Result<Value> {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let response = get(router, &format!("/api/v1/workflows/runs/{run_id}")).await?;
        let status = response.status();
        let body = text(response).await?;
        anyhow::ensure!(status == StatusCode::OK, "run poll status {status}: {body}");
        let detail: Value = serde_json::from_str(&body)?;
        if done(&detail) {
            return Ok(detail);
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}; last detail: {body}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn workflow_test_server(
    data_dir: &Path,
    store_path: &Path,
) -> Result<(Server, Router, Store)> {
    let store = Store::open(store_path)?;
    store.set_server_settings_json("{\"workflowsEnabled\":true}")?;
    let server = Server::new(
        store.clone(),
        data_dir.join("worktrees"),
        None,
        None,
    )?;
    server.start_workflow_engine();
    let router = server.router();
    Ok((server, router, store))
}

#[tokio::test]
async fn workflow_engine_runs_steps_asks_and_persists_across_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let data_dir = directory.path().join("data");
    let workflows_dir = data_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    std::fs::write(
        workflows_dir.join("release.ts"),
        r#"const { workflow, step, ask, stop, title } = T3;

workflow(
  "release",
  {
    version: 1,
    payload: Schema.Struct({ name: Schema.String }),
    returns: Schema.Struct({ shipped: Schema.String }),
    asks: { ship: "Ship it?" },
  },
  Effect.fn(function* (payload) {
    yield* title(`Release ${payload.name}`);
    const notes = yield* step("notes", { returns: Schema.String }, Effect.succeed("3 fixes"));
    const answer = yield* ask("ship", {
      title: `Ship ${payload.name}? ${notes}`,
      choices: ["Ship", "Hold"],
      kind: "ship",
    });
    if (Option.isNone(answer) || answer.value.choice !== "Ship") {
      return yield* stop("held back");
    }
    return { shipped: payload.name };
  }),
);
"#,
    )?;
    let db_path = data_dir.join("db.sqlite");
    let (_server, router, _store) =
        workflow_test_server(&data_dir, &db_path)?;
    let response = json_post(
        &router,
        "/api/v1/workflows/runs",
        json!({ "workflow": "release", "input": { "name": "v1" }, "key": "rel-1" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let started: Value = {
        // Re-issue is idempotent by key; read the run id from the first call
        // by listing runs instead of consuming the body twice above.
        let list = get(&router, "/api/v1/workflows/runs").await?;
        let body = text(list).await?;
        serde_json::from_str(&body)?
    };
    let run_id = started["runs"][0]["runId"]
        .as_str()
        .expect("run id")
        .to_string();

    // The run reaches the question and waits there.
    let waiting = poll_workflow_run(&router, &run_id, "waiting question", |detail| {
        detail["run"]["status"] == "waiting"
            && detail["questions"]
                .as_array()
                .is_some_and(|qs| qs.len() == 1)
    })
    .await?;
    assert_eq!(
        waiting["questions"][0]["request"]["title"], "Ship v1? 3 fixes",
        "{waiting}"
    );
    assert_eq!(waiting["questions"][0]["kind"], "ship", "{waiting}");
    assert_eq!(waiting["run"]["title"], "Release v1", "{waiting}");

    // Restart: a fresh server over the same store still sees the open
    // question (the run record and journal are durable).
    drop(router);
    let (_server2, router2, _store2) = workflow_test_server(&data_dir, &db_path)?;
    let after_restart = get(&router2, &format!("/api/v1/workflows/runs/{run_id}")).await?;
    let after_restart: Value = serde_json::from_str(&text(after_restart).await?)?;
    assert_eq!(after_restart["run"]["status"], "waiting", "{after_restart}");
    assert_eq!(
        after_restart["questions"].as_array().map(|qs| qs.len()),
        Some(1),
        "{after_restart}"
    );

    // Answering through the restarted server completes the run.
    let response = json_post(
        &router2,
        &format!("/api/v1/workflows/runs/{run_id}/answer"),
        json!({ "name": "ship", "choice": "Ship" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let done = poll_workflow_run(&router2, &run_id, "completion", |detail| {
        detail["run"]["status"] == "completed"
    })
    .await?;
    assert_eq!(done["run"]["result"], json!({ "shipped": "v1" }), "{done}");
    let steps = done["steps"].as_array().expect("steps");
    let notes = steps.iter().find(|s| s["name"] == "notes").expect("notes step");
    assert_eq!(notes["status"], "completed", "{notes}");
    assert_eq!(notes["result"], "3 fixes", "{notes}");
    let ship = steps.iter().find(|s| s["name"] == "ship").expect("ship step");
    assert_eq!(ship["kind"], "ask", "{ship}");
    assert_eq!(ship["result"]["choice"], "Ship", "{ship}");
    assert!(
        ship["result"]["answeredAt"].is_string(),
        "answer is stamped: {ship}"
    );
    assert_eq!(ship["result"]["answeredBySession"], "local-session", "{ship}");

    // The web workspace shows the finished run and its steps.
    let page = text(get(&router2, &format!("/workflows?run={run_id}")).await?).await?;
    assert!(page.contains("Release v1"), "{page}");
    assert!(page.contains("notes"), "{page}");
    Ok(())
}

#[tokio::test]
async fn workflow_engine_pauses_on_step_failure_and_resume_reruns_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let data_dir = directory.path().join("data");
    let workflows_dir = data_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    std::fs::write(
        workflows_dir.join("flaky.ts"),
        r#"const { workflow, step, store } = T3;

const seen = store.entry("flaky/count", Schema.Number);

workflow(
  "flaky",
  {
    version: 1,
    payload: Schema.Struct({}),
    returns: Schema.String,
  },
  Effect.fn(function* () {
    return yield* step(
      "flaky-step",
      { returns: Schema.String },
      Effect.gen(function* () {
        const current = yield* seen.get;
        const count = Option.getOrUndefined(current) ?? 0;
        yield* seen.set(count + 1);
        if (count === 0) return yield* Effect.fail("boom");
        return "ok-" + count;
      }),
    );
  }),
);
"#,
    )?;
    let (_server, router, _store) =
        workflow_test_server(&data_dir, &data_dir.join("db.sqlite"))?;
    let response = json_post(
        &router,
        "/api/v1/workflows/runs",
        json!({ "workflow": "flaky", "input": {}, "key": "flaky-1" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let list = get(&router, "/api/v1/workflows/runs").await?;
    let list: Value = serde_json::from_str(&text(list).await?)?;
    let run_id = list["runs"][0]["runId"].as_str().expect("run id").to_string();

    let paused = poll_workflow_run(&router, &run_id, "paused run", |detail| {
        detail["run"]["status"] == "paused"
    })
    .await?;
    assert!(
        paused["run"]["detail"].as_str().unwrap_or_default().contains("boom"),
        "{paused}"
    );
    let step = paused["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "flaky-step")
        .expect("flaky step");
    assert_eq!(step["status"], "failed", "{step}");

    let response = json_post(
        &router,
        &format!("/api/v1/workflows/runs/{run_id}/resume"),
        json!({}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let done = poll_workflow_run(&router, &run_id, "resumed completion", |detail| {
        detail["run"]["status"] == "completed"
    })
    .await?;
    assert_eq!(done["run"]["result"], "ok-1", "{done}");
    let step = done["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "flaky-step")
        .expect("flaky step");
    assert_eq!(step["attempts"], 2, "{step}");
    Ok(())
}

#[tokio::test]
async fn workflow_engine_cancel_runs_on_end_and_records_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let data_dir = directory.path().join("data");
    let workflows_dir = data_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    std::fs::write(
        workflows_dir.join("long-question.ts"),
        r#"const { workflow, ask, store } = T3;

const ended = store.entry("cancel/ended", Schema.String);

workflow(
  "long-question",
  {
    version: 1,
    payload: Schema.Struct({}),
    onEnd: (payload, end) =>
      Effect.gen(function* () {
        yield* ended.set(end.outcome);
      }),
  },
  Effect.fn(function* () {
    yield* ask("q1", { title: "Proceed?", choices: ["yes"] });
    return "done";
  }),
);
"#,
    )?;
    let (_server, router, _store) =
        workflow_test_server(&data_dir, &data_dir.join("db.sqlite"))?;
    let response = json_post(
        &router,
        "/api/v1/workflows/runs",
        json!({ "workflow": "long-question", "input": {}, "key": "lq-1" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let list = get(&router, "/api/v1/workflows/runs").await?;
    let list: Value = serde_json::from_str(&text(list).await?)?;
    let run_id = list["runs"][0]["runId"].as_str().expect("run id").to_string();
    poll_workflow_run(&router, &run_id, "waiting question", |detail| {
        detail["run"]["status"] == "waiting"
    })
    .await?;

    let response = json_post(
        &router,
        &format!("/api/v1/workflows/runs/{run_id}/cancel"),
        json!({ "reason": "changed my mind" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let done = poll_workflow_run(&router, &run_id, "cancelled run", |detail| {
        detail["run"]["status"] == "cancelled"
    })
    .await?;
    assert_eq!(done["run"]["detail"], "changed my mind", "{done}");
    let entries = get(&router, "/api/v1/workflows/store?prefix=cancel/").await?;
    let entries: Value = serde_json::from_str(&text(entries).await?)?;
    assert_eq!(
        entries["entries"],
        json!([{ "key": "cancel/ended", "value": "cancelled" }]),
        "{entries}"
    );
    Ok(())
}

#[tokio::test]
async fn workflow_engine_agent_invoke_and_webhook_trigger() -> Result<()> {
    #[cfg(unix)]
    let _lock = EnvLockGuard::acquire();
    let directory = tempfile::tempdir()?;
    let project_dir = directory.path().join("proj");
    std::fs::create_dir_all(&project_dir)?;
    // Fixture codex: replies with a fixed JSON result to any prompt.
    let bin = directory.path().join("fake-codex");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
cat >/dev/null
echo '{"type":"thread.started","thread_id":"fake-session"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"summary\":\"done\",\"count\":2}"}}'
echo '{"type":"turn.completed"}'
"#,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))?;
    }
    // SAFETY: the env lock above serializes every env mutation in this
    // test binary, and the variable is removed before the guard drops.
    unsafe { std::env::set_var("T3_CODEX_BIN", &bin) };

    let data_dir = directory.path().join("data");
    let workflows_dir = data_dir.join("workflows");
    std::fs::create_dir_all(&workflows_dir)?;
    let project_path = project_dir.to_string_lossy().into_owned();
    std::fs::write(
        workflows_dir.join("main.ts"),
        format!(
            r#"const {{ workflow, agent, invoke, stop, webhook, WebhookRequest }} = T3;

const check = workflow(
  "check",
  {{
    version: 1,
    payload: Schema.Struct({{ where: Schema.String }}),
    returns: Schema.Struct({{ summary: Schema.String, count: Schema.Number }}),
  }},
  Effect.fn(function* (payload) {{
    const looked = yield* agent("look", {{
      project: payload.where,
      brief: "Look at this project.",
      returns: Schema.Struct({{ summary: Schema.String, count: Schema.Number }}),
    }});
    return looked.value;
  }}),
);

workflow(
  "main-wf",
  {{
    version: 1,
    payload: Schema.Struct({{ where: Schema.String }}),
    returns: Schema.Number,
  }},
  Effect.fn(function* (payload) {{
    const ended = yield* invoke("check", check, {{ where: payload.where }});
    if (ended.outcome !== "completed") return yield* stop(ended.reason);
    return ended.value.count;
  }}),
);

workflow(
  "hook-wf",
  {{
    version: 1,
    payload: WebhookRequest,
    returns: Schema.String,
    triggers: [webhook("ping")],
  }},
  Effect.fn(function* (req) {{
    const ended = yield* invoke("lenonly", lenonly, {{ body: req.body }});
    if (ended.outcome !== "completed") return yield* stop(ended.reason);
    return req.method + ":" + ended.value;
  }}),
);

const lenonly = workflow(
  "lenonly",
  {{
    version: 1,
    payload: Schema.Struct({{ body: Schema.String }}),
    returns: Schema.Number,
  }},
  Effect.fn(function* (payload) {{
    return payload.body.length;
  }}),
);
"#
        ),
    )?;
    let (_server, router, _store) =
        workflow_test_server(&data_dir, &data_dir.join("db.sqlite"))?;

    // Manual start: parent invokes the agent-backed child and returns its count.
    let response = json_post(
        &router,
        "/api/v1/workflows/runs",
        json!({ "workflow": "main-wf", "input": { "where": project_path }, "key": "main-1" }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK, "{:?}", text(response).await?);
    let list = get(&router, "/api/v1/workflows/runs").await?;
    let list: Value = serde_json::from_str(&text(list).await?)?;
    let run_id = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["workflow"] == "main-wf")
        .expect("main run")["runId"]
        .as_str()
        .expect("run id")
        .to_string();
    let done = poll_workflow_run(&router, &run_id, "agent invoke completion", |detail| {
        detail["run"]["status"] == "completed"
    })
    .await?;
    assert_eq!(done["run"]["result"].as_f64(), Some(2.0), "{done}");
    assert_eq!(
        done["children"].as_array().map(|c| c.len()),
        Some(1),
        "{done}"
    );
    assert_eq!(done["children"][0]["status"], "completed", "{done}");

    // Webhook trigger: delivery header dedupes retries into one run.
    let hooks = get(&router, "/api/v1/workflows/hooks").await?;
    let hooks: Value = serde_json::from_str(&text(hooks).await?)?;
    let hook_path = hooks["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|hook| hook["name"] == "ping")
        .expect("ping hook")["path"]
        .as_str()
        .expect("hook path")
        .to_string();
    let first = router
        .clone()
        .oneshot(
            Request::post(hook_path.clone())
                .header(header::HOST, "127.0.0.1:7878")
                .header("x-github-delivery", "delivery-1")
                .body(Body::from("hello"))?,
        )
        .await?;
    assert_eq!(first.status(), StatusCode::ACCEPTED, "{:?}", text(first).await?);
    let second = router
        .clone()
        .oneshot(
            Request::post(hook_path.clone())
                .header(header::HOST, "127.0.0.1:7878")
                .header("x-github-delivery", "delivery-1")
                .body(Body::from("hello"))?,
        )
        .await?;
    assert_eq!(second.status(), StatusCode::ACCEPTED, "{:?}", text(second).await?);
    let hook_runs = get(&router, "/api/v1/workflows/runs?status=running").await?;
    let _ = text(hook_runs).await?;
    let list = get(&router, "/api/v1/workflows/runs").await?;
    let list: Value = serde_json::from_str(&text(list).await?)?;
    let hook_run_id = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["workflow"] == "hook-wf")
        .expect("hook run")["runId"]
        .as_str()
        .expect("run id")
        .to_string();
    let done = poll_workflow_run(&router, &hook_run_id, "webhook completion", |detail| {
        detail["run"]["status"] == "completed"
    })
    .await?;
    assert_eq!(done["run"]["result"], "POST:5", "{done}");

    // SAFETY: see the set_var above; still under the env lock.
    unsafe { std::env::remove_var("T3_CODEX_BIN") };
    Ok(())
}
#[tokio::test]
async fn agent_awareness_registration_requires_auth_and_round_trips() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let token = "aa".repeat(32);
    let app = app(&directory, None, Some(token.clone()))?;
    let registration = |overrides: Value| {
        let mut base = json!({
            "deviceId": "fixture-web-1",
            "label": "Fixture browser",
            "platform": "web",
            "preferences": {
                "liveActivitiesEnabled": false,
                "notificationsEnabled": true,
                "notifyOnApproval": true,
                "notifyOnInput": true,
                "notifyOnCompletion": true,
                "notifyOnFailure": true
            }
        });
        if let Some(object) = overrides.as_object() {
            for (key, value) in object {
                base[key] = value.clone();
            }
        }
        base
    };

    // Unauthenticated registration is refused before it can opt in.
    let denied = auth_request(
        &app,
        Method::POST,
        "/api/v1/agent-awareness/devices",
        None,
        Some(registration(json!({}))),
    )
    .await?;
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    // Relay-shaped validation: iOS without a major version is a 400.
    let invalid = auth_request(
        &app,
        Method::POST,
        "/api/v1/agent-awareness/devices",
        Some(&token),
        Some(registration(json!({"platform": "ios"}))),
    )
    .await?;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

    // Registration round-trips; push tokens are write-only (presence
    // flag only, never echoed back).
    let created = auth_request(
        &app,
        Method::POST,
        "/api/v1/agent-awareness/devices",
        Some(&token),
        Some(registration(json!({
            "platform": "ios",
            "iosMajorVersion": 18,
            "pushToken": "fixture-apns-token",
            "pushToStartToken": "fixture-push-to-start"
        }))),
    )
    .await?;
    assert_eq!(created.status(), StatusCode::OK);
    let record: Value = serde_json::from_str(&text(created).await?)?;
    assert_eq!(record["deviceId"], "fixture-web-1");
    assert_eq!(record["hasPushToken"], true);
    assert_eq!(record["hasPushToStartToken"], true);
    assert!(record.get("pushToken").is_none(), "{record}");
    assert_eq!(record["notifications"]["notifyOnApproval"], true);

    let listed = auth_request(
        &app,
        Method::GET,
        "/api/v1/agent-awareness/devices",
        Some(&token),
        None,
    )
    .await?;
    let listed: Value = serde_json::from_str(&text(listed).await?)?;
    assert_eq!(listed["devices"].as_array().unwrap().len(), 1);

    // Live Activity tokens attach to registered devices only.
    let activity = auth_request(
        &app,
        Method::POST,
        "/api/v1/agent-awareness/devices/fixture-web-1/live-activity",
        Some(&token),
        Some(json!({
            "deviceId": "fixture-web-1",
            "activityPushToken": "fixture-activity-token"
        })),
    )
    .await?;
    assert_eq!(activity.status(), StatusCode::OK);
    let unknown = auth_request(
        &app,
        Method::POST,
        "/api/v1/agent-awareness/devices/nope/live-activity",
        Some(&token),
        Some(json!({
            "deviceId": "nope",
            "activityPushToken": "fixture-activity-token"
        })),
    )
    .await?;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Activity snapshot + (empty) deliveries views.
    let snapshot = auth_request(
        &app,
        Method::GET,
        "/api/v1/agent-awareness/activity",
        Some(&token),
        None,
    )
    .await?;
    let snapshot: Value = serde_json::from_str(&text(snapshot).await?)?;
    assert_eq!(snapshot["aggregate"]["title"], "Gravel");
    assert!(snapshot["aggregate"]["activities"].as_array().is_some());
    let deliveries = auth_request(
        &app,
        Method::GET,
        "/api/v1/agent-awareness/deliveries",
        Some(&token),
        None,
    )
    .await?;
    let deliveries: Value = serde_json::from_str(&text(deliveries).await?)?;
    assert_eq!(deliveries["deliveries"].as_array().unwrap().len(), 0);

    // Unregister removes the opt-in.
    let removed = auth_request(
        &app,
        Method::DELETE,
        "/api/v1/agent-awareness/devices/fixture-web-1",
        Some(&token),
        None,
    )
    .await?;
    assert_eq!(removed.status(), StatusCode::OK);
    let removed: Value = serde_json::from_str(&text(removed).await?)?;
    assert_eq!(removed["ok"], true);
    let listed = auth_request(
        &app,
        Method::GET,
        "/api/v1/agent-awareness/devices",
        Some(&token),
        None,
    )
    .await?;
    let listed: Value = serde_json::from_str(&text(listed).await?)?;
    assert_eq!(listed["devices"].as_array().unwrap().len(), 0);
    Ok(())
}

#[tokio::test]
async fn agent_awareness_completion_delivers_to_loopback_webhook_fixture() -> Result<()> {
    use std::sync::{Arc, Mutex};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        process::Command,
    };

    /// Read one HTTP request (headers + Content-Length body) off a socket.
    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut chunk))
                .await
                .ok()?
                .ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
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
                if buf.len() >= pos + 4 + length {
                    break;
                }
            }
            if buf.len() > 65_536 {
                break;
            }
        }
        (!buf.is_empty()).then(|| String::from_utf8_lossy(&buf).into_owned())
    }

    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("fake-codex");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
cat >/dev/null
echo '{"type":"thread.started","thread_id":"fixture-session"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Done"}}'
echo '{"type":"turn.completed"}'
"#,
    )?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700))?;
    }

    // Loopback webhook fixture: captures every POST body, replies 200.
    // No live external notification is ever sent by this test.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let hook_port = listener.local_addr()?.port();
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_thread = captured.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured = captured_thread.clone();
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut socket).await {
                    captured.lock().unwrap().push(request);
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });

    let mut server = Command::new(env!("CARGO_BIN_EXE_workbench"))
        .arg("--data-dir")
        .arg(dir.path().join("data"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("T3_CODEX_BIN", &bin)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = BufReader::new(server.stdout.take().unwrap()).lines();
    let banner = tokio::time::timeout(Duration::from_secs(10), out.next_line())
        .await??
        .unwrap();
    let url = banner.split_ascii_whitespace().last().unwrap().to_owned();
    let base = format!("{url}/api/v1");
    let client = reqwest::Client::new();
    let project: Value = client
        .post(format!("{base}/projects"))
        .json(&json!({"path": dir.path()}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let thread: Value = client
        .post(format!("{base}/threads"))
        .json(&json!({"project_id": project["id"], "title": "Notify me", "provider": "codex"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let thread_id = thread["id"].as_i64().unwrap();

    let preferences = |notify_on_completion: bool| {
        json!({
            "liveActivitiesEnabled": false,
            "notificationsEnabled": true,
            "notifyOnApproval": true,
            "notifyOnInput": true,
            "notifyOnCompletion": notify_on_completion,
            "notifyOnFailure": true
        })
    };
    for registration in [
        json!({
            "deviceId": "hook-device",
            "label": "Webhook fixture",
            "platform": "web",
            "endpointUrl": format!("http://127.0.0.1:{hook_port}/hook"),
            "preferences": preferences(true)
        }),
        json!({
            "deviceId": "inbox-device",
            "label": "Inbox fixture",
            "platform": "web",
            "preferences": preferences(true)
        }),
        json!({
            "deviceId": "opted-out-device",
            "label": "Opted out",
            "platform": "web",
            "preferences": preferences(false)
        }),
    ] {
        client
            .post(format!("{base}/agent-awareness/devices"))
            .json(&registration)
            .send()
            .await?
            .error_for_status()?;
    }

    client
        .post(format!("{base}/threads/{thread_id}/send"))
        .json(&json!({"prompt": "Finish the fixture task"}))
        .send()
        .await?
        .error_for_status()?;

    // Poll deliveries until the completion alert lands for both opted-in
    // devices (the run itself is driven by the fake codex CLI above).
    let deliveries: Value = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let snapshot: Value = client
                .get(format!("{base}/agent-awareness/deliveries"))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let rows = snapshot["deliveries"].as_array().cloned().unwrap_or_default();
            if rows.iter().filter(|row| row["phase"] == "completed").count() >= 2 {
                return Ok::<_, anyhow::Error>(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;
    let rows = deliveries["deliveries"].as_array().unwrap();
    let for_device = |device_id: &str| {
        rows.iter()
            .find(|row| row["deviceId"] == device_id && row["phase"] == "completed")
            .cloned()
    };
    let hooked = for_device("hook-device").expect("webhook device delivered");
    assert_eq!(hooked["channel"], "webhook");
    assert_eq!(hooked["status"], "delivered");
    assert_eq!(hooked["headline"], "Agent finished");
    let inbox = for_device("inbox-device").expect("inbox device delivered");
    assert_eq!(inbox["channel"], "inbox");
    assert_eq!(inbox["providerDetail"], "local_inbox");
    assert!(for_device("opted-out-device").is_none(), "{deliveries}");

    // The fixture received the relay-shaped push payload exactly once.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let requests = captured.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let body = requests[0].split("\r\n\r\n").nth(1).unwrap_or_default();
    let payload: Value = serde_json::from_str(body)?;
    assert_eq!(payload["phase"], "completed");
    assert_eq!(payload["headline"], "Agent finished");
    assert_eq!(payload["threadTitle"], "Notify me");
    assert_eq!(payload["data"]["threadId"], thread_id.to_string());
    assert_eq!(
        payload["data"]["deepLink"],
        format!("/threads/local/{thread_id}")
    );

    // Activity snapshot no longer reports the thread as working.
    let activity: Value = client
        .get(format!("{base}/agent-awareness/activity"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(activity["aggregate"]["activeCount"], 0, "{activity}");
    Ok(())
}

#[tokio::test]
async fn general_notifications_preferences_persist_and_drive_the_client_script() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(get(&router, "/settings/general").await?).await?;
    for needle in [
        "Thread notifications",
        "In-app notifications",
        "Notifications and sound",
        "workbench-notifications.js",
        "data-workbench-toasts",
        "Navigation entries",
        "nav_pull_requests",
        "workbench-nav.js",
        "Confirmations",
        "confirm_archive",
        "confirm_terminal_close",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }

    // Mode cookie is accepted, persisted, and reflected back selected.
    let response = form(
        &router,
        "/settings/general",
        "notification_mode=notifications-and-sound".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()?
        .to_string();
    assert!(
        cookie.starts_with("workbench_notification_mode=notifications-and-sound"),
        "{cookie}"
    );
    let response = router
        .clone()
        .oneshot(
            Request::get("/settings/general")
                .header(header::HOST, "127.0.0.1:7878")
                .header(
                    header::COOKIE,
                    "workbench_notification_mode=notifications-and-sound",
                )
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(
        page.contains("value=\"notifications-and-sound\" selected"),
        "{page}"
    );

    // The checkbox form with no field means off, not "leave unchanged".
    let response = form(
        &router,
        "/settings/general",
        "in_app_notifications=1".to_string(),
    )
    .await?;
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()?
        .to_string();
    assert!(
        cookie.starts_with("workbench_in_app_notifications=1"),
        "{cookie}"
    );
    let response = form(&router, "/settings/general", String::new()).await?;
    let cookies: Vec<&str> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("workbench_in_app_notifications=0")),
        "{cookies:?}"
    );

    // Navigation entries: only the checked links survive.
    let response = form(
        &router,
        "/settings/general",
        "nav_entries_form=1&nav_issues=1".to_string(),
    )
    .await?;
    let cookie = response
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()?
        .to_string();
    assert!(
        cookie.starts_with("workbench_nav_entries=issues"),
        "{cookie}"
    );
    let response = router
        .clone()
        .oneshot(
            Request::get("/settings/general")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, "workbench_nav_entries=issues")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(
        page.contains("name=\"nav_issues\" value=\"1\" checked"),
        "{page}"
    );
    assert!(
        !page.contains("name=\"nav_usage\" value=\"1\" checked"),
        "{page}"
    );

    // Confirmation toggles persist as independent cookies; unchecked means
    // off even for the defaults-on terminal close.
    let response = form(
        &router,
        "/settings/general",
        "confirmations_form=1&confirm_archive=1".to_string(),
    )
    .await?;
    let cookies: Vec<String> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect();
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("workbench_confirm_archive=1")),
        "{cookies:?}"
    );
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("workbench_confirm_terminal_close=0")),
        "{cookies:?}"
    );

    // Bad mode is refused.
    let response = form(
        &router,
        "/settings/general",
        "notification_mode=loud".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = get(&router, "/workbench-notifications.js").await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/javascript; charset=utf-8"
    );
    let script = text(response).await?;
    assert!(script.contains("agent-awareness/deliveries"), "{script}");
    assert!(script.contains("Notification.requestPermission"), "{script}");
    assert!(script.contains("workbench_notification_mode"), "{script}");

    let script = text(get(&router, "/workbench-nav.js").await?).await?;
    assert!(script.contains("workbench_nav_entries"), "{script}");
    assert!(script.contains("/pull-requests"), "{script}");
    assert!(script.contains("hidden = true"), "{script}");
    assert!(script.contains("workbench_confirm_archive"), "{script}");
    assert!(script.contains("Archive this thread?"), "{script}");

    let script = text(get(&router, "/workbench-settings.js").await?).await?;
    assert!(script.contains("settings-row"), "{script}");
    assert!(script.contains("data-settings-no-match"), "{script}");
    assert!(script.contains("No settings match"), "{script}");
    Ok(())
}

/// General → Sidebar (project grouping/order, Working section) persists
/// as cookies and drives the workspace sidebar: the new-thread picker and
/// the boring-sidebar folders merge projects by repository identity, and
/// the notifications script gates delivery on app focus/active thread
/// with an inline browser-permission prompt.
#[tokio::test]
async fn general_sidebar_grouping_order_working_shelf_and_notification_focus() -> Result<()> {
    fn git(dir: &std::path::Path, args: &[&str]) -> Result<()> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("repo-a");
    let sub = root.join("packages").join("web");
    std::fs::create_dir_all(&sub)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(
        &root,
        &["remote", "add", "origin", "https://github.com/acme/demo.git"],
    )?;

    let store = Store::open(Path::new(":memory:"))?;
    let root_project = store.add_project(root.to_str().unwrap(), "Demo root")?;
    let sub_project = store.add_project(sub.to_str().unwrap(), "Demo web")?;
    let mut root_thread_id = 0;
    for (project, title) in [
        (&root_project, "Root thread"),
        (&sub_project, "Web thread"),
    ] {
        let thread = store.add_thread(
            project.id,
            &project.path,
            &workbench::store::ThreadSettings {
                title: title.into(),
                provider: "codex".into(),
                model: None,
                writable: true,
            },
        )?;
        if project.id == root_project.id {
            root_thread_id = thread.id;
        }
    }
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    // The Sidebar section renders the upstream rows with upstream
    // defaults selected (repository grouping, last-user-message order,
    // Working section on), and the notification form carries the
    // inline-permission message slot.
    let page = text(get(&router, "/settings/general").await?).await?;
    for needle in [
        "Project grouping",
        "Combine matching repositories across environments.",
        "Group by repository",
        "Group by repository path",
        "Keep separate",
        "Project order",
        "Order of projects in the sidebar project picker and command palette.",
        "Last user message",
        "Created at",
        "Working section",
        "Fold working and monitoring threads into a Working section.",
        "The boring sidebar in Labs has no Working section.",
        "notification-permission-message",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    assert!(page.contains("value=\"repository\" selected"), "{page}");
    assert!(page.contains("value=\"updated_at\" selected"), "{page}");
    assert!(page.contains("name=\"working_shelf\" value=\"1\" checked"), "{page}");

    // Grouping/order persist as cookies, reflect back selected, and
    // refuse unknown literals.
    let response = form(
        &router,
        "/settings/general",
        "project_grouping=separate".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let cookie = response.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.starts_with("workbench_project_grouping=separate"), "{cookie}");
    let response = form(
        &router,
        "/settings/general",
        "project_sort=created_at".to_string(),
    )
    .await?;
    let cookie = response.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.starts_with("workbench_project_sort=created_at"), "{cookie}");
    for body in ["project_grouping=bogus", "project_sort=bogus"] {
        let response = form(&router, "/settings/general", body.to_string()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }

    // The Working-section checkbox is its own form: unchecked writes 0
    // without touching the in-app-notification cookie.
    let response = form(
        &router,
        "/settings/general",
        "working_shelf_form=1".to_string(),
    )
    .await?;
    let cookies: Vec<String> = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_string)
        .collect();
    assert!(
        cookies.iter().any(|cookie| cookie.starts_with("workbench_working_shelf=0")),
        "{cookies:?}"
    );
    assert!(
        !cookies.iter().any(|cookie| cookie.starts_with("workbench_in_app_notifications")),
        "working-shelf save must not flip in-app notifications: {cookies:?}"
    );
    let response = form(
        &router,
        "/settings/general",
        "working_shelf_form=1&working_shelf=1".to_string(),
    )
    .await?;
    let cookie = response.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.starts_with("workbench_working_shelf=1"), "{cookie}");

    async fn workspace_with_cookies(
        router: &axum::Router,
        cookies: &str,
    ) -> Result<String> {
        let response = router
            .clone()
            .oneshot(
                Request::get("/")
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookies)
                    .body(Body::empty())?,
            )
            .await?;
        text(response).await
    }

    let root_link = format!("/new?project={}", root_project.id);
    let sub_link = format!("/new?project={}", sub_project.id);

    // Picker: default (repository) grouping merges the subfolder project
    // into the repository group anchored at the root project;
    // repository_path and separate keep both entries.
    let page = text(get(&router, "/").await?).await?;
    assert!(page.contains(&root_link), "picker offers the group root: {page}");
    assert!(!page.contains(&sub_link), "repository grouping merges the subfolder: {page}");
    for mode in ["repository_path", "separate"] {
        let page = workspace_with_cookies(
            &router,
            &format!("workbench_project_grouping={mode}"),
        )
        .await?;
        assert!(page.contains(&root_link), "{mode} picker root: {page}");
        assert!(page.contains(&sub_link), "{mode} picker keeps the subfolder: {page}");
    }

    // Boring-sidebar folders follow the same grouping.
    let folders = |page: &str| page.matches("class=\"sidebar-folder\"").count();
    let page = workspace_with_cookies(&router, "workbench_boring_sidebar=1").await?;
    assert_eq!(folders(&page), 1, "repository grouping folds to one folder: {page}");
    assert!(page.contains("Demo root"), "{page}");
    for mode in ["repository_path", "separate"] {
        let page = workspace_with_cookies(
            &router,
            &format!("workbench_boring_sidebar=1; workbench_project_grouping={mode}"),
        )
        .await?;
        assert_eq!(folders(&page), 2, "{mode} keeps two folders: {page}");
    }

    // The notifications script carries the focused-thread gate and the
    // inline permission prompt (upstream NotificationSettings copy).
    let script = text(get(&router, "/workbench-notifications.js").await?).await?;
    for needle in [
        "document.hasFocus()",
        "isActiveThread",
        "deliveryPlan",
        "isSecureContext",
        "Notifications need a supported browser over HTTPS, or the desktop app. Sound only is still available.",
        "Allow notifications in your browser or system settings, then choose this option again. Sound only is still available.",
        "Notifications are unavailable in this browser. Sound only is still available.",
    ] {
        assert!(script.contains(needle), "missing {needle}: {script}");
    }

    // The suppression gate only matters where a thread is open, so the
    // notifications script must load on thread pages too.
    let page = text(get(&router, &format!("/?thread={root_thread_id}")).await?).await?;
    assert!(page.contains("/workbench-notifications.js"), "{page}");
    Ok(())
}

#[tokio::test]
async fn thread_composer_has_an_inline_provider_model_picker() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Picker thread".into(),
            provider: "codex".into(),
            model: Some("gpt-test".into()),
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(get(&router, &format!("/?thread={}", thread.id)).await?).await?;
    assert!(page.contains("id=\"composer-model-picker\""), "{page}");
    assert!(page.contains("form=\"composer-settings\""), "{page}");
    assert!(page.contains("id=\"composer-settings\""), "{page}");
    assert!(
        page.contains(&format!("action=\"/thread/{}/settings\"", thread.id)),
        "{page}"
    );
    assert!(page.contains("value=\"gpt-test\""), "{page}");
    assert!(page.contains(">codex<") || page.contains("Codex"), "{page}");
    Ok(())
}

#[tokio::test]
async fn workspace_media_previews_stream_bytes_and_reject_escapes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("pixel.png"), b"\x89PNG\r\n\x1a\nfixture")?;
    std::fs::write(directory.path().join("doc.pdf"), b"%PDF-1.4 fixture")?;
    std::fs::write(directory.path().join("notes.txt"), b"plain text")?;
    std::fs::write(directory.path().join("bundle.zip"), b"PK\x03\x04fixture")?;
    std::fs::write(directory.path().join("book.epub"), b"PK\x03\x04fixture")?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Media")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Media thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(
        get(
            &router,
            &format!("/thread/{}/files?path=pixel.png&file=true", thread.id),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("workspace-media"), "{page}");
    assert!(page.contains("/thread/"), "{page}");
    assert!(page.contains("pixel.png"), "{page}");

    let page = text(
        get(
            &router,
            &format!("/thread/{}/files?path=doc.pdf&file=true", thread.id),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("workspace-pdf"), "{page}");

    let response = get(
        &router,
        &format!("/thread/{}/file?path=pixel.png", thread.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        response.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?,
        b"\x89PNG\r\n\x1a\nfixture".as_slice()
    );

    let response = get(
        &router,
        &format!("/thread/{}/file?path=doc.pdf", thread.id),
    )
    .await?;
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/pdf"
    );

    // The same bytes are available over the mobile/desktop JSON API prefix.
    let response = get(
        &router,
        &format!("/api/v1/threads/{}/file?path=pixel.png", thread.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );

    // Text files keep the editor path, and non-previewable/traversal paths
    // are refused.
    let page = text(
        get(
            &router,
            &format!("/thread/{}/files?path=notes.txt&file=true", thread.id),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("plain text"), "{page}");
    assert!(!page.contains("workspace-media"), "{page}");

    let response = get(
        &router,
        &format!("/thread/{}/file?path=notes.txt", thread.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = get(
        &router,
        &format!("/thread/{}/file?path=../pixel.png", thread.id),
    )
    .await?;
    assert!(response.status().is_client_error(), "{response:?}");

    // Secured host: the JSON file endpoint is reachable with a single-use
    // media ticket (the mobile client's preview flow) but not bare, not
    // reused, and not with an rpc ticket.
    let admin_token = "a".repeat(64);
    let secured_store = Store::open(Path::new(":memory:"))?;
    let secured_project =
        secured_store.add_project(directory.path().to_str().unwrap(), "MediaSecured")?;
    let secured_thread = secured_store.add_thread(
        secured_project.id,
        &secured_project.path,
        &workbench::store::ThreadSettings {
            title: "Media secured".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let secured = Server::new(
        secured_store,
        directory.path().join("worktrees-secured"),
        None,
        Some(admin_token.clone()),
    )?
    .router();
    let file_route = format!("/api/v1/threads/{}/file?path=pixel.png", secured_thread.id);
    let response = get(&secured, &file_route).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let mint = |path: &'static str| {
        let secured = secured.clone();
        let admin_token = admin_token.clone();
        async move {
            let response = auth_request(
                &secured,
                Method::POST,
                path,
                Some(&admin_token),
                None,
            )
            .await?;
            assert_eq!(response.status(), StatusCode::OK);
            let minted: Value = serde_json::from_str(&text(response).await?)?;
            Ok::<String, anyhow::Error>(
                minted["ticket"].as_str().unwrap().to_string(),
            )
        }
    };
    let ticket = mint("/api/auth/websocket-ticket/media").await?;
    let response = get(&secured, &format!("{file_route}&ticket={ticket}")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await?,
        b"\x89PNG\r\n\x1a\nfixture".as_slice()
    );
    // Single-use: the same ticket is spent.
    let response = get(&secured, &format!("{file_route}&ticket={ticket}")).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    // An rpc ticket does not validate for media.
    let rpc_ticket = mint("/api/auth/websocket-ticket/rpc").await?;
    let response = get(&secured, &format!("{file_route}&ticket={rpc_ticket}")).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Archives/books are served over the JSON file endpoint for
    // client-side preview (mobile ZIP listing / EPUB reader), including
    // via media ticket, while the web files page keeps the editor path.
    let zip_route = format!(
        "/api/v1/threads/{}/file?path=bundle.zip",
        secured_thread.id
    );
    let response = get(&secured, &zip_route).await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let ticket = mint("/api/auth/websocket-ticket/media").await?;
    let response = get(&secured, &format!("{zip_route}&ticket={ticket}")).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/zip"
    );
    let response = auth_request(
        &secured,
        Method::GET,
        &format!(
            "/api/v1/threads/{}/file?path=book.epub",
            secured_thread.id
        ),
        Some(&admin_token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/epub+zip"
    );
    let page = text(
        get(
            &router,
            &format!("/thread/{}/files?path=bundle.zip&file=true", thread.id),
        )
        .await?,
    )
    .await?;
    assert!(!page.contains("workspace-media"), "{page}");
    Ok(())
}

#[tokio::test]
async fn usage_panel_reports_provider_token_counts_without_estimating() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Usage")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Token thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "status", "turn completed (10 input / 4 output tokens)")?;
    store.add_message(thread.id, "status", "turn completed (2 input / 3 output tokens)")?;
    store.add_message(thread.id, "status", "usage: 42/200000 tokens")?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(get(&router, "/usage").await?).await?;
    assert!(page.contains("Provider-reported tokens"), "{page}");
    assert!(page.contains("<strong>12</strong> input"), "{page}");
    assert!(page.contains("<strong>7</strong> output"), "{page}");
    assert!(page.contains("Token thread"), "{page}");
    assert!(page.contains("12 input / 7 output"), "{page}");
    Ok(())
}

#[tokio::test]
async fn search_includes_workspace_file_contents_with_line_links() -> Result<()> {
    let directory = tempfile::tempdir()?;
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(directory.path())
        .status()?
        .success());
    std::fs::write(
        directory.path().join("needle.txt"),
        "first line\nthe needle is here\nlast\n",
    )?;
    assert!(std::process::Command::new("git")
        .args(["add", "needle.txt"])
        .current_dir(directory.path())
        .status()?
        .success());
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Search")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Search thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(get(&router, "/search?q=needle").await?).await?;
    assert!(page.contains("File contents"), "{page}");
    assert!(page.contains("needle.txt:2"), "{page}");
    assert!(page.contains("the needle is here"), "{page}");
    assert!(
        page.contains(&format!("/thread/{}/files", thread.id)),
        "{page}"
    );

    let response = get(&router, "/api/v1/search/files?q=needle").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let hits: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(hits[0]["path"], "needle.txt");
    assert_eq!(hits[0]["line"], 2);
    assert_eq!(hits[0]["projectId"], project.id);
    assert_eq!(hits[0]["threadId"], thread.id);

    let page = text(get(&router, "/search?q=absent-string").await?).await?;
    assert!(page.contains("File contents") == false, "{page}");
    Ok(())
}

#[tokio::test]
async fn run_checkpoint_restore_reverses_the_recorded_diff_only_when_clean() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    std::fs::write(directory.path().join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "base"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Checkpoint")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Checkpoint thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store.clone(), directory.path().join("worktrees"), None, None)?
        .router();

    let (_, run_id) = store.start_run(thread.id, "edit the file")?.expect("run");
    std::fs::write(directory.path().join("a.txt"), "one\ntwo\n")?;
    let after = workbench::workspace::diff(directory.path()).await?;
    store.store_run_diff(run_id, None, Some(&after))?;
    store.finish_run(thread.id, run_id, "completed", None)?;

    let page = text(get(&router, &format!("/?thread={}", thread.id)).await?).await?;
    assert!(
        page.contains(&format!("/thread/{}/runs/{}/diff", thread.id, run_id)),
        "{page}"
    );
    assert!(page.contains("Runs ("), "{page}");

    let response = form(
        &router,
        &format!("/thread/{}/runs/{}/restore", thread.id, run_id),
        String::new(),
    )
    .await?;
    let status = response.status();
    let body = text(response).await?;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert_eq!(std::fs::read_to_string(directory.path().join("a.txt"))?, "one\n");

    // A later change makes the recorded diff unsafe to reverse.
    let (_, second) = store.start_run(thread.id, "edit again")?.expect("run");
    std::fs::write(directory.path().join("a.txt"), "one\nthree\n")?;
    let after = workbench::workspace::diff(directory.path()).await?;
    store.store_run_diff(second, None, Some(&after))?;
    store.finish_run(thread.id, second, "completed", None)?;
    std::fs::write(directory.path().join("a.txt"), "one\nfour\n")?;
    let response = form(
        &router,
        &format!("/thread/{}/runs/{}/restore", thread.id, second),
        String::new(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        std::fs::read_to_string(directory.path().join("a.txt"))?,
        "one\nfour\n"
    );
    Ok(())
}

#[tokio::test]
async fn git_panel_renders_colour_coded_file_diffs() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    std::fs::write(directory.path().join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "base"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    std::fs::write(directory.path().join("a.txt"), "one\n<two>\n")?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Diff")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Diff thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(get(&router, &format!("/thread/{}/git", thread.id)).await?).await?;
    assert!(page.contains("class=\"diff-file\""), "{page}");
    assert!(page.contains("class=\"diff-line diff-add\""), "{page}");
    assert!(page.contains("+&lt;two&gt;"), "{page}");
    assert!(page.contains("a.txt"), "{page}");
    Ok(())
}

/// Settings → Chat completion: rich-text/skills/follow-up/side-target/
/// visibility/screen-reader preferences persist as validated cookies
/// and drive the thread page (composer, transcript filter, live
/// region, window title) and the skills endpoint.
#[tokio::test]
async fn chat_settings_preferences_persist_and_drive_thread_page() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Chat")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Chat seg thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    for (role, text) in [
        ("user", "hello there"),
        ("assistant", "assistant answer"),
        ("tool", "Bash: ls (exit 0)"),
        ("tool", "deploy failed: error boom"),
        ("status", "status step"),
        ("error", "something broke"),
    ] {
        store.add_message(thread.id, role, text)?;
    }
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    async fn with_cookies(router: &axum::Router, path: &str, cookies: &str) -> Result<String> {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookies)
                    .body(Body::empty())?,
            )
            .await?;
        text(response).await
    }

    let page = text(get(&router, "/settings/chat").await?).await?;
    for needle in [
        "Rich text composer",
        "Show formatted Markdown as you type.",
        "name=\"composer_rich_text\" value=\"1\" checked",
        "Send shortcut",
        "Choose when Enter sends a prompt or inserts a new line",
        "value=\"enter\" selected",
        "Ctrl/⌘ + Enter for multiline prompts",
        "Show skills in slash menu",
        "Also include skills in the / command menu. Skills always appear when you type $.",
        "Follow-up behavior",
        "Queue follow-ups while the agent runs or steer the current run. Press Ctrl/⌘ + Enter to do the opposite for one message.",
        "value=\"steer\" selected",
        "Open subagents and side chats in",
        "Where a click opens a subagent, a side chat, or a thread on a linked environment. Ctrl/⌘-click or middle-click opens it in the main view instead.",
        "value=\"panel\" selected",
        "Tool calls in chat",
        "Hide the commands, edits, and searches agents run. Hide successful keeps failures. Zen shows only final answers. Approvals, questions, and errors always show.",
        "value=\"showAll\" selected",
        "Screen reader announcements",
        "value=\"status\" selected",
        "Screen reader window title",
        "Start the window title with the thread's status, like Needs approval, and its name, so screen readers read them first when you switch apps. Taskbars, shared screens, and time trackers see it too.",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }

    // The follow-up description follows the send-shortcut mode.
    let page = with_cookies(
        &router,
        "/settings/chat",
        "workbench_send_shortcut=mod-enter-multiline",
    )
    .await?;
    assert!(
        page.contains("Press Ctrl/⌘ + Enter for single-line prompts or Ctrl/⌘ + Shift + Enter for multiline prompts to do the opposite for one message."),
        "{page}"
    );

    for body in [
        "follow_up_behavior=nope",
        "side_thread_target=nope",
        "tool_visibility=nope",
        "sr_announcements=nope",
        "send_shortcut=nope",
    ] {
        let response = form(&router, "/settings/chat", body.to_string()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    let response = form(&router, "/settings/chat", "follow_up_behavior=queue".to_string()).await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_follow_up_behavior=queue"),
        "{response:?}"
    );
    let response = form(&router, "/settings/chat", "rich_text_form=1".to_string()).await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_composer_rich_text=0"),
        "{response:?}"
    );
    let response = form(
        &router,
        "/settings/chat",
        "sr_title_form=1&sr_window_title=1".to_string(),
    )
    .await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_sr_window_title=1"),
        "{response:?}"
    );

    // Tool-call visibility filters the thread transcript.
    let thread_url = format!("/?thread={}", thread.id);
    let page = text(get(&router, &thread_url).await?).await?;
    for needle in ["Bash: ls (exit 0)", "deploy failed: error boom", "status step", "something broke"] {
        assert!(page.contains(needle), "default shows {needle}: {page}");
    }
    let page = with_cookies(&router, &thread_url, "workbench_tool_visibility=hideAll").await?;
    assert!(!page.contains("Bash: ls (exit 0)"), "{page}");
    assert!(page.contains("assistant answer"), "{page}");
    let page = with_cookies(&router, &thread_url, "workbench_tool_visibility=hideSuccessful").await?;
    assert!(!page.contains("Bash: ls (exit 0)"), "successful tool hidden: {page}");
    assert!(page.contains("deploy failed: error boom"), "failed tool kept: {page}");
    let page = with_cookies(&router, &thread_url, "workbench_tool_visibility=zen").await?;
    assert!(!page.contains("deploy failed: error boom"), "{page}");
    assert!(!page.contains("status step"), "{page}");
    assert!(page.contains("something broke"), "errors always show: {page}");

    // Screen-reader live region + window title.
    let page = text(get(&router, &thread_url).await?).await?;
    assert!(page.contains("data-sr-announcements=\"status\""), "{page}");
    assert!(page.contains("Done: Chat seg thread"), "{page}");
    let page = with_cookies(&router, &thread_url, "workbench_sr_announcements=messages").await?;
    assert!(page.contains("data-sr-announcements=\"messages\""), "{page}");
    assert!(page.contains("assistant answer"), "{page}");
    let page = with_cookies(&router, &thread_url, "workbench_sr_window_title=1").await?;
    assert!(page.contains("<title>Done · Chat seg thread · Gravel</title>"), "{page}");
    let page = text(get(&router, &thread_url).await?).await?;
    assert!(!page.contains("<title>Done ·"), "{page}");

    // Skills endpoint answers the composer's menu fetch.
    let response = get(&router, "/api/v1/skills").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let skills = text(response).await?;
    assert!(skills.trim_start().starts_with('['), "{skills}");
    Ok(())
}

/// Follow-up steering (subprocess server): with slow first run
/// active, a queued follow-up waits, then a steered prompt
/// interrupts run 1 and runs next (ahead of the queue), after which
/// the queued prompt runs. Driven over HTTP against the built
/// binary with a fake codex (first invocation blocks until
/// cancelled, later ones complete instantly).
#[cfg(unix)]
#[tokio::test]
async fn follow_up_steer_interrupts_current_run_and_jumps_queue() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let directory = tempfile::tempdir()?;
    let counter = directory.path().join("count");
    let release = directory.path().join("release");
    let log = directory.path().join("invocations.log");
    let bin = directory.path().join("fake-codex");
    std::fs::write(
        &bin,
        format!(
            r#"#!/bin/sh
echo "start" >> "{}"
cat >/dev/null || true
count_file="{}"
n=$(cat "$count_file" 2>/dev/null || echo 0)
n=$((n + 1))
printf '%s' "$n" > "$count_file"
echo "count=$n" >> "{}"
if [ "$n" = "1" ]; then while [ ! -f "{}" ]; do sleep 0.1; done; fi
echo '{{"type":"thread.started","thread_id":"fake-session"}}'
printf '%s\n' '{{"type":"item.completed","item":{{"type":"agent_message","text":"steered reply"}}}}'
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1,"reasoning_output_tokens":0}}}}'
"#,
            log.display(),
            counter.display(),
            log.display(),
            release.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&bin)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms)?;

    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_workbench"))
        .arg("--data-dir")
        .arg(directory.path().join("data"))
        .args(["serve", "--listen", "127.0.0.1:0"])
        .env("T3_CODEX_BIN", &bin)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let mut out = BufReader::new(server.stdout.take().unwrap()).lines();
    let banner = tokio::time::timeout(Duration::from_secs(10), out.next_line())
        .await??
        .unwrap();
    let url = banner.split_ascii_whitespace().last().unwrap().to_string();
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let project: Value = client
        .post(format!("{url}/api/v1/projects"))
        .json(&json!({ "path": directory.path() }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let thread: Value = client
        .post(format!("{url}/api/v1/threads"))
        .json(&json!({ "project_id": project["id"], "title": "Steer thread", "provider": "codex" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let thread_id = thread["id"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| thread["id"].to_string());

    async fn snapshot(client: &reqwest::Client, url: &str, thread_id: &str) -> Result<Value> {
        Ok(client
            .get(format!("{url}/api/v1/threads/{thread_id}"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }
    async fn wait_for<F: Fn(&Value) -> bool>(
        client: &reqwest::Client,
        url: &str,
        thread_id: &str,
        what: &str,
        condition: F,
    ) -> Result<Value> {
        for _ in 0..200 {
            let snapshot = snapshot(client, url, thread_id).await?;
            if condition(&snapshot) {
                return Ok(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("timed out waiting for {what}");
    }
    let send_form = |prompt: &str, follow_up: Option<&str>| {
        let client = client.clone();
        let url = url.clone();
        let thread_id = thread_id.clone();
        let prompt = prompt.to_string();
        let follow_up = follow_up.map(str::to_string);
        async move {
            let mut request = client
                .post(format!("{url}/thread/{thread_id}/send"))
                .header("content-type", "application/x-www-form-urlencoded");
            if let Some(follow_up) = &follow_up {
                request = request.header(reqwest::header::COOKIE, format!("workbench_follow_up_behavior={follow_up}"));
            }
            Ok::<bool, anyhow::Error>(
                request
                    .body(format!("prompt={}", prompt.replace(' ', "+")))
                    .send()
                    .await?
                    .status()
                    .is_redirection(),
            )
        }
    };

    // First (blocked) run starts.
    assert!(send_form("slow first", None).await?);
    wait_for(&client, &url, &thread_id, "first run running", |snapshot| {
        snapshot["thread"]["status"] == "running"
    })
    .await?;

    // A queued follow-up waits behind it.
    assert!(send_form("queued change", Some("queue")).await?);
    // Enqueue is synchronous in the send response; give the queue a
    // beat to be visible before steering past it.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Steering interrupts run 1 and runs the new prompt next.
    assert!(send_form("steer now", Some("steer")).await?);
    let snapshot = wait_for(&client, &url, &thread_id, "all runs settled", |snapshot| {
        let runs = snapshot["runs"].as_array().cloned().unwrap_or_default();
        runs.len() >= 3
            && runs.iter().all(|run| run["status"] != "running")
            && snapshot["queue"].as_array().is_some_and(|queue| queue.is_empty())
            && snapshot["thread"]["status"] != "running"
    })
    .await?;
    let run_statuses: Vec<&str> = snapshot["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .map(|run| run["status"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        run_statuses,
        vec!["cancelled", "completed", "completed"],
        "steer interrupts run 1, then steer + queued complete: {snapshot}"
    );

    let messages = snapshot["messages"].as_array().expect("messages").clone();
    let user_texts: Vec<&str> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .map(|message| message["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        user_texts,
        vec!["slow first", "steer now", "queued change"],
        "steer jumps the queue: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message["text"].as_str().unwrap_or_default().contains("cancelled")),
        "first run was interrupted: {messages:?}"
    );
    let invocations = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(
        invocations.matches("count=").count(),
        3,
        "three provider runs: {invocations}"
    );
    server.kill().await?;
    Ok(())
}

/// Keybindings catalogue: upstream defaults render grouped with
/// Default badges, conflicts are flagged, overrides replace a
/// command's defaults, reset restores them, unknown commands are
/// refused, and the effective endpoint merges defaults + overrides.
#[tokio::test]
async fn keybindings_catalogue_defaults_conflicts_reset_and_effective_endpoint() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    let page = text(get(&router, "/settings/keybindings").await?).await?;
    for needle in [
        "Command Palette: Toggle",
        "mod+k",
        "Sidebar: Toggle",
        "mod+b",
        "Navigation",
        "Composer",
        "Default",
        "data-record-shortcut",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }

    // Effective endpoint carries merged defaults up front.
    let bindings: Value = serde_json::from_str(&text(get(&router, "/api/v1/keybindings").await?).await?)?;
    let entries = bindings.as_array().expect("bindings array");
    assert!(entries.len() >= 90, "defaults+ jumps merged: {}", entries.len());
    let palette = entries
        .iter()
        .find(|entry| entry["command"] == "commandPalette.toggle")
        .expect("palette default");
    assert_eq!(palette["shortcut"]["key"], "k");
    assert_eq!(palette["shortcut"]["modKey"], true);

    // Unknown commands are refused with the error rendered on the page.
    let page = text(
        form(
            &router,
            "/settings/keybindings/add",
            "key=mod%2Bq&command=bogus.command".to_string(),
        )
        .await?,
    )
    .await?;
    assert!(page.contains("unknown keybinding command"), "{page}");

    // A conflicting unconditional mod+k for chat.new is flagged.
    let response = form(
        &router,
        "/settings/keybindings/add",
        "key=mod%2Bk&command=chat.new".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(get(&router, "/settings/keybindings").await?).await?;
    assert!(page.contains("Conflicts with"), "conflict flagged: {page}");

    // Overriding sidebar.toggle replaces its default everywhere.
    let response = form(
        &router,
        "/settings/keybindings/add",
        "key=mod%2Bshift%2Bk&command=sidebar.toggle".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let bindings: Value = serde_json::from_str(&text(get(&router, "/api/v1/keybindings").await?).await?)?;
    let sidebar: Vec<&Value> = bindings
        .as_array()
        .expect("bindings")
        .iter()
        .filter(|entry| entry["command"] == "sidebar.toggle")
        .collect();
    assert_eq!(sidebar.len(), 1, "override replaces defaults: {sidebar:?}");
    assert_eq!(sidebar[0]["shortcut"]["key"], "k");
    assert_eq!(sidebar[0]["shortcut"]["shiftKey"], true);

    // Reset restores the default chord.
    let response = form(
        &router,
        "/settings/keybindings/reset",
        "command=sidebar.toggle".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let bindings: Value = serde_json::from_str(&text(get(&router, "/api/v1/keybindings").await?).await?)?;
    let sidebar: Vec<&Value> = bindings
        .as_array()
        .expect("bindings")
        .iter()
        .filter(|entry| entry["command"] == "sidebar.toggle")
        .collect();
    assert_eq!(sidebar.len(), 1, "{sidebar:?}");
    assert_eq!(sidebar[0]["shortcut"]["key"], "b");
    Ok(())
}

/// Index landing (`_chat.index`): the draft starts in the most
/// recent project by thread activity, explicit `?project=` still
/// wins, and the completed-onboarding no-projects state renders
/// upstream's hero.
#[tokio::test]
async fn index_landing_starts_draft_in_most_recent_project_and_hero_without_projects() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let alpha_path = directory.path().join("alpha");
    let zeta_path = directory.path().join("zeta");
    std::fs::create_dir_all(&alpha_path)?;
    std::fs::create_dir_all(&zeta_path)?;
    let alpha = store.add_project(alpha_path.to_str().unwrap(), "Alpha")?;
    store.add_thread(
        alpha.id,
        &alpha.path,
        &workbench::store::ThreadSettings {
            title: "Alpha thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    // Ensure Zeta's thread activity lands in a later second.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let zeta = store.add_project(zeta_path.to_str().unwrap(), "Zeta")?;
    store.add_thread(
        zeta.id,
        &zeta.path,
        &workbench::store::ThreadSettings {
            title: "Zeta thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    let page = text(get(&router, "/").await?).await?;
    assert!(page.contains("<strong>Zeta</strong>"), "landing draft in most recent project: {page}");
    assert!(!page.contains("<strong>Alpha</strong>"), "{page}");

    let page = text(get(&router, &format!("/?project={}", alpha.id)).await?).await?;
    assert!(page.contains("<strong>Alpha</strong>"), "explicit project wins: {page}");

    // No-projects hero after onboarding completes.
    let empty_store = Store::open(Path::new(":memory:"))?;
    let empty_router = Server::new(empty_store, directory.path().join("wt2"), None, None)?.router();
    let response = empty_router
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, "workbench_onboarded=1")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(page.contains("What should we work on?"), "{page}");
    assert!(page.contains("Add a project, or start without one."), "{page}");
    assert!(page.contains("Start without a project"), "{page}");
    assert!(page.contains("action=\"/project\""), "{page}");
    Ok(())
}

/// Sidebar thread-row residuals: unread dot clears on visit, snooze
/// shelves until wake, manual drag order cookie, per-instance avatar
/// tints, and WS thread.snooze/unsnooze.
#[cfg(unix)]
#[tokio::test]
async fn sidebar_snooze_unread_drag_order_and_instance_avatars() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let make_thread = |title: &str| {
        store.add_thread(
            project.id,
            &project.path,
            &workbench::store::ThreadSettings {
                title: title.into(),
                provider: "codex".into(),
                model: None,
                writable: true,
            },
        )
    };
    let first = make_thread("First thread")?;
    let second = make_thread("Second thread")?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let http_router = serve_router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    async fn with_cookies(router: &axum::Router, path: &str, cookies: &str) -> Result<String> {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookies)
                    .body(Body::empty())?,
            )
            .await?;
        text(response).await
    }
    async fn post_form(
        router: &axum::Router,
        path: &str,
        body: &str,
    ) -> Result<StatusCode> {
        let response = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        Ok(response.status())
    }

    // Unread dot present before any visit; avatar tint class present.
    let page = text(get(&http_router, "/").await?).await?;
    assert!(page.contains("thread-unread"), "unread dot: {page}");
    assert!(page.contains("provider-avatar-instance-"), "instance tint: {page}");
    assert!(page.contains("data-thread-id=\""), "drag rows tagged: {page}");

    // Visiting the thread clears its dot.
    let _ = text(get(&http_router, &format!("/?thread={}", first.id)).await?).await?;
    let page = text(get(&http_router, "/").await?).await?;
    assert!(
        page.matches("thread-unread").count() == 1,
        "visited thread no longer unread (other thread still is): {page}"
    );

    // Manual drag order cookie ranks Second above First.
    let page = with_cookies(
        &http_router,
        "/",
        &format!("workbench_thread_order={},{}", second.id, first.id),
    )
    .await?;
    let first_at = page.find(&format!("data-thread-id=\"{}\"", first.id)).unwrap();
    let second_at = page.find(&format!("data-thread-id=\"{}\"", second.id)).unwrap();
    assert!(second_at < first_at, "cookie order wins: {page}");

    // Snooze via the row form (preset 0 = 1h default) shelves it.
    let status = post_form(&http_router, &format!("/thread/{}/snooze", first.id), "preset=0").await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let snoozed = store.thread(first.id)?.expect("thread");
    assert!(snoozed.snoozed_until.is_some_and(|until| until > 0), "{snoozed:?}");
    let page = text(get(&http_router, "/").await?).await?;
    assert!(page.contains("Snoozed"), "snoozed shelf: {page}");
    assert!(page.contains("Wake"), "wake control: {page}");
    let shelf_at = page.find("Snoozed").unwrap();
    let title_at = page.find("First thread").unwrap();
    assert!(title_at > shelf_at, "snoozed row lives in its shelf: {page}");

    // Wake returns it to the inbox.
    let status = post_form(&http_router, &format!("/thread/{}/unsnooze", first.id), "").await?;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(store.thread(first.id)?.expect("thread").snoozed_until.is_none());
    let page = text(get(&http_router, "/").await?).await?;
    assert!(!page.contains("Wake"), "woken: {page}");

    // WS thread.snooze / thread.unsnooze dispatch commands.
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("frame")
            .expect("stream item")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv(socket).await
    }
    let reply = send(
        &mut socket,
        1,
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.snooze",
            "commandId": "cmd-snooze-1",
            "threadId": first.id.to_string(),
            "snoozedUntil": "2027-01-01T00:00:00Z",
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let snoozed = store.thread(first.id)?.expect("thread");
    assert_eq!(snoozed.snoozed_until, Some(1_798_761_600_000), "{snoozed:?}");
    let reply = send(
        &mut socket,
        2,
        "orchestration.dispatchCommand",
        json!({
            "type": "thread.unsnooze",
            "commandId": "cmd-snooze-2",
            "threadId": first.id.to_string(),
            "reason": "user",
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(store.thread(first.id)?.expect("thread").snoozed_until.is_none());
    drop(socket);
    serve.abort();
    Ok(())
}

/// Settings → Diffs completion: layout/file-state/colors/proactive/
/// PR-links preferences persist as validated cookies and drive the
/// Git panel viewer and the thread page's proactive panel.
#[tokio::test]
async fn diffs_settings_viewer_preferences_and_proactive_panels() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let git = |args: &[&str]| -> Result<()> {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(directory.path())
            .status()?
            .success());
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["config", "user.email", "test@example.com"])?;
    git(&["config", "user.name", "Test"])?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(directory.path().join(name), "one\ntwo\nthree\n")?;
    }
    git(&["add", "."])?;
    git(&["commit", "-qm", "base"])?;
    // Three changed files (proactive Changes threshold met by count).
    std::fs::write(directory.path().join("a.txt"), "one\nTWO changed\nthree\n")?;
    std::fs::write(directory.path().join("b.txt"), "one\ntwo\nthree\nfour\n")?;
    std::fs::write(directory.path().join("c.txt"), "one\ntwo\nthree\nfour\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Diffs")?;
    let settings_for = |title: &str| workbench::store::ThreadSettings {
        title: title.into(),
        provider: "codex".into(),
        model: None,
        writable: true,
    };
    let linked_thread = store.add_thread(project.id, &project.path, &settings_for("Linked"))?;
    let plain_thread = store.add_thread(project.id, &project.path, &settings_for("Plain"))?;
    store.link_pull_request(linked_thread.id, "github.com", "example/repo", 42)?;
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    async fn with_cookies(router: &axum::Router, path: &str, cookies: &str) -> Result<String> {
        let response = router
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:7878")
                    .header(header::COOKIE, cookies)
                    .body(Body::empty())?,
            )
            .await?;
        text(response).await
    }

    // Settings page: upstream rows and defaults.
    let page = text(get(&router, "/settings/diffs").await?).await?;
    for needle in [
        "Diff layout",
        "Show diffs stacked or side by side. The toggle in the diff toolbar changes this too.",
        "value=\"stacked\" selected",
        "Hide whitespace changes",
        "Set whether the diff panel ignores whitespace-only edits by default.",
        "Default diff file state",
        "Start with files expanded or collapsed when opening diffs or a pull request's Code tab.",
        "value=\"collapsed\" selected",
        "Diff colors",
        "Choose colors for additions and deletions, including change counts.",
        "value=\"red-green\" selected",
        "Open pull requests and changes panels proactively",
        "Open linked pull requests first. Otherwise, open Changes for edits to at least 3 files or 50 lines.",
        "Open pull requests in Gravel",
        "Clicking a pull request link opens it in Gravel. Turn off to open pull request links like any other link, on your git host.",
        "name=\"pr_links_in_app\" value=\"1\" checked",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }

    // Invalid literals refuse; valid ones persist as cookies.
    for body in ["diff_layout=nope", "diff_file_state=nope", "diff_colors=nope"] {
        let response = form(&router, "/settings/diffs", body.to_string()).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
    }
    let response = form(&router, "/settings/diffs", "diff_layout=split".to_string()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .starts_with("workbench_diff_layout=split"),
        "{response:?}"
    );
    let response =
        form(&router, "/settings/diffs", "diff_file_state=expanded".to_string()).await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_diff_files_collapsed=0"),
        "{response:?}"
    );
    let response =
        form(&router, "/settings/diffs", "diff_colors=blue-orange".to_string()).await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_diff_colors=blue-orange"),
        "{response:?}"
    );
    let response = form(
        &router,
        "/settings/diffs",
        "proactive_panels_form=1&proactive_panels=1".to_string(),
    )
    .await?;
    assert!(
        response.headers()[header::SET_COOKIE]
            .to_str()?
            .contains("workbench_proactive_panels=1"),
        "{response:?}"
    );

    // Viewer defaults: stacked, files collapsed, red/green.
    let page = text(get(&router, &format!("/thread/{}/git", plain_thread.id)).await?).await?;
    assert!(page.contains("class=\"diff-file\">"), "collapsed by default: {page}");
    assert!(page.contains("class=\"diff-line diff-add\""), "{page}");
    assert!(!page.contains("diff-layout-split"), "{page}");

    // Viewer preferences: split pairing, expanded files, blue/orange.
    let page = with_cookies(
        &router,
        &format!("/thread/{}/git", plain_thread.id),
        "workbench_diff_layout=split; workbench_diff_files_collapsed=0; workbench_diff_colors=blue-orange",
    )
    .await?;
    assert!(page.contains("diff-layout-split"), "{page}");
    assert!(page.contains("diff-colors-blue-orange"), "{page}");
    assert!(page.contains("class=\"diff-file\" open"), "expanded: {page}");
    assert!(page.contains("class=\"diff-split\""), "{page}");
    assert!(page.contains("TWO changed"), "paired new line present: {page}");
    assert!(page.contains(">2</td>") || page.contains(">2<"), "line numbers: {page}");

    // Proactive panels: linked PR wins on that thread; Changes wins
    // on the unlinked thread over the 3-file threshold; off by default.
    let page = with_cookies(
        &router,
        &format!("/?thread={}", linked_thread.id),
        "workbench_proactive_panels=1",
    )
    .await?;
    assert!(page.contains("data-proactive-panel=\"pull-request\""), "{page}");
    assert!(page.contains("#42 example/repo"), "{page}");
    assert!(!page.contains("data-proactive-panel=\"changes\""), "{page}");

    let page = with_cookies(
        &router,
        &format!("/?thread={}", plain_thread.id),
        "workbench_proactive_panels=1",
    )
    .await?;
    assert!(page.contains("data-proactive-panel=\"changes\""), "{page}");
    assert!(page.contains("3 files"), "{page}");

    let page = text(get(&router, &format!("/?thread={}", linked_thread.id)).await?).await?;
    assert!(!page.contains("proactive-panel"), "off by default: {page}");
    Ok(())
}

#[tokio::test]
async fn browser_toolbar_offers_copying_the_remote_selection() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Browser")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Browser thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let page = text(
        get(&router, &format!("/thread/{}/preview?embed=true", thread.id)).await?,
    )
    .await?;
    assert!(page.contains("/workbench-browser.js"), "{page}");
    // The toolbar's Copy selection control is only emitted for a selected
    // tab (this page has none); the script that drives it is always served.

    let script = text(get(&router, "/workbench-browser.js").await?).await?;
    assert!(script.contains("clipboardRead"), "{script}");
    assert!(script.contains("navigator.clipboard"), "{script}");
    Ok(())
}

#[tokio::test]
async fn global_schedules_endpoint_lists_thread_and_project_context() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Scheduler")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Nightly".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let schedule = store.add_schedule(thread.id, "check the build", 60, Some(3600))?;
    let router = Server::new(store, directory.path().join("worktrees"), None, None)?.router();

    let response = get(&router, "/api/v1/schedules").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let rows: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(rows[0]["id"], schedule.id);
    assert_eq!(rows[0]["thread_id"], thread.id);
    assert_eq!(rows[0]["thread_title"], "Nightly");
    assert_eq!(rows[0]["project_id"], project.id);
    assert_eq!(rows[0]["project_name"], "Scheduler");
    Ok(())
}

#[tokio::test]
async fn archived_settings_delete_removes_the_thread_and_its_rows() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Archive")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Old thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.add_message(thread.id, "user", "hello")?;
    store.archive(thread.id, true)?;
    let router = Server::new(store.clone(), directory.path().join("worktrees"), None, None)?
        .router();

    let page = text(get(&router, "/settings/archived").await?).await?;
    assert!(page.contains(&format!("/thread/{}/delete", thread.id)), "{page}");
    assert!(page.contains("Delete"), "{page}");

    let response = form(
        &router,
        &format!("/thread/{}/delete", thread.id),
        String::new(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(store.thread(thread.id)?.is_none());
    let page = text(get(&router, "/settings/archived").await?).await?;
    assert!(!page.contains(&format!("/thread/{}/delete", thread.id)), "{page}");

    // A non-archived thread cannot be hard-deleted.
    let live = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Live".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let response = form(
        &router,
        &format!("/thread/{}/delete", live.id),
        String::new(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(store.thread(live.id)?.is_some());
    Ok(())
}

#[tokio::test]
async fn vcs_remove_worktree_over_websocket_removes_the_checkout() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "base"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    let worktree = directory.path().join("feature-tree");
    assert!(std::process::Command::new("git")
        .args([
            "worktree",
            "add",
            "-b",
            "feature",
            worktree.to_str().unwrap(),
        ])
        .current_dir(&repo)
        .status()?
        .success());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Worktree".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 1, "tag": "vcs.removeWorktree",
                "payload": { "cwd": repo, "path": worktree },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], Value::Null, "{reply}");
    assert!(!worktree.exists());
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn scheduler_persists_schedules_and_queue_across_store_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("scheduler.sqlite");
    let thread_id;
    {
        let store = Store::open(&path)?;
        let project = store.add_project(directory.path().to_str().unwrap(), "Scheduler")?;
        let thread = store.add_thread(
            project.id,
            &project.path,
            &workbench::store::ThreadSettings {
                title: "Nightly".into(),
                provider: "codex".into(),
                model: None,
                writable: true,
            },
        )?;
        thread_id = thread.id;
        store.add_schedule(thread.id, "check the build", 0, Some(3600))?;
    }

    // Reopen the database as a restarted server would.
    let store = Store::open(&path)?;
    let (changed, ready) = store.dispatch_schedules()?;
    assert!(changed.contains(&thread_id), "{changed:?}");
    assert!(ready.contains(&thread_id), "{ready:?}");
    let queued = store.snapshot(thread_id)?.expect("thread").queue;
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].prompt, "check the build");

    // The recurring schedule moved forward, so a second tick does not duplicate.
    let (changed, _) = store.dispatch_schedules()?;
    assert!(!changed.contains(&thread_id), "{changed:?}");
    let schedules = store.schedules(thread_id)?;
    assert_eq!(schedules.len(), 1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    assert!(schedules[0].next_at > now);
    Ok(())
}

#[tokio::test]
async fn websocket_tickets_survive_a_server_restart() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let token = "c".repeat(64);
    let store = Store::open(&directory.path().join("tickets.sqlite"))?;
    let first = Server::new(
        store.clone(),
        directory.path().join("wt"),
        None,
        Some(token.clone()),
    )?;
    let response = auth_request(
        &first.router(),
        Method::POST,
        "/api/auth/websocket-ticket",
        Some(&token),
        None,
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let ticket = minted["ticket"].as_str().expect("ticket").to_string();
    drop(first);

    // A fresh Server (as after a process restart) shares only the database.
    let second = Server::new(
        store,
        directory.path().join("wt"),
        None,
        Some(token),
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = second.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2&ticket={ticket}"
    ))
    .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "server.probe", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    drop(socket);

    // Still single-use after the restart.
    let reused = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/ws?orchestrationProtocol=2&ticket={ticket}"
    ))
    .await;
    assert!(reused.is_err(), "ticket must remain single-use");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn review_branch_commits_defaults_to_the_default_branch() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "init"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    assert!(std::process::Command::new("git")
        .args(["checkout", "-qb", "feature"])
        .current_dir(&repo)
        .status()?
        .success());
    std::fs::write(repo.join("b.txt"), "two\n")?;
    for args in [&["add", "b.txt"][..], &["commit", "-qm", "feature work"][..]] {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?;
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Review")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Feature".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    for (id, payload) in [
        (1, json!({ "cwd": repo })),
        (2, json!({ "cwd": repo, "baseRef": "main" })),
    ] {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "review.getBranchCommits", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        let frame = socket.next().await.expect("frame")?;
        let reply: Value = serde_json::from_str(&frame.into_text()?)?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        assert_eq!(
            reply["exit"]["value"]["commits"][0]["subject"], "feature work",
            "{reply}"
        );
    }
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn reclaim_database_space_keeps_data_after_restart() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let db = directory.path().join("reclaim.sqlite");
    let (thread_id, project_path) = {
        let store = Store::open(&db)?;
        let project = store.add_project(directory.path().to_str().unwrap(), "Reclaim")?;
        let thread = store.add_thread(
            project.id,
            &project.path,
            &workbench::store::ThreadSettings {
                title: "Keep me".into(),
                provider: "codex".into(),
                model: None,
                writable: true,
            },
        )?;
        store.add_message(thread.id, "user", "hello after vacuum")?;
        (thread.id, project.path)
    };

    let server = Server::new(
        Store::open(&db)?,
        directory.path().join("wt"),
        None,
        None,
    )?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "server.reclaimDatabaseSpace", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    serve.abort();

    // Reopen as a restarted server would; the row survives VACUUM.
    let store = Store::open(&db)?;
    let snapshot = store.snapshot(thread_id)?.expect("thread after restart");
    assert_eq!(snapshot.thread.title, "Keep me");
    assert_eq!(snapshot.thread.cwd, project_path);
    assert_eq!(snapshot.messages[0].text, "hello after vacuum");
    Ok(())
}

#[tokio::test]
async fn vcs_create_worktree_honors_the_requested_base() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "base"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    let base = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()?
            .stdout,
    )?
    .trim()
    .to_string();
    assert!(std::process::Command::new("git")
        .args(["tag", "base-tag", &base])
        .current_dir(&repo)
        .status()?
        .success());
    std::fs::write(repo.join("b.txt"), "two\n")?;
    for args in [&["add", "b.txt"][..], &["commit", "-qm", "later"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Worktree".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 1, "tag": "vcs.createWorktree",
                "payload": {
                    "cwd": repo, "refName": "from-base", "newRefName": "from-base",
                    "baseRefName": "base-tag", "path": null
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let worktree = reply["exit"]["value"]["worktree"]["path"]
        .as_str()
        .expect("worktree path");
    let head = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(worktree)
            .output()?
            .stdout,
    )?
    .trim()
    .to_string();
    assert_eq!(head, base);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn vcs_list_refs_refreshes_remotes_and_reports_root() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    let directory = tempfile::tempdir()?;
    let remote = directory.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    git(&remote, &["init", "--bare", "-q", "-b", "main"])?;
    let work = directory.path().join("work");
    git(directory.path(), &["clone", "-q", remote.to_str().unwrap(), "work"])?;
    git(&work, &["config", "user.email", "test@example.com"])?;
    git(&work, &["config", "user.name", "Test"])?;
    std::fs::write(work.join("a.txt"), "one\n")?;
    git(&work, &["add", "a.txt"])?;
    git(&work, &["commit", "-qm", "base"])?;
    git(&work, &["push", "-q", "origin", "main"])?;
    // A branch known only to the remote until refresh runs.
    let other = directory.path().join("other");
    git(directory.path(), &["clone", "-q", remote.to_str().unwrap(), "other"])?;
    git(&other, &["config", "user.email", "test@example.com"])?;
    git(&other, &["config", "user.name", "Test"])?;
    git(&other, &["checkout", "-qb", "remote-only"])?;
    std::fs::write(other.join("b.txt"), "two\n")?;
    git(&other, &["add", "b.txt"])?;
    git(&other, &["commit", "-qm", "remote branch"])?;
    git(&other, &["push", "-q", "origin", "remote-only"])?;
    let nested = work.join("nested");
    std::fs::create_dir_all(&nested)?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(work.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Refs".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    let request = |id: u64, cwd: &std::path::Path, refresh: bool| {
        let payload = json!({
            "cwd": cwd,
            "refKind": "all",
            "refresh": refresh,
            "limit": 500
        });
        let message = json!({
            "_tag": "Request", "id": id, "tag": "vcs.listRefs",
            "payload": payload, "headers": []
        });
        (message, id)
    };

    let (message, id) = request(1, &work, true);
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            message.to_string().into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(id) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["isAtRepositoryRoot"], json!(true));
    let refs = value["refs"].as_array().expect("refs");
    assert!(
        refs.iter().any(|entry| entry["name"] == "remote-only"
            && entry["isRemote"] == json!(true)),
        "refreshed refs: {refs:?}"
    );

    let (message, id) = request(2, &nested, false);
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            message.to_string().into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(id) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(
        reply["exit"]["value"]["isAtRepositoryRoot"],
        json!(false),
        "{reply}"
    );

    // Query, cursor and limit page through the same ref list.
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 3, "tag": "vcs.listRefs",
                "payload": {"cwd": work, "refKind": "all", "query": "REMOTE", "limit": 1},
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(3) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["totalCount"], json!(1), "{reply}");
    assert_eq!(reply["exit"]["value"]["refs"][0]["name"], "remote-only");
    assert_eq!(reply["exit"]["value"]["nextCursor"], Value::Null);

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 4, "tag": "vcs.listRefs",
                "payload": {"cwd": work, "refKind": "all", "cursor": 1, "limit": 1},
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(4) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["totalCount"], json!(3), "{reply}");
    assert_eq!(reply["exit"]["value"]["refs"].as_array().unwrap().len(), 1);
    assert_eq!(reply["exit"]["value"]["nextCursor"], json!(2), "{reply}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn vcs_switch_ref_refuses_dirty_conflicts_and_init_creates_a_repo() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<()> {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()?
            .success());
        Ok(())
    }

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        git(&repo, args)?;
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    git(&repo, &["add", "a.txt"])?;
    git(&repo, &["commit", "-qm", "base"])?;
    git(&repo, &["checkout", "-qb", "other"])?;
    std::fs::write(repo.join("a.txt"), "two\n")?;
    git(&repo, &["commit", "-qam", "other"])?;
    git(&repo, &["checkout", "-q", "main"])?;
    std::fs::write(repo.join("a.txt"), "dirty\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Switch".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    // A dirty file that differs between the branches blocks the checkout.
    let reply = call(
        &mut socket,
        1,
        "vcs.switchRef",
        json!({"cwd": repo, "refName": "other"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Once cleaned the same switch succeeds and reports the new branch.
    git(&repo, &["checkout", "--", "a.txt"])?;
    let reply = call(
        &mut socket,
        2,
        "vcs.switchRef",
        json!({"cwd": repo, "refName": "other"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["refName"], "other");

    let fresh = directory.path().join("fresh");
    let reply = call(
        &mut socket,
        3,
        "vcs.init",
        json!({"cwd": fresh, "kind": "git"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(fresh.join(".git").exists());
    let reply = call(
        &mut socket,
        4,
        "vcs.init",
        json!({"cwd": directory.path().join("jj"), "kind": "jj"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn vcs_pull_fast_forwards_and_reports_the_upstream() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        cwd: &std::path::Path,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({
                    "_tag": "Request", "id": id, "tag": "vcs.pull",
                    "payload": {"cwd": cwd}, "headers": []
                })
                .to_string()
                .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    let directory = tempfile::tempdir()?;
    let remote = directory.path().join("remote.git");
    std::fs::create_dir_all(&remote)?;
    git(&remote, &["init", "--bare", "-q", "-b", "main"])?;
    let work = directory.path().join("work");
    git(directory.path(), &["clone", "-q", remote.to_str().unwrap(), "work"])?;
    git(&work, &["config", "user.email", "test@example.com"])?;
    git(&work, &["config", "user.name", "Test"])?;
    std::fs::write(work.join("a.txt"), "one\n")?;
    git(&work, &["add", "a.txt"])?;
    git(&work, &["commit", "-qm", "base"])?;
    git(&work, &["push", "-q", "-u", "origin", "main"])?;
    let other = directory.path().join("other");
    git(directory.path(), &["clone", "-q", remote.to_str().unwrap(), "other"])?;
    git(&other, &["config", "user.email", "test@example.com"])?;
    git(&other, &["config", "user.name", "Test"])?;
    std::fs::write(other.join("b.txt"), "two\n")?;
    git(&other, &["add", "b.txt"])?;
    git(&other, &["commit", "-qm", "remote advance"])?;
    git(&other, &["push", "-q", "origin", "main"])?;
    let remote_head = git(&other, &["rev-parse", "HEAD"])?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(work.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Pull".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(&mut socket, 1, &work).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["status"], "pulled");
    assert_eq!(reply["exit"]["value"]["refName"], "main");
    assert_eq!(reply["exit"]["value"]["upstreamRef"], "origin/main");
    assert_eq!(git(&work, &["rev-parse", "HEAD"])?, remote_head);

    let reply = call(&mut socket, 2, &work).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["status"], "skipped_up_to_date");

    git(&work, &["checkout", "-q", "--detach"])?;
    let reply = call(&mut socket, 3, &work).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    let bare_local = directory.path().join("no-upstream");
    git(directory.path(), &["init", "-q", "-b", "main", "no-upstream"])?;
    git(&bare_local, &["config", "user.email", "test@example.com"])?;
    git(&bare_local, &["config", "user.name", "Test"])?;
    std::fs::write(bare_local.join("c.txt"), "three\n")?;
    git(&bare_local, &["add", "c.txt"])?;
    git(&bare_local, &["commit", "-qm", "local only"])?;
    let reply = call(&mut socket, 4, &bare_local).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn linked_thread_route_redirects_to_the_local_thread() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Linked")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Linked".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let router = server.router();

    let response = get(&router, &format!("/linked/host/env/{}", thread.id)).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response.headers()[header::LOCATION],
        format!("/?thread={}", thread.id)
    );
    let response = get(&router, "/linked/host/env/999999").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = get(&router, "/linked/host/env/not-a-thread").await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn review_diff_preview_serves_both_sources_files_and_commit_diffs() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "review.getDiffPreview", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()?;
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?.trim().to_string())
    }

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        git(&repo, args)?;
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    std::fs::write(repo.join("gone.txt"), "bye\n")?;
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 3])?;
    git(&repo, &["add", "."])?;
    git(&repo, &["commit", "-qm", "base"])?;
    let main_sha = git(&repo, &["rev-parse", "HEAD"])?;
    git(&repo, &["checkout", "-qb", "feature"])?;
    std::fs::write(repo.join("a.txt"), "one\ntwo\n")?;
    std::fs::write(repo.join("b.txt"), "brand new\n")?;
    std::fs::remove_file(repo.join("gone.txt"))?;
    git(&repo, &["add", "-A"])?;
    git(&repo, &["commit", "-qm", "feature work"])?;
    let feature_sha = git(&repo, &["rev-parse", "HEAD"])?;
    // Leave a tracked edit in the working tree too.
    std::fs::write(repo.join("b.txt"), "brand new\ndirty\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Review".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        json!({"cwd": repo, "baseRef": "main", "includeFileFingerprints": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let sources = reply["exit"]["value"]["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "{sources:?}");
    let working = &sources[0];
    assert_eq!(working["kind"], "working-tree");
    assert!(working["diff"].as_str().unwrap().contains("+dirty"));
    let working_files = working["files"].as_array().unwrap();
    assert!(working_files.iter().any(|file| {
        file["path"] == "b.txt"
            && file["additions"] == json!(1)
            && file["deletions"] == json!(0)
            && file["fingerprint"].as_str().is_some_and(|fp| !fp.is_empty())
    }), "{working_files:?}");
    let branch = &sources[1];
    assert_eq!(branch["kind"], "branch-range");
    assert_eq!(branch["baseRef"], "main");
    assert_eq!(branch["headRef"], "feature");
    let branch_files = branch["files"].as_array().unwrap();
    assert!(branch_files.iter().any(|file| file["path"] == "a.txt"
        && file["additions"] == json!(1)));
    assert!(branch_files.iter().any(|file| file["path"] == "gone.txt"
        && file["deletions"] == json!(1)));
    assert!(branch_files.iter().any(|file| file["path"] == "b.txt"
        && file["additions"] == json!(1)));

    // metadataOnly skips the patch but still lists the changed files.
    let reply = call(
        &mut socket,
        2,
        json!({"cwd": repo, "baseRef": "main", "metadataOnly": true, "sourceKind": "branch-range"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let sources = reply["exit"]["value"]["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1, "{sources:?}");
    assert_eq!(sources[0]["diff"], "");
    assert_eq!(sources[0]["patchesDeferred"], true);
    assert_eq!(sources[0]["files"].as_array().unwrap().len(), 3);

    // A single-file preview narrows both the patch and the files list.
    let reply = call(
        &mut socket,
        3,
        json!({"cwd": repo, "sourceKind": "working-tree", "file": {"path": "b.txt"}}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let sources = reply["exit"]["value"]["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1, "{sources:?}");
    let diff = sources[0]["diff"].as_str().unwrap();
    assert!(diff.contains("b.txt") && !diff.contains("a.txt"), "{diff}");
    assert_eq!(sources[0]["files"].as_array().unwrap().len(), 1);

    // Commit previews diff the selected commit against its parent.
    let reply = call(&mut socket, 4, json!({"cwd": repo, "commitSha": feature_sha})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let source = &reply["exit"]["value"]["sources"][0];
    assert_eq!(source["kind"], "commit");
    assert_eq!(source["headRef"], feature_sha);
    assert_eq!(source["baseRef"], main_sha);
    assert_eq!(source["commitSubject"], "feature work");
    assert!(source["title"].as_str().unwrap().starts_with("Commit "));
    assert!(source["diff"].as_str().unwrap().contains("+brand new"));
    assert!(source["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|file| file["path"] == "gone.txt" && file["deletions"] == json!(1)));

    // File contents follow changeType and the source's refs.
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 5, "tag": "review.getDiffFileContents",
                "payload": {
                    "cwd": repo, "sourceKind": "branch-range", "changeType": "change",
                    "baseRef": "main", "headRef": null, "oldPath": "a.txt", "newPath": "a.txt"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(5) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["oldContents"], "one\n");
    assert_eq!(reply["exit"]["value"]["newContents"], "one\ntwo\n");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 6, "tag": "review.getDiffFileContents",
                "payload": {
                    "cwd": repo, "sourceKind": "working-tree", "changeType": "new",
                    "baseRef": null, "headRef": null, "oldPath": "b.txt", "newPath": "b.txt"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(6) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["oldContents"], "");
    assert_eq!(reply["exit"]["value"]["newContents"], "brand new\ndirty\n");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 7, "tag": "review.getDiffFileContents",
                "payload": {
                    "cwd": repo, "sourceKind": "branch-range", "changeType": "deleted",
                    "baseRef": "main", "headRef": null, "oldPath": "gone.txt", "newPath": "gone.txt"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(7) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["oldContents"], "bye\n");
    assert_eq!(reply["exit"]["value"]["newContents"], "");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 8, "tag": "review.getDiffFileContents",
                "payload": {
                    "cwd": repo, "sourceKind": "commit", "changeType": "change",
                    "baseRef": main_sha, "headRef": feature_sha,
                    "oldPath": "a.txt", "newPath": "a.txt"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(8) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["oldContents"], "one\n");
    assert_eq!(reply["exit"]["value"]["newContents"], "one\ntwo\n");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 9, "tag": "review.getDiffFileContents",
                "payload": {
                    "cwd": repo, "sourceKind": "working-tree", "changeType": "change",
                    "baseRef": null, "headRef": null, "oldPath": "bin.dat", "newPath": "bin.dat"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(9) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_read_file_truncates_and_marks_outside_symlinks_read_only() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "projects.readFile", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("workspace");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("small.txt"), "hello\n")?;
    std::fs::write(root.join("large.txt"), "a".repeat(1_500_000))?;
    std::fs::write(root.join("binary.dat"), [0u8, 1, 2, 3])?;
    let outside = directory.path().join("outside.txt");
    std::fs::write(&outside, "outside secret\n")?;
    let link = root.join("link.txt");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&outside, &link)?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(root.to_str().unwrap(), "Workspace")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Read".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(&mut socket, 1, json!({"cwd": root, "relativePath": "small.txt"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["contents"], "hello\n");
    assert_eq!(reply["exit"]["value"]["byteLength"], json!(6));
    assert_eq!(reply["exit"]["value"]["truncated"], false);
    assert_eq!(reply["exit"]["value"]["readOnly"], false);

    let reply = call(&mut socket, 2, json!({"cwd": root, "relativePath": "large.txt"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["truncated"], true);
    assert_eq!(reply["exit"]["value"]["byteLength"], json!(1_500_000));
    assert_eq!(
        reply["exit"]["value"]["contents"].as_str().unwrap().len(),
        1_048_576
    );

    let reply = call(&mut socket, 3, json!({"cwd": root, "relativePath": "link.txt"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["contents"], "outside secret\n");
    assert_eq!(reply["exit"]["value"]["readOnly"], true);

    let reply = call(&mut socket, 4, json!({"cwd": root, "relativePath": "binary.dat"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    let reply = call(
        &mut socket,
        5,
        json!({"cwd": root, "relativePath": "missing.txt", "allowMissing": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["exists"], false);
    assert_eq!(reply["exit"]["value"]["contents"], "");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_list_ignored_files_skips_wholly_ignored_folders() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(repo.join("node_modules"))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join(".gitignore"), "*.log\nnode_modules/\n")?;
    std::fs::write(repo.join("ignored.log"), "0123456789\n")?;
    std::fs::write(repo.join("node_modules/pkg.js"), "module\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Repo")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Ignored".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 1, "tag": "projects.listIgnoredFiles",
                "payload": {"cwd": repo}, "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let files = reply["exit"]["value"]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0]["path"], "ignored.log");
    assert_eq!(files[0]["byteLength"], json!(11));
    assert_eq!(reply["exit"]["value"]["truncated"], false);

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 2, "tag": "projects.listIgnoredFiles",
                "payload": {"cwd": repo, "query": "LOG"}, "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["value"]["files"].as_array().unwrap().len(), 1);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_write_file_creates_parents_and_keeps_a_bom() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "projects.writeFile", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("workspace");
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("bom.txt"), b"\xef\xbb\xbfhello\n")?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(root.to_str().unwrap(), "Workspace")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Write".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        json!({"cwd": root, "relativePath": "nested/deep/new.txt", "contents": "hi\n"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(
        std::fs::read_to_string(root.join("nested/deep/new.txt"))?,
        "hi\n"
    );

    let reply = call(
        &mut socket,
        2,
        json!({"cwd": root, "relativePath": "bom.txt", "contents": "changed\n"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let bytes = std::fs::read(root.join("bom.txt"))?;
    assert!(bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "{bytes:?}");
    assert_eq!(&bytes[3..], b"changed\n");

    let reply = call(
        &mut socket,
        3,
        json!({"cwd": root, "relativePath": "../escape.txt", "contents": "no\n"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(!directory.path().join("escape.txt").exists());
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_mutate_force_delete_cascades_threads() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "projects.mutate", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Cascade")?;
    let first = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "One".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let second = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Two".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        json!({"type": "project.delete", "commandId": "c1", "projectId": project.id.to_string()}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    let reply = call(
        &mut socket,
        2,
        json!({"type": "project.delete", "commandId": "c2", "projectId": project.id.to_string(), "force": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["id"], project.id.to_string());
    assert!(store.thread(first.id)?.is_none());
    assert!(store.thread(second.id)?.is_none());
    assert!(store.projects()?.is_empty());
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_list_entries_labels_ignored_paths_and_truncates() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("workspace");
    std::fs::create_dir_all(root.join("node_modules"))?;
    std::fs::create_dir_all(root.join("many"))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .status()?
            .success());
    }
    std::fs::write(root.join(".gitignore"), "*.log\nnode_modules/\n")?;
    std::fs::write(root.join("ignored.log"), "log\n")?;
    std::fs::write(root.join("normal.txt"), "ok\n")?;
    for index in 0..10_001 {
        std::fs::File::create(root.join(format!("many/f{index:05}.txt")))?;
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(root.to_str().unwrap(), "Entries")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Entries".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let mut payload = json!({"cwd": root});
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "projects.listEntries", "payload": payload, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(1) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["truncated"], false);
    let entries = reply["exit"]["value"]["entries"].as_array().unwrap();
    let ignored: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry["ignored"] == json!(true))
        .collect();
    assert_eq!(ignored.len(), 2, "{ignored:?}");
    assert!(ignored.iter().any(|entry| entry["path"] == "ignored.log"));
    assert!(ignored.iter().any(|entry| entry["path"] == "node_modules"));
    assert!(entries
        .iter()
        .any(|entry| entry["path"] == "normal.txt" && entry.get("ignored").is_none()));

    payload["directoryPath"] = json!("many");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 2, "tag": "projects.listEntries", "payload": payload, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(2) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["truncated"], true);
    assert_eq!(
        reply["exit"]["value"]["entries"].as_array().unwrap().len(),
        10_000
    );
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn scheduled_task_metadata_tracks_title_creation_and_runs() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Schedules")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Schedule host".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let schedule = store.add_schedule_titled(
        thread.id,
        "Named task",
        "first line\nsecond line",
        0,
        Some(3600),
    )?;
    assert_eq!(schedule.title, "Named task");
    assert!(schedule.created_at > 0);
    let (changed, _) = store.dispatch_schedules()?;
    assert!(changed.contains(&thread.id));
    let after_run = store
        .schedules(thread.id)?
        .into_iter()
        .find(|entry| entry.id == schedule.id)
        .expect("schedule");
    assert_eq!(after_run.run_count, 1);
    assert!(after_run.last_run_at.is_some());
    assert_eq!(after_run.title, "Named task");

    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "scheduledTasks.subscribe", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let chunk: Value = serde_json::from_str(&frame.into_text()?)?;
    let task = chunk["values"][0]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == json!(schedule.id.to_string()))
        .expect("task");
    assert_eq!(task["title"], "Named task");
    assert_eq!(task["runCount"], 1);
    assert!(task["lastRunAt"].as_str().is_some());
    assert_eq!(task["lastRunStatus"], "succeeded");
    assert!(task["createdAt"]
        .as_str()
        .is_some_and(|value| !value.starts_with("1970")));

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 2, "tag": "scheduledTasks.upsert",
                "payload": {
                    "id": schedule.id.to_string(), "title": "Renamed task",
                    "prompt": "first line\nsecond line", "enabled": true,
                    "schedule": {"type": "interval", "everyMs": 3600000},
                    "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
                    "workspaceStrategy": {"type": "root"},
                    "modelSelection": {"instanceId": "codex", "model": "gpt-5-codex"},
                    "runtimeMode": "full-access", "interactionMode": "default"
                },
                "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let mut reply = Value::Null;
    while reply["requestId"] != json!(2) {
        let frame = socket.next().await.expect("frame")?;
        reply = serde_json::from_str(&frame.into_text()?)?;
    }
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["task"]["title"], "Renamed task");
    assert_eq!(reply["exit"]["value"]["task"]["runCount"], 1);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn scheduled_task_fixed_time_upsert_computes_next_run() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    fn civil_from_days(days: i64) -> (i64, u32, u32) {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Schedules")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Schedule host".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }

    // A time two hours from now today (rolling to tomorrow past 22:00).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let target = (now + 7200) % 86_400;
    let tod = format!("{:02}:{:02}", target / 3600, (target % 3600) / 60);
    let mut expected = now - (now % 86_400) + target;
    if expected <= now {
        expected += 86_400;
    }
    let (ey, em, ed) = civil_from_days(expected.div_euclid(86_400));
    let expected_iso = format!("{ey:04}-{em:02}-{ed:02}T{tod}:00Z");

    let reply = request(
        &mut socket,
        1,
        "scheduledTasks.upsert",
        json!({
            "title": "Daily ping", "prompt": "ping", "enabled": true,
            "schedule": { "type": "fixed_time", "timeOfDay": tod },
            "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
            "workspaceStrategy": { "type": "root" },
            "modelSelection": { "instanceId": "codex", "model": "gpt-5-codex" },
            "runtimeMode": "full-access", "interactionMode": "default"
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let task = &reply["exit"]["value"]["task"];
    assert_eq!(task["schedule"]["type"], "fixed_time", "{task}");
    assert_eq!(task["schedule"]["timeOfDay"], tod);
    assert!(task["schedule"].get("weekdays").is_none(), "{task}");
    assert_eq!(task["nextRunAt"], expected_iso, "{task}");

    // Weekdays round-trip sorted/deduped and narrow the next run.
    let task_id = task["id"].as_str().unwrap().to_string();
    let reply = request(
        &mut socket,
        2,
        "scheduledTasks.upsert",
        json!({
            "id": task_id, "title": "Daily ping", "prompt": "ping", "enabled": true,
            "schedule": { "type": "fixed_time", "timeOfDay": tod, "weekdays": [5, 1, 5] },
            "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
            "workspaceStrategy": { "type": "root" },
            "modelSelection": { "instanceId": "codex", "model": "gpt-5-codex" },
            "runtimeMode": "full-access", "interactionMode": "default"
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let task = &reply["exit"]["value"]["task"];
    assert_eq!(task["schedule"]["weekdays"], json!([1, 5]), "{task}");
    // nextRunAt weekday is Monday(1) or Friday(5): derive from its date.
    let next = task["nextRunAt"].as_str().unwrap().to_string();
    let (y, mo, d) = (
        next[0..4].parse::<i64>().unwrap(),
        next[5..7].parse::<i64>().unwrap(),
        next[8..10].parse::<i64>().unwrap(),
    );
    // days-from-civil
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let weekday = (days + 4).rem_euclid(7);
    assert!([1, 5].contains(&weekday), "nextRunAt {next} weekday {weekday}");

    // Invalid time/weekdays are defects.
    for (id, schedule) in [
        (3, json!({ "type": "fixed_time", "timeOfDay": "25:00" })),
        (4, json!({ "type": "fixed_time", "timeOfDay": tod, "weekdays": [7] })),
    ] {
        let reply = request(
            &mut socket,
            id,
            "scheduledTasks.upsert",
            json!({
                "title": "Bogus", "prompt": "ping", "enabled": true,
                "schedule": schedule,
                "projectId": project.id.to_string(), "threadId": thread.id.to_string(),
                "workspaceStrategy": { "type": "root" },
                "modelSelection": { "instanceId": "codex", "model": "gpt-5-codex" },
                "runtimeMode": "full-access", "interactionMode": "default"
            }),
        )
        .await?;
        assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    }

    drop(socket);
    serve.abort();
    Ok(())
}

/// `server.updateSettings` sparse wire reply: matching defaults
/// digest yields the SparseServerSettings envelope with defaults
/// stripped; mismatched/missing digest falls back to full settings.
#[tokio::test]
async fn update_settings_sparse_reply_gated_by_defaults_digest() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    fn canonicalize(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(number) => {
                if let Some(i) = number.as_i64() {
                    out.push_str(&i.to_string());
                } else if let Some(u) = number.as_u64() {
                    out.push_str(&u.to_string());
                } else if let Some(f) = number.as_f64()
                    && f.fract() == 0.0
                    && f.abs() < 9_007_199_254_740_992.0
                {
                    out.push_str(&format!("{}", f as i64));
                } else {
                    out.push_str(&number.to_string());
                }
            }
            Value::String(text) => {
                out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into()));
            }
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    canonicalize(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (index, key) in keys.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                    out.push(':');
                    canonicalize(&map[*key], out);
                }
                out.push('}');
            }
        }
    }
    fn canonical_digest(value: &Value) -> String {
        let mut canonical = String::new();
        canonicalize(value, &mut canonical);
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for unit in canonical.encode_utf16() {
            hash ^= u64::from(unit as u8);
            hash = hash.wrapping_mul(0x100_0000_01b3);
            hash ^= u64::from((unit >> 8) as u8);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        format!("{hash:016x}")
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }

    // Fresh-store defaults; digest over the canonical input shape.
    let reply = request(&mut socket, 1, "server.getSettings", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let defaults = reply["exit"]["value"].clone();
    let mut nested: Vec<Value> = [
        "storageCleanup",
        "agentFeedback",
        "cloudSpeechCredentials",
        "observability",
        "sourceControlWritingStyle",
    ]
    .iter()
    .map(|key| json!(*key))
    .collect();
    nested.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    let digest = canonical_digest(&json!({
        "defaults": defaults,
        "nested": nested,
        "legacy": [
            "projectAgentBrowserAccessOverrides",
            "projectAutoPullOverrides",
            "projectScriptOverrides",
        ],
    }));

    let reply = request(
        &mut socket,
        2,
        "server.updateSettings",
        json!({
            "patch": { "defaultAutoPull": true },
            "sparseResult": true,
            "settingsDefaultsDigest": digest,
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["_tag"], "SparseServerSettings", "{value}");
    assert_eq!(value["settings"]["defaultAutoPull"], true, "{value}");
    assert!(
        value["settings"].get("language").is_none(),
        "default-equal fields stripped: {value}"
    );

    // Mismatched digest falls back to the full settings reply.
    let reply = request(
        &mut socket,
        3,
        "server.updateSettings",
        json!({
            "patch": { "defaultAutoPull": true },
            "sparseResult": true,
            "settingsDefaultsDigest": "ffffffffffffffff",
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert!(value.get("_tag").is_none(), "{value}");
    assert_eq!(value["defaultAutoPull"], true);
    assert!(value.get("language").is_some(), "{value}");

    drop(socket);
    serve.abort();
    Ok(())
}

/// `server.discoverSourceControl` probing over a real websocket:
/// fixture `gh` (version + auth status) and loopback REST user
/// endpoints for GitLab/Forgejo/Bitbucket/Azure token probes.
#[cfg(unix)]
#[tokio::test]
async fn discover_source_control_probes_versions_and_auth() -> Result<()> {
    use axum::response::IntoResponse as _;
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    struct EnvGuard {
        _lock: EnvLockGuard,
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }
    impl EnvGuard {
        fn set(vars: &[(&'static str, String)]) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = vars
                .iter()
                .map(|(name, _)| (*name, std::env::var_os(name)))
                .collect();
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe {
                for (name, value) in vars {
                    std::env::set_var(name, value);
                }
            }
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then printf 'gh version 2.62.0 (2024-01-01)\n'; exit 0; fi
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  printf 'github.com\n  ✓ Logged in to github.com account octocat (keyring)\n' >&2
  exit 0
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let probe_router = axum::Router::new()
        .route(
            "/api/v4/user",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                if headers.get("PRIVATE-TOKEN").and_then(|v| v.to_str().ok()) == Some("glpat-test") {
                    axum::Json(json!({ "username": "gitlabuser" })).into_response()
                } else {
                    (axum::http::StatusCode::UNAUTHORIZED, axum::Json(json!({})))
                        .into_response()
                }
            }),
        )
        .route(
            "/api/v1/user",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                if headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("token fj-test") {
                    axum::Json(json!({ "login": "forgeuser" })).into_response()
                } else {
                    (axum::http::StatusCode::UNAUTHORIZED, axum::Json(json!({})))
                        .into_response()
                }
            }),
        )
        .route(
            "/2.0/user",
            axum::routing::get(|headers: axum::http::HeaderMap| async move {
                let _ = headers;
                axum::Json(json!({ "nickname": "bbuser", "display_name": "BB User" }))
            }),
        )
        .route(
            "/_apis/profile/profiles/me",
            axum::routing::get(|| async { axum::Json(json!({ "displayName": "Azure User" })) }),
        );
    let probe_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let probe_port = probe_listener.local_addr()?.port();
    let probe_serve = tokio::spawn(async move {
        let _ = axum::serve(probe_listener, probe_router).await;
    });
    let base = format!("http://127.0.0.1:{probe_port}");
    let _env_guard = EnvGuard::set(&[
        ("WORKBENCH_GITLAB_TOKEN", "glpat-test".to_string()),
        (
            "WORKBENCH_GITLAB_API_BASE_URL",
            format!("{base}/api/v4"),
        ),
        ("WORKBENCH_FORGEJO_TOKEN", "fj-test".to_string()),
        (
            "WORKBENCH_FORGEJO_API_BASE_URL",
            format!("{base}/api/v1"),
        ),
        ("WORKBENCH_BITBUCKET_EMAIL", "dev@example.com".to_string()),
        ("WORKBENCH_BITBUCKET_API_TOKEN", "bb-token".to_string()),
        (
            "WORKBENCH_BITBUCKET_API_BASE_URL",
            format!("{base}/2.0"),
        ),
        ("AZURE_DEVOPS_PAT", "az-pat".to_string()),
        ("WORKBENCH_AZURE_DEVOPS_BASE_URL", base.clone()),
    ]);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "server.discoverSourceControl", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    let provider = |kind: &str| {
        value["sourceControlProviders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["kind"] == kind)
            .unwrap_or_else(|| panic!("provider {kind} missing: {value}"))
            .clone()
    };
    let github = provider("github");
    assert_eq!(github["auth"]["status"], "authenticated", "{github}");
    assert_eq!(github["auth"]["account"], "octocat");
    assert!(github["version"].as_str().unwrap().contains("2.62.0"), "{github}");
    assert_eq!(provider("gitlab")["auth"]["account"], "gitlabuser");
    assert_eq!(provider("gitlab")["auth"]["status"], "authenticated");
    assert_eq!(provider("forgejo")["auth"]["account"], "forgeuser");
    assert_eq!(provider("bitbucket")["auth"]["account"], "bbuser");
    assert_eq!(provider("azure-devops")["auth"]["account"], "Azure User");
    assert_eq!(provider("gitcafe")["kind"], "gitcafe");
    let systems = value["versionControlSystems"].as_array().unwrap();
    let jj = systems
        .iter()
        .find(|item| item["kind"] == "jj")
        .expect("jj discovery item");
    assert_eq!(jj["implemented"], false);
    let git = systems
        .iter()
        .find(|item| item["kind"] == "git")
        .expect("git discovery item");
    assert!(git["version"].as_str().is_some_and(|v| v.contains("git version")), "{git}");

    drop(socket);
    serve.abort();
    probe_serve.abort();
    Ok(())
}

/// `tools.agentMcpServers` discovery over a real websocket: Claude +
/// Codex config fixtures merge into one server with both sources,
/// written secrets blanked, references preserved, sse unsupported.
#[cfg(unix)]
#[tokio::test]
async fn tools_agent_mcp_servers_discovers_and_merges_agent_configs() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    struct HomeGuard {
        _lock: EnvLockGuard,
        previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
    }
    impl HomeGuard {
        fn set(vars: &[(&'static str, &str)]) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = vars
                .iter()
                .map(|(name, _)| (*name, std::env::var_os(name)))
                .collect();
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe {
                for (name, value) in vars {
                    std::env::set_var(name, value);
                }
            }
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for HomeGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                for (name, value) in &self.previous {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let home = directory.path().join("home");
    let claude_dir = home.join("claude-config");
    let codex_home = home.join("codex-home");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&claude_dir)?;
    std::fs::create_dir_all(&codex_home)?;
    std::fs::write(
        claude_dir.join(".claude.json"),
        r#"{
          "mcpServers": {
            "shared-tool": { "command": "run-tool", "args": ["--x"], "env": { "TOKEN": "secret", "REF": "${MY_TOKEN}" } },
            "sse-one": { "type": "sse", "url": "https://example.com/sse" }
          },
          "projects": { "/work/proj": { "mcpServers": { "proj-tool": { "command": "ptool", "enabled": false } } } }
        }"#,
    )?;
    std::fs::write(
        codex_home.join("config.toml"),
        r#"[mcp_servers.shared-tool]
command = "run-tool"
args = ["--x"]
env = { TOKEN = "secret", REF = "${MY_TOKEN}" }
"#,
    )?;
    let _home_guard = HomeGuard::set(&[
        ("HOME", home.to_str().unwrap()),
        ("CLAUDE_CONFIG_DIR", claude_dir.to_str().unwrap()),
        ("CODEX_HOME", codex_home.to_str().unwrap()),
    ]);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "tools.agentMcpServers", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let servers = reply["exit"]["value"]["servers"].as_array().expect("servers");
    assert_eq!(servers.len(), 3, "{servers:?}");

    let shared = servers
        .iter()
        .find(|server| server["name"] == "shared-tool")
        .expect("shared server");
    let sources = shared["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "{shared}");
    assert_eq!(sources[0]["agent"], "Claude");
    assert_eq!(sources[0]["driver"], "claudeAgent");
    assert!(sources[0]["file"].as_str().unwrap().starts_with("~/"), "{sources:?}");
    assert_eq!(sources[1]["agent"], "Codex");
    assert_eq!(sources[1]["driver"], "codex");
    assert_eq!(shared["valuesToEnter"], json!(["TOKEN"]));
    let env = shared["transport"]["env"].as_array().unwrap();
    let by_name = |name: &str| {
        env.iter()
            .find(|entry| entry["name"] == name)
            .expect("env entry")
            .clone()
    };
    assert_eq!(by_name("TOKEN")["value"], "");
    assert_eq!(by_name("TOKEN")["sensitive"], true);
    assert_eq!(by_name("REF")["value"], "${MY_TOKEN}");

    let sse = servers
        .iter()
        .find(|server| server["name"] == "sse-one")
        .expect("sse server");
    assert_eq!(sse["unsupported"], "sse");
    assert!(sse.get("transport").is_none(), "{sse}");

    let proj = servers
        .iter()
        .find(|server| server["name"] == "proj-tool")
        .expect("project server");
    assert_eq!(proj["sources"][0]["project"], "/work/proj");
    assert_eq!(proj["sources"][0]["disabled"], true);

    drop(socket);
    serve.abort();
    Ok(())
}

/// `subscribePreviewEvents` + `preview.reportStatus` over a real
/// websocket on a desktop-runtime registry tab: opened → navigated
/// (reported) → resized → failed (reported) → closed, with revision
/// and epoch on every event.
#[tokio::test]
async fn preview_events_and_report_status_stream_desktop_tab_lifecycle() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Preview")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Preview".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_frame(socket: &mut ClientSocket) -> Result<Value> {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&frame.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let reply = recv_frame(socket).await?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }
    async fn next_event(socket: &mut ClientSocket) -> Result<Value> {
        loop {
            let frame = recv_frame(socket).await?;
            if frame["_tag"] == "Chunk" && frame["requestId"] == json!(50) {
                return Ok(frame["values"][0].clone());
            }
        }
    }

    // Subscribe first so the opened event is captured.
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 50, "tag": "subscribePreviewEvents", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;

    let reply = request(
        &mut socket,
        1,
        "preview.open",
        json!({
            "threadId": thread.id.to_string(),
            "runtime": "desktop",
            "url": "https://example.com/",
            "viewport": { "_tag": "fill" }
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let tab_id = reply["exit"]["value"]["tabId"].as_str().unwrap().to_string();
    assert_eq!(reply["exit"]["value"]["runtime"], "desktop");
    assert_eq!(reply["exit"]["value"]["headless"], false);

    let opened = next_event(&mut socket).await?;
    assert_eq!(opened["type"], "opened", "{opened}");
    assert_eq!(opened["tabId"], tab_id);
    assert_eq!(opened["threadId"], thread.id.to_string());
    assert!(opened["revision"].as_i64().unwrap() > 0, "{opened}");
    assert!(opened["serverEpoch"].as_str().is_some_and(|epoch| !epoch.is_empty()));
    let epoch = opened["serverEpoch"].clone();

    // Desktop host reports navigation success.
    let reply = request(
        &mut socket,
        2,
        "preview.reportStatus",
        json!({
            "threadId": thread.id.to_string(), "tabId": tab_id,
            "navStatus": { "_tag": "Success", "url": "https://example.com/", "title": "Example" },
            "canGoBack": false, "canGoForward": true
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let navigated = next_event(&mut socket).await?;
    assert_eq!(navigated["type"], "navigated", "{navigated}");
    assert_eq!(navigated["snapshot"]["navStatus"]["_tag"], "Success");
    assert_eq!(navigated["snapshot"]["canGoForward"], true);
    assert!(navigated["revision"].as_i64().unwrap() > opened["revision"].as_i64().unwrap());

    // Resize emits resized with the new viewport.
    let reply = request(
        &mut socket,
        3,
        "preview.resize",
        json!({
            "threadId": thread.id.to_string(), "tabId": tab_id,
            "viewport": { "_tag": "freeform", "width": 390, "height": 844 }
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let resized = next_event(&mut socket).await?;
    assert_eq!(resized["type"], "resized", "{resized}");
    assert_eq!(resized["snapshot"]["viewport"]["width"], 390);

    // A reported load failure becomes the failed event shape.
    let reply = request(
        &mut socket,
        4,
        "preview.reportStatus",
        json!({
            "threadId": thread.id.to_string(), "tabId": tab_id,
            "navStatus": { "_tag": "LoadFailed", "url": "https://example.com/x", "title": "Error", "code": -3, "description": "ERR_ABORTED" },
            "canGoBack": true, "canGoForward": false
        }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let failed = next_event(&mut socket).await?;
    assert_eq!(failed["type"], "failed", "{failed}");
    assert_eq!(failed["code"], -3);
    assert_eq!(failed["description"], "ERR_ABORTED");
    assert_eq!(failed["canGoBack"], true);

    // List reflects the reported status under the same epoch.
    let reply = request(
        &mut socket,
        5,
        "preview.list",
        json!({ "threadId": thread.id.to_string() }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let listed = &reply["exit"]["value"];
    assert_eq!(listed["serverEpoch"], epoch);
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["navStatus"]["_tag"], "LoadFailed");

    // Server-managed tabs reject reported status (no browser here to
    // conflict, so the desktop tab above is the accepted path).
    let reply = request(
        &mut socket,
        6,
        "preview.close",
        json!({ "threadId": thread.id.to_string(), "tabId": tab_id }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let closed = next_event(&mut socket).await?;
    assert_eq!(closed["type"], "closed", "{closed}");
    assert_eq!(closed["tabId"], tab_id);

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 50}).to_string().into(),
        ))
        .await?;
    drop(socket);
    serve.abort();
    Ok(())
}

/// `shell.openInEditor` launch styles over a real websocket with stub
/// editor binaries first on PATH (argv captured per editor).
#[cfg(unix)]
#[tokio::test]
async fn open_in_editor_launches_stub_editors_with_upstream_argv() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    struct PathGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl PathGuard {
        fn prepend(dir: &Path) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("PATH");
            let mut value = std::ffi::OsString::from(dir.as_os_str());
            if let Some(old) = &previous {
                value.push(":");
                value.push(old);
            }
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe { std::env::set_var("PATH", value) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for PathGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `prepend`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("PATH", value),
                    None => std::env::remove_var("PATH"),
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let bin = directory.path().join("bin");
    std::fs::create_dir_all(&bin)?;
    let log = directory.path().join("argv.log");
    for name in ["code", "zed", "idea", "cursor"] {
        let script = bin.join(name);
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s %s\\n' \"{name}\" \"$*\" >> \"{}\"\n", log.display()),
        )?;
        let mut perms = std::fs::metadata(&script)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms)?;
    }
    let _path_guard = PathGuard::prepend(&bin);
    let logged = || std::fs::read_to_string(&log).unwrap_or_default();

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let target = directory.path().join("src").join("main.rs");
    let target = target.to_str().unwrap().to_string();

    let reply = request(
        &mut socket,
        1,
        "shell.openInEditor",
        json!({ "cwd": target, "editor": "vscode", "position": { "line": 3, "column": 7 } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    let reply = request(
        &mut socket,
        2,
        "shell.openInEditor",
        json!({ "cwd": target, "editor": "zed", "position": { "line": 3, "column": 7 } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    let reply = request(
        &mut socket,
        3,
        "shell.openInEditor",
        json!({ "cwd": target, "editor": "idea", "position": { "line": 3, "column": 7 } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    let reply = request(
        &mut socket,
        4,
        "shell.openInEditor",
        json!({ "cwd": target, "editor": "cursor", "position": { "line": 3, "column": 7 } }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // Detached spawns race the log writes; give them a moment.
    let mut all = String::new();
    for _ in 0..20 {
        all = logged();
        if all.lines().count() >= 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(all.contains("code --goto"), "{all}");
    assert!(all.contains(&format!("--goto {target}:3:7")), "{all}");
    assert!(all.contains(&format!("zed {target}:3:7")), "{all}");
    assert!(all.contains(&format!("idea --line 3 --column 7 {target}")), "{all}");
    assert!(all.contains(&format!("cursor --classic --goto {target}:3:7")), "{all}");

    // Unknown editor and missing binary are honest defects.
    let reply = request(
        &mut socket,
        5,
        "shell.openInEditor",
        json!({ "cwd": target, "editor": "bogus" }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // getConfig advertises the stubbed editors as available.
    let reply = request(&mut socket, 6, "server.getConfig", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let editors = reply["exit"]["value"]["availableEditors"].as_array().unwrap();
    for expected in ["vscode", "zed", "idea", "cursor"] {
        assert!(editors.contains(&json!(expected)), "{editors:?}");
    }

    drop(socket);
    serve.abort();
    Ok(())
}

/// Thread defaults form persists server settings; the base directory
/// then drives `filesystem.browse` with an empty path.
#[cfg(unix)]
#[tokio::test]
async fn threads_defaults_persist_and_drive_folder_browse() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let base = directory.path().join("base");
    std::fs::create_dir_all(base.join("inside"))?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/threads").await?).await?;
    assert!(page.contains("Thread defaults"), "{page}");
    assert!(page.contains("Add project base directory"), "{page}");

    let response = form(
        &router,
        "/settings/threads/defaults",
        format!(
            "add_project_base={}&auto_settle_days=3&keep_pull_requests=on",
            base.display()
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.expect("settings saved");
    assert!(saved.contains("sidebarAutoSettleAfterDays"), "{saved}");
    assert!(saved.contains("sidebarAutoSettleKeepPullRequests"), "{saved}");

    let page = text(get(&router, "/settings/threads").await?).await?;
    assert!(page.contains("value=\"3\""), "{page}");
    assert!(page.contains("checked"), "{page}");

    // filesystem.browse with an empty path opens the configured base.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 1, "tag": "filesystem.browse", "payload": {"partialPath": ""}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let entries = reply["exit"]["value"]["entries"].as_array().expect("entries");
    assert!(
        entries.iter().any(|entry| entry["name"] == "inside"),
        "browse should list the configured base: {reply}"
    );
    drop(socket);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn threads_general_settings_persist_validate_and_scope() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/threads").await?).await?;
    for needle in [
        "Local (this server)",
        "Clone into host folders",
        "New threads",
        "Fallback model",
        "Default permissions",
        "Workspace",
        "Snooze",
        "In 1 hour",
        "Today 18:00",
        "Usage limits",
        "Auto-settle merged threads",
        "Text generation",
        "Thread title instructions",
        "Response streaming",
        "Show finished paragraphs",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }

    // Unknown environment scope: honest notice, no forms.
    let scoped = text(
        get(&router, "/settings/threads?environment=nope").await?,
    )
    .await?;
    assert!(scoped.contains("Unknown environment"), "{scoped}");
    assert!(!scoped.contains("name=\"section\""), "{scoped}");

    let stored = |needle: &str| -> Result<bool> {
        let saved = store.server_settings_json()?.unwrap_or_default();
        Ok(saved.contains(needle))
    };
    let post = |body: String| {
        let router = router.clone();
        async move { form(&router, "/settings/threads/general", body).await }
    };

    // ghq clone layout.
    let response = post("section=ghq&ghq_clone_layout=on".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"ghqCloneLayout\":true")?);

    // Default + fallback model selections.
    let response = post("section=model&model_instance=codex&model_name=gpt-test".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"defaultModelSelection\":{\"instanceId\":\"codex\"")?);
    assert!(stored("\"model\":\"gpt-test\"")?);
    let page = text(get(&router, "/settings/threads").await?).await?;
    assert!(page.contains("value=\"gpt-test\""), "{page}");
    let response = post("section=model&model_instance=bogus&model_name=x".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("section=model&model_instance=&model_name=".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"defaultModelSelection\":null")?);
    let response =
        post("section=fallback&fallback_instance=claude&fallback_name=claude-test".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"fallbackModelSelection\":{\"instanceId\":\"claude\"")?);

    // Default permissions + workspace.
    let response = post("section=permissions&default_runtime_mode=approval-required".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"defaultRuntimeMode\":\"approval-required\"")?);
    let response = post("section=permissions&default_runtime_mode=yolo".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("section=workspace&default_workspace=worktree".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"defaultThreadEnvMode\":\"worktree\"")?);
    let response = post("section=workspace&default_workspace=cloud".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    // Usage limits + auto-settle on merge.
    let response = post("section=usage&auto_resume_limited=on".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"autoResumeLimitedThreads\":true")?);
    assert!(stored("\"snoozeLimitedThreads\":false")?);
    let response = post("section=auto-settle".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"sidebarAutoSettleOnMerge\":false")?);
    let response = post("section=auto-settle&auto_settle_on_merge=on".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"sidebarAutoSettleOnMerge\":true")?);

    // Text generation: same instance+model keeps stored options; a new
    // model resets them. Title instructions trim; streaming validates.
    let response =
        post("section=textgen&textgen_instance=codex&textgen_model=gpt-6-luna".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("reasoningEffort")?, "options kept: {:?}", store.server_settings_json()?);
    let response =
        post("section=textgen&textgen_instance=codex&textgen_model=gpt-other".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"model\":\"gpt-other\"")?);
    assert!(stored("\"options\":[]")?);
    let response = post("section=textgen&textgen_instance=bogus&textgen_model=x".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response =
        post("section=title&thread_title_instructions=%20Keep%20short.%20".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"threadTitleInstructions\":\"Keep short.\"")?);
    let response = post("section=streaming&response_streaming=turn".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"responseStreamingMode\":\"turn\"")?);
    let response = post("section=streaming&response_streaming=fast".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = post("section=nope".into()).await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");

    // Snooze presets: add (both kinds), validate, remove, cap at 8.
    let response = form(
        &router,
        "/settings/threads/snooze",
        "action=add&kind=after&minutes=45".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"minutes\":45")?);
    let page = text(get(&router, "/settings/threads").await?).await?;
    assert!(page.contains("In 45 minutes"), "{page}");
    let response = form(
        &router,
        "/settings/threads/snooze",
        "action=add&kind=at&day=saturday&time=09:00".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(stored("\"day\":\"saturday\"")?);
    let response = form(
        &router,
        "/settings/threads/snooze",
        "action=add&kind=after&minutes=0".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = form(
        &router,
        "/settings/threads/snooze",
        "action=add&kind=at&day=saturday&time=25:00".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    let response = form(&router, "/settings/threads/snooze", "action=remove&index=0".into()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(!stored("\"minutes\":60")?, "first preset removed");
    // Six presets remain; two more fill to the cap, the ninth is refused.
    for minutes in ["15", "20"] {
        let response = form(
            &router,
            "/settings/threads/snooze",
            format!("action=add&kind=after&minutes={minutes}"),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    }
    let response = form(
        &router,
        "/settings/threads/snooze",
        "action=add&kind=after&minutes=25".into(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{response:?}");
    Ok(())
}

#[tokio::test]
async fn diagnostics_page_shows_retained_history_and_traces() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let router = server.router();

    // First render starts the sampler (warming-up notice is honest).
    let page = text(get(&router, "/settings/diagnostics").await?).await?;
    assert!(page.contains("Resource History"), "{page}");
    assert!(page.contains("Trace Diagnostics"), "{page}");

    // After samples accumulate on the 1s sampler tick, the history
    // section renders retained buckets instead of the empty notice.
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    let page = text(get(&router, "/settings/diagnostics").await?).await?;
    assert!(page.contains("Retained samples"), "{page}");
    assert!(page.contains("Bucket start"), "{page}");
    assert!(!page.contains("No process resource samples are retained"), "{page}");
    Ok(())
}

/// Maintenance page: retention form persists, cleanup removes an
/// aged-out clean worktree and records a report, reclaim runs.
#[tokio::test]
async fn maintenance_retention_cleanup_and_reclaim() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let worktrees = directory.path().join("wt");
    let old_wt = worktrees.join("proj").join("old-wt");
    std::fs::create_dir_all(&old_wt)?;
    std::fs::write(old_wt.join("file.txt"), "stale")?;
    let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
    let file = std::fs::File::options().write(true).open(old_wt.join("file.txt"))?;
    file.set_times(std::fs::FileTimes::new().set_modified(two_days_ago))?;
    drop(file);
    std::fs::File::open(&old_wt)?.set_times(
        std::fs::FileTimes::new().set_modified(two_days_ago),
    )?;

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), worktrees, None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/maintenance").await?).await?;
    assert!(page.contains("Worktree retention"), "{page}");
    assert!(page.contains("Run cleanup now"), "{page}");
    assert!(page.contains("No cleanup has run yet"), "{page}");

    let response = form(
        &router,
        "/settings/maintenance/retention",
        "worktree_after_days=1&worktree_keep_when=tracked-changes&worktree_settled_after_days=&browser_artifacts_after_days=&logs_after_days=".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let settings = workbench::store::Store::server_settings_json(&store)?;
    assert!(settings.is_some(), "retention settings saved");

    let response = form(&router, "/settings/maintenance/cleanup", String::new()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    assert!(!old_wt.exists(), "aged clean worktree removed by cleanup");

    let page = text(get(&router, "/settings/maintenance").await?).await?;
    assert!(page.contains("Last cleanup"), "{page}");
    assert!(page.contains("removed 1"), "{page}");

    let response = form(&router, "/settings/maintenance/reclaim", String::new()).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");

    let rejected = form(
        &router,
        "/settings/maintenance/retention",
        "worktree_after_days=abc".to_string(),
    )
    .await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

/// Worktrees settings: directory persists separately from the
/// retention-only save (which must not clear it).
#[tokio::test]
async fn worktrees_directory_setting_persists_without_retention_clearing_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/worktrees").await?).await?;
    assert!(page.contains("Worktrees directory"), "{page}");

    let custom = directory.path().join("custom-wts");
    let response = form(
        &router,
        "/settings/worktrees",
        format!(
            "worktree_after_days=5&worktree_keep_when=tracked-changes&worktrees_directory={}",
            custom.display()
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.expect("settings saved");
    assert!(saved.contains("worktreesDirectory"), "{saved}");
    assert!(saved.contains("custom-wts"), "{saved}");

    let page = text(get(&router, "/settings/worktrees").await?).await?;
    assert!(page.contains(&custom.display().to_string()), "{page}");

    // Retention-only save (no directory field) keeps the directory.
    let response = form(
        &router,
        "/settings/worktrees",
        "worktree_after_days=9&worktree_keep_when=any-local-files".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.expect("settings saved");
    assert!(saved.contains("custom-wts"), "directory cleared by retention save: {saved}");
    Ok(())
}

/// Labs toggles persist (boring-sidebar cookie gates the workspace
/// folder grouping; guest/gateway/skipped-runs land in server settings).
#[tokio::test]
async fn labs_toggles_bounding_sidebar_and_skipped_runs_persist() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Folders")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Grouped thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let page = text(get(&router, "/settings/labs").await?).await?;
    for needle in ["Boring sidebar", "Guest links", "MCP gateway", "Workflow skipped runs kept"] {
        assert!(page.contains(needle), "{page}");
    }

    let response = form(
        &router,
        "/settings/labs/toggle",
        "key=boring&enabled=true".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let cookie = response.headers()[header::SET_COOKIE].to_str()?.to_string();
    assert!(cookie.contains("workbench_boring_sidebar=1"), "{cookie}");

    // Workspace with the cookie groups threads into project folders.
    let response = router
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::COOKIE, "workbench_boring_sidebar=1")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(page.contains("sidebar-folder"), "{page}");
    assert!(page.contains("Folders"), "{page}");
    let response = router
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::HOST, "127.0.0.1:7878")
                .body(Body::empty())?,
        )
        .await?;
    let page = text(response).await?;
    assert!(!page.contains("sidebar-folder"), "{page}");

    let response = form(
        &router,
        "/settings/labs/toggle",
        "key=guest&enabled=true".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let response = form(
        &router,
        "/settings/labs/skipped-runs",
        "kept=250".to_string(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let saved = store.server_settings_json()?.expect("settings saved");
    assert!(saved.contains("\"guestSharingEnabled\":true"), "{saved}");
    assert!(saved.contains("\"workflowSkippedRunsKept\":250"), "{saved}");

    let rejected = form(&router, "/settings/labs/skipped-runs", "kept=99999".to_string()).await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let rejected = form(&router, "/settings/labs/toggle", "key=nope&enabled=true".to_string()).await?;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

/// Connections page lists authorized device sessions and revokes them.
#[tokio::test]
async fn access_settings_page_manages_pairings_and_devices_inline() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let token = "a".repeat(64);
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, Some(token.clone()))?;
    let router = server.router();

    let page = text(
        auth_request(&router, Method::GET, "/settings/access", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("Pair a device"), "{page}");
    assert!(page.contains("Outstanding codes"), "{page}");
    assert!(page.contains("Authorized clients"), "{page}");
    assert!(page.contains("action=\"/settings/access/pairings\""), "{page}");

    // Create a pairing through the settings form: the code renders inline.
    let response = router
        .clone()
        .oneshot(
            Request::post("/settings/access/pairings")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("label=Tab&access=operator"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    let code_start = page.find("wbp_").expect("pairing code rendered");
    let code: String = page[code_start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    assert!(code.starts_with("wbp_") && code.len() > 8, "{code}");
    let pairing_marker = "/settings/access/pairings/";
    let pairing_id: i64 = page[page.find(pairing_marker).expect("revoke form") + pairing_marker.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()?;

    // Redeem: the device appears under Authorized clients.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": code })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let devices: Value = serde_json::from_str(
        &text(
            auth_request(&router, Method::GET, "/api/v1/auth/devices", Some(&token), None)
                .await?,
        )
        .await?,
    )?;
    let session_id = devices
        .as_array()
        .unwrap()
        .iter()
        .find(|device| device["label"] == "Tab")
        .expect("redeemed device listed")["id"]
        .as_i64()
        .expect("session id");
    let page = text(
        auth_request(&router, Method::GET, "/settings/access", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("Tab"), "{page}");
    assert!(page.contains("operator"), "{page}");

    // Revoke the device inline.
    let response = router
        .clone()
        .oneshot(
            Request::post(format!("/settings/access/devices/{session_id}/revoke"))
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(
        auth_request(&router, Method::GET, "/settings/access", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("No authorized clients"), "{page}");

    // The first pairing was consumed by the redeem; mint a second
    // outstanding code and revoke that one inline.
    let response = router
        .clone()
        .oneshot(
            Request::post("/settings/access/pairings")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("label=Spare&access=read-only"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    let pairing_id: i64 = page[page.find(pairing_marker).expect("revoke form") + pairing_marker.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()?;
    let response = router
        .clone()
        .oneshot(
            Request::post(format!("/settings/access/pairings/{pairing_id}/revoke"))
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let page = text(
        auth_request(&router, Method::GET, "/settings/access", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("No outstanding codes"), "{page}");

    // A paired device token sees only the administrator notice and
    // cannot create pairings.
    let minted = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pairings",
        Some(&token),
        Some(json!({ "label": "Phone", "access": "read-only" })),
    )
    .await?;
    let minted: Value = serde_json::from_str(&text(minted).await?)?;
    let phone_code = minted["code"].as_str().unwrap().to_string();
    let redeemed = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": phone_code })),
    )
    .await?;
    let redeemed_value: Value = serde_json::from_str(&text(redeemed).await?)?;
    let device_token = redeemed_value["token"].as_str().unwrap().to_string();
    let page = text(
        auth_request(
            &router,
            Method::GET,
            "/settings/access",
            Some(&device_token),
            None,
        )
        .await?,
    )
    .await?;
    assert!(page.contains("administrator"), "{page}");
    assert!(!page.contains("Pair a device"), "{page}");
    let response = router
        .clone()
        .oneshot(
            Request::post("/settings/access/pairings")
                .header(header::HOST, "127.0.0.1:7878")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {device_token}"),
                )
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("label=Evil&access=operator"))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    Ok(())
}

#[tokio::test]
async fn connections_page_lists_and_revokes_device_sessions() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let token = "a".repeat(64);
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, Some(token.clone()))?;
    let router = server.router();

    // Mint + redeem a read-only device pairing for the admin bearer.
    let response = auth_request(
        &router,
        Method::POST,
        "/api/auth/pairing-token",
        Some(&token),
        Some(json!({ "label": "Phone", "access": "read-only" })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let minted: Value = serde_json::from_str(&text(response).await?)?;
    let code = minted["credential"].as_str().unwrap().to_string();
    let response = auth_request(
        &router,
        Method::POST,
        "/api/v1/auth/pair/redeem",
        None,
        Some(json!({ "code": code })),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::CREATED);
    let paired: Value = serde_json::from_str(&text(response).await?)?;
    let session_id = paired["id"].as_i64().expect("session id");

    let page = text(
        auth_request(&router, Method::GET, "/settings/connections", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("Authorized clients"), "{page}");
    assert!(page.contains("Phone"), "{page}");
    assert!(page.contains("read-only"), "{page}");

    // Revoke as admin via the form route (bearer-authenticated).
    let response = router
        .clone()
        .oneshot(
            Request::post("/settings/connections/revoke")
                .header(header::HOST, "127.0.0.1:7878")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("session_id={session_id}")))?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");

    let page = text(
        auth_request(&router, Method::GET, "/settings/connections", Some(&token), None).await?,
    )
    .await?;
    assert!(page.contains("No authorized clients"), "{page}");
    Ok(())
}

#[tokio::test]
async fn new_thread_route_redirects_to_a_working_draft() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Draft")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let router = server.router();

    let response = get(&router, "/new").await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .expect("location")
        .to_string();
    assert!(location.starts_with("/draft/"), "{location}");
    let draft_id = location
        .trim_start_matches("/draft/")
        .split('?')
        .next()
        .unwrap();
    assert_eq!(draft_id.len(), 36, "{draft_id}");
    assert_eq!(draft_id.matches('-').count(), 4, "{draft_id}");

    let response = get(&router, &format!("/new?project={}", project.id)).await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .expect("location")
        .to_string();
    assert!(location.starts_with("/draft/"), "{location}");
    assert!(location.ends_with(&format!("?project={}", project.id)), "{location}");

    let response = get(&router, "/new?scratch=true").await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .expect("location")
        .to_string();
    assert!(location.ends_with("?scratch=true"), "{location}");

    let response = get(&router, &location).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await?;
    assert!(body.contains("draft"), "{}", &body[..body.len().min(200)]);
    Ok(())
}

#[tokio::test]
async fn thread_queue_preserves_enqueue_order_and_removes_prompts() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Queue")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Queue".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let first = store.enqueue(thread.id, "first prompt")?.expect("first");
    let second = store.enqueue(thread.id, "second prompt")?.expect("second");
    assert!(first < second);
    let (started_thread, run_id, prompt, images) = store
        .start_queued_run(thread.id, false)?
        .expect("start queued run");
    assert_eq!(started_thread.id, thread.id);
    assert_eq!(prompt, "first prompt");
    assert!(images.is_empty());
    assert!(run_id > 0);
    let remaining = store.snapshot(thread.id)?.expect("snapshot").queue;
    assert_eq!(remaining.len(), 1, "{remaining:?}");
    assert_eq!(remaining[0].id, second);

    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();
    let response = router
        .clone()
        .oneshot(
            Request::post(format!(
                "/api/v1/threads/{}/queue/{}/remove",
                thread.id, second
            ))
            .header(header::HOST, "127.0.0.1:7878")
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(store.snapshot(thread.id)?.expect("snapshot").queue.is_empty());

    let response = router
        .oneshot(
            Request::post(format!(
                "/api/v1/threads/{}/queue/{}/remove",
                thread.id, second
            ))
            .header(header::HOST, "127.0.0.1:7878")
            .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn projects_http_snapshot_and_mutation_match_the_ws_surface() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let workspace = directory.path().join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let router = server.router();

    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.create", "commandId": "c1", "projectId": "client-project",
            "title": "HTTP project", "workspaceRoot": workspace
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let created: Value = serde_json::from_str(&text(response).await?)?;
    let project_id = created["id"].as_str().expect("project id").to_string();

    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.update", "commandId": "c2", "projectId": project_id,
            "title": "Renamed over HTTP"
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(updated["title"], "Renamed over HTTP");

    let response = get(&router, "/api/projects").await?;
    assert_eq!(response.status(), StatusCode::OK);
    let snapshot: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(snapshot["projects"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["projects"][0]["title"], "Renamed over HTTP");
    assert!(snapshot["updatedAt"].as_str().is_some());

    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.delete", "commandId": "c3", "projectId": project_id,
            "force": true
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let response = get(&router, "/api/projects").await?;
    let snapshot: Value = serde_json::from_str(&text(response).await?)?;
    assert!(snapshot["projects"].as_array().unwrap().is_empty());
    Ok(())
}

fn git_ok(dir: &Path, args: &[&str]) -> Result<()> {
    assert!(
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()?
            .success(),
        "git {args:?} failed in {}",
        dir.display()
    );
    Ok(())
}

fn init_committed_repo(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    git_ok(dir, &["init", "-q", "-b", "main"])?;
    git_ok(dir, &["config", "user.email", "test@example.com"])?;
    git_ok(dir, &["config", "user.name", "Test"])?;
    std::fs::write(dir.join("a.txt"), "one\n")?;
    git_ok(dir, &["add", "a.txt"])?;
    git_ok(dir, &["commit", "-qm", "base"])?;
    Ok(())
}

#[tokio::test]
async fn projects_mutate_update_persists_all_fields_and_timestamps() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let workspace = directory.path().join("workspace");
    init_committed_repo(&workspace)?;
    git_ok(
        &workspace,
        &["remote", "add", "origin", "https://github.com/acme/demo.git"],
    )?;
    std::fs::write(workspace.join("favicon.svg"), "<svg/>")?;
    let extra = directory.path().join("extra");
    std::fs::create_dir_all(&extra)?;
    let extra2 = directory.path().join("extra2");
    std::fs::create_dir_all(&extra2)?;

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.create", "commandId": "cf-1", "projectId": "client-x",
            "title": "Full fields", "workspaceRoot": workspace,
            "defaultModelSelection": {"provider": "codex", "model": "gpt-x"},
            "scripts": [{"id": "build", "name": "Build", "command": "make all",
                         "icon": "build", "runOnWorktreeCreate": true}],
            "trackedFolders": [{"path": extra, "name": "Extra"}]
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let created: Value = serde_json::from_str(&text(response).await?)?;
    let project_id = created["id"].as_str().expect("project id").to_string();
    assert_eq!(created["defaultModelSelection"]["instanceId"], "codex");
    assert_eq!(created["defaultModelSelection"]["model"], "gpt-x");
    assert_eq!(created["scripts"].as_array().unwrap().len(), 1);
    assert_eq!(created["scripts"][0]["icon"], "build");
    assert_eq!(created["trackedFolders"].as_array().unwrap().len(), 1);
    assert_eq!(created["trackedFolders"][0]["name"], "Extra");
    assert_ne!(created["createdAt"], "1970-01-01T00:00:00Z");
    assert_eq!(created["createdAt"], created["updatedAt"]);
    assert_eq!(
        created["repositoryIdentity"]["canonicalKey"],
        "github.com/acme/demo"
    );
    assert_eq!(created["repositoryIdentity"]["provider"], "github");
    assert_eq!(
        created["faviconPath"],
        json!(workspace.join("favicon.svg").to_string_lossy())
    );
    assert_eq!(created["autoPull"], false);
    assert_eq!(created["deletedAt"], Value::Null);

    // Replaying the create command returns the original receipt.
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.create", "commandId": "cf-1", "projectId": "client-x",
            "title": "Full fields", "workspaceRoot": workspace
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let replayed: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(replayed["id"], project_id);

    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.update", "commandId": "cf-2", "projectId": project_id,
            "pinned": true, "archived": true, "autoPull": true,
            "defaultThreadEnvMode": "worktree",
            "projectIcon": {"kind": "lucide", "name": "rocket", "color": "blue"},
            "faviconPath": "/tmp/custom.ico"
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let updated: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(updated["autoPull"], true);
    assert_eq!(updated["defaultThreadEnvMode"], "worktree");
    assert_eq!(updated["projectIcon"]["name"], "rocket");
    assert_eq!(updated["faviconPath"], "/tmp/custom.ico");
    assert!(updated["pinnedAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(updated["archivedAt"].as_str().is_some_and(|s| !s.is_empty()));
    let pinned_at = updated["pinnedAt"].clone();

    // Repeating pin keeps the original pinnedAt timestamp.
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({"type": "project.update", "commandId": "cf-3", "projectId": project_id, "pinned": true}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let repinned: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(repinned["pinnedAt"], pinned_at);
    assert_eq!(repinned["archivedAt"], updated["archivedAt"]);

    // trackFolders/untrackFolders apply against the stored list.
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.update", "commandId": "cf-4", "projectId": project_id,
            "trackFolders": [{"path": extra2, "name": "Extra2"}]
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let tracked: Value = serde_json::from_str(&text(response).await?)?;
    let names: Vec<&str> = tracked["trackedFolders"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["name"].as_str())
        .collect();
    assert!(names.contains(&"Extra") && names.contains(&"Extra2"), "{names:?}");
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.update", "commandId": "cf-5", "projectId": project_id,
            "untrackFolders": [extra2]
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let untracked: Value = serde_json::from_str(&text(response).await?)?;
    let names: Vec<&str> = untracked["trackedFolders"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["name"].as_str())
        .collect();
    assert_eq!(names, vec!["Extra"]);

    // Refusals: bad script id, oversized monogram, relative/self/missing folders.
    for payload in [
        json!({"type": "project.update", "commandId": "cf-bad1", "projectId": project_id,
               "scripts": [{"id": "Bad Id!", "name": "X", "command": "x", "icon": "play", "runOnWorktreeCreate": false}]}),
        json!({"type": "project.update", "commandId": "cf-bad2", "projectId": project_id,
               "projectIcon": {"kind": "monogram", "text": "abc", "color": "red"}}),
        json!({"type": "project.update", "commandId": "cf-bad3", "projectId": project_id,
               "trackedFolders": [{"path": "relative/path", "name": "Rel"}]}),
        json!({"type": "project.update", "commandId": "cf-bad4", "projectId": project_id,
               "trackedFolders": [{"path": workspace, "name": "Self"}]}),
        json!({"type": "project.update", "commandId": "cf-bad5", "projectId": project_id,
               "trackedFolders": [{"path": directory.path().join("missing"), "name": "Gone"}]}),
    ] {
        let response = json_post(&router, "/api/projects/mutate", payload).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    // Null clears: icon/model/env-mode clear; favicon falls back to discovered.
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({
            "type": "project.update", "commandId": "cf-6", "projectId": project_id,
            "projectIcon": null, "faviconPath": null,
            "defaultModelSelection": null, "defaultThreadEnvMode": null,
            "pinned": false, "archived": false
        }),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let cleared: Value = serde_json::from_str(&text(response).await?)?;
    assert_eq!(cleared["projectIcon"], Value::Null);
    assert_eq!(cleared["defaultModelSelection"], Value::Null);
    assert_eq!(cleared["defaultThreadEnvMode"], Value::Null);
    assert_eq!(cleared["pinnedAt"], Value::Null);
    assert_eq!(cleared["archivedAt"], Value::Null);
    assert_eq!(
        cleared["faviconPath"],
        json!(workspace.join("favicon.svg").to_string_lossy())
    );

    // Settings mirror recorded the model default under the project entry.
    let stored = store.project(project_id.parse()?)?.expect("project");
    assert!(stored.created_at > 0);
    assert!(stored.updated_at >= stored.created_at);

    // Soft delete: receipt carries deletedAt == updatedAt; snapshot excludes it.
    let response = json_post(
        &router,
        "/api/projects/mutate",
        json!({"type": "project.delete", "commandId": "cf-7", "projectId": project_id, "force": true}),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let deleted: Value = serde_json::from_str(&text(response).await?)?;
    assert!(deleted["deletedAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(deleted["deletedAt"], deleted["updatedAt"]);
    let response = get(&router, "/api/projects").await?;
    let snapshot: Value = serde_json::from_str(&text(response).await?)?;
    assert!(snapshot["projects"].as_array().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn settings_project_update_form_persists_pin_archive_model_and_env() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Form Project")?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let response = form(
        &router,
        "/settings/projects/update",
        format!(
            "project_id={}&pinned=on&auto_pull=on&env_mode=worktree&model_instance=codex&model_name=gpt-z",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let stored = store.project(project.id)?.expect("project");
    assert!(stored.pinned_at.is_some());
    assert!(stored.archived_at.is_none());
    assert!(stored.auto_pull);
    assert_eq!(stored.default_thread_env_mode.as_deref(), Some("worktree"));
    let model: Value = serde_json::from_str(stored.default_model_selection_json.as_deref().unwrap())?;
    assert_eq!(model["instanceId"], "codex");
    assert_eq!(model["model"], "gpt-z");

    let page = text(get(&router, "/settings/projects").await?).await?;
    assert!(page.contains("pinned"), "{page}");
    assert!(page.contains("gpt-z"), "{page}");

    // Unchecked boxes + empty selects/fields clear the values again.
    let response = form(
        &router,
        "/settings/projects/update",
        format!("project_id={}&env_mode=&model_instance=&model_name=", project.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let stored = store.project(project.id)?.expect("project");
    assert!(stored.pinned_at.is_none());
    assert!(!stored.auto_pull);
    assert!(stored.default_thread_env_mode.is_none());
    assert!(stored.default_model_selection_json.is_none());
    Ok(())
}

/// `pullRequests.runAction` (GitHub), `pullRequests.update` and
/// `pullRequests.comment` happy paths over a real websocket with a
/// fixture `gh` capturing argv and body files.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_run_action_update_and_comment_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    let capture_dir = directory.path().join("capture");
    std::fs::create_dir_all(&capture_dir)?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{cap}/args.log"
for a in "$@"; do
  case "$a" in
    --body-file=*) cat "${{a#--body-file=}}" >> "{cap}/body.log" 2>/dev/null || true ;;
    --input=*) cat "${{a#--input=}}" > "{cap}/graphql.log" 2>/dev/null || true ;;
  esac
done
if [ "$1" = "api" ] && [ "$2" = "graphql" ]; then
  q=$(cat "{cap}/graphql.log")
  case "$q" in
    *PullRequestHeads*) printf '{{"data":{{"repository":{{"pullRequests":{{"pageInfo":{{"hasNextPage":false,"endCursor":null}},"nodes":[{{"number":42,"headRefOid":"abc123","isCrossRepository":false,"headRepositoryOwner":{{"login":"example"}}}}]}}}}}}}}\n' ;;
    *headRefOid*)
      n=$(cat "{cap}/headcount" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "{cap}/headcount"
      if [ $n -le 3 ]; then sha=abc123; else sha=def999; fi
      printf '{{"data":{{"repository":{{"pullRequest":{{"number":42,"headRefOid":"%s","isCrossRepository":false,"headRepositoryOwner":{{"login":"example"}},"headRef":{{"name":"fix/frob"}}}}}}}}}}\n' "$sha" ;;
    *PullRequestBranchAccess*) printf '{{"data":{{"repository":{{"pullRequest":{{"headRepository":{{"viewerPermission":"READ"}},"maintainerCanModify":false}}}}}}}}\n' ;;
    *enablePullRequestAutoMerge*) printf '{{"data":{{"enablePullRequestAutoMerge":{{"pullRequest":{{"id":"PR_node42"}}}}}}}}\n' ;;
    *disablePullRequestAutoMerge*) printf '{{"data":{{"disablePullRequestAutoMerge":{{"pullRequest":{{"id":"PR_node42"}}}}}}}}\n' ;;
    *revertPullRequest*) printf '{{"data":{{"revertPullRequest":{{"revertPullRequest":{{"id":"PR_revert1"}}}}}}}}\n' ;;
    *) printf '{{"data":{{"repository":{{"pullRequest":{{"id":"PR_node42"}}}}}}}}\n' ;;
  esac
  exit 0
fi
if [ "$1" = "api" ]; then
  case "$*" in
    *stacks?pull_request=42*) printf '[{{"number":77,"html_url":"https://github.com/example/repo/stacks/77","base":"main","pull_requests":[{{"number":41,"title":"Base of stack","draft":false,"state":"open","merged_at":null,"head":{{"ref":"base-branch","sha":"sha41"}}}},{{"number":42,"title":"Fix the frobnicate","draft":false,"state":"open","merged_at":null,"head":{{"ref":"fix/frob","sha":"abc123"}}}}]}}]\n' ;;
    *stacks/77*) printf '{{"id":77,"number":77,"html_url":"https://github.com/example/repo/stacks/77","base":{{"ref":"main"}},"pull_requests":[{{"number":41,"title":"Base of stack","draft":false,"state":"open","merged_at":null,"head":{{"ref":"base-branch","sha":"sha41"}}}},{{"number":42,"title":"Fix the frobnicate","draft":false,"state":"open","merged_at":null,"head":{{"ref":"fix/frob","sha":"abc123"}}}}]}}\n' ;;
    *merge-async/u1*) printf '{{"status":"merged","details":{{}}}}\n' ;;
    *merge-async*) printf '{{"status":"pending","details":{{"uuid":"u1"}}}}\n' ;;
    *actions/runs/777/approve*) printf '{{}}\n' ;;
    *actions/runs?head_sha=*) printf '{{"total_count":1,"workflow_runs":[{{"id":777,"name":"CI","status":"action_required","pull_requests":[{{"number":42}}]}}]}}\n' ;;
    *) printf '{{}}\n' ;;
  esac
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  case "$3" in
    42) printf '{{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{{"login":"hubot"}},"headRefName":"fix/frob","baseRefName":"main","headRefOid":"abc123","additions":10,"deletions":2,"changedFiles":1,"mergeable":"MERGEABLE","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z","closedAt":null,"mergedAt":null}}\n'; exit 0 ;;
    43) printf '{{"number":43,"title":"Needs changes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{{"login":"hubot"}},"headRefName":"needs","baseRefName":"main","headRefOid":"def456","additions":5,"deletions":1,"changedFiles":1,"mergeable":"MERGEABLE","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","closedAt":null,"mergedAt":null}}\n'; exit 0 ;;
  esac
fi
if [ "$1" = "pr" ]; then exit 0; fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
            cap = capture_dir.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);
    let captured = |name: &str| {
        std::fs::read_to_string(capture_dir.join(name)).unwrap_or_default()
    };

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let reference = |number: i64, extra: Value| {
        let mut value = json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": number,
        });
        value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        value
    };

    // Merge with method + expected head, replying with the summary.
    let reply = request(
        &mut socket,
        1,
        "pullRequests.runAction",
        reference(42, json!({ "action": "merge", "mergeMethod": "squash", "expectedHeadSha": "abc123", "replyWithSummary": true })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["number"], 42, "{reply}");
    assert!(captured("args.log").contains("pr merge 42 --squash --match-head-commit=abc123"), "{}", captured("args.log"));

    for (id, action, number, needle) in [
        (2, "ready", 43, "pr ready 43"),
        (3, "draft", 42, "pr draft 42"),
        (4, "close", 42, "pr close 42"),
        (5, "reopen", 42, "pr reopen 42"),
    ] {
        let reply = request(
            &mut socket,
            id,
            "pullRequests.runAction",
            reference(number, json!({ "action": action })),
        )
        .await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        assert_eq!(reply["exit"]["value"], Value::Null, "{reply}");
        assert!(captured("args.log").contains(needle), "{}", captured("args.log"));
    }

    let reply = request(
        &mut socket,
        6,
        "pullRequests.runAction",
        reference(42, json!({ "action": "enable-auto-merge", "mergeMethod": "merge" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("pr merge 42 --auto --merge"), "{}", captured("args.log"));

    let reply = request(
        &mut socket,
        7,
        "pullRequests.runAction",
        reference(42, json!({ "action": "disable-auto-merge" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("graphql.log").contains("disablePullRequestAutoMerge"), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("PR_node42"), "{}", captured("graphql.log"));

    let reply = request(
        &mut socket,
        8,
        "pullRequests.runAction",
        reference(42, json!({ "action": "update-branch" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("repos/example/repo/pulls/42/update-branch"), "{}", captured("args.log"));

    let reply = request(
        &mut socket,
        9,
        "pullRequests.runAction",
        reference(42, json!({ "action": "delete-branch" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("repos/example/repo/git/refs/heads/fix/frob"), "{}", captured("args.log"));

    let reply = request(
        &mut socket,
        10,
        "pullRequests.runAction",
        reference(42, json!({ "action": "revert" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("graphql.log").contains("revertPullRequest"), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("PR_node42"), "{}", captured("graphql.log"));

    let reply = request(
        &mut socket,
        101,
        "pullRequests.runAction",
        reference(42, json!({ "action": "approve-workflows" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("status=action_required"), "{}", captured("args.log"));
    assert!(captured("args.log").contains("actions/runs/777/approve"), "{}", captured("args.log"));

    // Stack merge: pinned against both layer heads, then the async merge
    // PUT + poll on the target layer.
    let stack_heads = json!([
        { "number": 41, "headSha": "sha41" },
        { "number": 42, "headSha": "abc123" },
    ]);
    let reply = request(
        &mut socket,
        102,
        "pullRequests.runAction",
        reference(42, json!({
            "action": "merge", "mergeMethod": "squash", "stackNumber": 77,
            "expectedStackHeads": stack_heads,
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("pulls/42/merge-async"), "{}", captured("args.log"));
    assert!(captured("graphql.log").contains("\"merge_method\":\"squash\""), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("\"sha\":\"abc123\""), "{}", captured("graphql.log"));

    // A moved layer head refuses before any merge-async write.
    let merges_before = captured("args.log").matches("merge-async").count();
    let reply = request(
        &mut socket,
        103,
        "pullRequests.runAction",
        reference(42, json!({
            "action": "merge", "stackNumber": 77,
            "expectedStackHeads": [
                { "number": 41, "headSha": "moved-on" },
                { "number": 42, "headSha": "abc123" },
            ],
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert_eq!(captured("args.log").matches("merge-async").count(), merges_before);

    // Stack merge without pinned heads is refused at the service gate.
    let reply = request(
        &mut socket,
        104,
        "pullRequests.runAction",
        reference(42, json!({ "action": "merge", "stackNumber": 77 })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Stack auto-merge arms the whole stack via the GraphQL mutation.
    let reply = request(
        &mut socket,
        105,
        "pullRequests.runAction",
        reference(42, json!({
            "action": "enable-auto-merge", "mergeMethod": "squash", "stackNumber": 77,
            "expectedStackHeads": stack_heads,
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("graphql.log").contains("enablePullRequestAutoMerge"), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("\"includeStack\":true"), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("\"SQUASH\""), "{}", captured("graphql.log"));
    assert!(captured("graphql.log").contains("abc123"), "{}", captured("graphql.log"));

    // Stack disable needs no pins and carries includeStack too.
    let reply = request(
        &mut socket,
        106,
        "pullRequests.runAction",
        reference(42, json!({ "action": "disable-auto-merge", "stackNumber": 77 })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("graphql.log").contains("includeStack: true"), "{}", captured("graphql.log"));

    // Stack update-branch is rebase-only at the gate, and refuses when the
    // viewer cannot write a layer head branch.
    let reply = request(
        &mut socket,
        107,
        "pullRequests.runAction",
        reference(42, json!({
            "action": "update-branch", "stackNumber": 77,
            "expectedStackHeads": stack_heads,
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    let reply = request(
        &mut socket,
        108,
        "pullRequests.runAction",
        reference(42, json!({
            "action": "update-branch", "updateMethod": "rebase", "stackNumber": 77,
            "expectedStackHeads": stack_heads,
        })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(captured("graphql.log").contains("PullRequestBranchAccess"), "{}", captured("graphql.log"));

    // Approve-workflows re-reads the head per run: the fixture's head
    // moves after the third read, so approval stops before any POST.
    let approvals_before = captured("args.log").matches("actions/runs/777/approve").count();
    let reply = request(
        &mut socket,
        109,
        "pullRequests.runAction",
        reference(42, json!({ "action": "approve-workflows" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert_eq!(captured("args.log").matches("actions/runs/777/approve").count(), approvals_before);

    let reply = request(
        &mut socket,
        11,
        "pullRequests.runAction",
        reference(42, json!({ "action": "bogus" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Update: title/body via pr edit, maintainer edits refused.
    let reply = request(
        &mut socket,
        12,
        "pullRequests.update",
        reference(42, json!({ "title": "New title", "body": "New body" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("pr edit 42 --title=New title"), "{}", captured("args.log"));
    assert!(captured("body.log").contains("New body"), "{}", captured("body.log"));
    let reply = request(
        &mut socket,
        13,
        "pullRequests.update",
        reference(42, json!({ "title": "X", "maintainerCanModify": true })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Comment via pr comment --body-file.
    let reply = request(
        &mut socket,
        14,
        "pullRequests.comment",
        reference(42, json!({ "body": "Nice work" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(captured("args.log").contains("pr comment 42"), "{}", captured("args.log"));
    assert!(captured("body.log").contains("Nice work"), "{}", captured("body.log"));

    drop(socket);
    serve.abort();
    Ok(())
}

/// Bitbucket detail/checks/summary/preview/listStats over a real
/// websocket against a loopback Bitbucket REST fixture.
#[cfg(unix)]
#[tokio::test]
async fn bitbucket_detail_checks_and_summary_over_websocket_with_loopback_fixture() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    struct BitbucketBaseGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl BitbucketBaseGuard {
        fn set(value: &str) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_BITBUCKET_API_BASE_URL");
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe { std::env::set_var("WORKBENCH_BITBUCKET_API_BASE_URL", value) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for BitbucketBaseGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("WORKBENCH_BITBUCKET_API_BASE_URL", value),
                    None => std::env::remove_var("WORKBENCH_BITBUCKET_API_BASE_URL"),
                }
            }
        }
    }

    let bitbucket_recorded: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let bitbucket_router = axum::Router::new()
        .route(
            "/repositories/{ws}/{slug}/pullrequests/{id}/merge",
            axum::routing::post(
                |axum::extract::Extension(rec): axum::extract::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >,
                 axum::extract::Json(body): axum::extract::Json<Value>| async move {
                    rec.lock().unwrap().push(format!("POST merge {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/repositories/{ws}/{slug}/pullrequests/{id}/decline",
            axum::routing::post(
                |axum::extract::Extension(rec): axum::extract::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >| async move {
                    rec.lock().unwrap().push("POST decline".to_string());
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/repositories/{ws}/{slug}/pullrequests/{id}/comments",
            axum::routing::post(
                |axum::extract::Extension(rec): axum::extract::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >,
                 axum::extract::Json(body): axum::extract::Json<Value>| async move {
                    rec.lock().unwrap().push(format!("POST comments {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/repositories/{ws}/{slug}/pullrequests/{id}/diffstat",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!({
                    "values": [
                        { "lines_added": 40, "lines_removed": 10 },
                        { "lines_added": 15, "lines_removed": 2 }
                    ]
                }))
            }),
        )
        .route(
            "/repositories/{ws}/{slug}/commit/{sha}/statuses",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!({
                    "values": [
                        { "key": "ci/build", "state": "SUCCESSFUL", "name": "build", "url": "https://ci.example/1" },
                        { "key": "ci/lint", "state": "FAILED", "name": "lint", "url": "https://ci.example/2" }
                    ]
                }))
            }),
        )
        .route(
            "/repositories/{ws}/{slug}/pullrequests/{id}",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!({
                    "id": 42,
                    "title": "Bitbucket PR work",
                    "description": "PR body text",
                    "state": "OPEN",
                    "draft": false,
                    "author": { "nickname": "hubot", "display_name": "Hubot" },
                    "reviewers": [{ "nickname": "mona", "display_name": "Mona" }],
                    "created_on": "2026-12-01T10:00:00Z",
                    "updated_on": "2026-12-03T10:00:00Z",
                    "source": { "branch": { "name": "fix/frob" }, "commit": { "hash": "head42" } },
                    "destination": { "branch": { "name": "main" }, "commit": { "hash": "base1" } }
                }))
            })
            .put(
                |axum::extract::Extension(rec): axum::extract::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >,
                 axum::extract::Json(body): axum::extract::Json<Value>| async move {
                    rec.lock().unwrap().push(format!("PUT pr {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/repositories/{ws}/{slug}",
            axum::routing::get(|_: axum::extract::Path<(String, String)>| async {
                axum::Json(json!({ "permissions": { "read": true, "write": true, "admin": false } }))
            }),
        )
        .layer(axum::Extension(bitbucket_recorded.clone()));
    let bitbucket_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let bitbucket_port = bitbucket_listener.local_addr()?.port();
    let bitbucket_serve = tokio::spawn(async move {
        let _ = axum::serve(bitbucket_listener, bitbucket_router).await;
    });
    let _base_guard =
        BitbucketBaseGuard::set(&format!("http://127.0.0.1:{bitbucket_port}"));

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://bitbucket.org/acme/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let reference = json!({
        "projectId": project.id.to_string(),
        "repository": "acme/repo",
        "number": 42,
    });

    let reply = request(&mut socket, 1, "pullRequests.detail", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["provider"], "bitbucket", "{detail}");
    assert_eq!(detail["additions"], 55);
    assert_eq!(detail["deletions"], 12);
    assert_eq!(detail["changedFiles"], 2);
    assert_eq!(detail["headSha"], "head42");
    assert_eq!(detail["capabilities"]["actions"], json!(["merge", "close"]));
    assert!(detail["viewerPermissions"]["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("merge")));
    assert_eq!(detail["reviewers"][0]["login"], "mona");
    assert_eq!(detail["checksState"], "failing");
    assert_eq!(detail["checks"].as_array().unwrap().len(), 2);

    let reply = request(&mut socket, 2, "pullRequests.checks", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "failing", "{reply}");
    assert_eq!(reply["exit"]["value"]["checks"][1]["status"], "failure");

    let reply = request(&mut socket, 3, "pullRequests.summary", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["provider"], "bitbucket");
    assert_eq!(reply["exit"]["value"]["additions"], 55);
    assert_eq!(reply["exit"]["value"]["changedFiles"], 2);

    let reply = request(&mut socket, 4, "pullRequests.preview", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["createdAt"], "2026-12-01T10:00:00Z", "{reply}");
    assert!(reply["exit"]["value"].get("additions").is_none());

    let reply = request(
        &mut socket,
        5,
        "pullRequests.listStats",
        json!({ "refs": [reference] }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stats = &reply["exit"]["value"]["stats"];
    assert_eq!(stats.as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(stats[0]["additions"], 55);
    assert_eq!(stats[0]["deletions"], 12);

    // Writes: merge with strategy, decline, partial PUT update, comment.
    let with_action = |action: &str, extra: Value| {
        let mut value = reference.clone();
        value["action"] = json!(action);
        value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        value
    };
    let reply = request(
        &mut socket,
        6,
        "pullRequests.runAction",
        with_action("merge", json!({ "mergeMethod": "squash" })),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        7,
        "pullRequests.runAction",
        with_action("close", json!({})),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(
        &mut socket,
        8,
        "pullRequests.runAction",
        with_action("draft", json!({})),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    let recorded = bitbucket_recorded.lock().unwrap().clone();
    let recorded_text = recorded.join("\n");
    assert!(recorded_text.contains("POST merge"), "{recorded_text}");
    assert!(recorded_text.contains("\"merge_strategy\":\"squash\""), "{recorded_text}");
    assert!(recorded_text.contains("POST decline"), "{recorded_text}");
    assert!(!recorded_text.contains("POST merge") || !recorded_text.contains("draft"), "{recorded_text}");

    let mut update_payload = reference.clone();
    update_payload["title"] = json!("Renamed work");
    let reply = request(&mut socket, 9, "pullRequests.update", update_payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut comment_payload = reference.clone();
    comment_payload["body"] = json!("Nice work");
    let reply = request(&mut socket, 10, "pullRequests.comment", comment_payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let recorded_text = bitbucket_recorded.lock().unwrap().join("\n");
    assert!(recorded_text.contains("PUT pr"), "{recorded_text}");
    assert!(recorded_text.contains("\"title\":\"Renamed work\""), "{recorded_text}");
    assert!(!recorded_text.contains("description"), "title-only PUT: {recorded_text}");
    assert!(recorded_text.contains("POST comments"), "{recorded_text}");
    assert!(recorded_text.contains("Nice work"), "{recorded_text}");

    drop(socket);
    serve.abort();
    bitbucket_serve.abort();
    Ok(())
}

/// Azure DevOps detail/summary/preview over a real websocket against a
/// loopback Azure REST fixture. Counts stay zero (Azure has no
/// additions API) and checks stay empty (policy evaluations not read).
#[cfg(unix)]
#[tokio::test]
async fn azure_detail_and_summary_over_websocket_with_loopback_fixture() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    struct AzureBaseGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl AzureBaseGuard {
        fn set(value: &str) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_AZURE_DEVOPS_BASE_URL");
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe { std::env::set_var("WORKBENCH_AZURE_DEVOPS_BASE_URL", value) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for AzureBaseGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("WORKBENCH_AZURE_DEVOPS_BASE_URL", value),
                    None => std::env::remove_var("WORKBENCH_AZURE_DEVOPS_BASE_URL"),
                }
            }
        }
    }

    let azure_recorded: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let azure_router = axum::Router::new()
        .route(
            "/_apis/profile/profiles/me",
            axum::routing::get(|| async {
                axum::Json(json!({ "id": "user-1", "displayName": "Hubot" }))
            }),
        )
        .route(
            "/{project}/_apis/git/repositories/{repo}/pullrequests/{id}",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!({
                    "pullRequestId": 42,
                    "title": "Azure PR work",
                    "description": "PR body text",
                    "status": "active",
                    "isDraft": false,
                    "mergeStatus": "succeeded",
                    "creationDate": "2026-12-01T10:00:00Z",
                    "closedDate": null,
                    "createdBy": { "displayName": "Hubot", "uniqueName": "hubot@example.com" },
                    "reviewers": [{ "displayName": "Mona", "uniqueName": "mona@example.com", "vote": 10 }],
                    "sourceRefName": "refs/heads/fix/frob",
                    "targetRefName": "refs/heads/main",
                    "lastMergeSourceCommit": { "commitId": "head42" },
                    "labels": [{ "name": "bug" }]
                }))
            })
            .patch(
                |axum::extract::Extension(rec): axum::extract::Extension<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                >,
                 axum::extract::Json(body): axum::extract::Json<Value>| async move {
                    rec.lock().unwrap().push(format!("PATCH pr {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .layer(axum::Extension(azure_recorded.clone()));
    let azure_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let azure_port = azure_listener.local_addr()?.port();
    let azure_serve = tokio::spawn(async move {
        let _ = axum::serve(azure_listener, azure_router).await;
    });
    let _base_guard = AzureBaseGuard::set(&format!("http://127.0.0.1:{azure_port}"));

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &[
            "remote",
            "add",
            "origin",
            "https://dev.azure.com/acme/Web/_git/repo",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let reference = json!({
        "projectId": project.id.to_string(),
        "repository": "Web/repo",
        "number": 42,
    });

    let reply = request(&mut socket, 1, "pullRequests.detail", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["provider"], "azure-devops", "{detail}");
    assert_eq!(detail["headBranch"], "fix/frob");
    assert_eq!(detail["baseBranch"], "main");
    assert_eq!(detail["headSha"], "head42");
    assert_eq!(detail["capabilities"]["mergeMethods"], json!(["merge", "squash"]));
    assert_eq!(detail["capabilities"]["comment"], false);
    assert_eq!(detail["reviewers"][0]["login"], "mona@example.com");
    assert_eq!(detail["checks"], json!([]));

    let reply = request(&mut socket, 2, "pullRequests.summary", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["provider"], "azure-devops");
    assert_eq!(reply["exit"]["value"]["headSha"], "head42");
    assert_eq!(reply["exit"]["value"]["additions"], 0);

    let reply = request(&mut socket, 3, "pullRequests.preview", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["createdAt"], "2026-12-01T10:00:00Z", "{reply}");

    // Writes: merge/close/reopen/draft status PATCHes, auto-complete
    // via the profile id, and title update.
    let with_action = |action: &str, extra: Value| {
        let mut value = reference.clone();
        value["action"] = json!(action);
        value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        value
    };
    for (id, action, extra) in [
        (4, "merge", json!({ "mergeMethod": "squash" })),
        (5, "close", json!({})),
        (6, "reopen", json!({})),
        (7, "draft", json!({})),
        (8, "ready", json!({})),
        (9, "enable-auto-merge", json!({ "mergeMethod": "squash" })),
        (10, "disable-auto-merge", json!({})),
    ] {
        let reply = request(
            &mut socket,
            id,
            "pullRequests.runAction",
            with_action(action, extra),
        )
        .await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    }
    let recorded_text = azure_recorded.lock().unwrap().join("\n");
    assert!(recorded_text.contains("\"status\":\"completed\""), "{recorded_text}");
    assert!(recorded_text.contains("\"squashMerge\":true"), "{recorded_text}");
    assert!(recorded_text.contains("\"status\":\"abandoned\""), "{recorded_text}");
    assert!(recorded_text.contains("\"status\":\"active\""), "{recorded_text}");
    assert!(recorded_text.contains("\"isDraft\":true"), "{recorded_text}");
    assert!(recorded_text.contains("\"isDraft\":false"), "{recorded_text}");
    assert!(recorded_text.contains("\"autoCompleteSetBy\":{\"id\":\"user-1\"}"), "{recorded_text}");
    assert!(recorded_text.contains("\"autoCompleteSetBy\":null"), "{recorded_text}");

    let reply = request(
        &mut socket,
        11,
        "pullRequests.runAction",
        with_action("revert", json!({})),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("unsupported"), "{reply}");

    // Upstream's Azure driver reports comment: false and refuses the
    // comment operation outright; this port refuses the same way rather
    // than inventing thread creation upstream does not have.
    let mut comment_payload = reference.clone();
    comment_payload["body"] = json!("Azure PR note");
    let reply = request(&mut socket, 13, "pullRequests.comment", comment_payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("unsupported provider"), "{reply}");

    let mut update_payload = reference.clone();
    update_payload["title"] = json!("Renamed Azure work");
    let reply = request(&mut socket, 12, "pullRequests.update", update_payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let recorded_text = azure_recorded.lock().unwrap().join("\n");
    assert!(recorded_text.contains("\"title\":\"Renamed Azure work\""), "{recorded_text}");

    drop(socket);
    serve.abort();
    azure_serve.abort();
    Ok(())
}

/// `sourceControl.starred`/`sourceControl.star` happy paths over a real
/// websocket with a fixture `gh` (starred check and star write).
#[cfg(unix)]
#[tokio::test]
async fn source_control_starred_and_star_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
if [ "$1" = "api" ] && [ "$2" = "user/starred/example/repo" ]; then
  case "$4" in
    GET) printf '{"starred_at":"2026-12-01T10:00:00Z"}\n'; exit 0 ;;
    PUT) printf '{}\n'; exit 0 ;;
  esac
fi
if [ "$1" = "api" ] && [ "$2" = "user/starred/example/unstarred" ]; then
  echo "gh: Not Found (HTTP 404)" >&2; exit 1
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let starred = |repository: &str| {
        json!({ "provider": "github", "host": "github.com", "repository": repository })
    };
    let reply = request(&mut socket, 1, "sourceControl.starred", starred("example/repo")).await?;
    assert_eq!(reply["exit"]["value"], true, "{reply}");
    let reply = request(&mut socket, 2, "sourceControl.starred", starred("example/unstarred")).await?;
    assert_eq!(reply["exit"]["value"], false, "{reply}");
    let reply = request(&mut socket, 3, "sourceControl.star", starred("example/repo")).await?;
    assert_eq!(reply["exit"]["value"], true, "{reply}");
    // Non-GitHub providers cannot say (upstream registers no star driver there).
    let reply = request(
        &mut socket,
        4,
        "sourceControl.starred",
        json!({ "provider": "gitlab", "host": "gitlab.com", "repository": "example/repo" }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"], false, "{reply}");

    drop(socket);
    serve.abort();
    Ok(())
}

/// GitLab detail/checks/summary depth over a real websocket against a
/// loopback GitLab REST fixture (base URL overridden to the fixture
/// server, origin remote pointing at the same authority).
#[cfg(unix)]
#[tokio::test]
async fn gitlab_detail_checks_and_summary_over_websocket_with_loopback_fixture() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    struct GitlabBaseGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl GitlabBaseGuard {
        fn set(value: &str) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_GITLAB_BASE_URL");
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe { std::env::set_var("WORKBENCH_GITLAB_BASE_URL", value) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for GitlabBaseGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("WORKBENCH_GITLAB_BASE_URL", value),
                    None => std::env::remove_var("WORKBENCH_GITLAB_BASE_URL"),
                }
            }
        }
    }

    // Loopback GitLab REST fixture: one MR detail shape, success for
    // iid 42 and a merged/failed-pipeline variant for iid 43. Write
    // calls are recorded for assertions.
    let gitlab_records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let gitlab_router = axum::Router::new()
        .route(
            "/api/v4/projects/{project}/merge_requests/{iid}/merge",
            axum::routing::put(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_project, iid)): axum::extract::Path<(String, String)>,
                    axum::Json(body): axum::Json<Value>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("merge {iid} {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v4/projects/{project}/merge_requests/{iid}/notes",
            axum::routing::post(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_project, iid)): axum::extract::Path<(String, String)>,
                    axum::Json(body): axum::Json<Value>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("note {iid} {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v4/projects/{project}/merge_requests/{iid}",
        axum::routing::get(
            |axum::extract::Path((_project, iid)): axum::extract::Path<(String, String)>| async move {
                let (state, status, can_merge, merged_at) = if iid == "43" {
                    ("merged", "failed", false, Some("2026-12-05T10:00:00Z"))
                } else {
                    ("opened", "success", true, None)
                };
                axum::Json(json!({
                    "iid": iid.parse::<i64>().unwrap_or(0),
                    "title": "GitLab MR work",
                    "web_url": format!("https://gitlab.example.com/group/repo/-/merge_requests/{iid}"),
                    "state": state,
                    "draft": false,
                    "description": "MR body text",
                    "author": { "username": "hubot", "name": "Hubot" },
                    "reviewers": [{ "username": "mona", "name": "Mona" }],
                    "labels": ["bug"],
                    "created_at": "2026-12-01T10:00:00Z",
                    "updated_at": "2026-12-03T10:00:00Z",
                    "source_branch": "fix/frob",
                    "target_branch": "main",
                    "merge_status": "can_be_merged",
                    "detailed_merge_status": "mergeable",
                    "sha": "abc123def456",
                    "merged_at": merged_at,
                    "closed_at": null,
                    "changes_count": "4",
                    "diff_stats": { "additions": 120, "deletions": 30 },
                    "head_pipeline": {
                        "id": 99,
                        "status": status,
                        "source": "push",
                        "web_url": "https://gitlab.example.com/group/repo/-/pipelines/99"
                    },
                    "user": { "can_merge": can_merge }
                }))
            },
        ).put(
            |axum::extract::State(records): axum::extract::State<
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                axum::extract::Path((_project, iid)): axum::extract::Path<(String, String)>,
                axum::Json(body): axum::Json<Value>| async move {
                records
                    .lock()
                    .unwrap()
                    .push(format!("put {iid} {body}"));
                axum::Json(json!({}))
            },
        ),
        )
        .with_state(gitlab_records.clone());
    let gitlab_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gitlab_port = gitlab_listener.local_addr()?.port();
    let gitlab_serve = tokio::spawn(async move {
        let _ = axum::serve(gitlab_listener, gitlab_router).await;
    });
    let _base_guard =
        GitlabBaseGuard::set(&format!("http://127.0.0.1:{gitlab_port}"));

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &[
            "remote",
            "add",
            "origin",
            &format!("http://127.0.0.1:{gitlab_port}/group/repo.git"),
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let reference = |number: i64| {
        json!({
            "projectId": project.id.to_string(),
            "repository": "group/repo",
            "number": number,
        })
    };

    // Detail: real counts, reviewers, pipeline check, capabilities.
    let reply = request(&mut socket, 1, "pullRequests.detail", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["provider"], "gitlab", "{detail}");
    assert_eq!(detail["additions"], 120);
    assert_eq!(detail["deletions"], 30);
    assert_eq!(detail["changedFiles"], 4);
    assert_eq!(detail["body"], "MR body text");
    assert_eq!(detail["headSha"], "abc123def456");
    assert_eq!(detail["capabilities"]["referenceSigils"], json!(["#", "!"]));
    assert_eq!(detail["capabilities"]["viewedFiles"], "environment");
    assert!(detail["viewerPermissions"]["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("merge")));
    assert_eq!(detail["viewerPermissions"]["updateMethods"], json!(["rebase"]));
    assert_eq!(detail["mergeCapabilities"]["merge"], true);
    assert_eq!(detail["reviewers"][0]["login"], "mona");
    assert_eq!(detail["labels"][0]["name"], "bug");
    assert_eq!(detail["checks"][0]["name"], "Pipeline");
    assert_eq!(detail["checks"][0]["status"], "success");
    assert_eq!(detail["checksState"], "passing");

    // Checks RPC: pipeline row + roll-up.
    let reply = request(&mut socket, 2, "pullRequests.checks", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "passing", "{reply}");
    assert_eq!(reply["exit"]["value"]["checks"][0]["status"], "success");

    // Summary: counts + roll-up without the detail-only fields.
    let reply = request(&mut socket, 3, "pullRequests.summary", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["provider"], "gitlab");
    assert_eq!(reply["exit"]["value"]["additions"], 120);
    assert_eq!(reply["exit"]["value"]["changedFiles"], 4);
    assert_eq!(reply["exit"]["value"]["checksState"], "passing");
    assert_eq!(reply["exit"]["value"]["headSha"], "abc123def456");

    // Merged MR with a failed pipeline and no merge permission.
    let reply = request(&mut socket, 4, "pullRequests.detail", reference(43)).await?;
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["state"], "merged", "{detail}");
    assert_eq!(detail["mergedAt"], "2026-12-05T10:00:00Z");
    assert_eq!(detail["checksState"], "failing");
    assert_eq!(detail["mergeCapabilities"]["merge"], false);
    assert!(!detail["viewerPermissions"]["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("merge")));

    // Preview carries only the preview subset.
    let reply = request(&mut socket, 5, "pullRequests.preview", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let preview = &reply["exit"]["value"];
    assert_eq!(preview["createdAt"], "2026-12-01T10:00:00Z", "{preview}");
    assert!(preview.get("additions").is_none(), "{preview}");
    assert!(preview.get("observedAt").is_none(), "{preview}");

    // ListStats reads the same MR diff stats.
    let reply = request(
        &mut socket,
        6,
        "pullRequests.listStats",
        json!({ "refs": [reference(42)] }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stats = &reply["exit"]["value"]["stats"];
    assert_eq!(stats.as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(stats[0]["additions"], 120);
    assert_eq!(stats[0]["deletions"], 30);

    // Write actions record against the REST fixture.
    let mut payload = reference(42);
    payload["action"] = json!("merge");
    payload["mergeMethod"] = json!("squash");
    let reply = request(&mut socket, 7, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference(42);
    payload["action"] = json!("draft");
    let reply = request(&mut socket, 8, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference(42);
    payload["title"] = json!("Renamed MR");
    let reply = request(&mut socket, 9, "pullRequests.update", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference(42);
    payload["body"] = json!("MR note");
    let reply = request(&mut socket, 10, "pullRequests.comment", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let recorded = gitlab_records.lock().unwrap().join("\n");
    assert!(recorded.contains("merge 42") && recorded.contains("\"squash\":true"), "{recorded}");
    assert!(recorded.contains("\"title\":\"Draft: GitLab MR work\""), "{recorded}");
    assert!(recorded.contains("\"title\":\"Renamed MR\""), "{recorded}");
    assert!(recorded.contains("note 42") && recorded.contains("MR note"), "{recorded}");

    drop(socket);
    serve.abort();
    gitlab_serve.abort();
    Ok(())
}

/// Forgejo detail/checks/summary/preview/listStats over a real
/// websocket against a loopback Forgejo REST fixture.
#[cfg(unix)]
#[tokio::test]
async fn forgejo_detail_checks_and_summary_over_websocket_with_loopback_fixture() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    struct ForgejoBaseGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl ForgejoBaseGuard {
        fn set(value: &str) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_FORGEJO_BASE_URL");
            // SAFETY: the env lock serializes env mutation in this binary.
            unsafe { std::env::set_var("WORKBENCH_FORGEJO_BASE_URL", value) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for ForgejoBaseGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("WORKBENCH_FORGEJO_BASE_URL", value),
                    None => std::env::remove_var("WORKBENCH_FORGEJO_BASE_URL"),
                }
            }
        }
    }

    let forgejo_records = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let forgejo_router = axum::Router::new()
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{index}/merge",
            axum::routing::post(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_owner, _repo, index)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>,
                    axum::Json(body): axum::Json<Value>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("merge POST {index} {body}"));
                    axum::Json(json!({ "merged": true }))
                },
            )
            .delete(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_owner, _repo, index)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("merge DELETE {index}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{index}/update",
            axum::routing::post(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_owner, _repo, index)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>,
                    axum::extract::Query(query): axum::extract::Query<
                        std::collections::HashMap<String, String>,
                    >| async move {
                    records.lock().unwrap().push(format!(
                        "update {index} style={}",
                        query.get("style").map(String::as_str).unwrap_or_default()
                    ));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/issues/{index}/comments",
            axum::routing::post(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_owner, _repo, index)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>,
                    axum::Json(body): axum::Json<Value>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("comment {index} {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/pulls/{index}",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!({
                    "number": 42,
                    "title": "Forgejo PR work",
                    "html_url": "https://forgejo.example.com/acme/web/pulls/42",
                    "state": "open",
                    "draft": false,
                    "body": "PR body text",
                    "user": { "login": "hubot" },
                    "labels": [{ "name": "bug" }],
                    "mergeable": true,
                    "base": { "ref": "main", "sha": "base1" },
                    "head": { "ref": "fix/frob", "sha": "head42" },
                    "created_at": "2026-12-01T10:00:00Z",
                    "updated_at": "2026-12-03T10:00:00Z",
                    "additions": 55,
                    "deletions": 12,
                    "changed_files": 3,
                    "merged_at": null,
                    "requested_reviewers": [{ "login": "mona" }],
                    "merge_base": "base1"
                }))
            }).patch(
                |axum::extract::State(records): axum::extract::State<
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
                    axum::extract::Path((_owner, _repo, index)): axum::extract::Path<(
                        String,
                        String,
                        String,
                    )>,
                    axum::Json(body): axum::Json<Value>| async move {
                    records
                        .lock()
                        .unwrap()
                        .push(format!("patch {index} {body}"));
                    axum::Json(json!({}))
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}/statuses/{sha}",
            axum::routing::get(|_: axum::extract::Path<(String, String, String)>| async {
                axum::Json(json!([
                    { "id": 1, "context": "ci", "status": "failure", "description": "build broke", "target_url": "https://ci.example/1", "updated_at": "2026-12-01T09:00:00Z" },
                    { "id": 2, "context": "ci", "status": "success", "description": "fixed", "target_url": "https://ci.example/2", "updated_at": "2026-12-02T09:00:00Z" },
                    { "id": 3, "context": "lint", "status": "warning", "description": "style nits", "target_url": null, "updated_at": "2026-12-02T10:00:00Z" }
                ]))
            }),
        )
        .route(
            "/api/v1/repos/{owner}/{repo}",
            axum::routing::get(|_: axum::extract::Path<(String, String)>| async {
                axum::Json(json!({
                    "archived": false,
                    "permissions": { "admin": false, "push": true, "pull": true },
                    "allow_merge_commits": true,
                    "allow_squash_merge": true,
                    "allow_rebase": true,
                    "allow_rebase_update": true,
                    "default_delete_branch_after_merge": true
                }))
            }),
        )
        .route(
            "/api/v1/user",
            axum::routing::get(|| async { axum::Json(json!({ "login": "octocat" })) }),
        )
        .with_state(forgejo_records.clone());
    let forgejo_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let forgejo_port = forgejo_listener.local_addr()?.port();
    let forgejo_serve = tokio::spawn(async move {
        let _ = axum::serve(forgejo_listener, forgejo_router).await;
    });
    let _base_guard =
        ForgejoBaseGuard::set(&format!("http://127.0.0.1:{forgejo_port}"));

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &[
            "remote",
            "add",
            "origin",
            &format!("http://127.0.0.1:{forgejo_port}/acme/web.git"),
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let reference = json!({
        "projectId": project.id.to_string(),
        "repository": "acme/web",
        "number": 42,
    });

    let reply = request(&mut socket, 1, "pullRequests.detail", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let detail = &reply["exit"]["value"];
    assert_eq!(detail["provider"], "forgejo", "{detail}");
    assert_eq!(detail["additions"], 55);
    assert_eq!(detail["deletions"], 12);
    assert_eq!(detail["changedFiles"], 3);
    assert_eq!(detail["headSha"], "head42");
    assert_eq!(detail["baseComparison"], "up-to-date");
    assert_eq!(detail["capabilities"]["search"], false);
    assert_eq!(detail["capabilities"]["mergeMethods"], json!(["merge", "squash", "rebase", "fast-forward"]));
    assert!(detail["viewerPermissions"]["actions"]
        .as_array()
        .unwrap()
        .contains(&json!("merge")));
    assert_eq!(detail["viewerPermissions"]["updateMethods"], json!(["merge", "rebase"]));
    assert_eq!(detail["mergeCapabilities"]["fast-forward"], false);
    assert_eq!(detail["reviewers"][0]["login"], "mona");
    // Statuses deduped by context keeping the latest row; warning = neutral.
    let checks = detail["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2, "{detail}");
    assert_eq!(checks[0]["name"], "lint");
    assert_eq!(checks[0]["status"], "neutral");
    assert_eq!(checks[1]["name"], "ci");
    assert_eq!(checks[1]["status"], "success");
    assert_eq!(detail["checksState"], "passing");

    let reply = request(&mut socket, 2, "pullRequests.checks", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["state"], "open", "{reply}");
    assert_eq!(reply["exit"]["value"]["checks"].as_array().unwrap().len(), 2);

    let reply = request(&mut socket, 3, "pullRequests.summary", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["additions"], 55);
    assert_eq!(reply["exit"]["value"]["headSha"], "head42");

    let reply = request(&mut socket, 4, "pullRequests.preview", reference.clone()).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["createdAt"], "2026-12-01T10:00:00Z", "{reply}");
    assert!(reply["exit"]["value"].get("additions").is_none());

    let reply = request(
        &mut socket,
        5,
        "pullRequests.listStats",
        json!({ "refs": [reference] }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stats = &reply["exit"]["value"]["stats"];
    assert_eq!(stats.as_array().unwrap().len(), 1, "{reply}");
    assert_eq!(stats[0]["additions"], 55);
    assert_eq!(stats[0]["deletions"], 12);

    // Write actions record against the REST fixture.
    let mut payload = reference.clone();
    payload["action"] = json!("merge");
    let reply = request(&mut socket, 6, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference.clone();
    payload["action"] = json!("close");
    let reply = request(&mut socket, 7, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference.clone();
    payload["title"] = json!("Renamed PR");
    let reply = request(&mut socket, 8, "pullRequests.update", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference.clone();
    payload["body"] = json!("PR note");
    let reply = request(&mut socket, 9, "pullRequests.comment", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let recorded = forgejo_records.lock().unwrap().join("\n");
    assert!(recorded.contains("merge POST 42") && recorded.contains("\"Do\":\"merge\""), "{recorded}");
    assert!(recorded.contains("\"delete_branch_after_merge\":true"), "{recorded}");
    assert!(recorded.contains("patch 42") && recorded.contains("\"state\":\"closed\""), "{recorded}");
    assert!(recorded.contains("\"title\":\"Renamed PR\""), "{recorded}");
    assert!(recorded.contains("comment 42") && recorded.contains("PR note"), "{recorded}");

    // Auto-merge arm carries the expected head; disable deletes the
    // scheduled merge; update-branch posts the requested style.
    let mut payload = reference.clone();
    payload["action"] = json!("enable-auto-merge");
    payload["expectedHeadSha"] = json!("head42");
    let reply = request(&mut socket, 10, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference.clone();
    payload["action"] = json!("disable-auto-merge");
    let reply = request(&mut socket, 11, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let mut payload = reference.clone();
    payload["action"] = json!("update-branch");
    payload["updateMethod"] = json!("rebase");
    let reply = request(&mut socket, 12, "pullRequests.runAction", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let recorded = forgejo_records.lock().unwrap().join("\n");
    assert!(recorded.contains("\"merge_when_checks_succeed\":true"), "{recorded}");
    assert!(recorded.contains("\"head_commit_id\":\"head42\""), "{recorded}");
    assert!(recorded.contains("merge DELETE 42"), "{recorded}");
    assert!(recorded.contains("update 42 style=rebase"), "{recorded}");

    // Forgejo exposes no draft conversion or branch deletion, and stack
    // scope is GitHub-only: all refuse at the provider/service gate.
    for (id, extra) in [
        (13, json!({ "action": "draft" })),
        (14, json!({ "action": "delete-branch" })),
        (
            15,
            json!({
                "action": "merge", "stackNumber": 77,
                "expectedStackHeads": [{ "number": 42, "headSha": "head42" }],
            }),
        ),
    ] {
        let mut payload = reference.clone();
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let reply = request(&mut socket, id, "pullRequests.runAction", payload).await?;
        assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    }

    drop(socket);
    serve.abort();
    forgejo_serve.abort();
    Ok(())
}

/// Web forge panel action controls: the per-PR action form renders the
/// backend's action set and posts through the same dispatch as WS
/// `pullRequests.runAction` (fixture `gh` records the calls).
#[cfg(unix)]
#[tokio::test]
async fn forge_panel_action_controls_run_through_fixture_gh() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    let capture_dir = directory.path().join("capture");
    std::fs::create_dir_all(&capture_dir)?;
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{cap}/args.log"
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  printf '[{{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{{"login":"hubot"}},"headRefName":"fix/frob","baseRefName":"main","labels":[],"statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z"}}]\n'; exit 0;
fi
if [ "$1" = "pr" ]; then exit 0; fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
            cap = capture_dir.display(),
        ),
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Panel PRs".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let app = server.router();
    let action_path = format!("/thread/{}/source-control/action", thread.id);

    let page = text(get(&app, &format!("/thread/{}/source-control", thread.id)).await?).await?;
    assert!(page.contains(&action_path), "{page}");
    assert!(page.contains("Pull request actions"), "{page}");
    assert!(page.contains("<option value=\"close\">"), "{page}");
    assert!(page.contains("<option value=\"approve-workflows\">"), "{page}");
    assert!(page.contains("Run action"), "{page}");

    let response = form(&app, &action_path, "number=42&action=close&merge_method=merge".into()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await?;
    assert!(body.contains("Pull request action completed."), "{body}");
    let args = std::fs::read_to_string(capture_dir.join("args.log"))?;
    assert!(args.contains("pr close 42"), "{args}");

    let response = form(&app, &action_path, "number=42&action=merge&merge_method=squash".into()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let args = std::fs::read_to_string(capture_dir.join("args.log"))?;
    assert!(args.contains("pr merge 42 --squash"), "{args}");

    let response = form(&app, &action_path, "number=42&action=bogus".into()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = text(response).await?;
    assert!(body.contains("Could not run the pull request action"), "{body}");
    Ok(())
}

/// `pullRequests.filterOptions` references + kind dispatch, and the
/// latest-reviews reviewDecision fallback on summary/list reads.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_filter_options_references_and_review_fallback_with_fixture_gh(
) -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
case "$2" in
  "repos/example/repo/stacks?pull_request=42") printf '[{"number":77,"html_url":"https://github.com/example/repo/stacks/77","base":"main","pull_requests":[]}]\n'; exit 0 ;;
  "repos/example/repo/stacks/77") printf '{"id":77,"number":77,"html_url":"https://github.com/example/repo/stacks/77","base":{"ref":"main"},"pull_requests":[{"number":41,"title":"Base of stack","draft":false,"state":"open","merged_at":null,"head":{"ref":"base-branch","sha":"sha41"}},{"number":42,"title":"Fix the frobnicate","draft":false,"state":"open","merged_at":null,"head":{"ref":"fix/frob","sha":"abc123"}}]}\n'; exit 0 ;;
  "repos/example/repo/stacks?pull_request=43") echo "gh: Not Found (HTTP 404)" >&2; exit 1 ;;
esac
if [ "$1" = "api" ] && [ "$2" = "user" ]; then
  printf '{"id":12345,"login":"octocat"}\n'; exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  cat <<'JSON'
[{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"fix/frob","baseRefName":"main","labels":[{"name":"bug"}],"statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z","reviewRequests":[],"latestReviews":[{"state":"APPROVED","author":{"login":"mona"}}]},{"number":43,"title":"Needs changes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"needs","baseRefName":"main","labels":[],"reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","reviewRequests":[],"latestReviews":[{"state":"CHANGES_REQUESTED","author":{"login":"mona"}}]}]
JSON
  exit 0
fi
if [ "$1" = "issue" ] && [ "$2" = "list" ]; then
  cat <<'JSON'
[{"number":3,"title":"Something is broken","url":"https://github.com/example/repo/issues/3","state":"OPEN","author":{"login":"mona"},"labels":[],"createdAt":"2026-12-01T09:00:00Z","updatedAt":"2026-12-04T09:00:00Z","body":"it broke"}]
JSON
  exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  case "$3" in
    42) printf '{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"fix/frob","baseRefName":"main","headRefOid":"abc123","additions":10,"deletions":2,"changedFiles":1,"mergeable":"MERGEABLE","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z","closedAt":null,"mergedAt":null,"latestReviews":[{"state":"APPROVED","isMinimized":false}],"autoMergeRequest":{"mergeMethod":"SQUASH"}}\n'; exit 0 ;;
    43) printf '{"number":43,"title":"Needs changes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"needs","baseRefName":"main","headRefOid":"def456","additions":5,"deletions":1,"changedFiles":1,"reviewDecision":"REVIEW_REQUIRED","mergeable":"MERGEABLE","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","closedAt":null,"mergedAt":null,"latestReviews":[{"state":"CHANGES_REQUESTED","isMinimized":false}]}\n'; exit 0 ;;
  esac
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }
    let scope = json!({ "projectId": project.id.to_string() });
    let reference = |number: i64| {
        json!({
            "projectId": project.id.to_string(),
            "repository": "example/repo",
            "number": number,
        })
    };

    // References: PRs and issues, newest first, kind-dispatched.
    let mut payload = scope.clone();
    payload["kind"] = json!("references");
    let reply = request(&mut socket, 1, "pullRequests.filterOptions", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["labels"], json!([]));
    assert_eq!(value["authors"], json!([]));
    let refs = value["references"].as_array().unwrap();
    assert_eq!(refs.len(), 3, "{value}");
    assert_eq!(refs[0]["reference"], "#3");
    assert_eq!(refs[0]["kind"], "issue");
    assert_eq!(refs[1]["reference"], "#42");
    assert_eq!(refs[1]["kind"], "change-request");
    assert_eq!(refs[1]["state"], "open");
    assert!(refs[0].get("_updatedAt").is_none(), "sort key must not leak: {refs:?}");

    let mut payload = scope.clone();
    payload["kind"] = json!("references");
    payload["query"] = json!("frobnicate");
    let reply = request(&mut socket, 2, "pullRequests.filterOptions", payload).await?;
    let refs = reply["exit"]["value"]["references"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{reply}");
    assert_eq!(refs[0]["number"], 42);

    let mut payload = scope.clone();
    payload["kind"] = json!("references");
    payload["query"] = json!("3");
    let reply = request(&mut socket, 3, "pullRequests.filterOptions", payload).await?;
    let refs = reply["exit"]["value"]["references"].as_array().unwrap();
    assert_eq!(refs.len(), 1, "{reply}");
    assert_eq!(refs[0]["kind"], "issue");

    // Labels/authors kinds populate only their own slice.
    let mut payload = scope.clone();
    payload["kind"] = json!("labels");
    let reply = request(&mut socket, 4, "pullRequests.filterOptions", payload).await?;
    let value = &reply["exit"]["value"];
    assert_eq!(value["labels"][0]["name"], "bug");
    assert_eq!(value["references"], json!([]));
    let mut payload = scope.clone();
    payload["kind"] = json!("authors");
    let reply = request(&mut socket, 5, "pullRequests.filterOptions", payload).await?;
    let value = &reply["exit"]["value"];
    assert_eq!(value["authors"][0]["login"], "hubot");
    assert_eq!(value["labels"], json!([]));

    let mut payload = scope.clone();
    payload["kind"] = json!("bogus");
    let reply = request(&mut socket, 6, "pullRequests.filterOptions", payload).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Review-decision fallback on summary and list reads.
    let reply = request(&mut socket, 7, "pullRequests.summary", reference(42)).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["reviewDecision"], "approved", "{reply}");
    assert_eq!(reply["exit"]["value"]["autoMergeEnabled"], true, "{reply}");
    assert_eq!(reply["exit"]["value"]["autoMergeMethod"], "squash", "{reply}");
    assert_eq!(
        reply["exit"]["value"]["stack"],
        json!({ "number": 77, "position": 2, "size": 2, "base": "main" }),
        "{reply}"
    );
    let reply = request(&mut socket, 8, "pullRequests.summary", reference(43)).await?;
    assert_eq!(reply["exit"]["value"]["reviewDecision"], "changes-requested", "{reply}");
    assert_eq!(reply["exit"]["value"]["autoMergeEnabled"], false, "{reply}");
    assert_eq!(reply["exit"]["value"]["stack"], Value::Null, "{reply}");
    let mut payload = scope.clone();
    payload["state"] = json!("open");
    let reply = request(&mut socket, 9, "pullRequests.list", payload).await?;
    let entries = reply["exit"]["value"]["entries"].as_array().unwrap();
    assert_eq!(entries[0]["reviewDecision"], "approved", "{reply}");
    assert_eq!(entries[1]["reviewDecision"], "changes-requested", "{reply}");

    drop(socket);
    serve.abort();
    Ok(())
}

/// `pullRequests.list` depth: state-aware GitHub listing, viewer
/// resolution, involvement (authored/reviewing), row filters
/// (draft/review/checks/labels/author), entry completeness and
/// cursor paging over a real websocket with a fixture `gh`.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_list_state_involvement_filters_and_cursors_with_fixture_gh() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
    }

    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
state="open"
for a in "$@"; do case "$a" in --state=*) state=${a#--state=} ;; esac; done
if [ "$1" = "api" ] && [ "$2" = "user" ]; then
  printf '{"id":12345,"login":"octocat"}\n'; exit 0
fi
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  case "$state" in
    open) cat <<'JSON'
[{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"fix/frob","baseRefName":"main","labels":[{"name":"bug"},{"name":"priority"}],"reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z","reviewRequests":[],"latestReviews":[]},{"number":43,"title":"Needs your eyes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"eyes","baseRefName":"main","labels":[],"statusCheckRollup":[{"__typename":"StatusContext","name":"lint","state":"FAILURE"}],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","reviewRequests":["octocat"],"latestReviews":[]},{"number":44,"title":"Reviewed by you","url":"https://github.com/example/repo/pull/44","state":"OPEN","isDraft":true,"author":{"login":"mona"},"headRefName":"reviewed","baseRefName":"main","labels":[{"name":"enhancement"}],"reviewDecision":"APPROVED","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-01T10:00:00Z","reviewRequests":[],"latestReviews":[{"author":{"login":"octocat"}}]}]
JSON
      exit 0 ;;
    closed) cat <<'JSON'
[{"number":7,"title":"Closed cleanup","url":"https://github.com/example/repo/pull/7","state":"CLOSED","isDraft":false,"author":{"login":"hubot"},"headRefName":"cleanup","baseRefName":"main","labels":[],"createdAt":"2026-11-01T10:00:00Z","updatedAt":"2026-11-02T10:00:00Z","reviewRequests":[],"latestReviews":[]},{"number":9,"title":"Merged work","url":"https://github.com/example/repo/pull/9","state":"MERGED","isDraft":false,"author":{"login":"hubot"},"headRefName":"merged-work","baseRefName":"main","labels":[],"createdAt":"2026-11-01T10:00:00Z","updatedAt":"2026-11-03T10:00:00Z","reviewRequests":[],"latestReviews":[]}]
JSON
      exit 0 ;;
  esac
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    let mut next_id = 0i64;
    macro_rules! list {
        ($payload:expr) => {{
            next_id += 1;
            let payload: Value = $payload;
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({"_tag": "Request", "id": next_id, "tag": "pullRequests.list", "payload": payload, "headers": []})
                        .to_string()
                        .into(),
                ))
                .await?;
            let reply = recv_json(&mut socket).await?;
            assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
            reply["exit"]["value"].clone()
        }};
    }
    let numbers = |value: &Value| -> Vec<i64> {
        value["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["number"].as_i64().unwrap())
            .collect()
    };
    let base = json!({ "projectId": project.id.to_string() });

    // Open list: viewer resolved, complete entries, sorted newest first.
    let value = list!(base.clone());
    assert_eq!(numbers(&value), vec![42, 43, 44], "{value}");
    assert_eq!(value["viewers"]["github.com"], "octocat");
    assert_eq!(value["providers"][0]["configured"], true);
    let entries = value["entries"].as_array().unwrap();
    assert_eq!(entries[0]["labels"][0]["name"], "bug");
    assert_eq!(entries[0]["reviewDecision"], "review-required");
    assert_eq!(entries[0]["checksState"], "passing");
    assert_eq!(entries[0]["viewerReviewRequested"], false);
    assert_eq!(entries[1]["viewerReviewRequested"], true, "{value}");
    assert_eq!(entries[1]["checksState"], "failing");
    assert!(entries[0]["observedAt"].as_i64().unwrap() > 0);

    // State-aware listing.
    let mut payload = base.clone();
    payload["state"] = json!("closed");
    assert_eq!(numbers(&list!(payload)), vec![7]);
    let mut payload = base.clone();
    payload["state"] = json!("merged");
    assert_eq!(numbers(&list!(payload)), vec![9]);
    let mut payload = base.clone();
    payload["state"] = json!("all");
    assert_eq!(numbers(&list!(payload)), vec![42, 43, 44, 9, 7]);

    // Involvement.
    let mut payload = base.clone();
    payload["involvement"] = json!("authored");
    assert_eq!(numbers(&list!(payload)), vec![42]);
    let mut payload = base.clone();
    payload["involvement"] = json!("reviewing");
    assert_eq!(numbers(&list!(payload)), vec![43, 44]);

    // Row filters.
    let mut payload = base.clone();
    payload["filters"] = json!({ "draft": "only" });
    assert_eq!(numbers(&list!(payload)), vec![44]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "review": "approved" });
    // 43 reports no reviewDecision, so upstream's undefined branch passes it.
    assert_eq!(numbers(&list!(payload)), vec![43, 44]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "checks": "failing" });
    assert_eq!(numbers(&list!(payload)), vec![43, 44]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "labels": [["bug"]] });
    assert_eq!(numbers(&list!(payload)), vec![42]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "labels": [["bug", "enhancement"]] });
    assert_eq!(numbers(&list!(payload)), vec![42, 44]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "excludedLabels": ["bug"] });
    assert_eq!(numbers(&list!(payload)), vec![43, 44]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "author": "@me" });
    assert_eq!(numbers(&list!(payload)), vec![42]);
    let mut payload = base.clone();
    payload["filters"] = json!({ "author": "hubot" });
    assert_eq!(numbers(&list!(payload)), vec![43]);

    // Query narrows by title.
    let mut payload = base.clone();
    payload["query"] = json!("frobnicate");
    assert_eq!(numbers(&list!(payload)), vec![42]);

    // Cursor paging over the merged result.
    let mut payload = base.clone();
    payload["limit"] = json!(2);
    let first = list!(payload.clone());
    assert_eq!(numbers(&first), vec![42, 43]);
    assert_eq!(first["truncated"], true);
    assert!(!first["nextCursors"].as_object().unwrap().is_empty(), "{first}");
    payload["cursors"] = first["nextCursors"].clone();
    let second = list!(payload);
    assert_eq!(numbers(&second), vec![44], "{second}");
    assert_eq!(second["truncated"], false);
    assert_eq!(second["nextCursors"], json!({}));

    // Invalid literals are defects.
    let mut payload = base.clone();
    payload["state"] = json!("bogus");
    next_id += 1;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": next_id, "tag": "pullRequests.list", "payload": payload, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let reply = recv_json(&mut socket).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    drop(socket);
    serve.abort();
    Ok(())
}

/// The global pull-request inbox page (`GET /pull-requests`) over a
/// fixture `gh`: upstream search-param defaults/fallbacks, involvement
/// groups, ready/updated/newest/oldest/largest/smallest rankings,
/// state/draft/search filters, per-project errors, the empty state,
/// and the selected-PR detail section (counts, checks, stack, linked
/// thread) — all read through the same handlers as the WS transport.
#[cfg(unix)]
#[tokio::test]
async fn pull_requests_inbox_panel_filters_groups_sorts_and_detail_with_fixture_gh() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let broken = directory.path().join("brokenproj");
    for root in [directory.path(), broken.as_path()] {
        std::fs::create_dir_all(root)?;
    }
    for arguments in [
        ["init", "--quiet"].as_slice(),
        &["remote", "add", "origin", "https://github.com/example/repo.git"],
    ] {
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(directory.path())
            .status()?
            .success());
        assert!(std::process::Command::new("git")
            .args(arguments)
            .current_dir(&broken)
            .status()?
            .success());
    }

    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
case "$PWD" in *brokenproj*) echo "gh: not logged in" >&2; exit 1 ;; esac
state="open"
for a in "$@"; do case "$a" in --state=*) state=${a#--state=} ;; esac; done
if [ "$1" = "api" ] && [ "$2" = "user" ]; then
  printf '{"id":12345,"login":"octocat"}\n'; exit 0
fi
if [ "$1" = "api" ] && [ "$2" = "graphql" ]; then
  for a in "$@"; do case "$a" in --input=*) f=${a#--input=} ;; esac; done
  q=$(cat "$f")
  case "$q" in
    *mergeCommitAllowed*)
      printf '{"data":{"repository":{"mergeCommitAllowed":true,"squashMergeAllowed":false,"rebaseMergeAllowed":true,"autoMergeAllowed":true,"viewerPermission":"WRITE","pullRequest":{"viewerCanUpdate":true,"viewerDidAuthor":true,"viewerCanUpdateBranch":true,"maintainerCanModify":true,"mergeStateStatus":"CLEAN","isCrossRepository":false,"autoMergeRequest":null,"baseRef":{"compare":{"behindBy":0}},"headRef":{"name":"fix/frob"},"headRepository":{"nameWithOwner":"example/repo","viewerPermission":"WRITE"},"headRepositoryOwner":{"__typename":"User"},"mergedBy":null,"mergeCommit":null,"reviewRequests":{"nodes":[{"requestedReviewer":{"__typename":"User","login":"mona"}}]}}}}}\n'
      exit 0 ;;
  esac
  echo "fixture gh: unhandled graphql" >&2; exit 1
fi
if [ "$1" = "api" ]; then
  case "$2" in
    "repos/example/repo/stacks?pull_request=42")
      printf '[{"number":7}]\n'; exit 0 ;;
    "repos/example/repo/stacks/7")
      printf '{"id":7,"number":7,"html_url":"https://github.com/example/repo/stacks/7","base":{"ref":"main"},"pull_requests":[{"number":41,"title":"Stack bottom","state":"open","draft":false,"head":{"ref":"stack/1","sha":"s1"}},{"number":42,"title":"Fix the frobnicate","state":"open","draft":false,"head":{"ref":"fix/frob","sha":"s2"}}]}\n'
      exit 0 ;;
  esac
fi
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  case "$state" in
    open) cat <<'JSON'
[{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"fix/frob","baseRefName":"main","labels":[{"name":"bug"},{"name":"priority"}],"reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-03T10:00:00Z","reviewRequests":[],"latestReviews":[]},{"number":45,"title":"Stack base work","url":"https://github.com/example/repo/pull/45","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"stack/1","baseRefName":"main","labels":[],"reviewDecision":"APPROVED","statusCheckRollup":[{"__typename":"CheckRun","name":"ci","status":"COMPLETED","conclusion":"SUCCESS"}],"createdAt":"2026-12-04T10:00:00Z","updatedAt":"2026-11-30T10:00:00Z","reviewRequests":[],"latestReviews":[]},{"number":43,"title":"Needs your eyes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"eyes","baseRefName":"main","labels":[],"statusCheckRollup":[{"__typename":"StatusContext","name":"lint","state":"FAILURE"}],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","reviewRequests":["octocat"],"latestReviews":[]},{"number":44,"title":"Reviewed by you","url":"https://github.com/example/repo/pull/44","state":"OPEN","isDraft":true,"author":{"login":"mona"},"headRefName":"reviewed","baseRefName":"main","labels":[{"name":"enhancement"}],"reviewDecision":"APPROVED","statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-01T10:00:00Z","reviewRequests":[],"latestReviews":[{"author":{"login":"octocat"}}]}]
JSON
      exit 0 ;;
    closed) cat <<'JSON'
[{"number":7,"title":"Closed cleanup","url":"https://github.com/example/repo/pull/7","state":"CLOSED","isDraft":false,"author":{"login":"hubot"},"headRefName":"cleanup","baseRefName":"main","labels":[],"createdAt":"2026-11-01T10:00:00Z","updatedAt":"2026-11-02T10:00:00Z","reviewRequests":[],"latestReviews":[]}]
JSON
      exit 0 ;;
  esac
fi
if [ "$1" = "pr" ] && [ "$2" = "view" ]; then
  case "$3" in
    42) cat <<'JSON'
{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat", "name": "The Octocat"}, "headRefName": "fix/frob", "baseRefName": "main", "headRefOid": "abc123", "additions": 120, "deletions": 30, "changedFiles": 4, "reviewDecision": "REVIEW_REQUIRED", "mergeable": "MERGEABLE", "statusCheckRollup": [{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": "https://example.com/ci/1"}, {"__typename": "StatusContext", "name": "lint", "state": "FAILURE", "targetUrl": "https://example.com/lint"}], "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "closedAt": null, "mergedAt": null, "body": "PR body text", "labels": [{"name": "bug"}]}
JSON
      exit 0 ;;
    45) printf '{"number":45,"title":"Stack base work","url":"https://github.com/example/repo/pull/45","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"stack/1","baseRefName":"main","additions":200,"deletions":0,"changedFiles":9,"statusCheckRollup":[],"createdAt":"2026-12-04T10:00:00Z","updatedAt":"2026-11-30T10:00:00Z","body":"","labels":[]}\n'; exit 0 ;;
    43) printf '{"number":43,"title":"Needs your eyes","url":"https://github.com/example/repo/pull/43","state":"OPEN","isDraft":false,"author":{"login":"hubot"},"headRefName":"eyes","baseRefName":"main","additions":5,"deletions":5,"changedFiles":1,"statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T10:00:00Z","body":"","labels":[]}\n'; exit 0 ;;
    44) printf '{"number":44,"title":"Reviewed by you","url":"https://github.com/example/repo/pull/44","state":"OPEN","isDraft":true,"author":{"login":"mona"},"headRefName":"reviewed","baseRefName":"main","additions":50,"deletions":0,"changedFiles":2,"statusCheckRollup":[],"createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-01T10:00:00Z","body":"","labels":[]}\n'; exit 0 ;;
  esac
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let broken_project = store.add_project(broken.to_str().unwrap(), "Broken")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Inbox linked thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    store.link_pull_request(thread.id, "github.com", "example/repo", 42)?;
    let router = Server::new(store, directory.path().join("wt"), None, None)?.router();

    async fn inbox(router: &axum::Router, path: &str) -> Result<String> {
        text(get(router, path).await?).await
    }
    let pos = |page: &str, needle: &str| page.find(needle).unwrap_or_else(|| panic!("missing {needle}: {page}"));

    // Default view: upstream defaults, involvement groups, ready order
    // (approved+passing #45 outranks review-required #42), project error.
    let page = inbox(&router, "/pull-requests").await?;
    for needle in [
        "Search pull requests, or label:bug",
        "Merge readiness",
        "Blocked on me",
        "Recently updated",
        "Authored",
        "Review requested",
        "Others",
        "Fix the frobnicate",
        "Stack base work",
        "Needs your eyes",
        "Reviewed by you",
        "Broken",
        "gh: not logged in",
    ] {
        assert!(page.contains(needle), "missing {needle}: {page}");
    }
    assert!(
        pos(&page, "Stack base work") < pos(&page, "Fix the frobnicate"),
        "ready sort: approved+passing first: {page}"
    );
    assert!(
        pos(&page, "Authored") < pos(&page, "Review requested")
            && pos(&page, "Review requested") < pos(&page, "Others"),
        "group order authored/review-requested/others: {page}"
    );
    let _ = broken_project.id;

    // Sorts within the authored group.
    let cases: [(&str, bool); 4] = [
        ("updated", false),
        ("newest", true),
        ("oldest", false),
        ("largest", true),
    ];
    for (sort, base_first) in cases {
        let page = inbox(&router, &format!("/pull-requests?sort={sort}")).await?;
        let base_at = pos(&page, "Stack base work");
        let fix_at = pos(&page, "Fix the frobnicate");
        assert_eq!(
            base_at < fix_at,
            base_first,
            "sort={sort} base-first={base_first}: {page}"
        );
    }
    // Invalid sort falls back to the default (ready).
    let page = inbox(&router, "/pull-requests?sort=bogus").await?;
    assert!(page.contains("value=\"ready\" selected"), "{page}");
    assert!(pos(&page, "Stack base work") < pos(&page, "Fix the frobnicate"), "{page}");

    // State/involvement/draft filters + invalid state fallback to open.
    let page = inbox(&router, "/pull-requests?state=closed").await?;
    assert!(page.contains("Closed cleanup"), "{page}");
    assert!(!page.contains("Fix the frobnicate"), "{page}");
    let page = inbox(&router, "/pull-requests?state=bogus").await?;
    assert!(page.contains("Fix the frobnicate"), "{page}");
    let page = inbox(&router, "/pull-requests?involvement=authored").await?;
    assert!(page.contains("Fix the frobnicate"), "{page}");
    assert!(!page.contains("Needs your eyes"), "{page}");
    let page = inbox(&router, "/pull-requests?draft=only").await?;
    assert!(page.contains("Reviewed by you"), "{page}");
    assert!(!page.contains("Fix the frobnicate"), "{page}");

    // Text search: title term, label: term, author term.
    for (q, expected) in [
        ("frobnicate", "Fix the frobnicate"),
        ("label:bug", "Fix the frobnicate"),
        ("hubot", "Needs your eyes"),
    ] {
        let page = inbox(&router, &format!("/pull-requests?q={q}")).await?;
        assert!(page.contains(expected), "q={q}: {page}");
    }
    let page = inbox(&router, "/pull-requests?q=frobnicate").await?;
    assert!(!page.contains("Stack base work"), "{page}");

    // Empty state with upstream copy.
    let page = inbox(&router, "/pull-requests?q=zzzznomatch").await?;
    assert!(page.contains("No pull requests"), "{page}");
    assert!(
        page.contains("Pull requests from every project in this workspace appear here."),
        "{page}"
    );
    assert!(page.contains("Check again"), "{page}");

    // Selected detail: counts, body, checks, stack, linked thread.
    let page = inbox(
        &router,
        &format!(
            "/pull-requests?selectedProjectId={}&selectedNumber=42&selectedRepository=example/repo",
            project.id
        ),
    )
    .await?;
    for needle in [
        "pr-inbox-detail",
        "PR body text",
        "+120 −30",
        "Stack bottom",
        "Inbox linked thread",
    ] {
        assert!(page.contains(needle), "detail missing {needle}: {page}");
    }
    assert!(page.contains("href=\"https://example.com/ci/1\""), "{page}");
    assert!(page.contains("lint"), "{page}");
    assert!(
        page.contains(&format!("/thread/{}/source-control", thread.id)),
        "{page}"
    );

    // PR-links preference: by default row titles open the in-app
    // detail (with the host link beside them); opting out restores
    // the provider URL as the title link.
    let inbox_with_cookies = |cookies: &'static str| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(
                    Request::get("/pull-requests")
                        .header(header::HOST, "127.0.0.1:7878")
                        .header(header::COOKIE, cookies)
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            text(response).await.expect("body")
        }
    };
    let page = inbox_with_cookies("workbench_pr_links_in_app=1").await;
    assert!(page.contains("selectedNumber=42"), "in-app title link: {page}");
    assert!(page.contains("Open on host"), "{page}");
    let page = inbox_with_cookies("workbench_pr_links_in_app=0").await;
    assert!(
        page.contains("href=\"https://github.com/example/repo/pull/42\""),
        "host title link after opt-out: {page}"
    );
    Ok(())
}

/// `subscribeVcsStatus` remote half: snapshot carries the branch PR,
/// provider info and refsRevision 0; a ref move bumps the revision
/// and emits `remoteUpdated`.
#[cfg(unix)]
#[tokio::test]
async fn subscribe_vcs_status_streams_remote_pr_and_refs_revision() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir(&repo)?;
    for args in [
        &["init", "--quiet", "-b", "main"][..],
        &["config", "user.email", "ws@test.dev"][..],
        &["config", "user.name", "WS Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "--quiet", "-m", "init"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    for args in [
        &["checkout", "--quiet", "-b", "fix/frob"][..],
        &["remote", "add", "origin", "https://github.com/example/repo.git"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  cat <<'JSON'
[{"number":42,"title":"Fix the frobnicate","url":"https://github.com/example/repo/pull/42","state":"OPEN","isDraft":false,"author":{"login":"octocat"},"headRefName":"fix/frob","baseRefName":"main","createdAt":"2026-12-01T10:00:00Z","updatedAt":"2026-12-02T11:00:00Z","labels":[]}]
JSON
  exit 0
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 40, "tag": "subscribeVcsStatus", "payload": {"cwd": repo.to_str().unwrap(), "includeRemote": true}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let frame = recv_json(&mut socket).await?;
    assert_eq!(frame["_tag"], "Chunk", "{frame}");
    let snapshot = &frame["values"][0];
    assert_eq!(snapshot["_tag"], "snapshot", "{frame}");
    assert_eq!(snapshot["local"]["sourceControlProvider"]["kind"], "github", "{frame}");
    assert_eq!(snapshot["remote"]["pr"]["number"], 42, "{frame}");
    assert_eq!(snapshot["remote"]["pr"]["headRef"], "fix/frob");
    assert_eq!(snapshot["remote"]["refsRevision"], 0, "{frame}");

    // A new ref bumps refsRevision and emits remoteUpdated.
    assert!(std::process::Command::new("git")
        .args(["branch", "another"])
        .current_dir(&repo)
        .status()?
        .success());
    let mut saw_revision_one = false;
    for _ in 0..10 {
        let frame = recv_json(&mut socket).await?;
        if frame["values"][0]["_tag"] == "remoteUpdated"
            && frame["values"][0]["remote"]["refsRevision"] == 1
        {
            assert_eq!(frame["values"][0]["remote"]["pr"]["number"], 42, "{frame}");
            saw_revision_one = true;
            break;
        }
    }
    assert!(saw_revision_one, "expected remoteUpdated with refsRevision 1");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 40}).to_string().into(),
        ))
        .await?;
    drop(socket);
    serve.abort();
    Ok(())
}

/// `vcs.refreshStatus` remote half: the current branch's open PR
/// resolved through the forge listing, the source-control provider
/// info, and a refs digest that tracks ref changes (including on the
/// `omitResult` response).
#[cfg(unix)]
#[tokio::test]
async fn vcs_refresh_status_resolves_branch_pr_provider_and_refs_digest() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir(&repo)?;
    for args in [
        &["init", "--quiet", "-b", "main"][..],
        &["config", "user.email", "ws@test.dev"][..],
        &["config", "user.name", "WS Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "--quiet", "-m", "init"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    for args in [
        &["checkout", "--quiet", "-b", "fix/frob"][..],
        &["remote", "add", "origin", "https://github.com/example/repo.git"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }

    let fixture = directory.path().join("fixture-gh");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
if [ "$1" = "pr" ] && [ "$2" = "list" ]; then
  cat <<'JSON'
[{"number": 42, "title": "Fix the frobnicate", "url": "https://github.com/example/repo/pull/42", "state": "OPEN", "isDraft": false, "author": {"login": "octocat"}, "headRefName": "fix/frob", "baseRefName": "main", "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "labels": []}, {"number": 7, "title": "Other branch work", "url": "https://github.com/example/repo/pull/7", "state": "OPEN", "isDraft": true, "author": {"login": "hubot"}, "headRefName": "other", "baseRefName": "main", "createdAt": "2026-12-01T10:00:00Z", "updatedAt": "2026-12-02T11:00:00Z", "labels": []}]
JSON
  exit 0
fi
echo "fixture gh: unsupported command: $*" >&2
exit 1
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _gh_guard = GhBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn request(
        socket: &mut ClientSocket,
        id: i64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        recv_json(socket).await
    }

    let cwd = repo.to_str().unwrap().to_string();
    let reply = request(
        &mut socket,
        1,
        "vcs.refreshStatus",
        json!({ "cwd": cwd }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["isRepo"], true);
    assert_eq!(value["refName"], "fix/frob");
    assert_eq!(value["pr"]["number"], 42, "{reply}");
    assert_eq!(value["pr"]["state"], "open");
    assert_eq!(value["pr"]["title"], "Fix the frobnicate");
    assert_eq!(value["pr"]["headRef"], "fix/frob");
    assert_eq!(value["pr"]["baseRef"], "main");
    assert_eq!(value["pr"]["isDraft"], false);
    assert_eq!(value["sourceControlProvider"]["kind"], "github");
    assert_eq!(value["sourceControlProvider"]["name"], "GitHub");
    assert_eq!(value["sourceControlProvider"]["baseUrl"], "https://github.com");
    let digest = value["refsDigest"].as_str().expect("refsDigest").to_string();
    assert_eq!(digest.len(), 32, "{digest}");
    assert!(digest.chars().all(|c| c.is_ascii_hexdigit()), "{digest}");

    // Stable across identical reads, changes when a ref moves.
    let reply = request(
        &mut socket,
        2,
        "vcs.refreshStatus",
        json!({ "cwd": cwd }),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["refsDigest"], digest, "{reply}");
    assert!(std::process::Command::new("git")
        .args(["branch", "another"])
        .current_dir(&repo)
        .status()?
        .success());
    let reply = request(
        &mut socket,
        3,
        "vcs.refreshStatus",
        json!({ "cwd": cwd }),
    )
    .await?;
    let moved = reply["exit"]["value"]["refsDigest"].as_str().unwrap().to_string();
    assert_ne!(moved, digest);

    // omitResult keeps the digest and drops the body.
    let reply = request(
        &mut socket,
        4,
        "vcs.refreshStatus",
        json!({ "cwd": cwd, "omitResult": true }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["omitted"], true);
    assert_eq!(reply["exit"]["value"]["refsDigest"], moved, "{reply}");
    assert!(reply["exit"]["value"].get("refName").is_none(), "{reply}");

    // A non-repository answers isRepo:false with no PR, no provider and
    // no digest.
    let plain = directory.path().join("plain");
    std::fs::create_dir(&plain)?;
    let reply = request(
        &mut socket,
        5,
        "vcs.refreshStatus",
        json!({ "cwd": plain.to_str().unwrap() }),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["isRepo"], false);
    assert_eq!(reply["exit"]["value"]["pr"], Value::Null);
    assert!(reply["exit"]["value"].get("sourceControlProvider").is_none());
    assert!(reply["exit"]["value"].get("refsDigest").is_none());

    drop(socket);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn settings_projects_icon_actions_checkouts_and_environment_scope() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Scope Project")?;
    let worktree = directory.path().join("feature-checkout");
    store.add_thread(
        project.id,
        worktree.to_str().unwrap(),
        &workbench::store::ThreadSettings {
            title: "Checkout thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    // The page renders the environment scope row, the extra checkout
    // (the thread's worktree cwd), and the empty actions list.
    let page = text(get(&router, "/settings/projects").await?).await?;
    assert!(page.contains("Environment"), "{page}");
    assert!(page.contains("local · this server hosts one environment"), "{page}");
    assert!(page.contains("Checkouts:"), "{page}");
    assert!(page.contains("feature-checkout"), "{page}");
    assert!(page.contains("Actions: none"), "{page}");

    // Icon picker: monogram persists through the update form and is
    // prefilled on the next render.
    let response = form(
        &router,
        "/settings/projects/update",
        format!(
            "project_id={}&env_mode=&model_instance=&model_name=&icon_kind=monogram&icon_text=DP&icon_color=violet",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let stored = store.project(project.id)?.expect("project");
    let icon: Value =
        serde_json::from_str(stored.project_icon_json.as_deref().unwrap())?;
    assert_eq!(icon["kind"], "monogram");
    assert_eq!(icon["text"], "DP");
    assert_eq!(icon["color"], "violet");
    let page = text(get(&router, "/settings/projects").await?).await?;
    assert!(page.contains("value=\"DP\""), "{page}");
    assert!(page.contains("<option value=\"violet\" selected>"), "{page}");

    // An invalid monogram is refused with the validator's message and
    // leaves the stored icon untouched; an explicit empty kind clears.
    let response = form(
        &router,
        "/settings/projects/update",
        format!(
            "project_id={}&env_mode=&model_instance=&model_name=&icon_kind=monogram&icon_text=TOOLONG&icon_color=violet",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    assert!(page.contains("exceeds 2 characters"), "{page}");
    let stored = store.project(project.id)?.expect("project");
    assert!(stored.project_icon_json.is_some());
    let response = form(
        &router,
        "/settings/projects/update",
        format!(
            "project_id={}&env_mode=&model_instance=&model_name=&icon_kind=&icon_text=&icon_color=gray",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let stored = store.project(project.id)?.expect("project");
    assert!(stored.project_icon_json.is_none());

    // Emoji and lucide kinds round-trip through the same validator.
    for (kind, text) in [("emoji", "%F0%9F%9A%80"), ("lucide", "rocket")] {
        let response = form(
            &router,
            "/settings/projects/update",
            format!(
                "project_id={}&env_mode=&model_instance=&model_name=&icon_kind={kind}&icon_text={text}&icon_color=teal",
                project.id
            ),
        )
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{kind}");
        let stored = store.project(project.id)?.expect("project");
        let icon: Value =
            serde_json::from_str(stored.project_icon_json.as_deref().unwrap())?;
        assert_eq!(icon["kind"], kind);
    }

    // Project actions: add (slug id), duplicate refused, remove.
    let response = form(
        &router,
        "/settings/projects/scripts/add",
        format!(
            "project_id={}&name=Run+tests&command=cargo+test&icon=test",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER, "{response:?}");
    let stored = store.project(project.id)?.expect("project");
    let scripts: Value = serde_json::from_str(&stored.scripts_json)?;
    assert_eq!(scripts[0]["id"], "run-tests");
    assert_eq!(scripts[0]["name"], "Run tests");
    assert_eq!(scripts[0]["command"], "cargo test");
    assert_eq!(scripts[0]["icon"], "test");
    assert_eq!(scripts[0]["runOnWorktreeCreate"], false);
    let page = text(get(&router, "/settings/projects").await?).await?;
    assert!(page.contains("Actions: Run tests (test)"), "{page}");

    let response = form(
        &router,
        "/settings/projects/scripts/add",
        format!(
            "project_id={}&name=Run+tests&command=cargo+test&icon=test",
            project.id
        ),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let page = text(response).await?;
    assert!(page.contains("already exists"), "{page}");

    let response = form(
        &router,
        "/settings/projects/scripts/remove",
        format!("project_id={}&script_id=run-tests", project.id),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let stored = store.project(project.id)?.expect("project");
    assert_eq!(stored.scripts_json, "[]");

    // Environment scope: local lists projects; anything else is an
    // honest unknown-scope notice with no project rows.
    let page = text(
        get(&router, "/settings/projects?environment=local").await?,
    )
    .await?;
    assert!(page.contains("Scope Project"), "{page}");
    let page = text(
        get(&router, "/settings/projects?environment=remote-1").await?,
    )
    .await?;
    assert!(page.contains("Unknown environment"), "{page}");
    // No project rows (the header scope select may still name projects).
    assert!(
        !page.contains("<h3 class=\"settings-row-title\">Scope Project</h3>"),
        "{page}"
    );
    Ok(())
}

#[tokio::test]
async fn task_folder_add_repository_creates_multi_repo_worktrees() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    init_committed_repo(&root)?;
    let sibling = directory.path().join("extra-repo");
    init_committed_repo(&sibling)?;
    let late = directory.path().join("late-repo");
    init_committed_repo(&late)?;
    let untracked = directory.path().join("untracked-repo");
    init_committed_repo(&untracked)?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(root.to_str().unwrap(), "Multi")?;
    let mut patch = workbench::store::ProjectPatch::default();
    patch.tracked_folders_json = Some(
        json!([{"path": sibling, "name": "extra-repo"}]).to_string(),
    );
    store.update_project_full(project.id, &patch)?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    // No task folder for the plain checkout itself.
    let reply = call(
        &mut socket,
        1,
        "workspace.taskFolder",
        json!({"worktreePath": root}),
    )
    .await?;
    assert_eq!(reply["exit"]["value"]["taskFolder"], Value::Null, "{reply}");

    let reply = call(
        &mut socket,
        2,
        "vcs.createWorktree",
        json!({"cwd": root, "newRefName": "feature-x"}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let worktree_path = reply["exit"]["value"]["worktree"]["path"]
        .as_str()
        .unwrap()
        .to_string();

    let reply = call(
        &mut socket,
        3,
        "workspace.taskFolder",
        json!({"worktreePath": worktree_path}),
    )
    .await?;
    let folder = &reply["exit"]["value"]["taskFolder"];
    assert_eq!(folder["projectId"], project.id.to_string(), "{reply}");
    assert_eq!(folder["projectPath"], worktree_path);
    assert_eq!(folder["repositories"].as_array().unwrap().len(), 1);
    let mapped_sibling = folder["repositories"][0]["worktreePath"].as_str().unwrap().to_string();
    assert_eq!(folder["repositories"][0]["repositoryPath"], json!(sibling.to_string_lossy()));
    assert!(Path::new(&mapped_sibling).join(".git").exists());
    let branch_out = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&mapped_sibling)
        .output()?;
    assert_eq!(String::from_utf8_lossy(&branch_out.stdout).trim(), "feature-x");

    let thread = store.add_thread(
        project.id,
        &worktree_path,
        &workbench::store::ThreadSettings {
            title: "Multi thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;

    // Already-added repository is refused.
    let reply = call(
        &mut socket,
        4,
        "workspace.addTaskFolderRepository",
        json!({"threadId": thread.id.to_string(), "repositoryPath": sibling}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    // Track a second repo after layout, then add it to the live task folder.
    let mut patch = workbench::store::ProjectPatch::default();
    patch.tracked_folders_json = Some(
        json!([
            {"path": sibling, "name": "extra-repo"},
            {"path": late, "name": "late-repo"}
        ])
        .to_string(),
    );
    store.update_project_full(project.id, &patch)?;
    let reply = call(
        &mut socket,
        5,
        "workspace.addTaskFolderRepository",
        json!({"threadId": thread.id.to_string(), "repositoryPath": late}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let folder = &reply["exit"]["value"];
    assert_eq!(folder["repositories"].as_array().unwrap().len(), 2);
    let late_worktree = folder["repositories"][1]["worktreePath"].as_str().unwrap().to_string();
    assert!(Path::new(&late_worktree).join(".git").exists());
    let branch_out = std::process::Command::new("git")
        .args(["branch", "--show-current"])
        .current_dir(&late_worktree)
        .output()?;
    assert_eq!(String::from_utf8_lossy(&branch_out.stdout).trim(), "feature-x");

    // Untracked repository is refused.
    let reply = call(
        &mut socket,
        6,
        "workspace.addTaskFolderRepository",
        json!({"threadId": thread.id.to_string(), "repositoryPath": untracked}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(
        reply.to_string().contains("not a tracked folder"),
        "{reply}"
    );
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn terminal_multiple_ids_run_isolated_shells_over_websocket() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    type Socket =
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    async fn send(socket: &mut Socket, id: u64, tag: &str, payload: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        Ok(())
    }

    async fn collect_until<F: Fn(&Value) -> bool>(
        socket: &mut Socket,
        max_frames: usize,
        done: F,
    ) -> Result<Vec<Value>> {
        let mut frames = Vec::new();
        for _ in 0..max_frames {
            let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            let finished = done(&reply);
            frames.push(reply);
            if finished {
                break;
            }
        }
        Ok(frames)
    }

    fn chunk_values<'a>(frames: &'a [Value], request_id: u64) -> Vec<&'a Value> {
        frames
            .iter()
            .filter(|f| f["requestId"] == json!(request_id))
            .filter_map(|f| f["values"].as_array())
            .flatten()
            .collect()
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Terms")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Terms thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    let tid = thread.id.to_string();

    send(
        &mut socket,
        1,
        "terminal.open",
        json!({"threadId": tid, "terminalId": "term-1", "cwd": directory.path(), "cols": 100, "rows": 40}),
    )
    .await?;
    let frames = collect_until(&mut socket, 5, |f| f["requestId"] == json!(1)).await?;
    let opened = &frames.last().expect("open reply")["exit"]["value"];
    assert_eq!(opened["terminalId"], "term-1");
    assert_eq!(opened["status"], "running");
    assert_eq!(opened["cols"], 100);
    assert_eq!(opened["rows"], 40);
    assert!(opened["pid"].as_i64().is_some_and(|pid| pid > 0), "{opened}");
    assert!(opened["sequence"].as_u64().is_some());
    assert!(opened["sessionGeneration"].as_str().is_some_and(|s| !s.is_empty()));
    let pid1 = opened["pid"].clone();

    send(
        &mut socket,
        2,
        "terminal.open",
        json!({"threadId": tid, "terminalId": "term-2", "cwd": directory.path()}),
    )
    .await?;
    let frames = collect_until(&mut socket, 5, |f| f["requestId"] == json!(2)).await?;
    let opened2 = &frames.last().expect("open2 reply")["exit"]["value"];
    assert_ne!(opened2["pid"], pid1, "second terminal must be its own shell");

    send(
        &mut socket,
        3,
        "terminal.attach",
        json!({"threadId": tid, "terminalId": "term-1"}),
    )
    .await?;
    let frames = collect_until(&mut socket, 5, |f| {
        f["requestId"] == json!(3) && f["values"][0]["type"] == "snapshot"
    })
    .await?;
    let snap = &chunk_values(&frames, 3)[0]["snapshot"];
    assert_eq!(snap["pid"], pid1);
    assert_eq!(snap["terminalId"], "term-1");

    send(
        &mut socket,
        4,
        "terminal.write",
        json!({"threadId": tid, "terminalId": "term-1", "data": "echo one-111\n"}),
    )
    .await?;
    send(
        &mut socket,
        5,
        "terminal.write",
        json!({"threadId": tid, "terminalId": "term-2", "data": "echo two-222\n"}),
    )
    .await?;
    let frames = collect_until(&mut socket, 300, |f| {
        f["requestId"] == json!(3)
            && f["values"][0]["data"].as_str().is_some_and(|d| d.contains("one-111"))
    })
    .await?;
    let output: String = chunk_values(&frames, 3)
        .iter()
        .filter(|v| v["type"] == "output")
        .filter_map(|v| v["data"].as_str())
        .collect();
    assert!(output.contains("one-111"), "term-1 output: {output:?}");
    assert!(
        !output.contains("two-222"),
        "term-1 must not see term-2 output: {output:?}"
    );
    assert!(
        chunk_values(&frames, 3)
            .iter()
            .filter(|v| v["type"] == "output")
            .all(|v| v["sequence"].as_u64().is_some()),
        "output events carry sequences"
    );

    // Env overlay reaches the spawned shell; exit surfaces code + event.
    send(
        &mut socket,
        6,
        "terminal.open",
        json!({"threadId": tid, "terminalId": "term-env", "cwd": directory.path(), "env": {"WB_WS": "ws-overlay"}}),
    )
    .await?;
    let _ = collect_until(&mut socket, 5, |f| f["requestId"] == json!(6)).await?;
    send(
        &mut socket,
        7,
        "terminal.attach",
        json!({"threadId": tid, "terminalId": "term-env"}),
    )
    .await?;
    let _ = collect_until(&mut socket, 5, |f| {
        f["requestId"] == json!(7) && f["values"][0]["type"] == "snapshot"
    })
    .await?;
    send(
        &mut socket,
        8,
        "terminal.write",
        json!({"threadId": tid, "terminalId": "term-env", "data": "echo env=$WB_WS\n"}),
    )
    .await?;
    // Collect until BOTH signals arrive: the shell's echo output (on
    // the id-7 attach stream) and the id-8 write ack. These travel on
    // independent server tasks (PTY reader vs unary handler), so
    // their relative order is a scheduling race — under parallel load
    // (any neighbour test on this 2-core host, reproduced with both
    // the Chromium preview test and the light PTY test) the echo
    // routinely beats the ack. The previous form stopped at the echo
    // and asserted the ack was already among the frames, which is
    // what flaked. Wait for both instead of assuming an order.
    let mut saw_env_output = false;
    let mut saw_write_exit = false;
    for _ in 0..300 {
        if saw_env_output && saw_write_exit {
            break;
        }
        let frame = tokio::time::timeout(Duration::from_secs(20), socket.next())
            .await?
            .expect("frame")?;
        let reply: Value = serde_json::from_str(&frame.into_text()?)?;
        if reply["requestId"] == json!(7)
            && reply["values"][0]["data"]
                .as_str()
                .is_some_and(|d| d.contains("env=ws-overlay"))
        {
            saw_env_output = true;
        }
        if reply["requestId"] == json!(8) && reply["exit"]["_tag"] == "Success" {
            saw_write_exit = true;
        }
    }
    assert!(saw_env_output, "env overlay output never arrived");
    assert!(saw_write_exit, "terminal.write ack (id 8) never arrived");

    send(
        &mut socket,
        9,
        "terminal.write",
        json!({"threadId": tid, "terminalId": "term-env", "data": "exit 7\n"}),
    )
    .await?;
    let frames = collect_until(&mut socket, 300, |f| {
        f["requestId"] == json!(7) && f["values"][0]["type"] == "exited"
    })
    .await?;
    let binding = chunk_values(&frames, 7);
    let exited = binding
        .iter()
        .find(|v| v["type"] == "exited")
        .expect("exited event");
    assert_eq!(exited["exitCode"], 7);

    // Closing one terminal leaves the others; reopening starts a new shell.
    send(
        &mut socket,
        10,
        "terminal.close",
        json!({"threadId": tid, "terminalId": "term-1"}),
    )
    .await?;
    let _ = collect_until(&mut socket, 5, |f| f["requestId"] == json!(10)).await?;
    send(
        &mut socket,
        11,
        "terminal.open",
        json!({"threadId": tid, "terminalId": "term-1", "cwd": directory.path()}),
    )
    .await?;
    let frames = collect_until(&mut socket, 5, |f| f["requestId"] == json!(11)).await?;
    let reopened = &frames.last().expect("reopen reply")["exit"]["value"];
    assert_ne!(reopened["pid"], pid1);

    // Omitted terminalId closes every terminal of the thread.
    send(&mut socket, 12, "terminal.close", json!({"threadId": tid})).await?;
    let _ = collect_until(&mut socket, 5, |f| f["requestId"] == json!(12)).await?;
    send(
        &mut socket,
        13,
        "terminal.observe",
        json!({"threadId": tid, "terminalId": "term-2"}),
    )
    .await?;
    let frames = collect_until(&mut socket, 5, |f| f["requestId"] == json!(13)).await?;
    assert_eq!(
        frames.last().expect("observe reply")["exit"]["_tag"],
        "Failure"
    );
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn project_clone_progress_cancel_retry_and_repository_info_with_fixture_git() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    struct GitBinGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl GitBinGuard {
        fn set(path: &Path) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_GIT_BIN");
            // SAFETY: the env lock serializes env mutation in this binary;
            // the guard restores the previous value on drop.
            unsafe { std::env::set_var("WORKBENCH_GIT_BIN", path) };
            Self {
                _lock: lock,
                previous,
            }
        }
    }
    impl Drop for GitBinGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("WORKBENCH_GIT_BIN", value),
                    None => std::env::remove_var("WORKBENCH_GIT_BIN"),
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let fixture = directory.path().join("fixture-git");
    std::fs::write(
        &fixture,
        r#"#!/bin/sh
dest=""
for a in "$@"; do dest="$a"; done
ctl="$(dirname "$dest")/fixture-git-state"
printf '%s\n' 'remote: Counting objects:  42% (42/100), done.' >&2
printf '%s\r' 'Receiving objects:  75% (75/100)' >&2
mkdir -p "$dest/.git"
case "$dest" in
  *fail-dest*) printf '%s\n' 'fatal: fixture failure' >&2; exit 3 ;;
esac
if [ ! -f "$ctl" ]; then touch "$ctl"; sleep 60; fi
printf '%s\n' 'Checking out files: 100% (10/10), done.' >&2
printf 'cloned\n' > "$dest/README.md"
exit 0
"#,
    )?;
    let mut perms = std::fs::metadata(&fixture)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fixture, perms)?;
    let _git_guard = GitBinGuard::set(&fixture);

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(15), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        send_json(socket, json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})).await?;
        loop {
            let frame = recv_json(socket).await?;
            if frame.get("requestId") == Some(&json!(id)) && frame.get("exit").is_some() {
                return Ok(frame);
            }
        }
    }
    async fn clones_until<F: Fn(&Value) -> bool>(
        socket: &mut ClientSocket,
        stream_id: i64,
        done: F,
    ) -> Result<Value> {
        for _ in 0..200 {
            let frame = recv_json(socket).await?;
            if frame.get("requestId") != Some(&json!(stream_id)) {
                continue;
            }
            let Some(list) = frame["values"][0].as_array() else {
                continue;
            };
            if let Some(entry) = list.iter().find(|entry| done(entry)) {
                return Ok(entry.clone());
            }
        }
        anyhow::bail!("clone stream never matched")
    }

    send_json(&mut socket, json!({"_tag": "Request", "id": 20, "tag": "subscribeProjectClones", "payload": {}, "headers": []})).await?;

    let slow_dest = directory.path().join("clone-slow");
    let reply = request(&mut socket, 21, "projectClone.start", json!({
        "projectId": "9999",
        "title": "Slow Clone",
        "createdAt": "2026-12-10T00:00:00Z",
        "remoteUrl": "https://example.com/slow.git",
        "destinationPath": slow_dest,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let effective_id = reply["exit"]["value"]["projectId"].as_str().unwrap().to_string();
    assert_ne!(effective_id, "9999", "start created the project: {reply}");
    let created_project = store.project(effective_id.parse()?)?.expect("created project");
    assert_eq!(created_project.path, slow_dest.to_string_lossy());
    assert_eq!(reply["exit"]["value"]["repository"], Value::Null);

    let entry = clones_until(&mut socket, 20, |e| {
        e["projectId"] == effective_id && e["stage"] == "receiving"
    })
    .await?;
    assert_eq!(entry["percent"], 75, "{entry}");
    assert_eq!(entry["phase"], "running");
    assert_eq!(entry["stalled"], false);

    // Overlapping start into the same destination is refused.
    let reply = request(&mut socket, 22, "projectClone.start", json!({
        "projectId": effective_id,
        "title": "Slow Clone",
        "createdAt": "2026-12-10T00:00:00Z",
        "remoteUrl": "https://example.com/slow.git",
        "destinationPath": slow_dest,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("already in progress"), "{reply}");

    let reply = request(&mut socket, 23, "projectClone.cancel", json!({"projectId": effective_id})).await?;
    assert_eq!(reply["exit"]["value"], json!({"applied": true}), "{reply}");
    let entry = clones_until(&mut socket, 20, |e| {
        e["projectId"] == effective_id && e["phase"] == "cancelled"
    })
    .await?;
    assert_eq!(entry["phase"], "cancelled");
    // Partial checkout discarded; destination preserved empty. The discard runs
    // after the cancel is acknowledged, so this waits for the directory to go
    // rather than for a fixed number of ticks: on a loaded machine the cleanup
    // took longer than the five seconds the old count allowed, which made this
    // line fail one run in N and taught the reader to re-run instead of read.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while slow_dest.join(".git").exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "partial clone discarded: .git was still there 30s after the cancel"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let reply = request(&mut socket, 24, "projectClone.retry", json!({"projectId": effective_id})).await?;
    assert_eq!(reply["exit"]["value"], json!({"applied": true}), "{reply}");
    let entry = clones_until(&mut socket, 20, |e| {
        e["projectId"] == effective_id && e["phase"] == "done"
    })
    .await?;
    assert_eq!(entry["percent"], 100);
    assert!(slow_dest.join("README.md").is_file());

    // A failing clone lands in failed with the git error retained.
    let fail_project = store.add_project(directory.path().to_str().unwrap(), "Fail")?;
    let fail_dest = directory.path().join("fail-dest");
    let reply = request(&mut socket, 25, "projectClone.start", json!({
        "projectId": fail_project.id.to_string(),
        "title": "Fail Clone",
        "createdAt": "2026-12-10T00:00:00Z",
        "remoteUrl": "https://example.com/fail.git",
        "destinationPath": fail_dest,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let entry = clones_until(&mut socket, 20, |e| {
        e["projectId"] == fail_project.id.to_string() && e["phase"] == "failed"
    })
    .await?;
    assert!(
        entry["error"].as_str().unwrap_or_default().contains("fixture failure"),
        "{entry}"
    );

    // Synchronous cloneRepository reports repository info for provider+repo.
    let repo_dest = directory.path().join("clone-repo-dest");
    let reply = request(&mut socket, 26, "sourceControl.cloneRepository", json!({
        "provider": "github",
        "repository": "example/repo",
        "destinationPath": repo_dest,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert_eq!(value["repository"]["provider"], "github");
    assert_eq!(value["repository"]["nameWithOwner"], "example/repo");
    assert_eq!(value["repository"]["url"], "https://github.com/example/repo");
    assert_eq!(value["repository"]["sshUrl"], "git@github.com:example/repo.git");
    assert!(repo_dest.join("README.md").is_file());

    let ssh_dest = directory.path().join("clone-ssh-dest");
    let reply = request(&mut socket, 27, "sourceControl.cloneRepository", json!({
        "provider": "github",
        "repository": "example/repo",
        "protocol": "ssh",
        "destinationPath": ssh_dest,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["remoteUrl"], "git@github.com:example/repo.git");
    serve.abort();
    Ok(())
}

#[tokio::test]
// Hermeticity note (2026-12-12, updated): this test genuinely needs
// a real Chromium (snap profile/cookie semantics), and it used to
// flake in parallel suite runs purely from CPU contention — 137
// tests saturating this 2-core host starve Chromium startup past
// the server's 8s per-command CDP budget ("Chromium did not respond
// to Target.getTargets"). Deadlines below are sized for a loaded
// machine (120s cookie waits, 180s replies) AND the two
// launch-triggering opens retry with backoff (`open_with_retry`
// below; failed launches kill their child, so retrying is safe).
// If it still flakes under sustained load, the honest next step is
// `#[ignore = "needs real Chromium; run with --ignored"]`
// (explicit run: `cargo test --test http preview_profiles --
// --ignored`) — not another deadline bump and not a re-run. The
// test is also self-skipping when no Chromium binary exists.
async fn preview_profiles_persist_and_adjust_clears_cookies_with_real_chromium() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::io::{Read as _, Write as _};
    use std::sync::{Arc, Mutex as SyncMutex};

    // Gate on a real Chromium binary (the ignored-test pattern in
    // src/browser.rs): without one this exercises nothing, so skip.
    let binary = std::env::var_os("WORKBENCH_BROWSER_BIN")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| {
            [
                "/snap/bin/chromium",
                "/usr/bin/chromium",
                "/usr/bin/google-chrome",
                "/usr/bin/chromium-browser",
            ]
            .iter()
            .map(std::path::PathBuf::from)
            .find(|p| p.is_file())
        });
    let Some(binary) = binary else {
        return Ok(());
    };
    struct BrowserGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl BrowserGuard {
        fn set(path: &Path) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("WORKBENCH_BROWSER_BIN");
            // SAFETY: env lock serializes mutation in this test binary.
            unsafe { std::env::set_var("WORKBENCH_BROWSER_BIN", path) };
            Self { _lock: lock, previous }
        }
    }
    impl Drop for BrowserGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(v) => std::env::set_var("WORKBENCH_BROWSER_BIN", v),
                    None => std::env::remove_var("WORKBENCH_BROWSER_BIN"),
                }
            }
        }
    }
    let _browser_guard = BrowserGuard::set(&binary);

    // Loopback fixture: `/` sets a cookie then fetches `/echo`; `/check`
    // only fetches. Every `/echo` request's Cookie header is recorded.
    let seen_cookies: Arc<SyncMutex<Vec<String>>> = Arc::default();
    let fixture_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let fixture_port = fixture_listener.local_addr()?.port();
    let seen_task = Arc::clone(&seen_cookies);
    std::thread::spawn(move || {
        for stream in fixture_listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0_u8; 8192];
            let Ok(n) = stream.read(&mut buf) else { continue };
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_string();
            let cookie = request
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                .map(|l| l[7..].trim().to_string())
                .unwrap_or_else(|| "<none>".to_string());
            let body: String = if path == "/echo" {
                seen_task.lock().unwrap().push(cookie);
                "echo-ok".into()
            } else if path == "/check" {
                "<html><body><script>fetch('/echo')</script></body></html>".into()
            } else {
                "<html><body><script>document.cookie='wb-profile=alive; path=/; max-age=3600';fetch('/echo')</script></body></html>".into()
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let fixture_url = format!("http://127.0.0.1:{fixture_port}/");
    let check_url = format!("http://127.0.0.1:{fixture_port}/check");

    async fn wait_for_cookie(
        seen: &Arc<SyncMutex<Vec<String>>>,
        predicate: impl Fn(&[String]) -> bool,
        what: &str,
    ) -> Result<()> {
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        loop {
            if predicate(&seen.lock().unwrap()) {
                return Ok(());
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}; saw {:?}",
                seen.lock().unwrap()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    let directory = tempfile::tempdir()?;
    // The server data root (and thus the browser profile dirs) must live
    // under $HOME: snap-packaged Chromium cannot write profiles in /tmp.
    let data_root = std::env::home_dir()
        .expect("home dir")
        .join("snap/chromium/common")
        .join(format!("workbench-preview-test-{}-{}", std::process::id(), {
            let mut bytes = [0u8; 4];
            getrandom::fill(&mut bytes).expect("random");
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        }));
    std::fs::create_dir_all(data_root.join("wt"))?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Preview")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Preview thread".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store.clone(), data_root.join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(180), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }
    let tid = thread.id.to_string();

    // Launch-triggering opens retry with backoff: the server's per-
    // command CDP budget is 8s (`preview::chromium::COMMAND_TIMEOUT`),
    // and a cold Chromium start under full-suite CPU contention on
    // this 2-core host can exceed it ("Chromium did not respond to
    // Target.getTargets") even though a retry moments later lands.
    // Failed launches kill their child (`kill_on_drop`), so retrying
    // is safe. Exhaustion fails with the load average in the message
    // so contention is named, not mistaken for a product bug.
    async fn open_with_retry(
        socket: &mut ClientSocket,
        base_id: i64,
        payload: Value,
    ) -> Result<Value> {
        let mut last = Value::Null;
        for attempt in 0..6 {
            let reply = request(socket, base_id + attempt, "preview.open", payload.clone()).await?;
            if reply["exit"]["_tag"] == "Success" {
                return Ok(reply);
            }
            last = reply;
            if attempt < 5 {
                tokio::time::sleep(Duration::from_secs(1u64 << attempt)).await;
            }
        }
        let loadavg = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        anyhow::bail!(
            "Chromium launch (preview.open) failed after 6 attempts; \
             this box is CPU-contended (loadavg: {}). Last reply: {last}",
            loadavg.trim()
        )
    }

    let reply = request(&mut socket, 1, "preview.reportProfiles", json!({
        "profiles": [{"id": "work", "name": "Work", "kind": "persistent"}],
        "defaultProfileId": "work",
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let catalog_path = data_root.join("server-browser/reported-profiles.json");
    assert!(catalog_path.is_file(), "reported catalog persisted");
    let catalog_text = std::fs::read_to_string(&catalog_path)?;
    assert!(catalog_text.contains("\"work\""), "{catalog_text}");

    let reply = open_with_retry(&mut socket, 200, json!({
        "threadId": tid, "runtime": "server", "url": fixture_url, "profileId": "Work",
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let tab1 = reply["exit"]["value"]["tabId"].as_str().unwrap().to_string();
    assert_eq!(reply["exit"]["value"]["profileId"], "work");
    wait_for_cookie(&seen_cookies, |seen| seen.iter().any(|c| c.contains("wb-profile=alive")), "cookie set").await?;

    // Second tab on the same (default-named) profile shares the browser
    // context live: its /echo request already carries the cookie.
    let cookies_before = seen_cookies.lock().unwrap().len();
    let reply = request(&mut socket, 3, "preview.open", json!({
        "threadId": tid, "runtime": "server", "url": check_url,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let tab2 = reply["exit"]["value"]["tabId"].as_str().unwrap().to_string();
    assert_eq!(reply["exit"]["value"]["profileId"], "work");
    wait_for_cookie(&seen_cookies, |seen| {
        seen.len() > cookies_before && seen[cookies_before..].iter().any(|c| c.contains("wb-profile=alive"))
    }, "cookie shared with second tab").await?;

    // Closing one tab leaves the shared profile browser for the other.
    let reply = request(&mut socket, 4, "preview.close", json!({"threadId": tid, "tabId": tab1})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(&mut socket, 5, "preview.list", json!({"threadId": tid})).await?;
    let sessions = reply["exit"]["value"]["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|s| s["tabId"] == tab2), "{sessions:?}");
    let reply = request(&mut socket, 6, "preview.close", json!({"threadId": tid, "tabId": tab2})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // Reopening after the browser process exited still sees the cookie:
    // the profile directory persisted it.
    let cookies_before = seen_cookies.lock().unwrap().len();
    let reply = open_with_retry(&mut socket, 220, json!({
        "threadId": tid, "runtime": "server", "url": check_url, "profileId": "work",
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let tab3 = reply["exit"]["value"]["tabId"].as_str().unwrap().to_string();
    wait_for_cookie(&seen_cookies, |seen| {
        seen.len() > cookies_before && seen[cookies_before..].iter().any(|c| c.contains("wb-profile=alive"))
    }, "cookie persisted across reopen").await?;

    // Live adjust: zoom applies to the running page (snapshot + resized event).
    let reply = request(&mut socket, 77, "preview.adjust", json!({
        "threadId": tid, "tabId": tab3, "zoomFactor": 1.5,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["zoomFactor"], 1.5);

    // Live adjust: clearing cookies + hard reload drops it.
    let cookies_before = seen_cookies.lock().unwrap().len();
    let reply = request(&mut socket, 8, "preview.adjust", json!({
        "threadId": tid, "tabId": tab3, "clear": "cookies", "hardReload": true,
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    wait_for_cookie(&seen_cookies, |seen| {
        seen.len() > cookies_before && seen[cookies_before..].iter().all(|c| !c.contains("wb-profile"))
    }, "cookie cleared by adjust + hard reload").await?;

    // Unknown profiles refuse, listing what exists.
    let reply = request(&mut socket, 9, "preview.open", json!({
        "threadId": tid, "runtime": "server", "profileId": "nope",
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    assert!(reply.to_string().contains("Unknown browser profile"), "{reply}");

    // clearProfile deletes the persisted profile directory.
    let reply = request(&mut socket, 10, "preview.clearProfile", json!({"profileId": "work"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(
        !data_root.join("server-browser/profiles/work").exists(),
        "profile directory deleted"
    );
    serve.abort();
    let _ = std::fs::remove_dir_all(&data_root);
    Ok(())
}

#[tokio::test]
async fn resource_telemetry_history_retains_sampler_buckets() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(15), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }

    // First read starts the lazy sampler; poll until it has retained
    // at least two samples (1s interval plus the 150ms sample window).
    let mut last = Value::Null;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let reply = request(
            &mut socket,
            1,
            "server.getResourceTelemetryHistory",
            json!({"windowMs": 60000, "bucketMs": 5000}),
        )
        .await?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        last = reply["exit"]["value"].clone();
        if last["retainedSampleCount"].as_u64().is_some_and(|n| n >= 2) {
            break;
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "sampler never retained samples: {last}"
        );
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert_eq!(last["sampleIntervalMs"], 1000);
    let buckets = last["buckets"].as_array().expect("buckets");
    assert!(!buckets.is_empty(), "{last}");
    assert!(buckets[0].get("endedAt").is_some());
    let top = last["topProcesses"].as_array().expect("topProcesses");
    let server_pid = std::process::id();
    let server_entry = top
        .iter()
        .find(|e| e["identity"]["pid"] == json!(server_pid))
        .unwrap_or_else(|| panic!("server process summary missing: {top:?}"));
    assert_eq!(server_entry["category"], "server");
    assert!(server_entry["sampleCount"].as_u64().is_some_and(|n| n >= 2));

    // Legacy filtered view: same buckets minus io fields, legacy process
    // shape with cpuSecondsApprox totals.
    let reply = request(
        &mut socket,
        2,
        "server.getProcessResourceHistory",
        json!({"windowMs": 60000, "bucketMs": 5000}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let legacy = &reply["exit"]["value"];
    assert!(legacy["retainedSampleCount"].as_u64().is_some_and(|n| n >= 2), "{legacy}");
    assert!(legacy["totalCpuSecondsApprox"].is_number());
    let legacy_buckets = legacy["buckets"].as_array().expect("legacy buckets");
    assert!(!legacy_buckets.is_empty());
    assert!(legacy_buckets[0].get("ioReadBytes").is_none(), "{legacy_buckets:?}");
    let legacy_top = legacy["topProcesses"].as_array().expect("legacy top");
    let server_legacy = legacy_top
        .iter()
        .find(|e| e["pid"] == json!(server_pid))
        .unwrap_or_else(|| panic!("legacy server entry missing: {legacy_top:?}"));
    assert_eq!(server_legacy["isServerRoot"], true);
    assert!(server_legacy.get("cpuSecondsApprox").is_some());
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn trace_diagnostics_aggregates_seeded_and_live_spans() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let logs = directory.path().join("logs");
    std::fs::create_dir_all(&logs)?;
    let base_ms: i64 = 1_767_225_600_000;
    let nano = |ms_offset: i64| ((base_ms + ms_offset) * 1_000_000).to_string();
    let seeded = format!(
        "{{\"name\":\"seeded.slow\",\"traceId\":\"t1\",\"spanId\":\"s1\",\"startTimeUnixNano\":\"{}\",\"endTimeUnixNano\":\"{}\",\"durationMs\":1500,\"exit\":{{\"_tag\":\"Success\"}},\"status\":{{\"code\":\"0\"}},\"attributes\":{{\"rpc.method\":\"seeded.slow\"}},\"events\":[{{\"name\":\"careful now\",\"timeUnixNano\":\"{}\",\"attributes\":{{\"effect.logLevel\":\"Warning\"}}}}]}}\n{{\"name\":\"seeded.fail\",\"traceId\":\"t2\",\"spanId\":\"s2\",\"startTimeUnixNano\":\"{}\",\"endTimeUnixNano\":\"{}\",\"durationMs\":5,\"exit\":{{\"_tag\":\"Failure\",\"cause\":\"boom\"}},\"status\":{{\"code\":\"2\",\"message\":\"boom\"}},\"attributes\":{{}}}}\nnot json{{\n",
        nano(0),
        nano(1500),
        nano(100),
        nano(2000),
        nano(2005),
    );
    std::fs::write(logs.join("server.trace.ndjson"), seeded)?;
    let backup = format!(
        "{{\"name\":\"seeded.slow\",\"traceId\":\"t0\",\"spanId\":\"s0\",\"startTimeUnixNano\":\"{}\",\"endTimeUnixNano\":\"{}\",\"durationMs\":2500,\"exit\":{{\"_tag\":\"Success\"}},\"status\":{{\"code\":\"0\"}},\"attributes\":{{}}}}\n",
        nano(-5000),
        nano(-2500),
    );
    std::fs::write(logs.join("server.trace.ndjson.1"), backup)?;

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(15), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }

    // Live spans: one success (probe), one failure (terminal.open w/o ids).
    let reply = request(&mut socket, 1, "server.probe", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let reply = request(&mut socket, 2, "terminal.open", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");

    let reply = request(&mut socket, 3, "server.getTraceDiagnostics", json!({})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let value = &reply["exit"]["value"];
    assert!(
        value["traceFilePath"].as_str().unwrap().ends_with("logs/server.trace.ndjson"),
        "{value}"
    );
    assert_eq!(value["scannedFilePaths"].as_array().unwrap().len(), 11);
    assert_eq!(value["recordCount"], 5, "{value}");
    assert_eq!(value["parseErrorCount"], 1);
    assert_eq!(value["failureCount"], 2, "{value}");
    assert_eq!(value["slowSpanThresholdMs"], 1000);
    assert_eq!(value["slowSpanCount"], 2);
    assert_eq!(value["topSpansByCount"][0]["name"], "seeded.slow");
    assert_eq!(value["topSpansByCount"][0]["count"], 2);
    assert_eq!(value["slowestSpans"][0]["durationMs"], 2500.0);
    let common = value["commonFailures"].as_array().unwrap();
    assert!(
        common.iter().any(|f| f["name"] == "seeded.fail" && f["cause"] == "boom" && f["count"] == 1),
        "{common:?}"
    );
    let logs_out = value["latestWarningAndErrorLogs"].as_array().unwrap();
    assert_eq!(logs_out.len(), 1, "{logs_out:?}");
    assert_eq!(logs_out[0]["message"], "careful now");
    assert_eq!(logs_out[0]["level"], "Warning");
    assert_eq!(value["logLevelCounts"]["Warning"], 1);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn usage_summary_aggregates_records_and_live_provider_turns() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    struct CodexBinGuard {
        _lock: EnvLockGuard,
        previous: Option<std::ffi::OsString>,
    }
    impl CodexBinGuard {
        fn set(path: &Path) -> Self {
            let lock = EnvLockGuard::acquire();
            let previous = std::env::var_os("T3_CODEX_BIN");
            // SAFETY: env lock serializes mutation in this test binary.
            unsafe { std::env::set_var("T3_CODEX_BIN", path) };
            Self { _lock: lock, previous }
        }
    }
    impl Drop for CodexBinGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`.
            unsafe {
                match &self.previous {
                    Some(v) => std::env::set_var("T3_CODEX_BIN", v),
                    None => std::env::remove_var("T3_CODEX_BIN"),
                }
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let bin = directory.path().join("fake-codex");
    std::fs::write(
        &bin,
        r#"#!/bin/sh
cat >/dev/null
echo '{"type":"thread.started","thread_id":"fake-session"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"Live usage turn"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":25,"reasoning_output_tokens":5}}'
"#,
    )?;
    let mut perms = std::fs::metadata(&bin)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&bin, perms)?;
    let _codex_guard = CodexBinGuard::set(&bin);

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Usage")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Usage thread".into(),
            provider: "codex".into(),
            model: Some("gpt-live".into()),
            writable: true,
        },
    )?;
    let thread2 = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Seeded thread".into(),
            provider: "claude".into(),
            model: Some("claude-sonnet".into()),
            writable: true,
        },
    )?;
    // 2026-12-08T10:30:00Z and a second record the same day.
    let day_ms: i64 = 1_796_724_000_000;
    for (thread_id, provider, model, uncached, cached_read, creation, output, reasoning, at) in [
        (thread2.id, "claude", Some("claude-sonnet"), 100_i64, 40_i64, 10_i64, 50_i64, 0_i64, day_ms),
        (thread2.id, "claude", Some("claude-sonnet"), 20, 0, 0, 5, 0, day_ms + 3_600_000),
    ] {
        store.record_usage(&workbench::store::UsageRecord {
            thread_id,
            provider: provider.to_string(),
            model: model.map(str::to_string),
            uncached_input_tokens: uncached,
            cached_input_tokens: cached_read,
            cache_creation_tokens: creation,
            output_tokens: output,
            reasoning_tokens: reasoning,
            recorded_at_ms: at,
        })?;
    }
    // Beyond the 92-day retention horizon: excluded from summaries.
    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?;
    store.record_usage(&workbench::store::UsageRecord {
        thread_id: thread2.id,
        provider: "claude".to_string(),
        model: Some("claude-sonnet".into()),
        uncached_input_tokens: 999,
        cached_input_tokens: 0,
        cache_creation_tokens: 0,
        output_tokens: 999,
        reasoning_tokens: 0,
        recorded_at_ms: now_ms - 100 * 86_400_000,
    })?;

    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let http_router = serve_router.clone();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn request(socket: &mut ClientSocket, id: i64, tag: &str, payload: Value) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(15), socket.next())
                .await?
                .expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply.get("requestId") == Some(&json!(id)) && reply.get("exit").is_some() {
                return Ok(reply);
            }
        }
    }

    // Live turn through the fake codex records usage automatically. Its record
    // is stamped with the clock, so the window this test asks for has to reach
    // past today: a fixed December end made the live codex bucket vanish the
    // moment the date left December.
    let response = json_post(
        &http_router,
        &format!("/api/v1/threads/{}/send", thread.id),
        json!({"prompt": "Say something"}),
    )
    .await?;
    assert!(response.status().is_success(), "{response:?}");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let records = store.usage_records_between(0, i64::MAX)?;
        if records.iter().any(|r| r.provider == "codex") {
            break;
        }
        anyhow::ensure!(std::time::Instant::now() < deadline, "live usage never recorded");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let reply = request(&mut socket, 1, "server.getUsageSummary", json!({
        "sinceDay": "2026-12-01", "untilDay": "2100-01-01", "timeZone": "UTC",
    })).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let summary = &reply["exit"]["value"];
    let buckets = summary["buckets"].as_array().expect("buckets");
    let claude_bucket = buckets
        .iter()
        .find(|b| b["provider"] == "claude")
        .unwrap_or_else(|| panic!("claude bucket missing: {buckets:?}"));
    assert_eq!(claude_bucket["day"], "2026-12-08");
    assert_eq!(claude_bucket["totals"]["uncachedInputTokens"], 120);
    assert_eq!(claude_bucket["totals"]["cachedInputTokens"], 40);
    assert_eq!(claude_bucket["totals"]["cacheCreationTokens"], 10);
    assert_eq!(claude_bucket["totals"]["outputTokens"], 55);
    assert_eq!(claude_bucket["records"], 2);
    assert_eq!(claude_bucket["sessions"], 1);
    assert_eq!(claude_bucket["costSource"], "unpriced");
    let codex_bucket = buckets
        .iter()
        .find(|b| b["provider"] == "codex")
        .unwrap_or_else(|| panic!("live codex bucket missing: {buckets:?}"));
    assert_eq!(codex_bucket["model"], "gpt-live");
    assert_eq!(codex_bucket["totals"]["uncachedInputTokens"], 70);
    assert_eq!(codex_bucket["totals"]["cachedInputTokens"], 30);
    assert_eq!(codex_bucket["totals"]["outputTokens"], 25);
    assert_eq!(codex_bucket["totals"]["reasoningTokens"], 5);

    // Hour resolution carries hourStart bucket keys.
    let reply = request(&mut socket, 2, "server.getUsageSummary", json!({
        "sinceDay": "2026-12-08", "untilDay": "2026-12-08", "timeZone": "UTC", "resolution": "hour",
    })).await?;
    let hourly = reply["exit"]["value"]["buckets"].as_array().expect("hourly buckets");
    assert!(
        hourly.iter().any(|b| b["provider"] == "claude" && b["hourStart"] == "2026-12-08T10:00:00Z"),
        "{hourly:?}"
    );

    // Model filter excludes the claude model entirely.
    let reply = request(&mut socket, 3, "server.getUsageSummary", json!({
        "sinceDay": "2026-12-01", "untilDay": "2100-01-01", "timeZone": "UTC",
        "modelFilter": {"exclude": [{"provider": "claude", "model": "claude-sonnet"}]},
    })).await?;
    let filtered = reply["exit"]["value"]["buckets"].as_array().expect("filtered buckets");
    assert!(filtered.iter().all(|b| b["provider"] != "claude"), "{filtered:?}");

    // Revision round-trip: identical payload digest → notModified.
    let revision = summary["revision"].as_str().expect("revision").to_string();
    let reply = request(&mut socket, 4, "server.getUsageSummary", json!({
        "sinceDay": "2026-12-01", "untilDay": "2100-01-01", "timeZone": "UTC",
        "ifRevision": revision,
    })).await?;
    assert_eq!(reply["exit"]["value"]["notModified"], true, "{reply}");
    assert_eq!(reply["exit"]["value"]["buckets"], json!([]));
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn filesystem_browse_lists_folders_naturally_and_filters_hidden() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        partial: &str,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "filesystem.browse", "payload": {"partialPath": partial}, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let parent = directory.path().join("folders");
    std::fs::create_dir_all(parent.join("Dir2"))?;
    std::fs::create_dir_all(parent.join("dir10"))?;
    std::fs::create_dir_all(parent.join(".hidden"))?;
    std::fs::write(parent.join("file.txt"), "not a folder\n")?;
    std::os::unix::fs::symlink(parent.join("Dir2"), parent.join("linked"))?;

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let trailing = format!("{}/", parent.to_string_lossy());
    let reply = call(&mut socket, 1, &trailing).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let entries = reply["exit"]["value"]["entries"].as_array().unwrap();
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [".hidden", "Dir2", "dir10", "linked"], "{names:?}");
    assert_eq!(
        reply["exit"]["value"]["parentPath"],
        json!(parent.to_string_lossy())
    );

    let reply = call(
        &mut socket,
        2,
        &format!("{}/d", parent.to_string_lossy()),
    )
    .await?;
    let names: Vec<&str> = reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["Dir2", "dir10"], "{names:?}");

    let reply = call(
        &mut socket,
        3,
        &format!("{}/.h", parent.to_string_lossy()),
    )
    .await?;
    let names: Vec<&str> = reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [".hidden"], "{names:?}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_search_entries_uses_the_git_index_fuzzy_and_images() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "projects.searchEntries", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::create_dir_all(repo.join("assets"))?;
    std::fs::create_dir_all(repo.join("node_modules/pkg"))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join(".gitignore"), "node_modules/\n")?;
    std::fs::write(repo.join("src/main.rs"), "fn main() {}\n")?;
    std::fs::write(repo.join("assets/logo.png"), b"\x89PNG\r\n")?;
    std::fs::write(repo.join("notes.txt"), "notes\n")?;
    std::fs::write(repo.join("node_modules/pkg/big.js"), "ignored\n")?;
    assert!(std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(&repo)
        .status()?
        .success());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Search")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Search".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(&mut socket, 1, json!({"cwd": repo, "query": "mnr", "limit": 50})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry["path"] == "src/main.rs"), "{reply}");

    let reply = call(&mut socket, 2, json!({"cwd": repo, "query": "", "kind": "directory"})).await?;
    let paths: Vec<&str> = reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert!(paths.contains(&"src") && paths.contains(&"assets"), "{paths:?}");
    assert!(!paths.contains(&"node_modules"), "{paths:?}");

    let reply = call(
        &mut socket,
        3,
        json!({"cwd": repo, "query": "", "imageOnly": true}),
    )
    .await?;
    let paths: Vec<&str> = reply["exit"]["value"]["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, ["assets/logo.png"], "{paths:?}");

    let reply = call(&mut socket, 4, json!({"cwd": repo, "query": "big"})).await?;
    assert!(reply["exit"]["value"]["entries"].as_array().unwrap().is_empty());

    let reply = call(&mut socket, 5, json!({"cwd": repo, "query": "", "limit": 1})).await?;
    assert_eq!(reply["exit"]["value"]["truncated"], true);
    assert_eq!(reply["exit"]["value"]["entries"].as_array().unwrap().len(), 1);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn workspace_list_folders_reports_whether_git_folders_have_commits() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    std::fs::create_dir_all(&root)?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .status()?
            .success());
    }
    std::fs::write(root.join("a.txt"), "one\n")?;
    for args in [&["add", "a.txt"][..], &["commit", "-qm", "base"][..]] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .status()?
            .success());
    }
    std::fs::create_dir_all(root.join("empty"))?;
    assert!(std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(root.join("empty"))
        .status()?
        .success());
    std::fs::create_dir_all(root.join("plain"))?;

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(root.to_str().unwrap(), "Folders")?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({
                "_tag": "Request", "id": 1, "tag": "workspace.listFolders",
                "payload": {"projectId": project.id.to_string()}, "headers": []
            })
            .to_string()
            .into(),
        ))
        .await?;
    let frame = socket.next().await.expect("frame")?;
    let reply: Value = serde_json::from_str(&frame.into_text()?)?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let folders = reply["exit"]["value"]["folders"].as_array().unwrap();
    assert!(
        folders
            .iter()
            .all(|folder| folder["path"] != json!(root.to_string_lossy())),
        "project root itself is not a folder entry: {folders:?}"
    );
    let empty = folders
        .iter()
        .find(|folder| folder["name"] == "empty")
        .expect("empty repo");
    assert_eq!(empty["state"], "git");
    assert_eq!(empty["hasCommits"], false);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn preview_stop_local_server_signals_a_live_terminal_listener() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = probe.local_addr()?.port();
    drop(probe);
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Preview")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Preview".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        "terminal.open",
        json!({"threadId": thread.id.to_string(), "terminalId": "default", "cwd": directory.path(), "cols": 80, "rows": 24}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let script = format!(
        "python3 -u -c 'import signal,socket,time; signal.signal(signal.SIGINT, signal.SIG_IGN); s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind((\"127.0.0.1\",{port})); s.listen(); time.sleep(120)'\n"
    );
    let reply = call(
        &mut socket,
        2,
        "terminal.write",
        json!({"threadId": thread.id.to_string(), "terminalId": "default", "data": script}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // Subscribe until discovery finds the listener started inside the PTY.
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 3, "tag": "subscribeDiscoveredLocalServers", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let mut found: Option<Value> = None;
    for _ in 0..20 {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        let reply: Value = serde_json::from_str(&frame.into_text()?)?;
        let Some(servers) = reply["values"][0]["servers"].as_array() else {
            continue;
        };
        if let Some(server) = servers
            .iter()
            .find(|server| server["port"] == json!(port))
        {
            found = Some(server.clone());
            break;
        }
    }
    let server = found.expect("discovered local server");
    let pid = server["pid"].as_u64().expect("pid");
    assert_eq!(server["terminal"]["threadId"], thread.id.to_string());

    let reply = call(
        &mut socket,
        4,
        "preview.stopLocalServer",
        json!({"pid": pid, "port": port}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let stopped = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(stopped.is_ok(), "listener on port {port} kept running");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 3}).to_string().into(),
        ))
        .await?;
    let _ = call(
        &mut socket,
        5,
        "terminal.close",
        json!({"threadId": thread.id.to_string(), "terminalId": "default"}),
    )
    .await?;
    serve.abort();
    Ok(())
}

/// Stopping a discovered server signals its whole process group:
/// a listener forked by a shell wrapper dies with the wrapper.
#[cfg(unix)]
#[tokio::test]
async fn preview_stop_local_server_signals_the_whole_process_group() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        tag: &str,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let probe = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let port = probe.local_addr()?.port();
    drop(probe);
    let pid_file = directory.path().join("listener.pid");
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Preview")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Preview".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        "terminal.open",
        json!({"threadId": thread.id.to_string(), "terminalId": "default", "cwd": directory.path(), "cols": 80, "rows": 24}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    // Wrapper shell (group leader) forks the listener; record both pids.
    let script = format!(
        "sh -c 'echo $$ > {}; python3 -u -c \"import socket,time; s=socket.socket(); s.setsockopt(socket.SOL_SOCKET,socket.SO_REUSEADDR,1); s.bind((\\\"127.0.0.1\\\",{port})); s.listen(); time.sleep(120)\" & echo $! >> {}; wait'\n",
        pid_file.display(),
        pid_file.display()
    );
    let reply = call(
        &mut socket,
        2,
        "terminal.write",
        json!({"threadId": thread.id.to_string(), "terminalId": "default", "data": script}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Request", "id": 3, "tag": "subscribeDiscoveredLocalServers", "payload": {}, "headers": []})
                .to_string()
                .into(),
        ))
        .await?;
    let mut found: Option<Value> = None;
    for _ in 0..20 {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        let reply: Value = serde_json::from_str(&frame.into_text()?)?;
        let Some(servers) = reply["values"][0]["servers"].as_array() else {
            continue;
        };
        if let Some(server) = servers
            .iter()
            .find(|server| server["port"] == json!(port))
        {
            found = Some(server.clone());
            break;
        }
    }
    let server = found.expect("discovered local server");
    let listener_pid = server["pid"].as_u64().expect("pid");
    let recorded = std::fs::read_to_string(&pid_file)?;
    let mut pids = recorded
        .split_whitespace()
        .filter_map(|token| token.parse::<u32>().ok());
    let wrapper_pid = pids.next().expect("wrapper pid");
    let child_pid = pids.next().expect("listener pid file");
    assert_eq!(child_pid as u64, listener_pid, "discovered pid is the forked listener");
    assert_ne!(wrapper_pid, child_pid);

    let reply = call(
        &mut socket,
        4,
        "preview.stopLocalServer",
        json!({"pid": listener_pid, "port": port}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // Whole group gone: wrapper and listener both dead, port closed.
    let stopped = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let wrapper_gone = !Path::new(&format!("/proc/{wrapper_pid}")).exists();
            let listener_gone = !Path::new(&format!("/proc/{child_pid}")).exists();
            let port_closed =
                tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err();
            if wrapper_gone && listener_gone && port_closed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    assert!(stopped.is_ok(), "process group survived stop (wrapper {wrapper_pid}, listener {child_pid})");
    drop(socket);
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn projects_search_contents_supports_regex_unicode_ranges_and_gitignore() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "projects.searchContents", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let repo = directory.path().join("repo");
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::create_dir_all(repo.join("node_modules/pkg"))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()?
            .success());
    }
    std::fs::write(repo.join(".gitignore"), "node_modules/\n")?;
    std::fs::write(
        repo.join("src/notes.txt"),
        "first line\né needle needle\nregex needle\n",
    )?;
    std::fs::write(repo.join("node_modules/pkg/ignored.txt"), "needle\n")?;
    assert!(std::process::Command::new("git")
        .args(["add", ".gitignore", "src"])
        .current_dir(&repo)
        .status()?
        .success());

    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(repo.to_str().unwrap(), "Search")?;
    store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Search".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        json!({"cwd": repo, "query": "needle", "limit": 10, "caseSensitive": true, "wholeWord": false, "useRegex": false}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let matches = reply["exit"]["value"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2, "{matches:?}");
    assert!(matches.iter().all(|m| m["path"] == "src/notes.txt"));
    assert!(reply["exit"]["value"].get("regexFallbackError").is_none());

    let reply = call(
        &mut socket,
        2,
        json!({"cwd": repo, "query": "n[a-z]+dle", "limit": 10, "caseSensitive": true, "wholeWord": false, "useRegex": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    let matches = reply["exit"]["value"]["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2, "{matches:?}");
    assert!(reply["exit"]["value"].get("regexFallbackError").is_none());

    let reply = call(
        &mut socket,
        3,
        json!({"cwd": repo, "query": "needle", "limit": 10, "caseSensitive": true, "wholeWord": true, "useRegex": false}),
    )
    .await?;
    let matches = reply["exit"]["value"]["matches"].as_array().unwrap();
    let unicode_line = matches
        .iter()
        .find(|m| m["lineNumber"] == 2)
        .expect("unicode line");
    let ranges = unicode_line["matchRanges"].as_array().unwrap();
    assert_eq!(ranges.len(), 2, "{ranges:?}");
    // UTF-16 indices: "é " is two units, so the first match starts at 2, not byte 3.
    assert_eq!(ranges[0]["start"], 2, "{ranges:?}");

    let reply = call(
        &mut socket,
        4,
        json!({"cwd": repo, "query": "[", "limit": 10, "caseSensitive": true, "wholeWord": false, "useRegex": true}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert!(reply["exit"]["value"]["regexFallbackError"]
        .as_str()
        .is_some_and(|error| error.contains("literal search used")));
    assert!(reply["exit"]["value"]["matches"].as_array().unwrap().is_empty());
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn check_otlp_endpoint_posts_the_signal_envelope() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "server.checkOtlpEndpoint", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let probe = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let probe_addr = probe.local_addr()?;
    let capture = tokio::spawn(async move {
        let (mut stream, _) = probe.accept().await?;
        let mut request = Vec::new();
        loop {
            let mut chunk = [0u8; 1024];
            let read = tokio::time::timeout(Duration::from_millis(500), stream.read(&mut chunk)).await;
            match read {
                Ok(Ok(0)) | Err(_) => break,
                Ok(Ok(count)) => {
                    request.extend_from_slice(&chunk[..count]);
                    if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                        let header_end = end + 4;
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if request.len() >= header_end + length {
                            break;
                        }
                    }
                }
                Ok(Err(error)) => return Err(error),
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await?;
        Ok::<Vec<u8>, std::io::Error>(request)
    });

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(
        &mut socket,
        1,
        json!({"signal": "traces", "url": format!("http://{probe_addr}/v1/traces")}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["_tag"], "Accepted", "{reply}");
    let request = capture.await??;
    let text = String::from_utf8_lossy(&request);
    assert!(text.starts_with("POST /v1/traces"), "{text}");
    assert!(text.to_ascii_lowercase().contains("content-type: application/json"), "{text}");
    assert!(text.contains("\"resourceSpans\":[]"), "{text}");

    let reply = call(
        &mut socket,
        2,
        json!({"signal": "bogus", "url": format!("http://{probe_addr}/v1/traces")}),
    )
    .await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn get_npm_release_uses_npm_metadata_and_database_migration() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};
    use std::os::unix::fs::PermissionsExt as _;

    async fn call(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        payload: Value,
    ) -> Result<Value> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": "server.getNpmRelease", "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    let directory = tempfile::tempdir()?;
    let npm = directory.path().join("fake-npm");
    std::fs::write(
        &npm,
        r#"#!/bin/sh
case "$4" in
  t3@nightly)
    printf '%s\n' '{"error":{"code":"E404"}}'
    exit 1
    ;;
esac
printf '%s\n' '{"version":"1.2.3","t3code":{"databaseMigration":42}}'
"#,
    )?;
    std::fs::set_permissions(&npm, std::fs::Permissions::from_mode(0o700))?;
    unsafe { std::env::set_var("T3_NPM_BIN", &npm) };

    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;

    let reply = call(&mut socket, 1, json!({"spec": "1.2.3"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"]["version"], "1.2.3");
    assert_eq!(reply["exit"]["value"]["databaseMigration"], 42);

    let reply = call(&mut socket, 2, json!({"spec": "nightly"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    assert_eq!(reply["exit"]["value"], Value::Null);

    let reply = call(&mut socket, 3, json!({"spec": "not-a-version"})).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    unsafe { std::env::remove_var("T3_NPM_BIN") };
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn get_worktree_thread_ids_matches_through_a_symlinked_path() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let worktree = directory.path().join("worktree");
    std::fs::create_dir_all(&worktree)?;
    let alias = directory.path().join("alias");
    std::os::unix::fs::symlink(&worktree, &alias)?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(worktree.to_str().unwrap(), "Worktree")?;
    let thread = store.add_thread(
        project.id,
        worktree.to_str().unwrap(),
        &workbench::store::ThreadSettings {
            title: "Worktree".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    for (id, path) in [(1, alias.to_string_lossy().into_owned()), (2, worktree.to_string_lossy().into_owned())] {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({
                    "_tag": "Request", "id": id, "tag": "orchestration.getWorktreeThreadIds",
                    "payload": {"worktreePath": path}, "headers": []
                })
                .to_string()
                .into(),
            ))
            .await?;
        let frame = socket.next().await.expect("frame")?;
        let reply: Value = serde_json::from_str(&frame.into_text()?)?;
        assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
        assert_eq!(reply["exit"]["value"]["threadIds"], json!([thread.id.to_string()]), "{reply}");
    }
    serve.abort();
    Ok(())
}

#[tokio::test]
async fn terminal_close_keep_history_serves_the_final_scrollback() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    async fn recv_until(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
    ) -> Result<Value> {
        loop {
            let frame = socket.next().await.expect("frame")?;
            let reply: Value = serde_json::from_str(&frame.into_text()?)?;
            if reply["requestId"] == json!(id) {
                return Ok(reply);
            }
        }
    }

    async fn send(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        id: u64,
        tag: &str,
        payload: Value,
    ) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []})
                    .to_string()
                    .into(),
            ))
            .await?;
        Ok(())
    }

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let project = store.add_project(directory.path().to_str().unwrap(), "Terminal")?;
    let thread = store.add_thread(
        project.id,
        &project.path,
        &workbench::store::ThreadSettings {
            title: "Terminal".into(),
            provider: "codex".into(),
            model: None,
            writable: true,
        },
    )?;
    let server = Server::new(store, directory.path().join("wt"), None, None)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2"))
            .await?;
    let thread_id = thread.id.to_string();
    send(
        &mut socket,
        1,
        "terminal.open",
        json!({"threadId": thread_id, "terminalId": "default", "cwd": directory.path()}),
    )
    .await?;
    let reply = recv_until(&mut socket, 1).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    send(
        &mut socket,
        2,
        "terminal.write",
        json!({"threadId": thread_id, "terminalId": "default", "data": "echo kept-marker-42\n"}),
    )
    .await?;
    let reply = recv_until(&mut socket, 2).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    tokio::time::sleep(Duration::from_millis(250)).await;
    send(
        &mut socket,
        3,
        "terminal.attach",
        json!({"threadId": thread_id, "terminalId": "default"}),
    )
    .await?;
    let reply = recv_until(&mut socket, 3).await?;
    assert!(reply["values"][0]["snapshot"]["history"]
        .as_str()
        .unwrap()
        .contains("kept-marker-42"), "{reply}");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 3}).to_string().into(),
        ))
        .await?;

    send(
        &mut socket,
        4,
        "terminal.close",
        json!({"threadId": thread_id, "terminalId": "default", "deleteHistory": false}),
    )
    .await?;
    let reply = recv_until(&mut socket, 4).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");

    // History survives close and is served by observe with an exited status.
    send(
        &mut socket,
        5,
        "terminal.observe",
        json!({"threadId": thread_id, "terminalId": "default"}),
    )
    .await?;
    let reply = recv_until(&mut socket, 5).await?;
    assert_eq!(reply["_tag"], "Chunk", "{reply}");
    let snapshot = &reply["values"][0]["snapshot"];
    assert!(snapshot["history"].as_str().unwrap().contains("kept-marker-42"));
    assert_eq!(snapshot["status"], "exited");
    socket
        .send(tokio_tungstenite::tungstenite::Message::Text(
            json!({"_tag": "Interrupt", "requestId": 5}).to_string().into(),
        ))
        .await?;

    // deleteHistory=true drops the kept history.
    send(
        &mut socket,
        6,
        "terminal.close",
        json!({"threadId": thread_id, "terminalId": "default", "deleteHistory": true}),
    )
    .await?;
    let reply = recv_until(&mut socket, 6).await?;
    assert_eq!(reply["exit"]["_tag"], "Success", "{reply}");
    send(
        &mut socket,
        7,
        "terminal.observe",
        json!({"threadId": thread_id, "terminalId": "default"}),
    )
    .await?;
    let reply = recv_until(&mut socket, 7).await?;
    assert_eq!(reply["exit"]["_tag"], "Failure", "{reply}");
    serve.abort();
    Ok(())
}

/// `server.updateSettings` is the other route into the same record, and it used
/// to write whatever a client sent straight into the blob. A sensitive MCP value
/// goes to the secret store from here too, so the stored record and both reads
/// stay redacted whichever route carried the write.
#[tokio::test]
async fn update_settings_route_keeps_a_secret_out_of_the_settings_blob() -> Result<()> {
    use futures_util::{SinkExt as _, StreamExt as _};

    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    store.add_project(directory.path().to_str().unwrap(), "Demo")?;
    let server = Server::new(
        store.clone(),
        directory.path().join("worktrees"),
        None,
        None,
    )?;
    let router = server.router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let serve_router = server.router();
    let serve = tokio::spawn(async move {
        let _ = axum::serve(listener, serve_router).await;
    });

    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/ws?orchestrationProtocol=2")).await?;
    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn recv_json(socket: &mut ClientSocket) -> Result<Value> {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await?
            .expect("frame")?;
        Ok(serde_json::from_str(&message.into_text()?)?)
    }
    async fn send_json(socket: &mut ClientSocket, value: Value) -> Result<()> {
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await?;
        Ok(())
    }

    send_json(
        &mut socket,
        json!({"_tag": "Request", "id": 1, "tag": "server.updateSettings", "payload": {"patch": {
            "mcpServers": {"dialogs": {"enabled": true, "transport": {
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "server-filesystem"],
                "env": [{"name": "API_TOKEN", "value": "tok-123", "sensitive": true}],
            }}}
        }}, "headers": []}),
    )
    .await?;
    let reply = recv_json(&mut socket).await?;
    assert!(!reply.to_string().contains("tok-123"), "{reply}");
    assert_eq!(
        reply["exit"]["value"]["mcpServers"]["dialogs"]["transport"]["env"][0]["valueRedacted"],
        json!(true),
        "{reply}"
    );
    drop(socket);

    // The blob holds the redacted row, not the value.
    let stored = store.server_settings_json()?.expect("settings saved");
    assert!(!stored.contains("tok-123"), "{stored}");
    let parsed: Value = serde_json::from_str(&stored)?;
    assert_eq!(
        parsed["mcpServers"]["dialogs"]["transport"]["env"][0],
        json!({"name": "API_TOKEN", "value": "", "sensitive": true, "valueRedacted": true}),
        "{stored}"
    );

    // The value is in its own private file.
    let secrets = directory.path().join("secrets");
    let files: Vec<std::path::PathBuf> = std::fs::read_dir(&secrets)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(std::fs::read_to_string(&files[0])?, "tok-123");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&files[0])?.permissions().mode() & 0o777,
            0o600
        );
    }

    // Neither read shows it.
    for route in ["/api/v1/settings", "/api/v1/mcp/servers"] {
        let body = json_body(get(&router, route).await?).await?;
        assert!(!body.to_string().contains("tok-123"), "{route}: {body}");
    }

    serve.abort();
    Ok(())
}

/// Settings > MCP's write half: the environment's own servers are stored in the
/// settings record T3 uses (`mcpServers`, each with `enabled` and `transport`),
/// added, edited and removed through `POST /api/v1/mcp/servers`, and read back
/// from the store rather than from the request that wrote them.
#[tokio::test]
async fn mcp_servers_are_stored_edited_removed_and_validated() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    store.add_project(directory.path().to_str().unwrap(), "Folders")?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let listed = json_body(get(&router, "/api/v1/mcp/servers").await?).await?;
    assert_eq!(listed["configured"], json!([]), "{listed}");

    // A stdio server with arguments and an environment variable.
    let added = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "files", "config": {"enabled": true, "transport": {
            "type": "stdio",
            "command": " npx ",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
            "env": [{"name": "ROOT", "value": "/tmp", "sensitive": false}],
        }}}),
    )
    .await?;
    assert_eq!(added.status(), StatusCode::OK, "{added:?}");
    let body = json_body(added).await?;
    assert_eq!(body["configured"][0]["name"], json!("files"), "{body}");
    assert_eq!(
        body["configured"][0]["summary"],
        json!("npx -y @modelcontextprotocol/server-filesystem /tmp"),
        "{body}"
    );
    assert_eq!(
        body["configured"][0]["transport"]["env"][0]["name"],
        json!("ROOT"),
        "{body}"
    );

    // The proof is the store: the record the route wrote, in T3's shape.
    let stored = store.server_settings_json()?.expect("settings saved");
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(
        stored["mcpServers"]["files"],
        json!({"enabled": true, "transport": {
            "type": "stdio",
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
            "env": [{"name": "ROOT", "value": "/tmp", "sensitive": false}],
        }}),
        "{stored}"
    );
    // The same record is what the settings page reads.
    let settings = json_body(get(&router, "/api/v1/settings").await?).await?;
    assert_eq!(
        settings["mcpServers"]["files"]["transport"]["command"],
        json!("npx")
    );

    // Edit: the command, the arguments and a sensitive value replace the old ones.
    let edited = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "files", "config": {"enabled": true, "transport": {
            "type": "stdio",
            "command": "node",
            "args": ["server.js"],
            "env": [{"name": "API_TOKEN", "value": "s3cret", "sensitive": true}],
        }}}),
    )
    .await?;
    assert_eq!(edited.status(), StatusCode::OK, "{edited:?}");
    let body = json_body(edited).await?;
    assert_eq!(body["configured"][0]["summary"], json!("node server.js"), "{body}");
    assert_eq!(
        body["configured"][0]["transport"]["env"][0]["sensitive"],
        json!(true)
    );

    // A server on the other transport: http with a header reference.
    let remote = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "docs", "config": {"transport": {
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": [{"name": "Authorization", "value": "Bearer ${DOCS_TOKEN}", "sensitive": false}],
        }}}),
    )
    .await?;
    assert_eq!(remote.status(), StatusCode::OK, "{remote:?}");
    let body = json_body(remote).await?;
    assert_eq!(body["configured"].as_array().map(Vec::len), Some(2), "{body}");
    // Sorted by name, and the switch is on when the request leaves it out.
    assert_eq!(body["configured"][0]["name"], json!("docs"), "{body}");
    assert_eq!(body["configured"][0]["enabled"], json!(true), "{body}");
    assert_eq!(body["configured"][1]["name"], json!("files"), "{body}");
    let stored = store.server_settings_json()?.expect("settings saved");
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(
        stored["mcpServers"]["docs"]["transport"]["headers"][0]["value"],
        json!("Bearer ${DOCS_TOKEN}"),
        "{stored}"
    );

    // Refusals, each with the reason the form shows.
    let mut stdio = |command: &str| {
        json!({"transport": {"type": "stdio", "command": command}})
    };
    for (body, needle) in [
        (json!({"name": "Files", "config": stdio("npx")}), "lowercase"),
        (json!({"name": "t3-code", "config": stdio("npx")}), "reserved"),
        (json!({"name": "empty", "config": stdio("  ")}), "command"),
        (
            json!({"name": "nourl", "config": {"transport": {"type": "http", "url": ""}}}),
            "URL",
        ),
        (
            json!({"name": "sse", "config": {"transport": {"type": "sse", "url": "https://x.example"}}}),
            "sse",
        ),
        (
            json!({"name": "files", "config": {"transport": {"type": "stdio", "command": "npx",
                "env": [{"name": "A", "value": "", "sensitive": true}]}}}),
            "needs a value",
        ),
    ] {
        let refused = json_post(&router, "/api/v1/mcp/servers", body.clone()).await?;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{body}");
        let message = text(refused).await?;
        assert!(message.contains(needle), "{body}: {message}");
    }
    // A refusal left the record alone.
    let stored = store.server_settings_json()?.expect("settings saved");
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(
        stored["mcpServers"]["files"]["transport"]["command"],
        json!("node"),
        "{stored}"
    );

    // Remove: `config: null` drops one server, and only that one.
    let removed = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "files", "config": null}),
    )
    .await?;
    assert_eq!(removed.status(), StatusCode::OK, "{removed:?}");
    let body = json_body(removed).await?;
    assert_eq!(body["configured"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["configured"][0]["name"], json!("docs"), "{body}");
    let gone = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "files", "config": null}),
    )
    .await?;
    assert_eq!(gone.status(), StatusCode::BAD_REQUEST, "{gone:?}");

    let cleared = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "docs", "config": null}),
    )
    .await?;
    assert_eq!(cleared.status(), StatusCode::OK, "{cleared:?}");
    let body = json_body(cleared).await?;
    assert_eq!(body["configured"], json!([]), "{body}");
    let stored = store.server_settings_json()?.expect("settings saved");
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(stored["mcpServers"], json!({}), "{stored}");
    Ok(())
}

/// A sensitive MCP variable lives in the secret store, not in the settings
/// record: the settings read and the server list never show it, an empty
/// redacted row keeps it, and removing the server removes its file.
#[tokio::test]
async fn a_sensitive_mcp_value_never_appears_in_a_settings_read() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = Store::open(Path::new(":memory:"))?;
    let server = Server::new(store.clone(), directory.path().join("wt"), None, None)?;
    let router = server.router();

    let saved = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "search-gateway", "config": {"enabled": true, "transport": {
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": [
                {"name": "X-Tenant", "value": "acme"},
                {"name": "Authorization", "value": "Bearer sk-live-2f9c41", "sensitive": true},
            ],
        }}}),
    )
    .await?;
    assert_eq!(saved.status(), StatusCode::OK, "{saved:?}");

    // The record on disk is a pointer, not the value.
    let stored = store.server_settings_json()?.expect("settings saved");
    assert!(!stored.contains("sk-live"), "{stored}");
    let stored: Value = serde_json::from_str(&stored)?;
    assert_eq!(
        stored["mcpServers"]["search-gateway"]["transport"]["headers"][1],
        json!({"name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true}),
        "{stored}"
    );

    // Neither read shows it.
    for route in ["/api/v1/settings", "/api/v1/mcp/servers"] {
        let body = json_body(get(&router, route).await?).await?;
        assert!(!body.to_string().contains("sk-live"), "{route}: {body}");
    }
    let settings = json_body(get(&router, "/api/v1/settings").await?).await?;
    assert_eq!(
        settings["mcpServers"]["search-gateway"]["transport"]["headers"][1]["valueRedacted"],
        json!(true),
        "{settings}"
    );
    let listed = json_body(get(&router, "/api/v1/mcp/servers").await?).await?;
    assert_eq!(
        listed["configured"][0]["transport"]["headers"][1]["value"],
        json!(""),
        "{listed}"
    );

    // The value is in the store, in its own private file.
    let name = "mcp-env-c2VhcmNoLWdhdGV3YXk-header-QXV0aG9yaXphdGlvbg.bin";
    let path = directory.path().join("secrets").join(name);
    assert_eq!(std::fs::read_to_string(&path)?, "Bearer sk-live-2f9c41");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    }

    // A dialog sends the row back as it was shown: the stored secret stays.
    let edited = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "search-gateway", "config": {"enabled": true, "transport": {
            "type": "http",
            "url": "https://mcp.example.com/mcp",
            "headers": [
                {"name": "X-Tenant", "value": "acme"},
                {"name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true},
            ],
        }}}),
    )
    .await?;
    assert_eq!(edited.status(), StatusCode::OK, "{edited:?}");
    assert_eq!(std::fs::read_to_string(&path)?, "Bearer sk-live-2f9c41");

    // Removing the server removes its secret file.
    let removed = json_post(
        &router,
        "/api/v1/mcp/servers",
        json!({"name": "search-gateway", "config": null}),
    )
    .await?;
    assert_eq!(removed.status(), StatusCode::OK, "{removed:?}");
    assert!(!path.exists(), "the secret file is gone with the server");
    Ok(())
}
