//! Voice HTTP surface (`/api/voice/*`): honest unavailable responses.
//!
//! This host has no speech engines, downloaded models, or cloud
//! credentials wired to providers, so status/catalog endpoints report
//! the upstream unsupported/empty shapes and action endpoints refuse
//! with a clear error instead of simulating work. Cloud key storage
//! rides the existing `cloudSpeechCredentials` server settings.

use axum::{
    Router,
    extract::{Path as RoutePath, State},
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::server::App;

pub(crate) const UNSUPPORTED_REASON: &str =
    "Speech is not available on this server: no speech engine or models are installed";

const CLOUD_PROVIDERS: &[&str] = &["openai", "xai", "openrouter", "elevenlabs"];
const SYNTHESIS_PROVIDERS: &[&str] = &["xai", "openrouter", "elevenlabs", "local"];

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/voice/status", get(voice_status))
        .route("/api/voice/models", get(voice_models))
        .route("/api/voice/models/prepare", post(unavailable_action))
        .route("/api/voice/models/unload", post(voice_unload))
        .route("/api/voice/models/download", post(unavailable_action))
        .route("/api/voice/models/select", post(unavailable_action))
        .route("/api/voice/models/cancel", post(voice_models_catalog))
        .route("/api/voice/models/remove", post(voice_models_catalog))
        .route("/api/voice/models/link", post(voice_link_models))
        .route("/api/voice/acceleration", post(voice_acceleration))
        .route("/api/voice/model-unload-timeout", post(voice_unload_timeout))
        .route("/api/voice/transcribe", post(unavailable_action))
        .route("/api/voice/post-process", post(unavailable_action))
        .route("/api/voice/synthesis/{provider}/models", get(synthesis_models))
        .route("/api/voice/synthesis/{provider}/stream", post(unavailable_action))
        .route("/api/voice/synthesis/timings", post(synthesis_timings))
        .route("/api/voice/synthesis/math", post(synthesis_math))
        .route("/api/voice/synthesis/local/prepare", post(unavailable_action))
        .route("/api/voice/synthesis/local/models/download", post(unavailable_action))
        .route(
            "/api/voice/synthesis/local/models/cancel",
            post(synthesis_catalog),
        )
        .route(
            "/api/voice/synthesis/local/models/link",
            post(voice_link_models),
        )
        .route(
            "/api/voice/synthesis/local/models/remove",
            post(synthesis_catalog),
        )
        .route("/api/voice/cloud/keys", get(cloud_keys))
        .route("/api/voice/cloud/{provider}/key", post(set_cloud_key))
        .route(
            "/api/voice/cloud/openrouter/sign-in",
            post(unavailable_action),
        )
        .route(
            "/api/voice/cloud/openrouter/sign-in/code",
            post(unavailable_action),
        )
        .route(
            "/api/voice/cloud/openrouter/sign-in/status",
            post(openrouter_sign_in_status),
        )
        .route(
            "/api/voice/cloud/openrouter/callback",
            get(openrouter_callback),
        )
        .route("/api/voice/cloud/openrouter/models", get(cloud_models))
        .route(
            "/api/voice/cloud/{provider}/transcribe",
            post(unavailable_action),
        )
}

fn unsupported_status() -> Value {
    json!({ "supported": false, "reason": UNSUPPORTED_REASON })
}

fn unavailable() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": UNSUPPORTED_REASON })),
    )
        .into_response()
}

async fn voice_status() -> Json<Value> {
    Json(unsupported_status())
}

async fn voice_models() -> Json<Value> {
    Json(json!({ "models": [] }))
}

async fn voice_models_catalog() -> Json<Value> {
    Json(json!({ "models": [] }))
}

async fn voice_unload() -> StatusCode {
    // Nothing is ever loaded on this server, so unloading is a
    // truthful no-op (upstream success is Void).
    StatusCode::OK
}

async fn unavailable_action() -> Response {
    unavailable()
}

#[derive(Deserialize)]
struct ModelLinkForm {
    path: String,
}

async fn voice_link_models(Json(form): Json<ModelLinkForm>) -> Response {
    let path = form.path.trim();
    if path.is_empty() || path.chars().count() > 4096 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "path must be a non-empty string up to 4096 characters" })),
        )
            .into_response();
    }
    if std::path::Path::new(path).metadata().is_err() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("model path does not exist: {path}") })),
        )
            .into_response();
    }
    // The path exists, but without speech engines nothing can be
    // linked from it; the catalog stays honestly empty.
    Json(json!({ "models": [] })).into_response()
}

#[derive(Deserialize)]
struct AccelerationForm {
    acceleration: String,
}

async fn voice_acceleration(
    State(app): State<App>,
    Json(form): Json<AccelerationForm>,
) -> Response {
    let value = form.acceleration.trim();
    let valid = value == "auto" || value == "cpu" || value.starts_with("gpu:");
    if !valid || value.encode_utf16().count() > 500 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "acceleration must be auto, cpu, or gpu:<device>" })),
        )
            .into_response();
    }
    let _ = crate::ws::server_update_settings(
        &app,
        &json!({ "patch": { "speechAcceleration": value } }),
    )
    .await;
    Json(unsupported_status()).into_response()
}

#[derive(Deserialize)]
struct UnloadTimeoutForm {
    timeout: String,
}

async fn voice_unload_timeout(
    State(app): State<App>,
    Json(form): Json<UnloadTimeoutForm>,
) -> Response {
    const TIMEOUTS: &[&str] = &["never", "immediately", "min_2", "min_5", "min_10", "min_15", "hour_1"];
    if !TIMEOUTS.contains(&form.timeout.trim()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "timeout must be a known unload timeout" })),
        )
            .into_response();
    }
    let _ = crate::ws::server_update_settings(
        &app,
        &json!({ "patch": { "speechModelUnloadTimeout": form.timeout.trim() } }),
    )
    .await;
    Json(unsupported_status()).into_response()
}

fn synthesis_catalog_value() -> Value {
    // Upstream EMPTY_SPEECH_SYNTHESIS_CATALOG, verbatim fields.
    json!({
        "defaultModel": "",
        "apiKeyProvider": Value::Null,
        "supportsModelSelection": false,
        "supportsVoiceSelection": false,
        "speedAppliedByProvider": false,
        "models": [],
    })
}

async fn synthesis_models(RoutePath(provider): RoutePath<String>) -> Response {
    if !SYNTHESIS_PROVIDERS.contains(&provider.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("unsupported synthesis provider: {provider}") })),
        )
            .into_response();
    }
    Json(synthesis_catalog_value()).into_response()
}

async fn synthesis_catalog() -> Json<Value> {
    Json(synthesis_catalog_value())
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct TimingsForm {
    #[serde(default)]
    token: String,
    #[serde(default)]
    after: Option<i64>,
}

async fn synthesis_timings(Json(_form): Json<TimingsForm>) -> Json<Value> {
    // Upstream: a token that expired or never existed reads as finished
    // with no words. No synthesis ever starts here, so every token is
    // eventually that token.
    Json(json!({ "words": [], "done": true }))
}

#[derive(Deserialize)]
struct MathForm {
    #[serde(default)]
    formulas: Vec<MathFormula>,
}

#[derive(Deserialize)]
struct MathFormula {
    #[serde(default)]
    #[allow(dead_code)]
    tex: String,
    #[serde(default)]
    #[allow(dead_code)]
    display: bool,
}

async fn synthesis_math(Json(form): Json<MathForm>) -> Response {
    if form.formulas.len() > 1000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "at most 1000 formulas per request" })),
        )
            .into_response();
    }
    // No Speech Rule Engine on this host: null words read each formula
    // as its TeX, exactly the schema's fallback meaning.
    let words: Vec<Value> = form.formulas.iter().map(|_| Value::Null).collect();
    Json(json!({ "words": words })).into_response()
}

pub(crate) async fn cloud_keys_value(app: &App) -> Value {
    let settings = crate::ws::merged_server_settings(app).unwrap_or_else(|_| json!({}));
    let credentials = settings
        .get("cloudSpeechCredentials")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let present = |provider: &str| {
        credentials
            .get(provider)
            .and_then(Value::as_str)
            .is_some_and(|key| !key.trim().is_empty())
    };
    json!({
        "openai": present("openai"),
        "xai": present("xai"),
        "openrouter": present("openrouter"),
        "elevenlabs": present("elevenlabs"),
    })
}

pub(crate) async fn cloud_keys(State(app): State<App>) -> Json<Value> {
    Json(cloud_keys_value(&app).await)
}

#[derive(Deserialize)]
struct CloudKeyForm {
    #[serde(default)]
    key: Option<Value>,
}

async fn set_cloud_key(
    State(app): State<App>,
    RoutePath(provider): RoutePath<String>,
    Json(form): Json<CloudKeyForm>,
) -> Response {
    if !CLOUD_PROVIDERS.contains(&provider.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("unsupported cloud speech provider: {provider}") })),
        )
            .into_response();
    }
    let value = match &form.key {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "secret references are not supported on this host; store a key value or null" })),
            )
                .into_response();
        }
    };
    if let Err(error) = crate::ws::server_update_settings(
        &app,
        &json!({ "patch": { "cloudSpeechCredentials": { provider: value } } }),
    )
    .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error })),
        )
            .into_response();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct SignInStatusForm {
    #[serde(default)]
    #[allow(dead_code)]
    state: String,
}

async fn openrouter_sign_in_status(Json(_form): Json<SignInStatusForm>) -> Json<Value> {
    Json(json!({ "status": "unavailable" }))
}

async fn openrouter_callback() -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "OpenRouter sign-in is not available on this server.",
    )
        .into_response()
}

async fn cloud_models() -> Json<Value> {
    Json(json!({ "models": [] }))
}
