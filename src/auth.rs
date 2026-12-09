use std::{net::IpAddr, sync::Arc};

use anyhow::{Result, ensure};
use axum::{
    Extension, Form, Json, Router,
    extract::{FromRef, Path, Request, State},
    http::{HeaderName, HeaderValue, Method, StatusCode, Uri, header, uri::Authority},
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::{
    devices::{Access, DeviceSession, Devices, Grant, PairingCredential, SESSION_SECONDS},
    server::ApiError,
    store::Store,
    web::esc,
};

const SESSION_COOKIE: &str = "workbench_session";

#[derive(Debug, Clone, Copy)]
pub(crate) struct Principal {
    access: Access,
    device: Option<DeviceSession>,
}

impl Principal {
    const ADMIN: Self = Self {
        access: Access::Admin,
        device: None,
    };

    pub(crate) fn operates(self) -> bool {
        self.access != Access::ReadOnly
    }

    pub(crate) fn administers(self) -> bool {
        self.access == Access::Admin
    }
}

#[derive(Clone)]
pub(crate) struct Auth {
    origin: Option<Arc<str>>,
    authority: Option<Authority>,
    token: Option<Arc<str>>,
    devices: Devices,
}

impl Auth {
    pub(crate) fn new(origin: Option<&str>, token: Option<String>, store: Store) -> Result<Self> {
        let authority = if let Some(origin) = origin {
            let uri: Uri = origin.parse()?;
            ensure!(
                uri.scheme_str() == Some("https"),
                "Public origin must use HTTPS"
            );
            ensure!(
                uri.path() == "/" && uri.query().is_none(),
                "Public origin must be an HTTPS origin"
            );
            let authority = uri.authority().cloned();
            ensure!(
                authority
                    .as_ref()
                    .is_some_and(|value| !value.as_str().contains('@')),
                "Public origin must contain a host"
            );
            ensure!(token.is_some(), "Public origin requires an access token");
            authority
        } else {
            None
        };
        let origin = origin
            .map(reqwest::Url::parse)
            .transpose()?
            .map(|url| Arc::from(url.origin().ascii_serialization()));

        if let Some(token) = &token {
            ensure!(
                token.len() == 64 && token.bytes().all(|c| c.is_ascii_hexdigit()),
                "Expected a 64-character hexadecimal access token",
            );
        }
        Ok(Self {
            origin,
            authority,
            token: token.map(Arc::from),
            devices: Devices::new(store),
        })
    }

    fn accepts_host(&self, authority: &Authority) -> bool {
        if let Some(configured) = &self.authority {
            return configured.host().eq_ignore_ascii_case(authority.host())
                && configured.port_u16().unwrap_or(443) == authority.port_u16().unwrap_or(443);
        }
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
    }

    pub(crate) fn requires_token(&self) -> bool {
        self.token.is_some()
    }

    fn accepts_origin(&self, origin: &str, authority: &Authority) -> bool {
        if let Some(expected) = &self.origin {
            return origin == expected.as_ref();
        }
        let Ok(origin) = origin.parse::<Uri>() else {
            return false;
        };
        origin.scheme_str() == Some("http")
            && origin.path() == "/"
            && origin.query().is_none()
            && origin.authority().is_some_and(|site| {
                site.host().eq_ignore_ascii_case(authority.host())
                    && site.port_u16().unwrap_or(80) == authority.port_u16().unwrap_or(80)
            })
    }

    fn authenticates(&self, candidate: &str) -> bool {
        self.token
            .as_ref()
            .is_some_and(|token| bool::from(token.as_bytes().ct_eq(candidate.as_bytes())))
    }

    fn resolve(&self, candidate: &str) -> Result<Option<Principal>> {
        if self.authenticates(candidate) {
            return Ok(Some(Principal::ADMIN));
        }
        Ok(self
            .devices
            .authenticate(candidate)?
            .map(|device| Principal {
                access: device.access,
                device: Some(device),
            }))
    }

    pub(crate) async fn session_ended(&self, principal: Principal) {
        if let Some(device) = principal.device {
            self.devices.session_ended(device.id).await;
        } else {
            std::future::pending().await
        }
    }

    fn cookie(&self, token: &str, lifetime: i64) -> HeaderValue {
        let secure = if self.origin.is_some() {
            "; Secure"
        } else {
            ""
        };
        HeaderValue::from_str(&format!(
            "{SESSION_COOKIE}={token}; Path=/; Max-Age={lifetime}; HttpOnly; SameSite=Strict{secure}"
        ))
        .expect("Session cookies contain only fixed ASCII and generated credentials")
    }
}

pub(crate) async fn guard(State(auth): State<Auth>, mut req: Request, next: Next) -> Response {
    let authority = req
        .headers()
        .get(header::HOST)
        .and_then(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<Authority>().ok())
        })
        .or_else(|| req.uri().authority().cloned());
    let Some(authority) = authority.filter(|value| auth.accepts_host(value)) else {
        return (StatusCode::MISDIRECTED_REQUEST, "Unrecognized host").into_response();
    };

    let path = req.uri().path();
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) || path == "/mcp" {
        let origin_ok = match req.headers().get(header::ORIGIN) {
            Some(value) => value
                .to_str()
                .is_ok_and(|value| auth.accepts_origin(value, &authority)),
            None => !req.headers().contains_key("sec-fetch-site"),
        };
        if !origin_ok {
            return (
                StatusCode::FORBIDDEN,
                "Use the Workbench origin to submit requests",
            )
                .into_response();
        }
    }

    let public = matches!(
        path,
        "/healthz" | "/login" | "/workbench.css" | "/pair" | "/api/v1/auth/pair/redeem"
    );
    let mut refresh_cookie = None;
    let principal = if auth.requires_token() && !public {
        let cookie = req
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .find_map(|value| {
                value.to_str().ok()?.split(';').find_map(|pair| {
                    let (name, token) = pair.trim().split_once('=')?;
                    (name == SESSION_COOKIE).then_some(token)
                })
            });
        let authorization = req.headers().get(header::AUTHORIZATION);
        let credential = match authorization {
            Some(value) => value
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer ")),
            None => cookie,
        };
        let principal = match credential
            .map(|candidate| auth.resolve(candidate))
            .transpose()
        {
            Ok(principal) => principal.flatten(),
            Err(error) => {
                tracing::error!(%error, "Device authentication failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not validate device session",
                )
                    .into_response();
            }
        };
        let Some(principal) = principal else {
            if path == "/mcp"
                || path.starts_with("/api/")
                || !matches!(*req.method(), Method::GET | Method::HEAD)
            {
                return (StatusCode::UNAUTHORIZED, "Access token required").into_response();
            }
            return Redirect::to("/login").into_response();
        };
        if authorization.is_none() && principal.device.is_some_and(|device| device.refreshed) {
            refresh_cookie = cookie.map(|token| auth.cookie(token, SESSION_SECONDS));
        }
        principal
    } else {
        Principal::ADMIN
    };

    let administration = path == "/access"
        || path.starts_with("/access/")
        || (path.starts_with("/api/v1/auth/") && !public);
    if administration && (!auth.requires_token() || !principal.administers()) {
        return (StatusCode::FORBIDDEN, "Administrator access required").into_response();
    }
    if !principal.operates() && !read_only_route(req.method(), path) {
        return (StatusCode::FORBIDDEN, "This device has read-only access").into_response();
    }
    req.extensions_mut().insert(principal);

    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    if let Some(cookie) = refresh_cookie {
        headers.entry(header::SET_COOKIE).or_insert(cookie);
    }
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("x-frame-options", "SAMEORIGIN"),
        (
            "content-security-policy",
            "default-src 'none'; style-src 'self'; img-src 'self'; frame-src 'self'; frame-ancestors 'self'; form-action 'self'; base-uri 'none'",
        ),
    ] {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

fn read_only_route(method: &Method, path: &str) -> bool {
    if method == Method::POST && path == "/logout" {
        return true;
    }
    if !matches!(*method, Method::GET | Method::HEAD) {
        return false;
    }
    if matches!(
        path,
        "/" | "/search"
            | "/api/v1/search"
            | "/api/v1/providers"
            | "/api/v1/projects"
            | "/api/v1/threads"
    ) {
        return true;
    }
    let path = path.strip_prefix('/').unwrap_or(path);
    let mut segments = path.split('/');
    let kind = match segments.next() {
        Some("transcript") => None,
        Some("thread") => Some("export"),
        Some("api") if segments.next() == Some("v1") && segments.next() == Some("threads") => {
            Some("events")
        }
        _ => return false,
    };
    if !segments
        .next()
        .is_some_and(|id| id.parse::<i64>().is_ok_and(|id| id > 0))
    {
        return false;
    }
    match (kind, segments.next(), segments.next()) {
        (None, None, None) => true,
        (Some("events"), None, None) => true,
        (Some(expected), Some(actual), None) => expected == actual,
        _ => false,
    }
}

pub(crate) fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Auth: FromRef<S>,
{
    Router::new()
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .route("/pair", get(pair_page).post(pair_form))
        .route("/access", get(access_page))
        .route("/access/pairings", post(issue_form))
        .route("/access/pairings/{id}/revoke", post(revoke_pairing_form))
        .route("/access/devices/{id}/revoke", post(revoke_device_form))
        .route("/api/v1/auth/pair/redeem", post(redeem_json))
        .route("/api/v1/auth/pairings", get(pairings_json).post(issue_json))
        .route(
            "/api/v1/auth/pairings/{id}/revoke",
            post(revoke_pairing_json),
        )
        .route("/api/v1/auth/devices", get(devices_json))
        .route("/api/v1/auth/devices/{id}/revoke", post(revoke_device_json))
}

const LOGIN_PAGE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in · Workbench</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="workspace-panel"><h1>Sign in to Workbench</h1>
<form method="post" action="/login">
<label>Access token <input name="token" type="password" required autocomplete="current-password"></label>
<button type="submit">Sign in</button>
</form><p><a href="/pair">Pair a device</a></p></main></body></html>"#;

pub(crate) async fn login_page() -> Html<&'static str> {
    Html(LOGIN_PAGE)
}

#[derive(Deserialize)]
pub(crate) struct Login {
    token: String,
}

pub(crate) async fn login(
    State(auth): State<Auth>,
    Form(form): Form<Login>,
) -> Result<Response, ApiError> {
    if !auth.authenticates(form.token.trim()) {
        return Ok((StatusCode::UNAUTHORIZED, Html(LOGIN_PAGE)).into_response());
    }
    let token = auth.devices.administrator_cookie()?;
    Ok(sign_in(&auth, &token))
}

fn sign_in(auth: &Auth, token: &str) -> Response {
    let mut response = Redirect::to("/").into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, auth.cookie(token, SESSION_SECONDS));
    response
}

pub(crate) async fn logout(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
) -> Result<Response, ApiError> {
    if let Some(device) = principal.device {
        auth.devices.revoke(device.id)?;
    }
    let mut response = Redirect::to("/login").into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, auth.cookie("", 0));
    Ok(response)
}

const PAIR_PAGE: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pair a device · Workbench</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="workspace-panel"><h1>Pair a device</h1>
<p>Enter a one-time code from the host's access settings.</p>
<form class="stacked-form" method="post" action="/pair">
<label>Pairing code <input name="code" type="password" autocomplete="one-time-code"
 required maxlength="52" autocapitalize="off" spellcheck="false"></label>
<button class="btn btn-primary" type="submit">Pair device</button>
</form><p><a href="/login">Sign in with an access token</a></p></main></body></html>"#;

async fn pair_page(State(auth): State<Auth>) -> Result<Html<&'static str>, ApiError> {
    if !auth.requires_token() {
        return Err(ApiError::forbidden(
            "Device pairing requires token authentication on the host",
        ));
    }
    Ok(Html(PAIR_PAGE))
}

#[derive(Deserialize)]
struct PairRequest {
    code: String,
    access: Option<Grant>,
}

async fn pair_form(
    State(auth): State<Auth>,
    Form(form): Form<PairRequest>,
) -> Result<Response, ApiError> {
    let paired = redeem(&auth, form)?;
    Ok(sign_in(&auth, &paired.token))
}

async fn redeem_json(
    State(auth): State<Auth>,
    Json(form): Json<PairRequest>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((StatusCode::CREATED, Json(redeem(&auth, form)?)))
}

fn redeem(auth: &Auth, form: PairRequest) -> Result<crate::devices::SessionCredential, ApiError> {
    if !auth.requires_token() {
        return Err(ApiError::forbidden(
            "Device pairing requires token authentication on the host",
        ));
    }
    auth.devices
        .redeem(form.code.trim(), form.access)?
        .ok_or_else(|| {
            ApiError::unauthorized(
                "Pairing code is expired, already used, or insufficient for the requested access",
            )
        })
}

#[derive(Deserialize)]
struct InviteRequest {
    label: String,
    access: Grant,
}

fn issue(auth: &Auth, form: InviteRequest) -> Result<PairingCredential, ApiError> {
    let label = form.label.trim();
    if label.is_empty() || label.len() > 80 || label.chars().any(char::is_control) {
        return Err(ApiError::bad(
            "Use a device label of up to 80 bytes on one line",
        ));
    }
    Ok(auth.devices.issue(label, form.access)?)
}

async fn issue_json(
    State(auth): State<Auth>,
    Json(form): Json<InviteRequest>,
) -> Result<impl IntoResponse, ApiError> {
    Ok((StatusCode::CREATED, Json(issue(&auth, form)?)))
}

async fn issue_form(
    State(auth): State<Auth>,
    Form(form): Form<InviteRequest>,
) -> Result<Html<String>, ApiError> {
    let invite = issue(&auth, form)?;
    Ok(Html(render_access(&auth, Some(&invite))?))
}

async fn access_page(State(auth): State<Auth>) -> Result<Html<String>, ApiError> {
    Ok(Html(render_access(&auth, None)?))
}

async fn devices_json(State(auth): State<Auth>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(auth.devices.list()?))
}

async fn pairings_json(State(auth): State<Auth>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(auth.devices.list_pairings()?))
}

fn revoke_device(auth: &Auth, id: i64) -> Result<(), ApiError> {
    if !auth.devices.revoke(id)? {
        return Err(ApiError::missing("Device session not found"));
    }
    Ok(())
}

fn revoke_pairing(auth: &Auth, id: i64) -> Result<(), ApiError> {
    if !auth.devices.revoke_pairing(id)? {
        return Err(ApiError::missing("Pairing code not found"));
    }
    Ok(())
}

async fn revoke_device_form(
    State(auth): State<Auth>,
    Path(id): Path<i64>,
) -> Result<Redirect, ApiError> {
    revoke_device(&auth, id)?;
    Ok(Redirect::to("/access"))
}

async fn revoke_device_json(
    State(auth): State<Auth>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    revoke_device(&auth, id)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke_pairing_form(
    State(auth): State<Auth>,
    Path(id): Path<i64>,
) -> Result<Redirect, ApiError> {
    revoke_pairing(&auth, id)?;
    Ok(Redirect::to("/access"))
}

async fn revoke_pairing_json(
    State(auth): State<Auth>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    revoke_pairing(&auth, id)?;
    Ok(StatusCode::NO_CONTENT)
}

fn render_access(auth: &Auth, invite: Option<&PairingCredential>) -> Result<String, ApiError> {
    use std::fmt::Write;
    let mut html = String::from(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Device access · Workbench</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="workspace-panel"><p><a href="/">Workspace</a></p><h1>Device access</h1>
<section class="panel"><h2>Pair a device</h2>
<form class="stacked-form" action="/access/pairings" method="post">
<label>Device label <input name="label" required maxlength="80"></label>
<label>Access <select name="access"><option value="read-only">Read-only</option>
<option value="operator">Operator</option></select></label>
<p>Operators can run agents and terminal commands on this host.</p>
<button class="btn btn-primary" type="submit">Create pairing code</button>
</form>"#,
    );
    if let Some(invite) = invite {
        write!(
            html,
            "<p role=\"status\">Enter this code on the other device within 10 minutes.</p>\
             <p><code>{}</code></p>",
            esc(&invite.code)
        )
        .unwrap();
    }
    html.push_str("</section><section class=\"panel\"><h2>Outstanding codes</h2><ul>");
    for pairing in auth.devices.list_pairings()? {
        write!(
            html,
            "<li><form method=\"post\" action=\"/access/pairings/{}/revoke\">\
             <strong>{}</strong> · {} <button class=\"btn\" type=\"submit\">Revoke code</button></form></li>",
            pairing.id, esc(&pairing.label), pairing.access.as_str(),
        )
        .unwrap();
    }
    html.push_str("</ul></section><section class=\"panel\"><h2>Device sessions</h2><ul>");
    for device in auth.devices.list()? {
        write!(
            html,
            "<li><form method=\"post\" action=\"/access/devices/{}/revoke\">\
             <strong>{}</strong> · {} <button class=\"btn\" type=\"submit\">Revoke device</button></form></li>",
            device.id, esc(&device.label), device.access.as_str(),
        )
        .unwrap();
    }
    html.push_str("</ul></section></main></body></html>");
    Ok(html)
}
