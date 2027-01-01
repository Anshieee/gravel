use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use anyhow::{Result, ensure};
use axum::{
    Extension, Form, Json, Router,
    extract::{Path, Query, Request, State},
    http::{
        HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header, uri::Authority,
    },
    middleware::Next,
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{
    devices::{Access, DeviceSession, Devices, Grant, PairingCredential, SESSION_SECONDS},
    server::{ApiError, random_hex},
    store::Store,
    web::esc,
};

const SESSION_COOKIE: &str = "workbench_session";

#[derive(Debug, Clone, Copy)]
pub(crate) struct Principal {
    access: Access,
    device: Option<DeviceSession>,
}

/// Whether this request carried a credential the host accepted, and via
/// the session cookie vs the bearer token. Public paths resolve
/// opportunistically so `/api/auth/session` can report real state; other
/// handlers keep using `Principal` unchanged.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionInfo {
    pub authenticated: bool,
    pub via_cookie: bool,
    pub via_dpop: bool,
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

    pub(crate) fn device_id(self) -> Option<i64> {
        self.device.map(|device| device.id)
    }
}

#[derive(Clone)]
pub(crate) struct Auth {
    origin: Option<Arc<str>>,
    authority: Option<Authority>,
    token: Option<Arc<str>>,
    pub(crate) devices: Devices,
    store: Store,
    /// Single-use websocket tickets live in SQLite so a restart does not
    /// invalidate a client that already minted one.
    csrf_tokens: Arc<Mutex<HashMap<String, (String, i64)>>>,
}

impl Auth {
    /// Host part of the configured public origin, when serving behind
    /// an HTTPS reverse proxy.
    pub(crate) fn origin_host(&self) -> Option<String> {
        let origin = self.origin.as_deref()?;
        let uri: Uri = origin.parse().ok()?;
        uri.authority().map(|authority| authority.host().to_string())
    }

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
            devices: Devices::new(store.clone()),
            store,
            csrf_tokens: Arc::default(),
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

    fn now_unix() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64)
    }

    /// Mint a single-use websocket ticket for `use_` ("" = either use).
    pub(crate) fn mint_ticket(&self, principal: Principal, use_: &str) -> Result<(String, i64), ApiError> {
        let ticket = random_hex::<32>().map_err(ApiError::from)?;
        let expires = Self::now_unix() + 300;
        let digest = ring::digest::digest(&ring::digest::SHA256, ticket.as_bytes());
        self.store
            .insert_ws_ticket(
                digest.as_ref(),
                use_,
                principal.device.map(|device| device.id),
                principal.device.is_none(),
                expires,
            )
            .map_err(ApiError::from)?;
        Ok((ticket, expires))
    }

    /// Consume a ticket for `required_use` ("rpc" for /ws). Tickets minted
    /// at the bare path (empty use) validate for either use upstream. An
    /// rpc ticket for a DPoP-bound session also requires the proof passed in
    /// the upgrade query (`?dpop=`); media tickets stay unbound because an
    /// `<img>`/EventSource cannot carry a fresh proof per request.
    pub(crate) fn consume_ticket(
        &self,
        ticket: &str,
        required_use: &str,
        proof: Option<&str>,
        target: &str,
    ) -> Option<Principal> {
        let digest = ring::digest::digest(&ring::digest::SHA256, ticket.as_bytes());
        let (use_, device_id, admin, _expires) = self
            .store
            .peek_ws_ticket(digest.as_ref(), Self::now_unix())
            .ok()??;
        if !use_.is_empty() && use_ != required_use {
            return None;
        }
        let principal = if admin {
            Principal::ADMIN
        } else {
            let device = self.devices.session_by_id(device_id?).ok()??;
            Principal {
                access: device.access,
                device: Some(device),
            }
        };
        if let Some(device) = &principal.device
            && required_use == "rpc"
            && let Some(bound) = device.proof_key_thumbprint()
        {
            let mut headers = HeaderMap::new();
            headers.insert("dpop", HeaderValue::from_str(proof?).ok()?);
            let proof = crate::dpop::verify(
                &headers,
                "GET",
                target,
                Self::now_unix(),
                Some(bound),
                Some(ticket),
            )?;
            if !self
                .store
                .consume_dpop_replay(&proof.replay_key, proof.expires_at)
                .ok()?
            {
                return None;
            }
        }
        if !self.store.delete_ws_ticket(digest.as_ref()).ok()? {
            return None;
        }
        Some(principal)
    }

    fn mint_csrf(&self, principal: Principal) -> Result<String, ApiError> {
        let token = random_hex::<24>().map_err(ApiError::from)?;
        let mut tokens = self
            .csrf_tokens
            .lock()
            .map_err(|_| ApiError::from(anyhow::anyhow!("csrf lock poisoned")))?;
        tokens.insert(
            token.clone(),
            (
                principal.access.as_str().to_string(),
                Self::now_unix() + 600,
            ),
        );
        Ok(token)
    }

    fn consume_csrf(&self, token: &str, principal: Principal) -> bool {
        let Ok(mut tokens) = self.csrf_tokens.lock() else {
            return false;
        };
        match tokens.remove(token) {
            Some((access, expires)) => {
                expires > Self::now_unix() && access == principal.access.as_str()
            }
            None => false,
        }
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

/// RFC 9449 challenge for a missing, invalid, or replayed DPoP proof.
fn dpop_unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [
            (
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("DPoP algs=\"ES256\""),
            ),
            (header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8")),
        ],
        "A valid DPoP proof is required",
    )
        .into_response()
}

fn ticket_from_query(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "ticket" && !value.is_empty()).then(|| value.to_string())
    })
}

/// DPoP proof for a WebSocket upgrade. JWTs are URL-safe, so the raw query
/// value needs no percent-decoding.
fn ticket_proof_from_query(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "dpop" && !value.is_empty()).then(|| value.to_string())
    })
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
    let workspace_shell = path == "/" || path.starts_with("/draft/");
    let settings_shell = path.starts_with("/settings/");
    let device_surface = path == "/settings/devices"
        || (path.starts_with("/thread/") && path.ends_with("/devices"));
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS)
        || matches!(path, "/mcp" | "/api/preview-stream/ws")
    {
        let origin_ok = match req.headers().get(header::ORIGIN) {
            Some(value) => value
                .to_str()
                .is_ok_and(|value| auth.accepts_origin(value, &authority)),
            None => !req.headers().contains_key("sec-fetch-site"),
        };
        if !origin_ok {
            return (
                StatusCode::FORBIDDEN,
                "Use the Gravel origin to submit requests",
            )
                .into_response();
        }
    }

    let public = path.starts_with("/api/hooks/")
        || path.starts_with("/api/assets/")
        || path.starts_with("/api/attachments/upload/")
        || path == "/guest"
        || path.starts_with("/api/guest/")
        || matches!(
            path,
            "/healthz"
                | "/login"
                | "/workbench.css"
                | "/workbench-composer.js"
                | "/workbench-browser.js"
                | "/workbench-device.js"
                | "/workbench-settings.js"
                | "/workbench-palette.js"
                | "/workbench-notifications.js"
                | "/workbench-nav.js"
                | "/inter-variable.woff2"
                | "/pair"
                | "/api/v1/auth/pair/redeem"
                | "/.well-known/t3/environment"
                | "/api/peer-link/client-pairing"
                | "/api/auth/session"
                | "/api/auth/browser-session"
                | "/oauth/mcp/register"
                | "/oauth/mcp/authorize"
                | "/oauth/mcp/token"
                | "/oauth/mcp/revoke"
                | "/oauth/token"
                | "/api/t3-connect/health"
                | "/api/t3-connect/mint-credential"
                | "/api/voice/cloud/openrouter/callback"
                | "/connect-agent"
                | "/connect-agent/decision"
                | "/.well-known/oauth-protected-resource"
                | "/.well-known/oauth-protected-resource/mcp"
                | "/.well-known/oauth-authorization-server"
        );
    let mut refresh_cookie = None;
    let mut session_info = SessionInfo {
        authenticated: true,
        via_cookie: false,
        via_dpop: false,
    };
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
        let ticket_use = match path {
            "/ws" => "rpc",
            "/api/preview-stream/ws" => "media",
            path if path.starts_with("/api/v1/devices/")
                && matches!(*req.method(), Method::GET | Method::HEAD)
                && (path.ends_with("/screenshot") || path.ends_with("/stream.mjpeg")) => "media",
            // Thread workspace-file previews (mobile/web media clients fetch
            // these without an Authorization header, via a media ticket).
            path if path.starts_with("/api/v1/threads/")
                && *req.method() == Method::GET
                && path.ends_with("/file") => "media",
            _ => "",
        };
        let ticket = (!ticket_use.is_empty()).then(|| ticket_from_query(req.uri().query())).flatten();
        let bearer = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let dpop_token = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(crate::dpop::authorization_token);
        let (credential, source) = match (bearer, dpop_token) {
            (Some(token), _) => (Some(token), "bearer"),
            (None, Some(token)) => (Some(token), "dpop"),
            (None, None) => (cookie, "cookie"),
        };
        let via_ticket = authorization.is_none() && credential.is_none() && ticket.is_some();
        let principal = if via_ticket {
            let target = format!(
                "{}{}",
                request_origin(&auth, req.headers()),
                req.uri().path()
            );
            auth.consume_ticket(
                ticket.as_deref().expect("checked"),
                ticket_use,
                ticket_proof_from_query(req.uri().query()).as_deref(),
                &target,
            )
        } else {
            let resolved = match credential.map(|candidate| auth.resolve(candidate)).transpose() {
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
            let Some(principal) = resolved else {
                if path == "/mcp"
                    || path.starts_with("/api/")
                    || !matches!(*req.method(), Method::GET | Method::HEAD)
                {
                    return (StatusCode::UNAUTHORIZED, "Access token required").into_response();
                }
                return Redirect::to("/login").into_response();
            };
            if let Some(bound) = principal
                .device
                .as_ref()
                .and_then(DeviceSession::proof_key_thumbprint)
            {
                if source != "dpop" {
                    return dpop_unauthorized();
                }
                let target = format!(
                    "{}{}",
                    request_origin(&auth, req.headers()),
                    req.uri().path()
                );
                let Some(proof) = crate::dpop::verify(
                    req.headers(),
                    req.method().as_str(),
                    &target,
                    Auth::now_unix(),
                    Some(bound),
                    credential,
                ) else {
                    return dpop_unauthorized();
                };
                match auth.store.consume_dpop_replay(&proof.replay_key, proof.expires_at) {
                    Ok(true) => {}
                    Ok(false) => return dpop_unauthorized(),
                    Err(error) => {
                        tracing::error!(%error, "Could not record DPoP proof");
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Could not validate device session",
                        )
                            .into_response();
                    }
                }
            } else if source == "dpop" {
                return dpop_unauthorized();
            }
            session_info.via_cookie = authorization.is_none() && cookie.is_some();
            session_info.via_dpop = source == "dpop";
            if authorization.is_none()
                && principal
                    .device
                    .as_ref()
                    .is_some_and(|device| device.refreshed)
            {
                refresh_cookie = cookie.map(|token| auth.cookie(token, SESSION_SECONDS));
            }
            Some(principal)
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
        principal
    } else if auth.requires_token() {
        // Public path on a token host: resolve any credential provided so
        // `/api/auth/session` reports real state. Unresolved public
        // handlers keep the ADMIN fallback principal as before.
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
        let bearer = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let dpop_token = authorization
            .and_then(|value| value.to_str().ok())
            .and_then(crate::dpop::authorization_token);
        let (credential, source) = match (bearer, dpop_token) {
            (Some(token), _) => (Some(token), "bearer"),
            (None, Some(token)) => (Some(token), "dpop"),
            (None, None) => (cookie, "cookie"),
        };
        let mut resolved = credential
            .and_then(|candidate| auth.resolve(candidate).ok())
            .flatten();
        if let Some(principal) = resolved.as_ref()
            && let Some(bound) = principal
                .device
                .as_ref()
                .and_then(DeviceSession::proof_key_thumbprint)
        {
            let target = format!(
                "{}{}",
                request_origin(&auth, req.headers()),
                req.uri().path()
            );
            let valid = source == "dpop"
                && crate::dpop::verify(
                    req.headers(),
                    req.method().as_str(),
                    &target,
                    Auth::now_unix(),
                    Some(bound),
                    credential,
                )
                .is_some_and(|proof| {
                    auth.store
                        .consume_dpop_replay(&proof.replay_key, proof.expires_at)
                        .unwrap_or(false)
                });
            if !valid {
                resolved = None;
            }
        } else if source == "dpop" {
            resolved = None;
        }
        session_info.authenticated = resolved.is_some();
        session_info.via_cookie = authorization.is_none() && resolved.is_some();
        session_info.via_dpop = source == "dpop" && resolved.is_some();
        resolved.unwrap_or(Principal::ADMIN)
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
    req.extensions_mut().insert(session_info);

    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    if let Some(cookie) = refresh_cookie {
        headers.entry(header::SET_COOKIE).or_insert(cookie);
    }
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        // Chromium sends an opaque Origin on form navigation under no-referrer.
        // Keep the Origin check strict while withholding referrers off-origin.
        ("referrer-policy", "same-origin"),
        ("cache-control", "no-store"),
        ("x-frame-options", "SAMEORIGIN"),
        (
            "content-security-policy",
            if device_surface {
                "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'self'; form-action 'self'; base-uri 'none'"
            } else if workspace_shell || settings_shell {
                "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'self'; form-action 'self'; base-uri 'none'"
            } else {
                "default-src 'none'; style-src 'self'; font-src 'self'; img-src 'self'; frame-src 'self'; frame-ancestors 'self'; form-action 'self'; base-uri 'none'"
            },
        ),
    ] {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

fn read_only_route(method: &Method, path: &str) -> bool {
    if method == Method::POST && matches!(path,
        "/logout" | "/settings/appearance" | "/api/auth/websocket-ticket"
        | "/api/auth/websocket-ticket/rpc" | "/api/auth/websocket-ticket/media"
    ) {
        return true;
    }
    // Agent-awareness registration is a read-only device's own opt-in to
    // receive alerts (its deliveries/activity reads are GETs below); it
    // grants no operating power over threads.
    if path == "/api/v1/agent-awareness/devices"
        || path.starts_with("/api/v1/agent-awareness/devices/")
    {
        return true;
    }
    if matches!(*method, Method::GET | Method::HEAD)
        && path.starts_with("/api/v1/agent-awareness/")
    {
        return true;
    }
    if !matches!(*method, Method::GET | Method::HEAD) {
        return false;
    }
    if path.starts_with("/api/orchestration/")
        || path.starts_with("/draft/")
        || matches!(path, "/ws" | "/api/preview-stream/ws")
    {
        return true;
    }
    if path == "/settings" || path.starts_with("/settings/") {
        return true;
    }
    // Viewing the device list/screenshots is read-only; sending input
    // (POST) and every `device.*` mutation stay operator-level.
    if path == "/api/v1/devices"
        || (path.starts_with("/api/v1/devices/")
            && (path.ends_with("/screenshot") || path.ends_with("/stream.mjpeg")))
    {
        return true;
    }
    if matches!(
        path,
        "/" | "/search" | "/welcome"
            | "/api/v1/search"
            | "/api/v1/providers"
            | "/api/v1/projects"
            | "/api/v1/threads"
            | "/workflows"
            | "/api/v1/workflows/definitions"
            | "/api/v1/issue-trackers"
            | "/api/auth/session"
            | "/.well-known/t3/environment"
    ) {
        return true;
    }
    let path = path.strip_prefix('/').unwrap_or(path);
    if let Some(tracker_path) = path.strip_prefix("api/v1/issue-trackers/") {
        let segments: Vec<_> = tracker_path.split('/').collect();
        return matches!(
            segments.as_slice(),
            [_] | [_, "scopes", _, "issues"] | [_, "issues", _] | [_, "issues", _, "comments"]
        );
    }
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
        (Some("events"), Some("terminal"), Some("session" | "events")) => segments.next().is_none(),
        (Some("export"), Some("terminal"), Some("output")) => segments.next().is_none(),
        (Some("export"), Some("devices"), None) => true,
        (Some(expected), Some(actual), None) => expected == actual,
        _ => false,
    }
}

pub(crate) fn routes() -> Router<crate::server::App> {
    Router::new()
        .route("/.well-known/t3/environment", get(environment_descriptor))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth_protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth_protected_resource_mcp),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server),
        )
        .route("/api/auth/session", get(auth_session))
        .route("/api/auth/browser-session", post(browser_session))
        .route("/oauth/mcp/register", post(oauth_register))
        .route("/oauth/mcp/authorize", get(oauth_authorize))
        .route("/oauth/mcp/approval", post(oauth_approval))
        .route("/oauth/mcp/decision", post(oauth_decision_json))
        .route("/oauth/mcp/token", post(oauth_token))
        .route("/oauth/mcp/revoke", post(oauth_revoke))
        .route("/oauth/token", post(oauth_token_exchange))
        .route(
            "/api/auth/connect-devices/approve",
            post(approve_connect_device),
        )
        .route(
            "/api/auth/connect-devices/revoke",
            post(revoke_connect_device),
        )
        .route("/api/peer-links", get(peer_links_index))
        .route("/api/peer-link/client-pairing", post(peer_client_pairing))
        .route("/api/v1/peer-links", get(peer_links_index))
        .route("/api/v1/peer-links/link", post(peer_links_create))
        .route("/api/v1/peer-links/unlink", post(peer_links_remove))
        .route("/api/v1/peer-links/threads", post(peer_links_threads))
        .route("/api/v1/peer-links/thread", post(peer_links_thread))
        .route("/api/peer-links/link", post(peer_links_create))
        .route("/api/peer-links/unlink", post(peer_links_remove))
        .route("/api/connect/link-proof", post(connect_link_proof))
        .route("/api/connect/relay-config", post(connect_relay_config))
        .route("/api/connect/link-state", get(connect_link_state))
        .route("/api/connect/reachability", post(connect_reachability))
        .route("/api/connect/unlink", post(connect_unlink))
        .route("/api/connect/preferences", post(connect_preferences))
        .route(
            "/api/connect/live-activity-preference",
            post(connect_live_activity_preference),
        )
        .route("/api/t3-connect/health", post(connect_relay_not_configured))
        .route(
            "/api/t3-connect/mint-credential",
            post(connect_relay_not_configured),
        )
        .route("/connect-agent", get(connect_agent_page))
        .route("/connect-agent/decision", post(connect_agent_decision))
        .route("/api/auth/pairing-token", post(pairing_credential))
        .route("/api/auth/pairing-links/revoke", post(revoke_pairing_link))
        .route("/api/auth/clients/revoke", post(revoke_client))
        .route("/api/auth/clients/revoke-others", post(revoke_other_clients))
        .route("/api/auth/websocket-ticket", post(websocket_ticket_bare))
        .route(
            "/api/auth/websocket-ticket/{use}",
            post(websocket_ticket_for),
        )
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

/// Upstream scope literals (`AuthGrantScope` in `packages/contracts/src/
/// auth.ts`): every grantable scope except retained `review:write`.
const ALL_GRANT_SCOPES: [&str; 17] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "filesystem:read",
    "filesystem:write",
    "source-control:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
    "relay:configure",
];

pub(crate) fn scopes_for(access: Access) -> Vec<&'static str> {
    match access {
        Access::Admin => ALL_GRANT_SCOPES.to_vec(),
        Access::Operator => vec![
            "orchestration:read",
            "orchestration:operate",
            "preview:operate",
            "terminal:read",
            "terminal:operate",
            "filesystem:read",
            "filesystem:write",
            "source-control:write",
        ],
        Access::ReadOnly => vec![
            "orchestration:read",
            "terminal:read",
            "filesystem:read",
        ],
    }
}

fn platform_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        _ => "unknown",
    }
}

fn platform_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}

/// Upstream `metadata.get descriptor`
/// (`GET /.well-known/t3/environment`, success
/// `ExecutionEnvironmentDescriptor`). Single-environment host: id `local`,
/// no optional capabilities claimed.
pub(crate) fn environment_descriptor_value(store: &Store) -> Value {
    json!({
        "environmentId": "local",
        "label": environment_label(store),
        "platform": {
            "os": platform_os(),
            "arch": platform_arch(),
            "machine": "server",
        },
        "serverVersion": env!("CARGO_PKG_VERSION"),
        "orchestrationProtocolVersion": 2,
        "capabilities": environment_capabilities_value(),
    })
}

/// Capabilities this host really serves, using upstream names so clients
/// hide or offer features exactly where Workbench supports them. Anything
/// not implemented stays absent rather than being claimed.
pub(crate) fn environment_capabilities_value() -> Value {
    json!({
        "repositoryIdentity": true,
        "connectionProbe": true,
        "accessTokenRenewal": true,
        "attachmentUploads": true,
        "fileAttachments": {
            "maxUploadBytes": crate::attachments::MAX_ATTACHMENT_BYTES,
        },
        "pullRequests": true,
        "pullRequestChecks": true,
        "issues": true,
        "vcsBranchStatus": true,
        "inlineMessageContext": true,
        "storageCleanup": true,
        "storageCleanupRun": true,
        "databaseStorage": true,
        "otlpEndpointCheck": true,
        "secretSourceCheck": true,
        "projectWorktreeCleanup": true,
        "worktreesDirectory": true,
        "threadForceStop": true,
        "environmentThemes": true,
        "threadPinning": true,
        "threadPullRequestLinking": true,
        "threadStop": true,
        "localServerStop": true,
        "threadPullRequests": true,
        "threadPullRequestWatch": true,
        "pullRequestStackActions": true,
        "npmReleaseLookup": true,
        "projectCloneTracking": true,
        "ignoredFileListing": true,
        "ignoredFileSearch": true,
        "environmentName": true,
        "commandOutputStreaming": true,
        "serverBrowser": true,
        "triage": true,
        "htmlPreviewTheme": true,
        "linkedThreadRefreshes": true,
        // What a linked environment may rely on here: this host keeps links and
        // serves a linked thread's stream, history pages and item detail to a
        // link's session (upstream `linkThreadStream`). The pairing flags
        // (`linkClientPairing`, `linkPairingForLink`) stay absent until this
        // host authenticates a link session the way upstream does, and
        // `linkFence` stays absent because work a link starts here is not yet
        // fenced to that link.
        "peerLinks": true,
        "linkThreadStream": true,
        "agentFeedback": true,
        "issueLinkedThreads": true,
    })
}

pub(crate) fn environment_label(store: &Store) -> String {
    std::env::var("WORKBENCH_ENVIRONMENT_LABEL")
        .ok()
        .or_else(|| {
            let settings = store.server_settings_json().ok().flatten()?;
            let settings: Value = serde_json::from_str(&settings).ok()?;
            settings["environmentName"].as_str().map(str::to_owned)
        })
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty() && !label.chars().any(char::is_control))
        .unwrap_or_else(|| "Local".into())
}

async fn environment_descriptor(State(app): State<crate::server::App>) -> Json<Value> {
    Json(environment_descriptor_value(&app.store))
}

/// Upstream `ServerAuthDescriptor` for this host's auth configuration.
pub(crate) fn auth_descriptor_value(auth: &Auth) -> Value {
    let policy = if auth.origin.is_some() {
        "remote-reachable"
    } else if auth.requires_token() {
        "loopback-browser"
    } else {
        "unsafe-no-auth"
    };
    json!({
        "policy": policy,
        "bootstrapMethods": if auth.requires_token() { json!(["one-time-token"]) } else { json!([]) },
        "sessionMethods": if auth.requires_token() {
            json!([
                "browser-session-cookie",
                "bearer-access-token",
                "dpop-access-token"
            ])
        } else {
            json!([])
        },
        "sessionCookieName": SESSION_COOKIE,
    })
}

/// Upstream `auth.get session` (`GET /api/auth/session` with optional
/// bearer/cookie credential, success `AuthSessionState`). Our two-role
/// device model maps to upstream scopes via [`scopes_for`].
async fn auth_session(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Extension(info): Extension<SessionInfo>,
) -> Json<Value> {
    let mut body = json!({
        "authenticated": info.authenticated,
        "auth": auth_descriptor_value(&auth),
    });
    if info.authenticated {
        let scopes = scopes_for(principal.access);
        body["scopes"] = json!(scopes);
        body["permissions"] = json!(scopes);
        if auth.requires_token() {
            body["sessionMethod"] = json!(if info.via_dpop {
                "dpop-access-token"
            } else if info.via_cookie {
                "browser-session-cookie"
            } else {
                "bearer-access-token"
            });
        }
        if let Some(device) = principal.device {
            body["sessionId"] = json!(device.id.to_string());
        }
    }
    Json(body)
}

/// All upstream `AuthEnvironmentScope` literals (incl. retained
/// `review:write`, which grants nothing) for discovery documents.
const ALL_ENVIRONMENT_SCOPES: [&str; 18] = [
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "filesystem:read",
    "filesystem:write",
    "review:write",
    "source-control:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
    "relay:configure",
];

fn request_origin(auth: &Auth, headers: &HeaderMap) -> String {
    if let Some(origin) = &auth.origin {
        return origin.to_string();
    }
    let scheme = if auth.origin.is_some() { "https" } else { "http" };
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    format!("{scheme}://{host}")
}

/// Upstream `mcpOAuth.get protectedResource` /
/// `mcpOAuth.get mcpProtectedResource` discovery documents.
async fn oauth_protected_resource(
    State(auth): State<Auth>,
    headers: HeaderMap,
) -> Json<Value> {
    Json(protected_resource_value(&auth, &headers, ""))
}

async fn oauth_protected_resource_mcp(
    State(auth): State<Auth>,
    headers: HeaderMap,
) -> Json<Value> {
    Json(protected_resource_value(&auth, &headers, "/mcp"))
}

fn protected_resource_value(auth: &Auth, headers: &HeaderMap, suffix: &str) -> Value {
    let origin = request_origin(auth, headers);
    json!({
        "resource": format!("{origin}{suffix}"),
        "authorization_servers": [origin],
        "scopes_supported": ALL_ENVIRONMENT_SCOPES,
        "bearer_methods_supported": ["header"],
        "resource_name": "Gravel",
    })
}

/// Upstream `mcpOAuth.get authorizationServer` discovery document.
/// The OAuth endpoints themselves are not implemented (see PARITY §4a);
/// this only advertises their shapes for discovery clients.
async fn oauth_authorization_server(
    State(auth): State<Auth>,
    headers: HeaderMap,
) -> Json<Value> {
    let issuer = request_origin(&auth, &headers);
    Json(json!({
        "issuer": issuer.clone(),
        "authorization_endpoint": format!("{issuer}/oauth/mcp/authorize"),
        "token_endpoint": format!("{issuer}/oauth/mcp/token"),
        "registration_endpoint": format!("{issuer}/oauth/mcp/register"),
        "revocation_endpoint": format!("{issuer}/oauth/mcp/revoke"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ALL_ENVIRONMENT_SCOPES,
        "authorization_response_iss_parameter_supported": true,
    }))
}

const MCP_ACCESS_LEVELS: [&str; 5] = [
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

fn mcp_client_scopes(access: &str) -> Vec<&'static str> {
    match access {
        "read-only" => vec!["orchestration:read"],
        "full-access" => vec![
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
            "source-control:write",
        ],
        _ => vec!["orchestration:read", "orchestration:operate"],
    }
}

fn access_grant(access: &str) -> Grant {
    if access == "read-only" {
        Grant::ReadOnly
    } else {
        Grant::Operator
    }
}

fn grant_level(grant: Grant) -> &'static str {
    match grant {
        Grant::ReadOnly => "read-only",
        Grant::Operator => "auto",
    }
}

fn one_click_levels(principal: Principal) -> Vec<&'static str> {
    let held = scopes_for(principal.access);
    MCP_ACCESS_LEVELS
        .iter()
        .copied()
        .filter(|level| {
            mcp_client_scopes(level)
                .iter()
                .all(|scope| held.contains(scope))
        })
        .collect()
}

struct ValidatedAuthorization {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    state: Option<String>,
    challenge: String,
}

enum AuthorizationProblem {
    /// Never redirect: the client or redirect target is unverified.
    Page(String),
    /// Safe to send back to the verified redirect_uri.
    Redirect(String, String),
}

fn validate_authorization(
    auth: &Auth,
    params: &HashMap<String, String>,
) -> Result<ValidatedAuthorization, AuthorizationProblem> {
    let get = |key: &str| params.get(key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let client_id = get("client_id").ok_or_else(|| {
        AuthorizationProblem::Page("client_id is required".to_string())
    })?;
    let client = auth
        .store
        .oauth_client(&client_id)
        .map_err(|error| AuthorizationProblem::Page(error.to_string()))?
        .ok_or_else(|| AuthorizationProblem::Page("unknown client".to_string()))?;
    let (client_name, redirect_uris, _software) = client;
    let redirect_uri = get("redirect_uri").ok_or_else(|| {
        AuthorizationProblem::Page("redirect_uri is required".to_string())
    })?;
    if !redirect_uris.contains(&redirect_uri) {
        return Err(AuthorizationProblem::Page(
            "redirect_uri is not registered for this client".to_string(),
        ));
    }
    if get("response_type").as_deref() != Some("code") {
        return Err(AuthorizationProblem::Redirect(
            "unsupported_response_type".to_string(),
            "only response_type=code is supported".to_string(),
        ));
    }
    let challenge = get("code_challenge");
    let method = get("code_challenge_method");
    if challenge.is_none() || method.as_deref() != Some("S256") {
        return Err(AuthorizationProblem::Redirect(
            "invalid_request".to_string(),
            "PKCE with code_challenge_method=S256 is required.".to_string(),
        ));
    }
    Ok(ValidatedAuthorization {
        client_id,
        client_name,
        redirect_uri,
        state: get("state"),
        challenge: challenge.expect("checked above"),
    })
}

fn append_query(base: &str, pairs: &[(&str, String)]) -> String {
    let separator = if base.contains('?') { '&' } else { '?' };
    let mut url = format!("{base}{separator}");
    url.push_str(
        &pairs
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&"),
    );
    url
}

fn redirect_for_error(
    validated_redirect: &str,
    error: &str,
    description: &str,
    state: &Option<String>,
) -> String {
    let mut pairs = vec![
        ("error", error.to_string()),
        ("error_description", description.to_string()),
    ];
    if let Some(state) = state {
        pairs.push(("state", state.clone()));
    }
    append_query(validated_redirect, &pairs)
}

fn oauth_error_json(error: &str, description: &str) -> Value {
    json!({ "error": error, "error_description": description })
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("pragma"),
        HeaderValue::from_static("no-cache"),
    );
    response
}

/// Upstream `mcpOAuth.post register` (RFC 7591 dynamic client registration).
async fn oauth_register(
    State(auth): State<Auth>,
    Json(body): Json<Value>,
) -> Response {
    let invalid = |description: &str| {
        no_store(
            (
                StatusCode::BAD_REQUEST,
                Json(oauth_error_json("invalid_client_metadata", description)),
            )
                .into_response(),
        )
    };
    if let Some(method) = body.get("token_endpoint_auth_method")
        && method.as_str() != Some("none")
    {
        return invalid("token_endpoint_auth_method must be none");
    }
    let Some(redirect_uris) = body.get("redirect_uris").and_then(Value::as_array) else {
        return invalid("redirect_uris is required");
    };
    if redirect_uris.is_empty() || redirect_uris.len() > 16 {
        return invalid("redirect_uris must contain 1 to 16 entries");
    }
    let mut uris: Vec<String> = Vec::new();
    for uri in redirect_uris {
        let Some(uri) = uri.as_str().map(str::trim).filter(|u| !u.is_empty()) else {
            return invalid("redirect_uris entries must be non-empty strings");
        };
        match reqwest::Url::parse(uri) {
            Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => {
                uris.push(uri.to_string());
            }
            _ => return invalid("redirect_uris entries must be absolute http(s) URLs"),
        }
    }
    let name = body
        .get("client_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("MCP client")
        .to_string();
    let software_id = body
        .get("software_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let client_id = match random_hex::<16>() {
        Ok(id) => format!("mcp_{id}"),
        Err(error) => return ApiError::from(error).into_response(),
    };
    let uris_json = match serde_json::to_string(&uris) {
        Ok(json_text) => json_text,
        Err(error) => return ApiError::from(anyhow::Error::new(error)).into_response(),
    };
    if let Err(error) = auth.store.register_oauth_client(
        &client_id,
        &name,
        &uris_json,
        software_id.as_deref(),
    ) {
        return ApiError::from(error).into_response();
    }
    no_store(
        (
            StatusCode::CREATED,
            Json(json!({
                "client_id": client_id,
                "client_name": name,
                "redirect_uris": uris,
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            })),
        )
            .into_response(),
    )
}

/// Upstream `mcpOAuth.get authorize`: validate, then redirect to the
/// approval page (state carried in the raw query).
async fn oauth_authorize(
    State(auth): State<Auth>,
    Query(params): Query<HashMap<String, String>>,
    req: axum::extract::Request,
) -> Response {
    let raw_query = req.uri().query().unwrap_or("").to_string();
    match validate_authorization(&auth, &params) {
        Ok(_) => {
            let mut response =
                Redirect::to(&format!("/connect-agent?{raw_query}")).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            response
        }
        Err(AuthorizationProblem::Page(message)) => {
            oauth_error_page(&message, StatusCode::BAD_REQUEST)
        }
        Err(AuthorizationProblem::Redirect(error, description)) => {
            let redirect_uri = params
                .get("redirect_uri")
                .map(|v| v.trim().to_string())
                .unwrap_or_default();
            let state = params.get("state").cloned();
            let target = redirect_for_error(&redirect_uri, &error, &description, &state);
            let mut response = Redirect::to(&target).into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            response
        }
    }
}

fn oauth_error_page(message: &str, status: StatusCode) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Authorization failed</title></head><body><main><h1>Authorization failed</h1><p>{}</p></main></body></html>",
        esc(message)
    );
    (status, headers, Html(html)).into_response()
}

fn params_from_value(body: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = body.as_object() {
        for (key, value) in obj {
            if let Some(text) = value.as_str() {
                out.insert(key.clone(), text.to_string());
            }
        }
    }
    out
}

fn host_of(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.authority().to_string().into())
        .unwrap_or_default()
}

/// Upstream `mcpOAuth.post approval`: details for the approval page.
async fn oauth_approval(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let params = params_from_value(&body);
    let validated = match validate_authorization(&auth, &params) {
        Ok(validated) => validated,
        Err(AuthorizationProblem::Page(message)) => return Err(ApiError::bad(message)),
        Err(AuthorizationProblem::Redirect(error, description)) => {
            let state = params.get("state").cloned();
            let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
            return Err(ApiError::bad(redirect_for_error(
                &redirect_uri,
                &error,
                &description,
                &state,
            )));
        }
    };
    let csrf = auth.mint_csrf(principal)?;
    let issuer = request_origin(&auth, &headers);
    Ok(Json(json!({
        "clientName": validated.client_name,
        "redirectHost": host_of(&validated.redirect_uri),
        "environmentHost": host_of(&issuer),
        "csrfToken": csrf,
        "oneClickAccess": one_click_levels(principal),
    })))
}

fn oauth_decide(
    auth: &Auth,
    principal: Principal,
    issuer: &str,
    authorization: &HashMap<String, String>,
    decision: &Value,
) -> Result<String, String> {
    let validated = match validate_authorization(auth, authorization) {
        Ok(validated) => validated,
        Err(AuthorizationProblem::Page(message)) => return Err(message),
        Err(AuthorizationProblem::Redirect(error, description)) => {
            let state = authorization.get("state").cloned();
            return Ok(redirect_for_error(
                &authorization
                    .get("redirect_uri")
                    .cloned()
                    .unwrap_or_default(),
                &error,
                &description,
                &state,
            ));
        }
    };
    let tag = decision.get("_tag").and_then(Value::as_str).unwrap_or("");
    if tag == "deny" {
        let state = validated.state.clone();
        return Ok(redirect_for_error(
            &validated.redirect_uri,
            "access_denied",
            "The user denied the request",
            &state,
        ));
    }
    let access = decision
        .get("access")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_string();
    if !MCP_ACCESS_LEVELS.contains(&access.as_str()) {
        return Err(format!("unknown access level: {access}"));
    }
    let approved_level: String = match tag {
        "browser-session" => {
            let csrf = decision
                .get("csrfToken")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !auth.consume_csrf(csrf, principal) {
                return Err("csrf token is invalid or expired".to_string());
            }
            if !one_click_levels(principal).contains(&access.as_str()) {
                return Err("access level exceeds your session scopes".to_string());
            }
            access.clone()
        }
        "pairing-code" => {
            let code = decision
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let requested = access_grant(&access);
            match auth.devices.redeem(code.trim(), Some(requested)) {
                Ok(Some(credential)) => grant_level(match credential.access {
                    Access::ReadOnly => Grant::ReadOnly,
                    _ => Grant::Operator,
                })
                .to_string(),
                Ok(None) => {
                    return Err(
                        "pairing code is expired, already used, or insufficient".to_string()
                    );
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        other => return Err(format!("unknown decision: {other}")),
    };
    let code = random_hex::<24>().map_err(|e| e.to_string())?;
    auth.store
        .store_oauth_code(
            &code,
            &validated.client_id,
            &validated.redirect_uri,
            &approved_level,
            &validated.challenge,
            Auth::now_unix() + 600,
        )
        .map_err(|error| error.to_string())?;
    let mut pairs = vec![("code", code), ("iss", issuer.to_string())];
    if let Some(state) = &validated.state {
        pairs.push(("state", state.clone()));
    }
    Ok(append_query(&validated.redirect_uri, &pairs))
}

/// Upstream `mcpOAuth.post decision` (JSON API used by the approval page app).
async fn oauth_decision_json(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let authorization = body
        .get("authorization")
        .cloned()
        .unwrap_or(Value::Null);
    let params = params_from_value(&authorization);
    let decision = body.get("decision").cloned().unwrap_or(Value::Null);
    let issuer = request_origin(&auth, &headers);
    match oauth_decide(&auth, principal, &issuer, &params, &decision) {
        Ok(redirect_to) => Ok(Json(json!({ "redirectTo": redirect_to }))),
        Err(message) => Err(ApiError::bad(message)),
    }
}

fn base64url_nopad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(ALPHABET[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b[2] & 0x3f) as usize] as char);
        }
    }
    out
}

/// Upstream `mcpOAuth.post token` (authorization_code exchange, PKCE enforced).
async fn oauth_token(
    State(auth): State<Auth>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let token_error = |error: &str, description: &str| {
        no_store(
            (
                StatusCode::BAD_REQUEST,
                Json(oauth_error_json(error, description)),
            )
                .into_response(),
        )
    };
    if form.get("grant_type").map(|v| v.trim()) != Some("authorization_code") {
        return token_error("unsupported_grant_type", "only authorization_code is supported");
    }
    let Some(code) = form.get("code").map(|v| v.trim()).filter(|v| !v.is_empty()) else {
        return token_error("invalid_request", "code is required");
    };
    let Some((client_id, redirect_uri, access, challenge)) = auth
        .store
        .take_oauth_code(code, Auth::now_unix())
        .ok()
        .flatten()
    else {
        return token_error("invalid_grant", "code expired or already used");
    };
    if form.get("client_id").map(|v| v.trim()) != Some(client_id.as_str()) {
        return token_error("invalid_client", "client_id does not match the code");
    }
    if form.get("redirect_uri").map(|v| v.trim()) != Some(redirect_uri.as_str()) {
        return token_error("invalid_grant", "redirect_uri does not match the code");
    }
    let Some(verifier) = form
        .get("code_verifier")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    else {
        return token_error("invalid_request", "code_verifier is required");
    };
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    if base64url_nopad(digest.as_ref()) != challenge {
        return token_error("invalid_grant", "PKCE verification failed");
    }
    let client_name = auth
        .store
        .oauth_client(&client_id)
        .ok()
        .flatten()
        .map(|(name, _, _)| name)
        .unwrap_or_else(|| "MCP client".to_string());
    let session_access = if access.as_str() == "read-only" {
        Access::ReadOnly
    } else {
        Access::Operator
    };
    let session = match auth.devices.create_session(&client_name, session_access) {
        Ok(session) => session,
        Err(error) => return ApiError::from(error).into_response(),
    };
    no_store(
        Json(json!({
            "access_token": session.token,
            "token_type": "Bearer",
            "expires_in": SESSION_SECONDS,
            "scope": mcp_client_scopes(&access).join(" "),
        }))
        .into_response(),
    )
}

const TOKEN_EXCHANGE_GRANT: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";
const BOOTSTRAP_TOKEN_TYPE: &str = "urn:t3:params:oauth:token-type:environment-bootstrap";

#[derive(Deserialize)]
struct TokenExchangeForm {
    grant_type: String,
    subject_token: String,
    subject_token_type: String,
    requested_token_type: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    client_label: Option<String>,
}

/// Upstream `auth.post token` (`POST /oauth/token`): RFC 8693-style
/// token exchange. The subject token is our host token (bootstrap) or
/// an existing device session token (renewal); either mints a fresh
/// device session at the same access level. A request carrying a DPoP
/// proof binds the new session to that key; renewing an access token
/// requires a proof from the key the session is bound to.
async fn oauth_token_exchange(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Form(form): Form<TokenExchangeForm>,
) -> Response {
    let token_error = |status: StatusCode, error: &str, description: &str| {
        no_store(
            (
                status,
                Json(oauth_error_json(error, description)),
            )
                .into_response(),
        )
    };
    if form.grant_type.trim() != TOKEN_EXCHANGE_GRANT {
        return token_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only token-exchange is supported",
        );
    }
    if form.requested_token_type.trim() != ACCESS_TOKEN_TYPE {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "requested_token_type must be access_token",
        );
    }
    if !matches!(
        form.subject_token_type.trim(),
        ACCESS_TOKEN_TYPE | BOOTSTRAP_TOKEN_TYPE
    ) {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "unsupported subject_token_type",
        );
    }
    let subject = form.subject_token.trim();
    let renewal = form.subject_token_type.trim() == ACCESS_TOKEN_TYPE;
    let target = format!("{}/oauth/token", request_origin(&auth, &headers));
    let proof = if headers.contains_key("dpop") {
        match crate::dpop::verify(
            &headers,
            "POST",
            &target,
            Auth::now_unix(),
            None,
            None,
        ) {
            Some(proof) => Some(proof),
            None => {
                let mut response = token_error(
                    StatusCode::UNAUTHORIZED,
                    "invalid_credential",
                    "DPoP proof is invalid",
                );
                response.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("DPoP algs=\"ES256\""),
                );
                return response;
            }
        }
    } else {
        None
    };
    if renewal && proof.is_none() {
        let mut response = token_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credential",
            "access token renewal requires a DPoP proof",
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("DPoP algs=\"ES256\""),
        );
        return response;
    }
    if renewal && form.scope.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
        return token_error(
            StatusCode::BAD_REQUEST,
            "invalid_scope",
            "renewal keeps the subject token's scopes",
        );
    }
    let (access, default_label, bound) = if auth.authenticates(subject) {
        (Access::Admin, "Token exchange", proof.as_ref().map(|p| p.thumbprint.clone()))
    } else {
        match auth.devices.authenticate(subject) {
            Ok(Some(session)) => {
                if renewal
                    && session.proof_key_thumbprint()
                        != proof.as_ref().map(|p| p.thumbprint.as_str())
                {
                    return token_error(
                        StatusCode::UNAUTHORIZED,
                        "invalid_grant",
                        "DPoP proof key does not match the subject token",
                    );
                }
                let bound = if renewal {
                    session.proof_key_thumbprint().map(str::to_string)
                } else {
                    proof
                        .as_ref()
                        .map(|p| p.thumbprint.clone())
                        .or_else(|| session.proof_key_thumbprint().map(str::to_string))
                };
                (session.access, "Token renewal", bound)
            }
            Ok(None) => {
                return token_error(
                    StatusCode::UNAUTHORIZED,
                    "invalid_grant",
                    "subject token is not valid",
                );
            }
            Err(error) => return ApiError::from(error).into_response(),
        }
    };
    if renewal {
        if let Some(proof) = &proof {
            match auth
                .store
                .consume_dpop_replay(&proof.replay_key, proof.expires_at)
            {
                Ok(true) => {}
                Ok(false) => {
                    return token_error(
                        StatusCode::UNAUTHORIZED,
                        "invalid_credential",
                        "DPoP proof replayed",
                    );
                }
                Err(error) => return ApiError::from(error).into_response(),
            }
        }
    }
    let granted_scopes = scopes_for(access);
    let scope_text = match form
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !renewal)
    {
        Some(requested) => {
            for scope in requested.split_whitespace() {
                if !granted_scopes.contains(&scope) {
                    return token_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_scope",
                        "requested scope exceeds the subject token's scopes",
                    );
                }
            }
            requested.to_string()
        }
        None => granted_scopes.join(" "),
    };
    let label = form
        .client_label
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(default_label);
    let session = match auth
        .devices
        .create_session_bound(label, access, bound.as_deref())
    {
        Ok(session) => session,
        Err(error) => return ApiError::from(error).into_response(),
    };
    no_store(
        Json(json!({
            "access_token": session.token,
            "issued_token_type": ACCESS_TOKEN_TYPE,
            "token_type": if bound.is_some() { "DPoP" } else { "Bearer" },
            "expires_in": SESSION_SECONDS,
            "scope": scope_text,
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
struct ApproveConnectDeviceForm {
    #[serde(rename = "pairingLinkId")]
    pairing_link_id: String,
}

/// Upstream `auth.post approveConnectDevice`: approves a Connect
/// pairing link. Our pairing codes are redeemable immediately (there
/// is no pending-approval state), so approval reports whether the
/// pairing link exists.
async fn approve_connect_device(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Json(form): Json<ApproveConnectDeviceForm>,
) -> Response {
    if !principal.administers() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "administrator access is required" })),
        )
            .into_response();
    }
    let link_id = form.pairing_link_id.trim();
    let approved = link_id
        .parse::<i64>()
        .ok()
        .and_then(|id| auth.devices.list_pairings().ok().map(|pairings| {
            pairings.iter().any(|pairing| pairing.id == id)
        }))
        .unwrap_or(false);
    Json(json!({ "approved": approved })).into_response()
}

#[derive(Deserialize)]
struct RevokeConnectDeviceForm {
    #[serde(rename = "proofKeyThumbprint")]
    _proof_key_thumbprint: String,
}

/// Upstream `auth.post revokeConnectDevice`: revokes by DPoP proof-key
/// thumbprint. This host has no DPoP keys, so nothing ever matches.
async fn revoke_connect_device(
    Extension(principal): Extension<Principal>,
    Json(_form): Json<RevokeConnectDeviceForm>,
) -> Response {
    if !principal.administers() {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "administrator access is required" })),
        )
            .into_response();
    }
    Json(json!({ "revoked": false })).into_response()
}

fn connect_prefs(auth: &Auth) -> Value {
    auth
        .store
        .server_settings_json()
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| {
            value
                .get("__connect_preferences")
                .cloned()
                .filter(Value::is_object)
        })
        .unwrap_or_else(|| json!({}))
}

fn save_connect_prefs(auth: &Auth, prefs: &Value) -> Result<(), String> {
    let mut stored = auth
        .store
        .server_settings_json()
        .map_err(|error| error.to_string())?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    stored.insert("__connect_preferences".to_string(), prefs.clone());
    let text = Value::Object(stored).to_string();
    auth.store
        .set_server_settings_json(&text)
        .map_err(|error| error.to_string())
}

fn connect_link_state_value(auth: &Auth) -> Value {
    let prefs = connect_prefs(auth);
    let mut state = json!({
        "linked": false,
        "cloudUserId": Value::Null,
        "relayUrl": Value::Null,
        "relayIssuer": Value::Null,
        "publishAgentActivity": prefs
            .get("publishAgentActivity")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "holdWebhooksWhileOffline": prefs
            .get("holdWebhooksWhileOffline")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        "linkableHere": false,
    });
    if let Some(reachability) = prefs.get("lastReachability") {
        state["reachability"] = reachability.clone();
    }
    state
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerClientPairingLink {
    #[serde(default)]
    access: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerClientPairingRequest {
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    client_label: Option<String>,
    #[serde(default)]
    link: Option<PeerClientPairingLink>,
}

/// T3's receiving side of a peer link: another environment presents a pairing
/// code it was given, and gets a session credential back. The code is spent by
/// redeeming it, so one link costs one code. This route is reachable without a
/// session (the caller has none yet), which is why it is listed as public and
/// why the code itself is the only thing that authorises it.
async fn peer_client_pairing(
    State(auth): State<Auth>,
    headers: axum::http::HeaderMap,
    Json(body): Json<PeerClientPairingRequest>,
) -> Result<Json<Value>, ApiError> {
    let _ = (&body.scopes, &body.client_label);
    let code = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::unauthorized("a pairing code is required"))?;
    // Two callers reach this route. A linked environment that was handed a
    // pairing code spends it here; a client of a linked environment asks with
    // the session that link already issued it, and this host mints a one-time
    // credential for it (upstream `PeerClientPairing.issue`). Only a session at
    // full access may ask, since a lower link must not gain what it lacks.
    if code.starts_with("wbd_") {
        let principal = auth
            .resolve(code)
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::unauthorized("that session is not recognized"))?;
        if !principal.operates() {
            return Err(ApiError::forbidden(
                "a link below full access cannot ask for a client pairing",
            ));
        }
        let label = body
            .client_label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or("Linked client")
            .to_string();
        let grant = match body.link.as_ref().and_then(|link| link.access.as_deref()) {
            Some("read-only") => Grant::ReadOnly,
            _ => Grant::Operator,
        };
        let credential = auth.devices.issue(&label, grant).map_err(ApiError::from)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or_default();
        return Ok(Json(json!({
            "credential": credential.code,
            "expiresAt": crate::server::iso_utc(now + crate::devices::SESSION_SECONDS),
        })));
    }
    let requested = match body.link.as_ref().and_then(|link| link.access.as_deref()) {
        Some("read-only") => Some(Grant::ReadOnly),
        Some("read-write") | Some("full-access") | Some("approval-required") => Some(Grant::Operator),
        _ => None,
    };
    let session = auth
        .devices
        .redeem(code, requested)
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unauthorized("that pairing code is not valid or has expired"))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let expires_at = crate::server::iso_utc(now + crate::devices::SESSION_SECONDS);
    Ok(Json(json!({
        "credential": session.token,
        "expiresAt": expires_at,
    })))
}

/// The linked environments this host has recorded, for the desktop's Connect
/// page. The websocket method and this route read the same store.
async fn peer_links_index(State(auth): State<Auth>) -> Response {
    Json(json!({ "links": crate::ws::peer_links_with_health(&auth.store).await })).into_response()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkForm {
    url: String,
    pairing_code: String,
    access: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    environment_id: Option<String>,
}

async fn peer_links_create(State(auth): State<Auth>, Json(form): Json<PeerLinkForm>) -> Response {
    match crate::ws::peer_link_create(
        &auth.store,
        &form.url,
        &form.pairing_code,
        &form.access,
        form.label.as_deref(),
        form.environment_id.as_deref(),
    )
    .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkThreadForm {
    environment_id: String,
    thread_id: String,
}

async fn peer_links_thread(
    State(auth): State<Auth>,
    Json(form): Json<PeerLinkThreadForm>,
) -> Response {
    match crate::ws::peer_thread_history_for(&auth.store, &form.environment_id, &form.thread_id)
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": error }))).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkThreadsForm {
    environment_id: String,
}

async fn peer_links_threads(
    State(auth): State<Auth>,
    Json(form): Json<PeerLinkThreadsForm>,
) -> Response {
    match crate::ws::peer_links_threads_for(&auth.store, &form.environment_id).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": error }))).into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PeerLinkUnlinkForm {
    environment_id: String,
}

async fn peer_links_remove(State(auth): State<Auth>, Json(form): Json<PeerLinkUnlinkForm>) -> Response {
    let mut links = crate::ws::peer_links_records(&auth.store);
    let before = links.len();
    links.retain(|link| {
        link.get("environmentId").and_then(Value::as_str) != Some(form.environment_id.as_str())
    });
    let removed = links.len() != before;
    if removed {
        if let Err(error) = crate::ws::save_peer_links_records(&auth.store, &links) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": error })),
            )
                .into_response();
        }
    }
    Json(json!({ "removed": removed })).into_response()
}

async fn connect_link_state(State(auth): State<Auth>) -> Response {
    Json(connect_link_state_value(&auth)).into_response()
}

#[derive(Deserialize)]
struct ConnectPreferencesForm {
    #[serde(rename = "publishAgentActivity")]
    publish_agent_activity: bool,
    #[serde(rename = "holdWebhooksWhileOffline", default)]
    hold_webhooks_while_offline: Option<bool>,
}

async fn connect_preferences(
    State(auth): State<Auth>,
    Json(form): Json<ConnectPreferencesForm>,
) -> Response {
    let mut prefs = connect_prefs(&auth);
    if let Some(object) = prefs.as_object_mut() {
        object.insert(
            "publishAgentActivity".to_string(),
            json!(form.publish_agent_activity),
        );
        if let Some(hold) = form.hold_webhooks_while_offline {
            object.insert("holdWebhooksWhileOffline".to_string(), json!(hold));
        }
    }
    if let Err(error) = save_connect_prefs(&auth, &prefs) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error }))).into_response();
    }
    Json(connect_link_state_value(&auth)).into_response()
}

#[derive(Deserialize)]
struct LiveActivityPreferenceForm {
    #[serde(rename = "liveActivitiesEnabled")]
    live_activities_enabled: bool,
}

async fn connect_live_activity_preference(
    State(auth): State<Auth>,
    Json(form): Json<LiveActivityPreferenceForm>,
) -> Response {
    let mut prefs = connect_prefs(&auth);
    if let Some(object) = prefs.as_object_mut() {
        object.insert(
            "liveActivitiesEnabled".to_string(),
            json!(form.live_activities_enabled),
        );
    }
    if let Err(error) = save_connect_prefs(&auth, &prefs) {
        return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error }))).into_response();
    }
    Json(json!({ "ok": true })).into_response()
}

async fn connect_reachability(State(auth): State<Auth>) -> Response {
    let result = json!({
        "status": "unreachable",
        "checkedAt": crate::server::iso_utc(Auth::now_unix()),
        "cause": "not_linked",
        "reason": "This environment is not linked to T3 Connect",
        "hint": "No hosted account is configured on this host",
        "fix": "Sign in to T3 Connect and link this environment",
    });
    let mut prefs = connect_prefs(&auth);
    if let Some(object) = prefs.as_object_mut() {
        object.insert("lastReachability".to_string(), result.clone());
    }
    let _ = save_connect_prefs(&auth, &prefs);
    Json(result).into_response()
}

async fn connect_unlink(State(auth): State<Auth>) -> Response {
    let mut prefs = connect_prefs(&auth);
    if let Some(object) = prefs.as_object_mut() {
        object.remove("lastReachability");
    }
    let _ = save_connect_prefs(&auth, &prefs);
    Json(json!({ "ok": true, "endpointRuntimeStatus": Value::Null })).into_response()
}

async fn connect_relay_config(State(_auth): State<Auth>) -> Response {
    // No hosted relay exists to configure from; the honest answer is an
    // unconfigured result, never a fabricated endpoint.
    Json(json!({ "ok": false, "endpointRuntimeStatus": Value::Null })).into_response()
}

async fn connect_link_proof(State(_auth): State<Auth>) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "T3 Connect linking is unavailable on this host: no hosted account is configured"
        })),
    )
        .into_response()
}

async fn connect_relay_not_configured(State(_auth): State<Auth>) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": "T3 Connect relay is not configured on this host"
        })),
    )
        .into_response()
}

/// Upstream `mcpOAuth.post revoke` (RFC 7009: always 200).
async fn oauth_revoke(
    State(auth): State<Auth>,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    if let Some(token) = form.get("token") {
        let _ = auth.devices.revoke_token(token.trim());
    }
    no_store(StatusCode::OK.into_response())
}

fn approval_page_html(
    validated: &ValidatedAuthorization,
    issuer: &str,
    csrf: &str,
    levels: &[&str],
    params: &HashMap<String, String>,
) -> String {
    let options: String = levels
        .iter()
        .map(|level| format!("<option value=\"{level}\">{level}</option>"))
        .collect();
    let hidden = ["client_id", "redirect_uri", "state", "code_challenge", "code_challenge_method", "resource"]
        .iter()
        .filter_map(|key| {
            params.get(*key).map(|value| {
                format!(
                    "<input type=\"hidden\" name=\"{key}\" value=\"{}\">",
                    esc(value)
                )
            })
        })
        .collect::<String>();
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Approve sign-in</title><link rel=\"stylesheet\" href=\"/workbench.css\"></head><body><main class=\"auth-shell\"><section class=\"auth-card\"><div class=\"auth-header\"><span class=\"auth-brand\"><strong>T3</strong> <span>Code</span></span></div><h1>Approve sign-in</h1><p class=\"auth-description\">{} wants to connect this environment. It will return to <code>{}</code>. This environment is <code>{}</code>.</p><form class=\"auth-form stacked-form\" method=\"post\" action=\"/connect-agent/decision\">{hidden}<input type=\"hidden\" name=\"csrfToken\" value=\"{csrf}\"><div class=\"auth-field field\"><label class=\"auth-label\" for=\"access\">Access level</label><select id=\"access\" name=\"access\">{options}</select></div><div class=\"auth-field field\"><label class=\"auth-label\" for=\"pairing_code\">Pairing code (for a higher level)</label><input id=\"pairing_code\" name=\"pairing_code\" type=\"text\" autocomplete=\"off\" placeholder=\"Optional\"></div><div class=\"auth-actions\"><button class=\"btn btn-primary auth-button\" type=\"submit\">Approve</button><button class=\"btn auth-button\" type=\"submit\" name=\"decision\" value=\"deny\">Deny</button></div></form></section></main></body></html>",
        esc(&validated.client_name),
        esc(&host_of(&validated.redirect_uri)),
        esc(&host_of(issuer)),
    )
}

/// Approval page served at `/connect-agent` (upstream SPA route analogue).
async fn connect_agent_page(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let validated = match validate_authorization(&auth, &params) {
        Ok(validated) => validated,
        Err(AuthorizationProblem::Page(message)) => {
            return oauth_error_page(&message, StatusCode::BAD_REQUEST);
        }
        Err(AuthorizationProblem::Redirect(error, description)) => {
            let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
            let state = params.get("state").cloned();
            let target = redirect_for_error(&redirect_uri, &error, &description, &state);
            return Redirect::to(&target).into_response();
        }
    };
    let csrf = match auth.mint_csrf(principal) {
        Ok(csrf) => csrf,
        Err(error) => return error.into_response(),
    };
    let issuer = request_origin(&auth, &headers);
    let levels = one_click_levels(principal);
    let html = approval_page_html(&validated, &issuer, &csrf, &levels, &params);
    let mut response = Html(html).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

/// Form post from the approval page (our server-rendered analogue of the
/// JSON decision endpoint, which the SPA calls).
async fn connect_agent_decision(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    let issuer = request_origin(&auth, &headers);
    let decision = if form.get("decision").map(|v| v.trim()) == Some("deny") {
        json!({ "_tag": "deny" })
    } else if form
        .get("pairing_code")
        .map(|v| v.trim())
        .is_some_and(|code| !code.is_empty())
    {
        json!({
            "_tag": "pairing-code",
            "access": form.get("access").cloned().unwrap_or_default(),
            "code": form.get("pairing_code").cloned().unwrap_or_default(),
        })
    } else {
        json!({
            "_tag": "browser-session",
            "access": form.get("access").cloned().unwrap_or_default(),
            "csrfToken": form.get("csrfToken").cloned().unwrap_or_default(),
        })
    };
    match oauth_decide(&auth, principal, &issuer, &form, &decision) {
        Ok(target) => Redirect::to(&target).into_response(),
        Err(message) => oauth_error_page(&message, StatusCode::BAD_REQUEST),
    }
}

#[derive(Deserialize)]
struct BrowserSessionRequest {
    credential: String,
}

/// Upstream `auth.post browserSession` (`POST /api/auth/browser-session`):
/// exchange a host/device credential for a browser session cookie.
async fn browser_session(
    State(auth): State<Auth>,
    Json(body): Json<BrowserSessionRequest>,
) -> Result<Response, ApiError> {
    let credential = body.credential.trim();
    if credential.is_empty() {
        return Err(ApiError::bad("credential required"));
    }
    let principal = auth
        .resolve(credential)
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unauthorized("credential is not recognized"))?;
    let scopes = scopes_for(principal.access);
    let expires_at = Auth::now_unix() + SESSION_SECONDS;
    let mut response = Json(json!({
        "authenticated": true,
        "scopes": scopes,
        "permissions": scopes,
        "sessionMethod": "browser-session-cookie",
        "expiresAt": crate::server::iso_utc(expires_at),
    }))
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        auth.cookie(credential, SESSION_SECONDS),
    );
    Ok(response)
}

#[derive(Deserialize)]
struct PairingCredentialRequest {
    label: Option<String>,
    scopes: Option<Vec<String>>,
    access: Option<String>,
    purpose: Option<String>,
    #[serde(rename = "bindToSessionKey")]
    bind_to_session_key: Option<bool>,
}

/// Upstream `auth.post pairingCredential`: mint a one-time pairing code.
/// Upstream access levels collapse onto our two device grants
/// (read-only → ReadOnly; any operate-level → Operator), capped at the
/// caller's own level. DPoP binding and peer-link purpose are refused.
async fn pairing_credential(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<PairingCredentialRequest>,
) -> Result<Json<Value>, ApiError> {
    if body.bind_to_session_key == Some(true) {
        return Err(ApiError::bad(
            "bindToSessionKey requires DPoP, which this host does not offer",
        ));
    }
    if body.purpose.as_deref() == Some("peer-link") {
        return Err(ApiError::bad("peer-link pairing is not supported"));
    }
    let grant = match body.access.as_deref() {
        Some("read-only") => Grant::ReadOnly,
        Some("approval-required" | "auto-accept-edits" | "auto" | "full-access") => {
            Grant::Operator
        }
        Some(other) => return Err(ApiError::bad(format!("unknown access: {other}"))),
        None => match &body.scopes {
            Some(scopes)
                if scopes
                    .iter()
                    .any(|s| s == "orchestration:operate" || s == "access:write") =>
            {
                Grant::Operator
            }
            _ => Grant::ReadOnly,
        },
    };
    if matches!(grant, Grant::Operator) && !principal.operates() {
        return Err(ApiError::forbidden(
            "cannot mint a pairing credential above your own access",
        ));
    }
    let label = body
        .label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or("Device")
        .to_string();
    let credential = auth
        .devices
        .issue(&label, grant)
        .map_err(ApiError::from)?;
    let mut result = json!({
        "id": credential.pairing.id.to_string(),
        "credential": credential.code,
        "expiresAt": crate::server::iso_utc(credential.pairing.expires_at),
    });
    if body.label.is_some() {
        result["label"] = json!(label);
    }
    if let Some(access) = &body.access {
        result["access"] = json!(access);
    }
    Ok(Json(result))
}

#[derive(Deserialize)]
struct RevokePairingLinkRequest {
    id: String,
}

/// Upstream `auth.post revokePairingLink` (admin only).
async fn revoke_pairing_link(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<RevokePairingLinkRequest>,
) -> Result<Json<Value>, ApiError> {
    if !principal.administers() {
        return Err(ApiError::forbidden("Administrator access required"));
    }
    let id: i64 = body
        .id
        .trim()
        .parse()
        .map_err(|_| ApiError::bad("unknown pairing link id"))?;
    let revoked = auth
        .devices
        .revoke_pairing(id)
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "revoked": revoked })))
}

#[derive(Deserialize)]
struct RevokeClientRequest {
    #[serde(rename = "sessionId")]
    session_id: String,
}

/// Upstream `auth.post revokeClient` (admin only).
async fn revoke_client(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Json(body): Json<RevokeClientRequest>,
) -> Result<Json<Value>, ApiError> {
    if !principal.administers() {
        return Err(ApiError::forbidden("Administrator access required"));
    }
    let id: i64 = body
        .session_id
        .trim()
        .parse()
        .map_err(|_| ApiError::bad("unknown session id"))?;
    let revoked = auth.devices.revoke(id).map_err(ApiError::from)?;
    Ok(Json(json!({ "revoked": revoked })))
}

/// Upstream `auth.post revokeOtherClients`: revoke every other device
/// session (the host token itself is not a device session).
async fn revoke_other_clients(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    if !principal.administers() {
        return Err(ApiError::forbidden("Administrator access required"));
    }
    let revoked_count = auth
        .devices
        .revoke_all_except(principal.device_id())
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "revokedCount": revoked_count })))
}

fn mint_ticket_response(
    auth: &Auth,
    principal: Principal,
    use_: &str,
) -> Result<Json<Value>, ApiError> {
    let (ticket, expires) = auth.mint_ticket(principal, use_)?;
    Ok(Json(json!({
        "ticket": ticket,
        "expiresAt": crate::server::iso_utc(expires),
    })))
}

/// Upstream `auth.post webSocketTicket` — bare-path tickets validate for
/// either use, matching upstream's older-client compatibility note.
async fn websocket_ticket_bare(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, ApiError> {
    mint_ticket_response(&auth, principal, "")
}

/// Upstream `auth.post webSocketTicketFor` (`POST /api/auth/websocket-ticket/:use`).
async fn websocket_ticket_for(
    State(auth): State<Auth>,
    Extension(principal): Extension<Principal>,
    Path(use_): Path<String>,
) -> Result<Json<Value>, ApiError> {
    match use_.as_str() {
        "rpc" | "media" => mint_ticket_response(&auth, principal, &use_),
        other => Err(ApiError::bad(format!("unknown ticket use: {other}"))),
    }
}

// The auth frame mirrors upstream `StandalonePage` / `StandalonePageHeader`
// (apps/web/src/components/ui/standalone-page.tsx): a full-height shell
// centering one glass card, with the wordmark row above the title.
fn auth_alert(error: Option<&str>) -> String {
    match error {
        None => String::new(),
        Some(message) => format!(
            r#"<div class="auth-alert alert alert-error" role="alert" data-slot="alert"><div class="auth-alert-description alert-description" data-slot="alert-description">{}</div></div>"#,
            esc(message)
        ),
    }
}

fn render_login(error: Option<&str>) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in · Gravel</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="auth-shell"><section class="auth-card dialog-glass">
<div class="auth-header standalone-page-header"><span class="auth-brand" role="img" aria-label="Gravel"><strong class="auth-wordmark">Gravel</strong></span><span class="auth-context"><a class="auth-context-link" href="/pair">Pair a device</a></span></div>
<h1 class="auth-title">Sign in to Gravel</h1>
<p class="auth-description">Enter the host access token to start a session with this environment.</p>
<form class="auth-form stacked-form" method="post" action="/login">
<div class="auth-field field">
<label class="auth-label" for="access-token">Access token</label>
<span class="auth-input-control input-control" data-slot="input-control"><input class="auth-input" id="access-token" name="token" type="password" required autocomplete="current-password" autocapitalize="off" autocorrect="off" spellcheck="false" placeholder="Paste your access token" data-slot="input"></span>
</div>
{}
<div class="auth-actions">
<button class="btn btn-primary auth-button" type="submit">Sign in</button>
</div>
</form>
<div class="auth-info">This environment accepts the host access token. Device pairing codes are redeemed on the pair page.</div>
</section></main></body></html>"#,
        auth_alert(error)
    )
}

pub(crate) async fn login_page() -> Html<String> {
    Html(render_login(None))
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
        return Ok((
            StatusCode::UNAUTHORIZED,
            Html(render_login(Some("Access token is incorrect."))),
        )
            .into_response());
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

// Mirrors upstream `PairingRouteSurface` (one-time-token branch of
// `describeAuthGate` / `describeSupportedMethods`) in the same auth frame.
// "Reload app" is a plain link to this page rather than button+script: the
// response CSP forbids inline scripts, and a link keeps it keyboard-operable.
fn render_pair(error: Option<&str>) -> String {
    format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Pair with this environment · Gravel</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="auth-shell"><section class="auth-card dialog-glass">
<div class="auth-header standalone-page-header"><span class="auth-brand" role="img" aria-label="Gravel"><strong class="auth-wordmark">Gravel</strong></span><span class="auth-context"><a class="auth-context-link" href="/login">Sign in with an access token</a></span></div>
<h1 class="auth-title">Pair with this environment</h1>
<p class="auth-description">Enter a pairing token to start a session with this environment.</p>
<form class="auth-form stacked-form" method="post" action="/pair">
<div class="auth-field field">
<label class="auth-label" for="pairing-token">Pairing token</label>
<span class="auth-input-control input-control" data-slot="input-control"><input class="auth-input" id="pairing-token" name="code" type="password" autocomplete="one-time-code" autocapitalize="off" autocorrect="off" spellcheck="false" required maxlength="52" placeholder="Paste a one-time token or pairing secret" data-slot="input"></span>
</div>
{}
<div class="auth-actions">
<button class="btn btn-primary auth-button" type="submit">Continue</button>
<a class="btn auth-button auth-button-outline" href="/pair">Reload app</a>
</div>
</form>
<div class="auth-info">This environment accepts one-time pairing tokens. Pairing links can open this page directly, or you can paste the token here.</div>
</section></main></body></html>"#,
        auth_alert(error)
    )
}

async fn pair_page(State(auth): State<Auth>) -> Result<impl IntoResponse, ApiError> {
    if !auth.requires_token() {
        // A browser navigation gets the pairing card with an explanation
        // instead of raw JSON; the JSON redeem route keeps its error shape.
        return Ok((
            StatusCode::FORBIDDEN,
            Html(render_pair(Some(
                "This host does not require token sign-in, so there is nothing to pair. Open Gravel to continue.",
            ))),
        )
            .into_response());
    }
    Ok(Html(render_pair(None)).into_response())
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
    match redeem(&auth, form) {
        Ok(paired) => Ok(sign_in(&auth, &paired.token)),
        // Browser-form failures re-render the surface with an alert, keeping
        // the validation status; the JSON redeem route is unchanged.
        Err(error) => {
            Ok((error.status(), Html(render_pair(Some(error.message())))).into_response())
        }
    }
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
<title>Device access · Gravel</title><link rel="stylesheet" href="/workbench.css"></head>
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
