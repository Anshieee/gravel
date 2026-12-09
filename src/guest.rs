//! Guest-share pages and routes (`/guest`, `/api/guest/…`).
//!
//! A share lets one unauthenticated browser watch a thread and propose
//! messages the owner sends or dismisses from the thread view. The
//! credential in the share link is exchanged (redeem) for a per-share
//! session cookie; only its SHA-256 hash is stored. Shares expire
//! after 24h. This is the local analogue of upstream's T3-Connect
//! guest flow: there is no tunnel hostname, so `host` is the public
//! origin host (or `localhost`) and the link is a same-origin path.

use std::{
    fmt::Write,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Form, Router,
    extract::{Path as RoutePath, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        Html, IntoResponse, Redirect, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    auth::Principal,
    server::{ApiError, App},
    store::{GuestMessage, GuestShare},
    web::esc,
};

fn tr(locale: &str, id: &str) -> String {
    crate::i18n::t(locale, id)
}

pub(crate) const GUEST_SHARE_TTL_SECONDS: i64 = 24 * 60 * 60;
pub(crate) const GUEST_PENDING_LIMIT: usize = 3;
pub(crate) const GUEST_MESSAGE_MAX_CHARS: usize = 4_000;
pub(crate) const GUEST_NAME_MAX_CHARS: usize = 40;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/guest", get(guest_page))
        .route("/api/guest/redeem", post(guest_redeem))
        .route("/api/guest/submit", post(guest_submit))
        .route("/api/guest/stream", get(guest_stream))
        .route(
            "/thread/{id}/guest-messages/{gid}/send",
            post(guest_message_send),
        )
        .route(
            "/thread/{id}/guest-messages/{gid}/dismiss",
            post(guest_message_dismiss),
        )
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub(crate) fn sha256_hex(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("getrandom must succeed on supported platforms");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) struct CreatedGuestShare {
    pub id: String,
    pub credential: String,
}

/// Create a share row for a thread (credential returned once, for the
/// link; only its hash is stored).
pub(crate) fn create_share(app: &App, thread_id: i64) -> Result<CreatedGuestShare, String> {
    let id = format!("gs_{}", random_hex(12));
    let credential = random_hex(32);
    let created_at = now_secs();
    let expires_at = created_at + GUEST_SHARE_TTL_SECONDS;
    let host = app
        .auth
        .origin_host()
        .unwrap_or_else(|| "localhost".to_string());
    app.store
        .create_guest_share(
            &id,
            thread_id,
            &sha256_hex(&credential),
            &host,
            created_at,
            expires_at,
        )
        .map_err(|error| error.to_string())?;
    Ok(CreatedGuestShare { id, credential })
}

fn share_expired(share: &GuestShare) -> bool {
    now_secs() > share.expires_at
}

fn guest_name_valid(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > GUEST_NAME_MAX_CHARS {
        return false;
    }
    !trimmed.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}'
                    | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    })
}

fn cookie_session(headers: &HeaderMap, share_id: &str) -> Option<String> {
    let name = format!("t3_guest_{share_id}");
    crate::settings_ui::cookie_value(headers, &name)
}

fn session_share(app: &App, headers: &HeaderMap, share_id: &str) -> Option<GuestShare> {
    let presented = cookie_session(headers, share_id)?;
    let share = app.store.guest_share(share_id).ok().flatten()?;
    (sha256_hex(&presented) == share.credential_hash).then_some(share)
}

fn guest_message_value(message: &GuestMessage) -> Value {
    let mut value = json!({
        "id": message.id,
        "text": message.text,
        "status": message.status,
        "submittedAt": crate::server::iso_utc(message.submitted_at),
    });
    if let Ok(attachments) = serde_json::from_str::<Value>(&message.attachments_json)
        && attachments.as_array().is_some_and(|items| !items.is_empty())
    {
        value["attachments"] = attachments;
    }
    value
}

fn guest_view(app: &App, share: &GuestShare) -> Result<Value, String> {
    let thread = app
        .store
        .thread(share.thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "shared thread unavailable".to_string())?;
    let messages = app
        .store
        .guest_messages(&share.id)
        .map_err(|error| error.to_string())?;
    let driver = crate::provider::providers()
        .iter()
        .any(|provider| provider.id == thread.provider)
        .then_some(thread.provider.clone());
    let model_name = thread
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_else(|| thread.provider.clone());
    Ok(json!({
        "shareId": share.id,
        "title": thread.title,
        "guestName": share.guest_name.clone().unwrap_or_default(),
        "expiresAt": crate::server::iso_utc(share.expires_at),
        "messages": messages.iter().map(guest_message_value).collect::<Vec<_>>(),
        "model": {
            "driver": driver,
            "name": model_name,
        },
    }))
}

#[derive(Deserialize)]
struct GuestQuery {
    share: Option<String>,
    credential: Option<String>,
}

fn page_shell(locale: &str, title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="{locale}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} · Guest view · T3 Code</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="guest-main">{body}</main></body></html>"#,
        title = esc(title),
        body = body,
    )
}

async fn guest_page(
    State(app): State<App>,
    Query(query): Query<GuestQuery>,
    req: Request,
) -> Response {
    let locale = crate::settings_ui::locale_for_request(&app, req.headers());
    let Some(share_id) = query.share.filter(|s| !s.trim().is_empty()) else {
        return Html(page_shell(
            locale,
            &tr(locale, "guest_link"),
            &format!(
                "<h1>{}</h1><p role=\"alert\">{}</p>",
                tr(locale, "guest_link"),
                tr(locale, "local.guest_link_missing")
            ),
        ))
        .into_response();
    };
    let share = match app.store.guest_share(&share_id) {
        Ok(Some(share)) => share,
        _ => {
            return Html(page_shell(
                locale,
                &tr(locale, "guest_link"),
                &format!(
                    "<h1>{}</h1><p role=\"alert\">{}</p>",
                    tr(locale, "guest_link"),
                    tr(locale, "local.guest_link_not_found")
                ),
            ))
            .into_response();
        }
    };
    if share_expired(&share) {
        return Html(page_shell(
            locale,
            &tr(locale, "local.guest_link_ended"),
            &format!(
                "<h1>{}</h1><p>{}</p>",
                tr(locale, "local.guest_link_has_ended"),
                tr(locale, "local.ask_owner_new_link")
            ),
        ))
        .into_response();
    }
    let thread = match app.store.thread(share.thread_id) {
        Ok(Some(thread)) => thread,
        _ => {
            return Html(page_shell(
                locale,
                &tr(locale, "guest_link"),
                &format!(
                    "<h1>{}</h1><p role=\"alert\">{}</p>",
                    tr(locale, "guest_link"),
                    tr(locale, "local.shared_thread_unavailable")
                ),
            ))
            .into_response();
        }
    };
    // Not redeemed yet: the link credential (first visit) or the session
    // cookie (return visits) proves possession; redeeming sets the name.
    let session = session_share(&app, req.headers(), &share_id);
    let link_credential_ok = query
        .credential
        .as_deref()
        .is_some_and(|cred| sha256_hex(cred) == share.credential_hash);
    if session.is_none() && share.guest_name.is_none() {
        let credential_field = query.credential.as_deref().unwrap_or_default();
        let body = format!(
            "<h1>{}</h1><p>{}</p>\
             <form method=\"post\" action=\"/api/guest/redeem\">\
             <input type=\"hidden\" name=\"share_id\" value=\"{}\">\
             <input type=\"hidden\" name=\"credential\" value=\"{}\">\
             <label>{} <input name=\"name\" maxlength=\"40\" required></label>\
             <button class=\"btn\" type=\"submit\">{}</button></form>",
            esc(&thread.title),
            tr(locale, "local.guest_invite"),
            esc(&share_id),
            esc(credential_field),
            tr(locale, "display_name"),
            tr(locale, "join"),
        );
        return Html(page_shell(locale, &tr(locale, "local.join_shared_thread"), &body))
            .into_response();
    }
    if session.is_none() && !link_credential_ok {
        let body = format!(
            "<h1>{}</h1><p role=\"alert\">{}</p>",
            esc(&thread.title),
            tr(locale, "local.link_needs_credential")
        );
        return Html(page_shell(locale, &tr(locale, "local.shared_thread"), &body))
            .into_response();
    }
    let share = session.unwrap_or(share);
    let messages = app.store.guest_messages(&share.id).unwrap_or_default();
    let pending = messages.iter().filter(|m| m.status == "pending").count();
    let snapshot = app.store.snapshot(thread.id).ok().flatten();
    let mut body = String::new();
    let expires = crate::i18n::format_datetime(locale, share.expires_at);
    let guest_name = share
        .guest_name
        .clone()
        .unwrap_or_else(|| tr(locale, "local.guest"));
    let watching = crate::i18n::t_with(
        locale,
        "local.watching_as",
        &[("name", &guest_name), ("date", &expires)],
    );
    write!(body, "<h1>{}</h1><p>{watching}</p>", esc(&thread.title)).unwrap();
    write!(body, "<h2>{}</h2>", tr(locale, "thread")).unwrap();
    match &snapshot {
        Some(snapshot) if !snapshot.messages.is_empty() => {
            body.push_str("<ol class=\"guest-transcript\">");
            for message in &snapshot.messages {
                body.push_str(&format!(
                    "<li><strong>{}</strong> {}</li>",
                    esc(&message.role),
                    esc(&message.text)
                ));
            }
            body.push_str("</ol>");
        }
        _ => {
            write!(body, "<p>{}</p>", tr(locale, "local.no_messages_yet")).unwrap();
        }
    }
    write!(
        body,
        "<h2>{}</h2>",
        tr(locale, "local.your_proposed_messages")
    )
    .unwrap();
    if messages.is_empty() {
        write!(body, "<p>{}</p>", tr(locale, "local.none_yet")).unwrap();
    } else {
        body.push_str("<ul>");
        for message in &messages {
            body.push_str(&format!(
                "<li>{} · <em>{}</em></li>",
                esc(&message.text),
                esc(&message.status)
            ));
        }
        body.push_str("</ul>");
    }
    if pending >= GUEST_PENDING_LIMIT {
        write!(
            body,
            "<p>{}</p>",
            tr(locale, "local.owner_not_answered")
        )
        .unwrap();
    } else {
        write!(
            body,
            "<form method=\"post\" action=\"/api/guest/submit\">\
             <input type=\"hidden\" name=\"share_id\" value=\"{}\">\
             <label>{} <textarea name=\"text\" rows=\"3\" maxlength=\"4000\" required></textarea></label>\
             <button class=\"btn\" type=\"submit\">{}</button></form>",
            esc(&share.id),
            tr(locale, "local.propose_a_message"),
            tr(locale, "local.propose_message"),
        )
        .unwrap();
    }
    Html(page_shell(locale, &tr(locale, "local.shared_thread"), &body)).into_response()
}

#[derive(Deserialize)]
struct RedeemForm {
    share_id: String,
    credential: String,
    name: String,
}

async fn guest_redeem(
    State(app): State<App>,
    Form(form): Form<RedeemForm>,
) -> Response {
    let share = match app.store.guest_share(&form.share_id) {
        Ok(Some(share)) => share,
        _ => return (StatusCode::NOT_FOUND, "Share not found").into_response(),
    };
    if share_expired(&share) {
        return (StatusCode::GONE, "This guest link has ended").into_response();
    }
    if sha256_hex(form.credential.trim()) != share.credential_hash {
        return (StatusCode::FORBIDDEN, "Invalid guest credential").into_response();
    }
    let name = form.name.trim().to_string();
    if !guest_name_valid(&name) {
        return (StatusCode::BAD_REQUEST, "Choose a single-line display name up to 40 characters").into_response();
    }
    let _ = app.store.redeem_guest_share(&share.id, &name);
    let mut response =
        Redirect::to(&format!("/guest?share={}", share.id)).into_response();
    let cookie = format!(
        "t3_guest_{}={}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax",
        share.id,
        form.credential.trim(),
        GUEST_SHARE_TTL_SECONDS,
    );
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

#[derive(Deserialize)]
struct SubmitForm {
    share_id: String,
    text: String,
}

async fn guest_submit(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<SubmitForm>,
) -> Response {
    let Some(share) = session_share(&app, &headers, &form.share_id) else {
        return (StatusCode::FORBIDDEN, "This link needs a redeemed guest session").into_response();
    };
    if share_expired(&share) {
        return (StatusCode::GONE, "This guest link has ended").into_response();
    }
    let text = form.text.trim().to_string();
    if text.is_empty() || text.chars().count() > GUEST_MESSAGE_MAX_CHARS {
        return (
            StatusCode::BAD_REQUEST,
            format!("Message must be 1 to {GUEST_MESSAGE_MAX_CHARS} characters"),
        )
            .into_response();
    }
    let pending = app
        .store
        .guest_messages(&share.id)
        .map(|messages| messages.iter().filter(|m| m.status == "pending").count())
        .unwrap_or(GUEST_PENDING_LIMIT);
    if pending >= GUEST_PENDING_LIMIT {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            "The owner has not answered your earlier proposals yet",
        )
            .into_response();
    }
    let id = format!("gm_{}", random_hex(12));
    if let Err(error) = app.store.add_guest_message(&id, &share.id, &text, now_secs()) {
        return (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response();
    }
    let _ = app.updates.send(share.thread_id);
    Redirect::to(&format!("/guest?share={}", share.id)).into_response()
}

async fn guest_stream(
    State(app): State<App>,
    Query(query): Query<GuestQuery>,
    req: Request,
) -> Response {
    let Some(share_id) = query.share.filter(|s| !s.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, "share required").into_response();
    };
    let Some(share) = session_share(&app, req.headers(), &share_id) else {
        return (StatusCode::FORBIDDEN, "This link needs a redeemed guest session").into_response();
    };
    if share_expired(&share) {
        return (StatusCode::GONE, "This guest link has ended").into_response();
    }
    let thread_id = share.thread_id;
    let stream = async_stream::stream! {
        let mut updates = app.updates.subscribe();
        // Opening: view first, then the thread snapshot item.
        if let Ok(view) = guest_view(&app, &share) {
            yield Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "view", "view": view }).to_string()));
        }
        if let Ok(Some(snapshot)) = app.store.snapshot(thread_id) {
            let item = json!({
                "kind": "snapshot",
                "snapshotSequence": crate::server::snapshot_sequence(&snapshot),
                "projection": crate::server::projection(&snapshot, None, 0..snapshot.messages.len()),
            });
            yield Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "thread", "item": item }).to_string()));
        }
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => break,
                update = updates.recv() => {
                    match update {
                        Ok(updated) if updated != thread_id => continue,
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                    if share_expired(&share) {
                        yield Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "ended" }).to_string()));
                        break;
                    }
                    if let Ok(Some(snapshot)) = app.store.snapshot(thread_id) {
                        let item = json!({
                            "kind": "snapshot",
                            "snapshotSequence": crate::server::snapshot_sequence(&snapshot),
                            "projection": crate::server::projection(&snapshot, None, 0..snapshot.messages.len()),
                        });
                        yield Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "thread", "item": item }).to_string()));
                    }
                    if let Ok(view) = guest_view(&app, &share) {
                        yield Ok::<Event, std::convert::Infallible>(Event::default().data(json!({ "type": "view", "view": view }).to_string()));
                    }
                }
            }
        }
    };
    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(15)).text("keep-alive"))
        .into_response()
}

async fn guest_message_action(
    app: &App,
    principal: Principal,
    thread_id: i64,
    gid: &str,
    send: bool,
) -> Result<Redirect, ApiError> {
    if !principal.operates() {
        return Err(ApiError::forbidden("Operator access is required"));
    }
    let thread = app.thread(thread_id)?;
    let _ = thread;
    let messages = app.store.pending_guest_messages_for_thread(thread_id)?;
    let Some(message) = messages.iter().find(|m| m.id == gid) else {
        return Err(ApiError::missing("Pending guest message not found"));
    };
    if send {
        let text = message.text.clone();
        let id = message.id.clone();
        // Mark sent only after the prompt is accepted, so a failed send
        // leaves the proposal pending for the owner to retry.
        app.send(thread_id, text).await?;
        app.store.set_guest_message_status(&id, "sent")?;
    } else {
        app.store.set_guest_message_status(gid, "dismissed")?;
    }
    let _ = app.updates.send(thread_id);
    Ok(Redirect::to(&format!("/?thread={thread_id}")))
}

async fn guest_message_send(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath((id, gid)): RoutePath<(i64, String)>,
) -> Result<Redirect, ApiError> {
    guest_message_action(&app, principal, id, &gid, true).await
}

async fn guest_message_dismiss(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    RoutePath((id, gid)): RoutePath<(i64, String)>,
) -> Result<Redirect, ApiError> {
    guest_message_action(&app, principal, id, &gid, false).await
}
