//! Signed asset/attachment URLs (`assets.createUrl`,
//! `attachments.createUploadUrl`) and their serving endpoints.
//!
//! URLs carry an HMAC-signed payload (absolute file path or upload
//! metadata + expiry) under a per-install signing key kept in the data
//! directory, mirroring upstream's signed `/api/assets/…` and
//! `/api/attachments/upload/…` URLs. The guard whitelists those two
//! prefixes because the signature is the credential; expiry and
//! signature are verified here on every serve/upload.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{Path as RoutePath, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Json, Response},
    routing::{get, put},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use crate::server::App;

pub(crate) const ASSET_URL_TTL_MS: i64 = 60 * 60 * 1000;
pub(crate) const UPLOAD_URL_TTL_MS: i64 = 10 * 60 * 1000;
pub(crate) const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: usize = 50 * 1024 * 1024;
pub(crate) const SUPPORTED_IMAGE_MIME_TYPES: &[&str] =
    &["image/gif", "image/jpeg", "image/png", "image/webp"];

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/api/assets/{key_id}/{token}", get(serve_asset))
        .route(
            "/api/attachments/upload/{token}",
            put(upload_attachment).post(upload_attachment),
        )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("getrandom must succeed on supported platforms");
    hex(&buf)
}

/// Per-install signing key, generated on first use under the data dir.
fn signing_key(app: &App) -> Result<Vec<u8>, String> {
    let dir = crate::ws::data_base(app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create data directory: {e}"))?;
    let path = dir.join("asset-signing-key");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut key = Vec::new();
            let bytes = trimmed.as_bytes();
            let mut i = 0;
            while i + 1 < bytes.len() {
                let hi = (bytes[i] as char).to_digit(16).unwrap_or(0) as u8;
                let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
                key.push((hi << 4) | lo);
                i += 2;
            }
            if !key.is_empty() {
                return Ok(key);
            }
        }
    }
    let key_hex = random_hex(32);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("could not create signing key: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(key_hex.as_bytes())
        .map_err(|e| format!("could not write signing key: {e}"))?;
    Ok(hex::decode_for_key(&key_hex))
}

mod hex {
    pub(super) fn decode_for_key(text: &str) -> Vec<u8> {
        let bytes = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < bytes.len() {
            let hi = (bytes[i] as char).to_digit(16).unwrap_or(0) as u8;
            let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
            out.push((hi << 4) | lo);
            i += 2;
        }
        out
    }
}

fn key_id(key: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, key);
    hex(digest.as_ref())[..8].to_string()
}

fn sign(key: &[u8], payload_b64: &str) -> String {
    let authenticator = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let tag = ring::hmac::sign(&authenticator, payload_b64.as_bytes());
    hex(tag.as_ref())
}

fn mint_token(app: &App, payload: &Value) -> Result<(String, i64), String> {
    let key = signing_key(app)?;
    let exp = payload
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or_else(|| "payload without expiry".to_string())?;
    let encoded = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
    let signature = sign(&key, &encoded);
    Ok((format!("{encoded}.{signature}"), exp))
}

fn verify_token(app: &App, token: &str) -> Result<Value, String> {
    let (encoded, signature) = token
        .split_once('.')
        .ok_or_else(|| "malformed token".to_string())?;
    let key = signing_key(app)?;
    let expected = sign(&key, encoded);
    // Constant-time comparison over the hex signatures.
    let provided = signature.as_bytes();
    let want = expected.as_bytes();
    let mut diff: u8 = if provided.len() == want.len() { 0 } else { 1 };
    for (a, b) in provided.iter().zip(want.iter()) {
        diff |= a ^ b;
    }
    if diff != 0 {
        return Err("invalid token signature".to_string());
    }
    let raw = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| "malformed token payload".to_string())?;
    let payload: Value =
        serde_json::from_slice(&raw).map_err(|_| "malformed token payload".to_string())?;
    let exp = payload
        .get("exp")
        .and_then(Value::as_i64)
        .ok_or_else(|| "token without expiry".to_string())?;
    if now_ms() > exp {
        return Err("token expired".to_string());
    }
    Ok(payload)
}

/// Mint a signed asset URL for an absolute file path.
/// Returns `(relativeUrl, expiresAt)`.
pub(crate) fn mint_asset_url(
    app: &App,
    absolute_path: &Path,
    disposition: Option<&str>,
) -> Result<(String, i64), String> {
    let key = signing_key(app)?;
    let mut payload = json!({
        "p": absolute_path.to_string_lossy(),
        "exp": now_ms() + ASSET_URL_TTL_MS,
        "k": "asset",
    });
    if let Some(disposition) = disposition {
        payload["d"] = json!(disposition);
    }
    let (token, exp) = mint_token(app, &payload)?;
    Ok((format!("/api/assets/{}/{token}", key_id(&key)), exp))
}

/// Mint a signed upload URL for one pending attachment.
/// Returns `(attachmentId, relativeUrl, expiresAt)`.
pub(crate) fn mint_upload_url(
    app: &App,
    name: &str,
    mime_type: &str,
    size_bytes: i64,
) -> Result<(String, String, i64), String> {
    let attachment_id = random_hex(16);
    let payload = json!({
        "a": attachment_id,
        "exp": now_ms() + UPLOAD_URL_TTL_MS,
        "k": "upload",
        "n": name,
        "m": mime_type,
        "s": size_bytes,
    });
    let (token, exp) = mint_token(app, &payload)?;
    Ok((
        attachment_id,
        format!("/api/attachments/upload/{token}"),
        exp,
    ))
}

pub(crate) fn uploads_root(app: &App) -> PathBuf {
    crate::ws::data_base(app).join("attachment-uploads")
}

pub(crate) fn chat_attachments_root(app: &App) -> PathBuf {
    crate::ws::data_base(app).join("chat-attachments")
}

/// Stored file path for an uploaded attachment id (validated shape).
pub(crate) fn uploaded_attachment_path(app: &App, attachment_id: &str) -> Option<PathBuf> {
    if !attachment_id_valid(attachment_id) {
        return None;
    }
    let path = uploads_root(app).join(attachment_id).join("data");
    path.is_file().then_some(path)
}

pub(crate) fn attachment_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.encode_utf16().count() <= 256
        && id.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Delete a stored upload (and its metadata). Returns whether anything
/// was removed.
pub(crate) fn delete_upload(app: &App, attachment_id: &str) -> bool {
    if !attachment_id_valid(attachment_id) {
        return false;
    }
    let dir = uploads_root(app).join(attachment_id);
    std::fs::remove_dir_all(&dir).is_ok()
}

/// Delete every persisted chat image with this attachment id across
/// threads/messages. Returns whether anything was removed.
pub(crate) fn delete_chat_attachment(app: &App, attachment_id: &str) -> bool {
    if !attachment_id_valid(attachment_id) {
        return false;
    }
    fn visit(dir: &Path, prefix: &str) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut removed = false;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                removed |= visit(&path, prefix);
                let _ = std::fs::remove_dir(&path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(prefix))
            {
                removed |= std::fs::remove_file(&path).is_ok();
            }
        }
        removed
    }
    let prefix = format!("{attachment_id}-");
    visit(&chat_attachments_root(app), &prefix)
}

/// Persist one decoded chat image under
/// `chat-attachments/{threadId}/{messageId}/` and return its path.
pub(crate) fn store_chat_image(
    app: &App,
    thread_id: &str,
    message_id: &str,
    attachment_id: &str,
    safe_name: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let dir = chat_attachments_root(app)
        .join(sanitize_segment(thread_id))
        .join(sanitize_segment(message_id));
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create attachment dir: {e}"))?;
    let path = dir.join(format!("{attachment_id}-{safe_name}"));
    std::fs::write(&path, bytes).map_err(|e| format!("could not store attachment: {e}"))?;
    Ok(path)
}

fn sanitize_segment(segment: &str) -> String {
    segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub(crate) fn sanitize_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(['.', '-']).to_string();
    if cleaned.is_empty() {
        "attachment".to_string()
    } else {
        cleaned.chars().take(120).collect()
    }
}

fn content_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "pdf" => "application/pdf",
        "html" | "htm" => "text/html; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "md" => "text/markdown; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

async fn serve_asset(
    State(app): State<App>,
    RoutePath((_key_id, token)): RoutePath<(String, String)>,
) -> Response {
    let payload = match verify_token(&app, &token) {
        Ok(payload) => payload,
        Err(error) => {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": error }))).into_response();
        }
    };
    if payload.get("k").and_then(Value::as_str) != Some("asset") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "invalid token" }))).into_response();
    }
    let Some(path_text) = payload.get("p").and_then(Value::as_str) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "token has no path" })))
            .into_response();
    };
    let path = PathBuf::from(path_text);
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "asset not found" })))
            .into_response();
    };
    if bytes.len() > MAX_ASSET_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": "asset too large" })))
            .into_response();
    }
    let content_type = content_type_for(&path);
    let disposition = payload
        .get("d")
        .and_then(Value::as_str)
        .unwrap_or("inline");
    let file_name = path
        .file_name()
        .map_or_else(|| "asset".to_string(), |n| n.to_string_lossy().into_owned());
    let disposition_header = if disposition == "attachment" {
        format!("attachment; filename=\"{}\"", file_name.replace('"', ""))
    } else {
        "inline".to_string()
    };
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_str(content_type).unwrap()),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&disposition_header).unwrap_or(HeaderValue::from_static("inline")),
            ),
            (header::HeaderName::from_static("x-content-type-options"), HeaderValue::from_static("nosniff")),
            (
                header::HeaderName::from_static("content-security-policy"),
                HeaderValue::from_static(
                    "default-src 'self' 'unsafe-inline' 'unsafe-eval' data: blob:; \
                     img-src data: https: blob:; media-src data: https: blob:; \
                     style-src 'unsafe-inline' data: https:; font-src data: https:",
                ),
            ),
        ],
        bytes,
    )
        .into_response()
}

async fn upload_attachment(
    State(app): State<App>,
    RoutePath(token): RoutePath<String>,
    body: axum::body::Body,
) -> Response {
    let payload = match verify_token(&app, &token) {
        Ok(payload) => payload,
        Err(error) => {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": error }))).into_response();
        }
    };
    if payload.get("k").and_then(Value::as_str) != Some("upload") {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "invalid token" }))).into_response();
    }
    let Some(attachment_id) = payload.get("a").and_then(Value::as_str) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "token has no attachment" })))
            .into_response();
    };
    if !attachment_id_valid(attachment_id) {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid attachment id" })))
            .into_response();
    }
    let declared = payload.get("s").and_then(Value::as_i64).unwrap_or(0);
    let cap = (declared.max(0) as usize).min(MAX_FILE_BYTES);
    let bytes = match axum::body::to_bytes(body, cap.max(1)).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "upload exceeds the declared size or the 50 MiB limit" })),
            )
                .into_response();
        }
    };
    let dir = uploads_root(&app).join(attachment_id);
    if let Err(error) = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join("data"), &bytes))
        .and_then(|()| {
            std::fs::write(
                dir.join("meta.json"),
                json!({
                    "name": payload.get("n").and_then(Value::as_str).unwrap_or("attachment"),
                    "mimeType": payload.get("m").and_then(Value::as_str).unwrap_or("application/octet-stream"),
                    "sizeBytes": bytes.len(),
                })
                .to_string(),
            )
        })
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("could not store upload: {error}") })),
        )
            .into_response();
    }
    Json(json!({
        "attachmentId": attachment_id,
        "sizeBytes": bytes.len(),
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_and_ids() {
        assert_eq!(sanitize_file_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_file_name("a/b c.png"), "b-c.png");
        assert_eq!(sanitize_file_name("..."), "attachment");
        assert!(attachment_id_valid("abc-123_X"));
        assert!(!attachment_id_valid("../escape"));
        assert!(!attachment_id_valid(""));
    }

    #[test]
    fn content_types() {
        assert_eq!(content_type_for(Path::new("a.PNG")), "image/png");
        assert_eq!(content_type_for(Path::new("a.html")), "text/html; charset=utf-8");
        assert_eq!(content_type_for(Path::new("a.bin")), "application/octet-stream");
    }
}
