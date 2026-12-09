//! RFC 9449 proof validation for Workbench's local OAuth exchange.
use axum::http::HeaderMap;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use ring::{
    digest::{SHA256, digest},
    signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey},
};
use serde::Deserialize;
use subtle::ConstantTimeEq;

pub(crate) const CLOCK_SKEW_SECONDS: i64 = 300;
const MAX_PROOF_BYTES: usize = 8192;

#[derive(Deserialize)]
struct ProtectedHeader {
    typ: String,
    alg: String,
    jwk: PublicKey,
    #[serde(flatten)]
    parameters: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct PublicKey {
    kty: String,
    crv: String,
    x: String,
    y: String,
    #[serde(flatten)]
    parameters: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct Claims {
    jti: String,
    htm: String,
    htu: String,
    iat: i64,
    ath: Option<String>,
}

pub(crate) struct Proof {
    pub(crate) thumbprint: String,
    pub(crate) replay_key: String,
    pub(crate) expires_at: i64,
}

pub(crate) fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest(&SHA256, value.as_bytes()).as_ref())
}

pub(crate) fn authorization_token(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("DPoP").then_some(token)
}

/// Verifies the proof but leaves consuming it to the authenticated
/// database operation, so unauthenticated requests cannot fill the replay store.
pub(crate) fn verify(
    headers: &HeaderMap,
    method: &str,
    target: &str,
    now: i64,
    expected_thumbprint: Option<&str>,
    expected_token: Option<&str>,
) -> Option<Proof> {
    let mut proofs = headers.get_all("dpop").iter();
    let proof = proofs.next()?.to_str().ok()?;
    if proof.len() > MAX_PROOF_BYTES || proofs.next().is_some() {
        return None;
    }
    let (message, signature) = proof.rsplit_once('.')?;
    let (header, claims) = message.split_once('.')?;
    let header: ProtectedHeader =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).ok()?).ok()?;
    if !header.typ.eq_ignore_ascii_case("dpop+jwt")
        || header.alg != "ES256"
        || header.parameters.contains_key("crit")
        || header.jwk.kty != "EC"
        || header.jwk.crv != "P-256"
        || header.jwk.parameters.contains_key("d")
        || claims.htm != method
        || claims.jti.is_empty()
        || claims.jti.len() > 256
        || !claims.jti.bytes().all(|byte| byte.is_ascii_graphic())
        || now.abs_diff(claims.iat) > CLOCK_SKEW_SECONDS as u64
    {
        return None;
    }
    let mut target = Url::parse(target).ok()?;
    target.set_query(None);
    target.set_fragment(None);
    let actual = Url::parse(&claims.htu).ok()?;
    if !matches!(target.scheme(), "http" | "https")
        || !actual.username().is_empty()
        || actual.password().is_some()
        || actual != target
    {
        return None;
    }
    if let Some(token) = expected_token {
        if !claims
            .ath
            .as_deref()
            .is_some_and(|ath| bool::from(hash(token).as_bytes().ct_eq(ath.as_bytes())))
        {
            return None;
        }
    }
    let mut public_key = [0u8; 65];
    public_key[0] = 0x04;
    URL_SAFE_NO_PAD
        .decode_slice(&header.jwk.x, &mut public_key[1..33])
        .ok()
        .filter(|&length| length == 32)?;
    URL_SAFE_NO_PAD
        .decode_slice(&header.jwk.y, &mut public_key[33..])
        .ok()
        .filter(|&length| length == 32)?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, public_key)
        .verify(message.as_bytes(), &signature)
        .ok()?;

    let thumbprint = hash(&format!(
        r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
        header.jwk.x, header.jwk.y
    ));
    if let Some(expected) = expected_thumbprint
        && !bool::from(thumbprint.as_bytes().ct_eq(expected.as_bytes()))
    {
        return None;
    }
    let replay_key = hash(&format!("{thumbprint}:{}", claims.jti));
    Some(Proof {
        thumbprint,
        replay_key,
        expires_at: claims.iat + CLOCK_SKEW_SECONDS + 1,
    })
}
