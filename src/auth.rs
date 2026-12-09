use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use anyhow::{Result, ensure};
use axum::{
    Extension, Form, Json, Router,
    extract::{FromRef, Path, Request, State},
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
    /// Single-use websocket tickets: ticket -> (access, use, expires_unix).
    tickets: Arc<Mutex<HashMap<String, (String, String, i64)>>>,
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
            tickets: Arc::default(),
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
        let mut tickets = self
            .tickets
            .lock()
            .map_err(|_| ApiError::from(anyhow::anyhow!("ticket lock poisoned")))?;
        if tickets.len() > 1024 {
            tickets.retain(|_, (_, _, expiry)| *expiry > Self::now_unix());
        }
        tickets.insert(
            ticket.clone(),
            (principal.access.as_str().to_string(), use_.to_string(), expires),
        );
        Ok((ticket, expires))
    }

    /// Consume a ticket for `required_use` ("rpc" for /ws). Tickets minted
    /// at the bare path (empty use) validate for either use upstream.
    pub(crate) fn consume_ticket(&self, ticket: &str, required_use: &str) -> Option<Principal> {
        let mut tickets = self.tickets.lock().ok()?;
        let (access, use_, expires) = tickets.remove(ticket)?;
        if expires <= Self::now_unix() {
            return None;
        }
        if !use_.is_empty() && use_ != required_use {
            return None;
        }
        let access = match access.as_str() {
            "operator" => Access::Operator,
            "read-only" => Access::ReadOnly,
            _ => Access::Admin,
        };
        Some(Principal {
            access,
            device: None,
        })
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

fn ticket_from_query(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "ticket" && !value.is_empty()).then(|| value.to_string())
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

    let public = path.starts_with("/api/hooks/") || matches!(
        path,
        "/healthz"
            | "/login"
            | "/workbench.css"
            | "/inter-variable.woff2"
            | "/pair"
            | "/api/v1/auth/pair/redeem"
            | "/.well-known/t3/environment"
            | "/api/auth/session"
            | "/api/auth/browser-session"
            | "/.well-known/oauth-protected-resource"
            | "/.well-known/oauth-protected-resource/mcp"
            | "/.well-known/oauth-authorization-server"
    );
    let mut refresh_cookie = None;
    let mut session_info = SessionInfo {
        authenticated: true,
        via_cookie: false,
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
        let ticket = if path == "/ws" {
            ticket_from_query(req.uri().query())
        } else {
            None
        };
        let credential = match authorization {
            Some(value) => value
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer ")),
            None => cookie,
        };
        let via_ticket = authorization.is_none() && credential.is_none() && ticket.is_some();
        let principal = if via_ticket {
            auth.consume_ticket(ticket.as_deref().expect("checked"), "rpc")
        } else {
            match credential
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
        session_info.via_cookie = authorization.is_none() && cookie.is_some();
        if authorization.is_none() && principal.device.is_some_and(|device| device.refreshed) {
            refresh_cookie = cookie.map(|token| auth.cookie(token, SESSION_SECONDS));
        }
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
        let credential = match authorization {
            Some(value) => value
                .to_str()
                .ok()
                .and_then(|value| value.strip_prefix("Bearer ")),
            None => cookie,
        };
        let resolved = credential
            .and_then(|candidate| auth.resolve(candidate).ok())
            .flatten();
        session_info.authenticated = resolved.is_some();
        session_info.via_cookie = authorization.is_none() && resolved.is_some();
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
        ("referrer-policy", "no-referrer"),
        ("cache-control", "no-store"),
        ("x-frame-options", "SAMEORIGIN"),
        (
            "content-security-policy",
            "default-src 'none'; style-src 'self'; font-src 'self'; img-src 'self'; frame-src 'self'; frame-ancestors 'self'; form-action 'self'; base-uri 'none'",
        ),
    ] {
        headers
            .entry(HeaderName::from_static(name))
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

fn read_only_route(method: &Method, path: &str) -> bool {
    if method == Method::POST && matches!(path, "/logout" | "/settings/appearance") {
        return true;
    }
    if !matches!(*method, Method::GET | Method::HEAD) {
        return false;
    }
    if path.starts_with("/api/orchestration/") || path == "/ws" {
        return true;
    }
    if path == "/settings" || path.starts_with("/settings/") {
        return true;
    }
    if matches!(
        path,
        "/" | "/search"
            | "/api/v1/search"
            | "/api/v1/providers"
            | "/api/v1/projects"
            | "/api/v1/threads"
            | "/api/auth/session"
            | "/.well-known/t3/environment"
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
pub(crate) fn environment_descriptor_value() -> Value {
    json!({
        "environmentId": "local",
        "label": "Workbench",
        "platform": { "os": platform_os(), "arch": platform_arch() },
        "serverVersion": env!("CARGO_PKG_VERSION"),
        "capabilities": {},
    })
}

async fn environment_descriptor() -> Json<Value> {
    Json(environment_descriptor_value())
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
            json!(["browser-session-cookie", "bearer-access-token"])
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
            body["sessionMethod"] = json!(if info.via_cookie {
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
        "resource_name": "Workbench",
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
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": ALL_ENVIRONMENT_SCOPES,
        "authorization_response_iss_parameter_supported": true,
    }))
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
<title>Sign in · Workbench</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="auth-shell"><section class="auth-card dialog-glass">
<div class="auth-header standalone-page-header"><span class="auth-brand" role="img" aria-label="Workbench"><strong class="auth-wordmark">Work</strong><span class="auth-brand-name">bench</span></span><span class="auth-context"><a class="auth-context-link" href="/pair">Pair a device</a></span></div>
<h1 class="auth-title">Sign in to Workbench</h1>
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
<title>Pair with this environment · Workbench</title><link rel="stylesheet" href="/workbench.css"></head>
<body><main class="auth-shell"><section class="auth-card dialog-glass">
<div class="auth-header standalone-page-header"><span class="auth-brand" role="img" aria-label="Workbench"><strong class="auth-wordmark">Work</strong><span class="auth-brand-name">bench</span></span><span class="auth-context"><a class="auth-context-link" href="/login">Sign in with an access token</a></span></div>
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
                "This host does not require token sign-in, so there is nothing to pair. Open Workbench to continue.",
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
