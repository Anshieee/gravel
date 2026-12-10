use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ring::digest::{SHA256, digest};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::{server::random_hex, store::Store};

const PAIRING_SECONDS: i64 = 10 * 60;
pub(crate) const SESSION_SECONDS: i64 = 30 * 24 * 60 * 60;
const TOUCH_SECONDS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Grant {
    ReadOnly,
    Operator,
}

impl Grant {
    fn access(self) -> Access {
        match self {
            Self::ReadOnly => Access::ReadOnly,
            Self::Operator => Access::Operator,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Access {
    ReadOnly,
    Operator,
    Admin,
}

impl Access {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::Operator => "operator",
            Self::Admin => "admin",
        }
    }

    fn parse(text: &str) -> Result<Self> {
        match text {
            "read-only" => Ok(Self::ReadOnly),
            "operator" => Ok(Self::Operator),
            "admin" => Ok(Self::Admin),
            _ => anyhow::bail!("Unrecognized device access level"),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DeviceSession {
    pub id: i64,
    pub access: Access,
    pub refreshed: bool,
    /// Base64url RFC 9449 JWK thumbprint this session's token is bound to,
    /// when it is a DPoP access token rather than a plain bearer/cookie
    /// session. A SHA-256 thumbprint is always 43 unpadded base64url bytes;
    /// keeping the fixed array makes `Principal` copyable.
    pub proof_key: Option<[u8; 43]>,
}

impl DeviceSession {
    /// The stored thumbprint as text, for comparing with a verified proof.
    pub(crate) fn proof_key_thumbprint(&self) -> Option<&str> {
        std::str::from_utf8(self.proof_key.as_ref()?).ok()
    }
}

fn proof_key_bytes(value: &str) -> Option<[u8; 43]> {
    let bytes = value.as_bytes();
    let array: [u8; 43] = bytes.try_into().ok()?;
    array
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        .then_some(array)
}

#[derive(Serialize)]
pub(crate) struct Device {
    pub id: i64,
    pub label: String,
    pub access: Access,
    pub created_at: i64,
    pub last_seen_at: i64,
}

#[derive(Serialize)]
pub(crate) struct Pairing {
    pub id: i64,
    pub label: String,
    pub access: Access,
    pub expires_at: i64,
}

#[derive(Serialize)]
pub(crate) struct PairingCredential {
    #[serde(flatten)]
    pub pairing: Pairing,
    pub code: String,
}

#[derive(Serialize)]
pub(crate) struct SessionCredential {
    pub token: String,
    pub id: i64,
    pub access: Access,
}

#[derive(Clone)]
pub(crate) struct Devices {
    store: Store,
    changed: watch::Sender<u64>,
}

impl Devices {
    pub(crate) fn new(store: Store) -> Self {
        Self {
            store,
            changed: watch::channel(0).0,
        }
    }

    pub(crate) fn issue(&self, label: &str, grant: Grant) -> Result<PairingCredential> {
        let code = format!("wbp_{}", random_hex::<24>()?);
        let code_digest = digest(&SHA256, code.as_bytes());
        let access = grant.access();
        let now = now();
        let expires_at = now + PAIRING_SECONDS;
        self.store.query(|conn| {
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM device_pairings WHERE expires_at <= ?1", [now])?;
            tx.execute(
                "INSERT INTO device_pairings (digest, label, access, expires_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![code_digest.as_ref(), label, access.as_str(), expires_at],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok(PairingCredential {
                pairing: Pairing {
                    id,
                    label: label.into(),
                    access,
                    expires_at,
                },
                code,
            })
        })
    }

    pub(crate) fn redeem(
        &self,
        code: &str,
        requested: Option<Grant>,
    ) -> Result<Option<SessionCredential>> {
        let Some(code_digest) = credential_digest(code, "wbp_", 48) else {
            return Ok(None);
        };
        let token = session_token()?;
        let now = now();
        self.store.query(|conn| {
            let tx = conn.transaction()?;
            let entry: Option<(i64, String, String)> = tx
                .query_row(
                    "SELECT id, label, access FROM device_pairings
                     WHERE digest = ?1 AND expires_at > ?2",
                    params![code_digest.as_ref(), now],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((id, label, stored)) = entry else {
                return Ok(None);
            };
            let stored = Access::parse(&stored)?;
            let access = requested.map_or(stored, Grant::access);
            // An unsuccessful attempt to broaden a grant leaves the code usable.
            if access == Access::Operator && stored != Access::Operator {
                return Ok(None);
            }
            tx.execute("DELETE FROM device_pairings WHERE id = ?1", [id])?;
            let session = register(&tx, &token, &label, access, now, None)?;
            tx.commit()?;
            Ok(Some(SessionCredential {
                token,
                id: session.id,
                access,
            }))
        })
    }

    pub(crate) fn create_session(
        &self,
        label: &str,
        access: Access,
    ) -> Result<SessionCredential> {
        self.create_session_bound(label, access, None)
    }

    /// Creates a session, optionally bound to a DPoP proof key.
    pub(crate) fn create_session_bound(
        &self,
        label: &str,
        access: Access,
        proof_key_thumbprint: Option<&str>,
    ) -> Result<SessionCredential> {
        let token = session_token()?;
        let session = self.store.query(|conn| {
            register(conn, &token, label, access, now(), proof_key_thumbprint)
        })?;
        Ok(SessionCredential {
            token,
            id: session.id,
            access,
        })
    }

    pub(crate) fn revoke_token(&self, token: &str) -> Result<bool> {
        let digest = digest(&SHA256, token.as_bytes());
        self.store.query(|conn| {
            Ok(conn.execute(
                "DELETE FROM device_sessions WHERE digest = ?1",
                [digest.as_ref()],
            )? != 0)
        })
    }

    pub(crate) fn administrator_cookie(&self) -> Result<String> {
        let token = session_token()?;
        self.store.query(|conn| {
            register(conn, &token, "Browser session", Access::Admin, now(), None)
        })?;
        Ok(token)
    }

    pub(crate) fn authenticate(&self, token: &str) -> Result<Option<DeviceSession>> {
        let Some(token_digest) = credential_digest(token, "wbd_", 64) else {
            return Ok(None);
        };
        let now = now();
        let cutoff = now - SESSION_SECONDS;
        self.store.query(|conn| {
            let entry: Option<(i64, String, i64, Option<String>)> = conn
                .query_row(
                    "SELECT id, access, last_seen_at, proof_key_thumbprint FROM device_sessions
                     WHERE digest = ?1 AND last_seen_at > ?2",
                    params![token_digest.as_ref(), cutoff],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((id, access, last_seen, proof_key_thumbprint)) = entry else {
                return Ok(None);
            };
            let refreshed = now - last_seen >= TOUCH_SECONDS;
            if refreshed {
                conn.execute(
                    "UPDATE device_sessions SET last_seen_at = ?1 WHERE id = ?2",
                    params![now, id],
                )?;
            }
            Ok(Some(DeviceSession {
                id,
                access: Access::parse(&access)?,
                refreshed,
                proof_key: proof_key_thumbprint.as_deref().and_then(proof_key_bytes),
            }))
        })
    }

    /// Load one still-active session by id (used to resolve persisted
    /// websocket tickets after a restart).
    pub(crate) fn session_by_id(&self, id: i64) -> Result<Option<DeviceSession>> {
        let cutoff = now() - SESSION_SECONDS;
        self.store.query(|conn| {
            let row: Option<(i64, String, Option<String>)> = conn
                .query_row(
                    "SELECT id, access, proof_key_thumbprint FROM device_sessions
                     WHERE id = ?1 AND last_seen_at > ?2",
                    params![id, cutoff],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((id, access, proof)) = row else {
                return Ok(None);
            };
            Ok(Some(DeviceSession {
                id,
                access: Access::parse(&access)?,
                refreshed: false,
                proof_key: proof.as_deref().and_then(proof_key_bytes),
            }))
        })
    }

    pub(crate) fn list(&self) -> Result<Vec<Device>> {
        let cutoff = now() - SESSION_SECONDS;
        self.store.query(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, label, access, created_at, last_seen_at FROM device_sessions
                 WHERE last_seen_at > ?1 ORDER BY created_at DESC, id DESC",
            )?;
            let mut rows = statement.query([cutoff])?;
            let mut sessions = Vec::new();
            while let Some(row) = rows.next()? {
                sessions.push(Device {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    access: Access::parse(row.get_ref(2)?.as_str()?)?,
                    created_at: row.get(3)?,
                    last_seen_at: row.get(4)?,
                });
            }
            Ok(sessions)
        })
    }

    pub(crate) fn list_pairings(&self) -> Result<Vec<Pairing>> {
        self.store.query(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, label, access, expires_at FROM device_pairings
                 WHERE expires_at > ?1 ORDER BY id DESC",
            )?;
            let mut rows = statement.query([now()])?;
            let mut pairings = Vec::new();
            while let Some(row) = rows.next()? {
                pairings.push(Pairing {
                    id: row.get(0)?,
                    label: row.get(1)?,
                    access: Access::parse(row.get_ref(2)?.as_str()?)?,
                    expires_at: row.get(3)?,
                });
            }
            Ok(pairings)
        })
    }

    pub(crate) fn revoke_all_except(&self, except: Option<i64>) -> Result<u64> {
        self.store.query(|conn| {
            let deleted = match except {
                Some(id) => conn.execute(
                    "DELETE FROM device_sessions WHERE id != ?1",
                    [id],
                )?,
                None => conn.execute("DELETE FROM device_sessions", [])?,
            };
            Ok(deleted as u64)
        })
    }

    pub(crate) fn revoke_pairing(&self, id: i64) -> Result<bool> {
        self.store
            .query(|conn| Ok(conn.execute("DELETE FROM device_pairings WHERE id = ?1", [id])? != 0))
    }

    pub(crate) fn revoke(&self, id: i64) -> Result<bool> {
        let removed = self.store.query(|conn| {
            Ok(conn.execute("DELETE FROM device_sessions WHERE id = ?1", [id])? != 0)
        })?;
        if removed {
            self.changed
                .send_modify(|revision| *revision = revision.wrapping_add(1));
        }
        Ok(removed)
    }

    pub(crate) async fn session_ended(&self, id: i64) {
        let mut changed = self.changed.subscribe();
        loop {
            let remaining = self.session_seconds_remaining(id);
            if remaining == 0 {
                return;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(remaining)) => {},
                result = changed.changed() => if result.is_err() { return; },
            }
        }
    }

    pub(crate) fn is_session_active(&self, id: i64) -> bool {
        self.session_seconds_remaining(id) > 0
    }

    fn session_seconds_remaining(&self, id: i64) -> u64 {
        self.store.query(|conn| {
            conn.query_row(
                "SELECT last_seen_at FROM device_sessions WHERE id = ?1",
                [id],
                |row| row.get::<_, i64>(0),
            ).optional().context("Checking active device")
        }).ok().flatten().map_or(0, |last_seen| {
            let expires = last_seen.saturating_add(SESSION_SECONDS);
            u64::try_from(expires.saturating_sub(now())).unwrap_or_default()
        })
    }
}

fn register(
    conn: &rusqlite::Connection,
    token: &str,
    label: &str,
    access: Access,
    now: i64,
    proof_key_thumbprint: Option<&str>,
) -> Result<DeviceSession> {
    conn.execute(
        "DELETE FROM device_sessions WHERE last_seen_at <= ?1",
        [now - SESSION_SECONDS],
    )?;
    conn.execute(
        "INSERT INTO device_sessions
            (digest, label, access, proof_key_thumbprint, created_at, last_seen_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![
            digest(&SHA256, token.as_bytes()).as_ref(),
            label,
            access.as_str(),
            proof_key_thumbprint,
            now
        ],
    )?;
    Ok(DeviceSession {
        id: conn.last_insert_rowid(),
        access,
        refreshed: false,
        proof_key: proof_key_thumbprint.and_then(proof_key_bytes),
    })
}

fn session_token() -> Result<String> {
    Ok(format!("wbd_{}", random_hex::<32>()?))
}

fn credential_digest(token: &str, prefix: &str, length: usize) -> Option<ring::digest::Digest> {
    let value = token.strip_prefix(prefix)?;
    (value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| digest(&SHA256, token.as_bytes()))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}
