//! Read-only extraction of projects, threads and chat history from a legacy
//! T3 Code SQLite database.
//!
//! Two layouts are supported, both of which share the `projection_projects`
//! table:
//!
//! * Legacy v1: `projection_threads` / `projection_thread_messages`.
//! * Orchestration v2: `orchestration_v2_projection_threads` /
//!   `orchestration_v2_projection_messages`, whose rows carry a
//!   `payload_json` document in the upstream camelCase shape.
//!
//! When both layouts are present the v2 tables are authoritative (a migrated
//! database keeps stale v1 copies): v2 is used whenever it contains any rows,
//! so v2 deletions act as tombstones. An empty v2 table falls back to v1.
//!
//! The file given by the caller is the only file touched: it is opened with
//! SQLite's read-only flag and every read runs inside one deferred
//! transaction, giving a consistent snapshot. Deleted projects/threads (and
//! threads belonging to deleted projects) are skipped, as are messages whose
//! role is neither `user` nor `assistant`. Timestamps are returned as UTC
//! epoch seconds. Row counts and field sizes are hard-bounded; exceeding a
//! bound or finding malformed required data is an error, never a truncation.

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OpenFlags, Transaction, types::Value as SqlValue};
use serde_json::{Map as JsonMap, Value as JsonValue};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyProject {
    pub id: String,
    pub title: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyThread {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub provider: String,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub archived: bool,
    pub pinned: bool,
    pub updated_at: i64,
    pub messages: Vec<LegacyMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyMessage {
    pub role: String,
    pub text: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyDb {
    pub projects: Vec<LegacyProject>,
    pub threads: Vec<LegacyThread>,
}

const PROJECTS_TABLE: &str = "projection_projects";
const V1_THREADS_TABLE: &str = "projection_threads";
const V1_MESSAGES_TABLE: &str = "projection_thread_messages";
const V1_SESSIONS_TABLE: &str = "projection_thread_sessions";
const V2_THREADS_TABLE: &str = "orchestration_v2_projection_threads";
const V2_MESSAGES_TABLE: &str = "orchestration_v2_projection_messages";

const MAX_PROJECTS: usize = 10_000;
const MAX_THREADS: usize = 100_000;
const MAX_MESSAGES_PER_THREAD: usize = 100_000;
const MAX_MESSAGES_TOTAL: usize = 1_000_000;
const MAX_MESSAGE_TEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_MESSAGE_TEXT_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TITLE_BYTES: usize = 64 * 1024;
const MAX_ID_BYTES: usize = 8 * 1024;
const MAX_PATH_BYTES: usize = 64 * 1024;
const MAX_PROVIDER_BYTES: usize = 8 * 1024;
const MAX_MODEL_BYTES: usize = 8 * 1024;
const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_MODEL_SELECTION_BYTES: usize = 64 * 1024;

/// Reads projects, threads and user/assistant history from the T3 database at
/// `path`, using only the explicit file supplied by the caller.
pub fn read(path: &Path) -> Result<LegacyDb> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("cannot read legacy T3 database at {}", path.display()))?;
    if !metadata.is_file() {
        bail!(
            "legacy T3 database path {} is not a regular file",
            path.display()
        );
    }

    let mut conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("cannot open legacy T3 database at {}", path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .context("failed to configure legacy T3 database connection")?;
    conn.execute_batch("PRAGMA query_only = ON;")
        .context("failed to configure legacy T3 database connection")?;
    // One deferred transaction: the first read pins a consistent snapshot
    // for everything below.
    let tx = conn
        .transaction()
        .context("failed to start read snapshot of legacy T3 database")?;

    let projects = read_projects(&tx)?;
    let deleted_projects = projects.deleted_ids;

    let v2_threads = table_columns(&tx, V2_THREADS_TABLE)?;
    let v1_threads = table_columns(&tx, V1_THREADS_TABLE)?;

    // v2 is authoritative whenever it contains any rows (its deletions are
    // tombstones over the stale v1 copies a migrated database keeps). An
    // empty v2 table — a snapshot taken mid-migration — falls back to v1.
    let v2_drafts = match v2_threads {
        Some(v2_cols) => {
            let (drafts, raw_rows) = read_v2_threads(&tx, v2_cols, &deleted_projects)?;
            if raw_rows || v1_threads.is_none() {
                Some(drafts)
            } else {
                None
            }
        }
        None => None,
    };
    let mut drafts = match (v2_drafts, v1_threads) {
        (Some(mut drafts), _) => {
            read_v2_messages(&tx, &mut drafts)?;
            drafts
        }
        (None, Some(v1_cols)) => {
            let mut drafts = read_v1_threads(&tx, v1_cols, &deleted_projects)?;
            read_v1_messages(&tx, &mut drafts)?;
            drafts
        }
        (None, None) => bail!(
            "no supported legacy T3 thread tables ({V1_THREADS_TABLE} or \
             {V2_THREADS_TABLE}) found in {}",
            path.display()
        ),
    };

    drafts.sort_by(|a, b| {
        a.created_sort
            .cmp(&b.created_sort)
            .then_with(|| a.thread.id.cmp(&b.thread.id))
    });
    let threads: Vec<LegacyThread> = drafts.into_iter().map(|draft| draft.thread).collect();

    tx.commit()
        .context("failed to finish read snapshot of legacy T3 database")?;

    Ok(LegacyDb {
        projects: projects.projects,
        threads,
    })
}

// ---------------------------------------------------------------------------
// Schema helpers
// ---------------------------------------------------------------------------

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Lower-cased column names of `table`, or `None` when the table is absent.
fn table_columns(tx: &Transaction<'_>, table: &str) -> Result<Option<HashSet<String>>> {
    let sql = format!("PRAGMA table_info({})", quote_ident(table));
    let mut stmt = tx
        .prepare(&sql)
        .with_context(|| format!("failed to inspect table {table} in legacy T3 database"))?;
    let mut rows = stmt
        .query([])
        .with_context(|| format!("failed to inspect table {table} in legacy T3 database"))?;
    let mut columns = HashSet::new();
    while let Some(row) = rows
        .next()
        .with_context(|| format!("failed to inspect table {table} in legacy T3 database"))?
    {
        let name: String = row
            .get(1)
            .with_context(|| format!("failed to inspect table {table} in legacy T3 database"))?;
        columns.insert(name.to_ascii_lowercase());
    }
    if columns.is_empty() {
        Ok(None)
    } else {
        Ok(Some(columns))
    }
}

fn has_col(columns: &HashSet<String>, name: &str) -> bool {
    columns.contains(name)
}

fn first_col<'a>(columns: &HashSet<String>, candidates: &[&'a str]) -> Option<&'a str> {
    candidates.iter().copied().find(|c| has_col(columns, c))
}

/// `t."col" AS "alias"` when the column exists, else `NULL AS "alias"`, so
/// databases from different schema generations all read through one query.
fn col_expr(columns: &HashSet<String>, col: Option<&str>, alias: &str) -> String {
    match col {
        Some(col) if columns.contains(col) => {
            format!("t.{} AS {}", quote_ident(col), quote_ident(alias))
        }
        _ => format!("NULL AS {}", quote_ident(alias)),
    }
}

/// Runs a bounded SELECT and collects every row as SQLite values. `sql` must
/// already carry `LIMIT max_rows + 1`; more than `max_rows` rows is an error.
fn fetch_rows(
    tx: &Transaction<'_>,
    sql: &str,
    max_rows: usize,
    label: &str,
) -> Result<Vec<Vec<SqlValue>>> {
    let mut stmt = tx
        .prepare(sql)
        .with_context(|| format!("failed to read {label} from legacy T3 database"))?;
    let column_count = stmt.column_count();
    let mut rows = stmt
        .query([])
        .with_context(|| format!("failed to read {label} from legacy T3 database"))?;
    let mut collected = Vec::new();
    while let Some(row) = rows
        .next()
        .with_context(|| format!("failed to read {label} from legacy T3 database"))?
    {
        let mut values = Vec::with_capacity(column_count);
        for index in 0..column_count {
            let value: SqlValue = row
                .get(index)
                .with_context(|| format!("failed to read {label} from legacy T3 database"))?;
            values.push(value);
        }
        collected.push(values);
        if collected.len() > max_rows {
            bail!("{label} exceeds the hard limit of {max_rows} rows");
        }
    }
    Ok(collected)
}

// ---------------------------------------------------------------------------
// Value conversion
// ---------------------------------------------------------------------------

fn value_text(value: &SqlValue, label: &str) -> Result<Option<String>> {
    match value {
        SqlValue::Null => Ok(None),
        SqlValue::Text(text) => Ok(Some(text.clone())),
        SqlValue::Integer(int) => Ok(Some(int.to_string())),
        SqlValue::Real(real) => {
            if !real.is_finite() {
                bail!("{label} contains a non-finite number");
            }
            if real.fract() == 0.0 && real.abs() < 9.0e15 {
                Ok(Some((*real as i64).to_string()))
            } else {
                Ok(Some(real.to_string()))
            }
        }
        SqlValue::Blob(bytes) => Ok(Some(
            String::from_utf8(bytes.clone())
                .with_context(|| format!("{label} is not valid UTF-8 text"))?,
        )),
    }
}

fn text_at(row: &[SqlValue], index: usize, label: &str) -> Result<Option<String>> {
    value_text(&row[index], label)
}

fn nonblank(value: Option<String>) -> Option<String> {
    value.and_then(|text| {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn check_bounded(value: &str, label: &str, max_bytes: usize) -> Result<()> {
    if value.contains('\0') {
        bail!("{label} contains a NUL byte");
    }
    if value.len() > max_bytes {
        bail!(
            "{label} exceeds the hard limit of {max_bytes} bytes ({} bytes)",
            value.len()
        );
    }
    Ok(())
}

fn required_id(value: Option<String>, label: &str) -> Result<String> {
    let id = nonblank(value).ok_or_else(|| anyhow!("{label} is missing or empty"))?;
    check_bounded(&id, label, MAX_ID_BYTES)?;
    Ok(id)
}

fn optional_trimmed(
    value: Option<String>,
    label: &str,
    max_bytes: usize,
) -> Result<Option<String>> {
    match nonblank(value) {
        Some(text) => {
            check_bounded(&text, label, max_bytes)?;
            Ok(Some(text))
        }
        None => Ok(None),
    }
}

/// True for non-NULL timestamp-like markers (`archived_at`, `deleted_at`,
/// `pinned_at`): any present, non-blank value counts, mirroring upstream,
/// where a malformed marker still carries its state.
fn marker_present(value: &SqlValue) -> bool {
    match value {
        SqlValue::Null => false,
        SqlValue::Integer(_) | SqlValue::Real(_) => true,
        SqlValue::Text(text) => !text.trim().is_empty(),
        SqlValue::Blob(bytes) => !bytes.is_empty(),
    }
}

fn truthy_str(text: &str) -> bool {
    let lowered = text.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "true" | "t" | "yes" | "y" => true,
        _ => lowered.parse::<f64>().is_ok_and(|n| n != 0.0),
    }
}

fn truthy_value(value: &SqlValue) -> bool {
    match value {
        SqlValue::Null => false,
        SqlValue::Integer(int) => *int != 0,
        SqlValue::Real(real) => *real != 0.0,
        SqlValue::Text(text) => truthy_str(text),
        SqlValue::Blob(bytes) => String::from_utf8(bytes.clone())
            .map(|text| truthy_str(&text))
            .unwrap_or(false),
    }
}

fn preview(text: &str) -> String {
    let clipped: String = text.chars().take(64).collect();
    if text.chars().count() > 64 {
        format!("{clipped}…")
    } else {
        clipped
    }
}

// ---------------------------------------------------------------------------
// Timestamps
// ---------------------------------------------------------------------------

fn epoch_from_unix_number(value: i128) -> i64 {
    // Modern dates: seconds ~1e9, millis ~1e12, micros ~1e15, nanos ~1e18.
    let magnitude = value.abs();
    if magnitude >= 100_000_000_000_000_000 {
        (value / 1_000_000_000) as i64
    } else if magnitude >= 100_000_000_000_000 {
        (value / 1_000_000) as i64
    } else if magnitude >= 100_000_000_000 {
        (value / 1_000) as i64
    } else {
        value as i64
    }
}

fn epoch_from_float(value: f64) -> i64 {
    let magnitude = value.abs();
    if magnitude >= 1.0e17 {
        (value / 1.0e9) as i64
    } else if magnitude >= 1.0e14 {
        (value / 1.0e6) as i64
    } else if magnitude >= 1.0e11 {
        (value / 1.0e3) as i64
    } else {
        value as i64
    }
}

fn parse_timestamp_text(text: &str, label: &str) -> Result<i64> {
    let trimmed = text.trim();
    if is_numeric_timestamp(trimmed) {
        if trimmed.contains('.') {
            let number: f64 = trimmed
                .parse()
                .with_context(|| format!("{label} has invalid timestamp {:?}", preview(trimmed)))?;
            if !number.is_finite() {
                bail!("{label} has invalid timestamp {:?}", preview(trimmed));
            }
            return Ok(epoch_from_float(number));
        }
        let number: i128 = trimmed
            .parse()
            .with_context(|| format!("{label} has invalid timestamp {:?}", preview(trimmed)))?;
        return Ok(epoch_from_unix_number(number));
    }
    parse_iso8601(trimmed)
        .with_context(|| format!("{label} has invalid timestamp {:?}", preview(trimmed)))
}

fn is_numeric_timestamp(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some('+') | Some('-') => {}
        Some(c) if c.is_ascii_digit() => {}
        _ => return false,
    }
    let mut seen_dot = false;
    for c in chars {
        match c {
            '0'..='9' => {}
            '.' if !seen_dot => seen_dot = true,
            _ => return false,
        }
    }
    text.chars().any(|c| c.is_ascii_digit())
}

fn parse_timestamp_value(value: &SqlValue, label: &str) -> Result<Option<i64>> {
    match value {
        SqlValue::Null => Ok(None),
        SqlValue::Integer(int) => Ok(Some(epoch_from_unix_number(i128::from(*int)))),
        SqlValue::Real(real) => {
            if !real.is_finite() {
                bail!("{label} has a non-finite timestamp");
            }
            Ok(Some(epoch_from_float(*real)))
        }
        SqlValue::Text(text) => {
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(parse_timestamp_text(text, label)?))
            }
        }
        SqlValue::Blob(bytes) => {
            let text = String::from_utf8(bytes.clone())
                .with_context(|| format!("{label} is not valid UTF-8 text"))?;
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(parse_timestamp_text(&text, label)?))
            }
        }
    }
}

fn timestamp_at(row: &[SqlValue], index: usize, label: &str) -> Result<Option<i64>> {
    parse_timestamp_value(&row[index], label)
}

fn parse_unsigned(text: &str) -> Option<i64> {
    if text.is_empty() || text.len() > 9 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<i64>().ok()
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's
/// days-from-civil algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = if month <= 2 { year - 1 } else { year };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_utc_offset(text: &str) -> Option<i64> {
    if text == "Z" || text == "z" {
        return Some(0);
    }
    let (sign, rest) = match text.strip_prefix('+') {
        Some(rest) => (1_i64, rest),
        None => (-1_i64, text.strip_prefix('-')?),
    };
    let (hours, minutes) = if let Some((h, m)) = rest.split_once(':') {
        (parse_unsigned(h)?, parse_unsigned(m)?)
    } else if rest.len() == 4 {
        (parse_unsigned(&rest[..2])?, parse_unsigned(&rest[2..])?)
    } else if rest.len() == 2 || rest.len() == 1 {
        (parse_unsigned(rest)?, 0)
    } else {
        return None;
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// Parses upstream ISO-8601 UTC timestamps (`2026-01-01T00:00:00.000Z`, with
/// a space separator, optional fraction and numeric offsets also accepted)
/// into epoch seconds. Fractional seconds are truncated.
pub(crate) fn parse_iso8601(text: &str) -> Option<i64> {
    let (date_part, time_part) = match text.find(['T', 't', ' ']) {
        Some(index) => (&text[..index], Some(text[index + 1..].trim_start())),
        None => (text, None),
    };
    let date_bits: Vec<&str> = date_part.split(['-', '/']).collect();
    if date_bits.len() != 3 || !(4..=6).contains(&date_bits[0].len()) {
        return None;
    }
    let year = parse_unsigned(date_bits[0])?;
    let month = parse_unsigned(date_bits[1])?;
    let day = parse_unsigned(date_bits[2])?;
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let Some(time) = time_part else {
        return Some(days * 86_400);
    };
    if time.is_empty() {
        return Some(days * 86_400);
    }
    let offset_at = time.find(['Z', 'z', '+', '-']);
    let (core, offset_seconds) = match offset_at {
        Some(index) => (&time[..index], parse_utc_offset(&time[index..])?),
        None => (time, 0),
    };
    let core = core.trim_end();
    let core = match core.find(['.', ',']) {
        Some(index) => {
            let fraction = &core[index + 1..];
            if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            &core[..index]
        }
        None => core,
    };
    let time_bits: Vec<&str> = core.split(':').collect();
    if !(2..=3).contains(&time_bits.len()) {
        return None;
    }
    let hour = parse_unsigned(time_bits[0])?;
    let minute = parse_unsigned(time_bits[1])?;
    let second = if time_bits.len() == 3 {
        parse_unsigned(time_bits[2])?
    } else {
        0
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second - offset_seconds)
}

fn resolve_thread_timestamps(
    created: Option<i64>,
    updated: Option<i64>,
    thread_id: &str,
) -> Result<(i64, i64)> {
    let created_sort = created.or(updated);
    let updated_at = updated.or(created);
    match (created_sort, updated_at) {
        (Some(created), Some(updated)) => Ok((created, updated)),
        _ => bail!("thread {thread_id} has no usable created_at/updated_at timestamp"),
    }
}

// ---------------------------------------------------------------------------
// JSON helpers
// ---------------------------------------------------------------------------

fn parse_json_object(
    text: &str,
    label: &str,
    max_bytes: usize,
) -> Result<JsonMap<String, JsonValue>> {
    check_bounded(text, label, max_bytes)?;
    let parsed: JsonValue =
        serde_json::from_str(text).with_context(|| format!("{label} contains invalid JSON"))?;
    match parsed {
        JsonValue::Object(map) => Ok(map),
        _ => bail!("{label} is not a JSON object"),
    }
}

fn json_string_field(object: &JsonMap<String, JsonValue>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match object.get(*key) {
            Some(JsonValue::String(text)) if !text.trim().is_empty() => {
                return Some(text.clone());
            }
            _ => {}
        }
    }
    None
}

/// Like [`json_string_field`] but preserves empty strings (message text may
/// legitimately be empty).
fn json_text_field(object: &JsonMap<String, JsonValue>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(JsonValue::String(text)) = object.get(*key) {
            return Some(text.clone());
        }
    }
    None
}

fn json_scalar_string(object: &JsonMap<String, JsonValue>, keys: &[&str]) -> Option<String> {
    for key in keys {
        match object.get(*key) {
            Some(JsonValue::String(text)) if !text.trim().is_empty() => {
                return Some(text.clone());
            }
            Some(JsonValue::Number(number)) => return Some(number.to_string()),
            _ => {}
        }
    }
    None
}

fn json_marker(object: &JsonMap<String, JsonValue>, keys: &[&str]) -> bool {
    for key in keys {
        match object.get(*key) {
            Some(JsonValue::Null) | None => {}
            Some(JsonValue::Bool(flag)) => {
                if *flag {
                    return true;
                }
            }
            Some(JsonValue::String(text)) => {
                if !text.trim().is_empty() {
                    return true;
                }
            }
            Some(_) => return true,
        }
    }
    false
}

fn json_truthy(object: &JsonMap<String, JsonValue>, keys: &[&str]) -> bool {
    for key in keys {
        match object.get(*key) {
            Some(JsonValue::Bool(flag)) => {
                if *flag {
                    return true;
                }
            }
            Some(JsonValue::Number(number)) => {
                if number.as_f64().is_some_and(|n| n != 0.0) {
                    return true;
                }
            }
            Some(JsonValue::String(text)) if truthy_str(text) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn json_timestamp(
    object: &JsonMap<String, JsonValue>,
    keys: &[&str],
    label: &str,
) -> Result<Option<i64>> {
    for key in keys {
        match object.get(*key) {
            Some(JsonValue::String(text)) => {
                if text.trim().is_empty() {
                    continue;
                }
                return Ok(Some(parse_timestamp_text(text, label)?));
            }
            Some(JsonValue::Number(number)) => {
                if let Some(int) = number.as_i64() {
                    return Ok(Some(epoch_from_unix_number(i128::from(int))));
                }
                if let Some(unsigned) = number.as_u64() {
                    return Ok(Some(epoch_from_unix_number(i128::from(unsigned))));
                }
                if let Some(float) = number.as_f64() {
                    if !float.is_finite() {
                        bail!("{label} has a non-finite timestamp");
                    }
                    return Ok(Some(epoch_from_float(float)));
                }
                bail!("{label} has invalid timestamp {number}");
            }
            Some(_) => bail!("{label} has a non-timestamp {key} value"),
            None => {}
        }
    }
    Ok(None)
}

/// Extracts `(provider, model)` from a model-selection JSON value — v1
/// `model_selection_json` objects and v2 `modelSelection` payload fields,
/// which use `instanceId` (newer) or `provider` (older) plus `model`.
fn model_selection_fields(
    value: &JsonValue,
    label: &str,
) -> Result<(Option<String>, Option<String>)> {
    let JsonValue::Object(object) = value else {
        bail!("{label} is not a JSON object");
    };
    let provider = nonblank(json_scalar_string(
        object,
        &["instanceId", "instance_id", "provider"],
    ));
    let model = nonblank(json_scalar_string(object, &["model"]));
    Ok((provider, model))
}

/// Upstream's derivation for threads that only carry a bare model name
/// (migration 016): Claude-named models belong to `claudeAgent`, the rest
/// to `codex`.
fn provider_for_model(model: &str) -> String {
    if model.to_ascii_lowercase().contains("claude") {
        "claudeAgent".to_string()
    } else {
        "codex".to_string()
    }
}

// ---------------------------------------------------------------------------
// Projects (shared by both layouts)
// ---------------------------------------------------------------------------

struct ProjectRead {
    projects: Vec<LegacyProject>,
    deleted_ids: HashSet<String>,
}

fn read_projects(tx: &Transaction<'_>) -> Result<ProjectRead> {
    let empty = ProjectRead {
        projects: Vec::new(),
        deleted_ids: HashSet::new(),
    };
    let Some(columns) = table_columns(tx, PROJECTS_TABLE)? else {
        return Ok(empty);
    };
    let id_col = first_col(&columns, &["project_id", "id"])
        .ok_or_else(|| anyhow!("{PROJECTS_TABLE} has no project_id/id column"))?;
    let path_col = first_col(
        &columns,
        &[
            "workspace_root",
            "path",
            "workspace_root_path",
            "root",
            "cwd",
        ],
    )
    .ok_or_else(|| anyhow!("{PROJECTS_TABLE} has no workspace_root/path column"))?;
    let title_col = first_col(&columns, &["title", "name", "custom_title"]);

    let sql = format!(
        "SELECT {}, {}, {}, {} \
         FROM {} AS t ORDER BY 1 ASC LIMIT {}",
        col_expr(&columns, Some(id_col), "id"),
        col_expr(&columns, title_col, "title"),
        col_expr(&columns, Some(path_col), "path"),
        col_expr(&columns, Some("deleted_at"), "deleted_at"),
        quote_ident(PROJECTS_TABLE),
        MAX_PROJECTS + 1,
    );
    let rows = fetch_rows(tx, &sql, MAX_PROJECTS, PROJECTS_TABLE)?;

    let mut projects = Vec::new();
    let mut deleted_ids = HashSet::new();
    let mut seen_ids = HashSet::new();
    for row in &rows {
        let raw_id = text_at(row, 0, "project_id")?;
        if marker_present(&row[3]) {
            if let Some(id) = nonblank(raw_id) {
                deleted_ids.insert(id);
            }
            continue;
        }
        let id = required_id(raw_id, "project_id")?;
        let label = format!("project {id}");
        let path = optional_trimmed(text_at(row, 2, &label)?, &label, MAX_PATH_BYTES)?
            .ok_or_else(|| anyhow!("{label} has no workspace_root/path"))?;
        let title = match text_at(row, 1, &label)? {
            Some(title) if !title.trim().is_empty() => {
                check_bounded(&title, &format!("title of {label}"), MAX_TITLE_BYTES)?;
                title
            }
            _ => path.clone(),
        };
        if !seen_ids.insert(id.clone()) {
            bail!("duplicate project id {id:?} in {PROJECTS_TABLE}");
        }
        projects.push(LegacyProject { id, title, path });
    }
    Ok(ProjectRead {
        projects,
        deleted_ids,
    })
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

struct ThreadDraft {
    thread: LegacyThread,
    created_sort: i64,
}

fn thread_title(raw: Option<String>, thread_id: &str) -> Result<String> {
    match raw {
        Some(title) if !title.trim().is_empty() => {
            check_bounded(
                &title,
                &format!("title of thread {thread_id}"),
                MAX_TITLE_BYTES,
            )?;
            Ok(title)
        }
        // Upstream's v1 importer substitutes this for blank titles.
        _ => Ok("Untitled thread".to_string()),
    }
}

/// Bounds-checks the thread's scalar fields and resolves its timestamps
/// (`updated_at` is filled in here, so callers pass a placeholder).
fn finish_thread(
    mut thread: LegacyThread,
    created: Option<i64>,
    updated: Option<i64>,
) -> Result<ThreadDraft> {
    let label = format!("thread {}", thread.id);
    check_bounded(
        &thread.provider,
        &format!("provider of {label}"),
        MAX_PROVIDER_BYTES,
    )?;
    if let Some(model) = &thread.model {
        check_bounded(model, &format!("model of {label}"), MAX_MODEL_BYTES)?;
    }
    if let Some(cwd) = &thread.cwd {
        check_bounded(cwd, &format!("cwd of {label}"), MAX_PATH_BYTES)?;
    }
    let (created_sort, updated_at) = resolve_thread_timestamps(created, updated, &thread.id)?;
    thread.updated_at = updated_at;
    Ok(ThreadDraft {
        thread,
        created_sort,
    })
}

fn read_v1_threads(
    tx: &Transaction<'_>,
    columns: HashSet<String>,
    deleted_projects: &HashSet<String>,
) -> Result<Vec<ThreadDraft>> {
    let id_col = first_col(&columns, &["thread_id", "id"])
        .ok_or_else(|| anyhow!("{V1_THREADS_TABLE} has no thread_id/id column"))?;
    let project_col = first_col(&columns, &["project_id", "projectId", "project"])
        .ok_or_else(|| anyhow!("{V1_THREADS_TABLE} has no project_id column"))?;
    let title_col = first_col(&columns, &["title", "name"]);
    let has_pinned_at = has_col(&columns, "pinned_at");
    let has_pinned = has_col(&columns, "pinned");

    // Provider recorded on the thread's session row (pre-model-selection
    // databases, migration 016's derivation).
    let session_provider_expr = match table_columns(tx, V1_SESSIONS_TABLE)? {
        Some(session_cols)
            if has_col(&session_cols, "thread_id") && has_col(&session_cols, "provider_name") =>
        {
            format!(
                "(SELECT s.{} FROM {} AS s WHERE s.{} = t.{}) AS \"session_provider\"",
                quote_ident("provider_name"),
                quote_ident(V1_SESSIONS_TABLE),
                quote_ident("thread_id"),
                quote_ident(id_col),
            )
        }
        _ => "NULL AS \"session_provider\"".to_string(),
    };

    let order = if has_col(&columns, "created_at") {
        format!("ORDER BY t.{} ASC, 1 ASC", quote_ident("created_at"))
    } else {
        "ORDER BY 1 ASC".to_string()
    };
    let deleted_filter = if has_col(&columns, "deleted_at") {
        format!("WHERE t.{} IS NULL ", quote_ident("deleted_at"))
    } else {
        String::new()
    };
    // Indexes: 0 id, 1 project, 2 title, 3 model_selection_json, 4 model,
    // 5 session_provider, 6 worktree_path, 7 cwd, 8 created_at, 9 updated_at,
    // 10 archived_at, 11 archived, 12 pinned_at, 13 pinned, 14 pin_order_key,
    // 15 deleted_at.
    let sql = format!(
        "SELECT \
            {id}, {project}, {title}, {selection}, {model}, {session}, \
            {worktree}, {cwd}, {created}, {updated}, {archived_at}, {archived}, \
            {pinned_at}, {pinned}, {pin_order}, {deleted} \
         FROM {table} AS t {filter}{order} LIMIT {limit}",
        id = col_expr(&columns, Some(id_col), "thread_id"),
        project = col_expr(&columns, Some(project_col), "project_id"),
        title = col_expr(&columns, title_col, "title"),
        selection = col_expr(
            &columns,
            Some("model_selection_json"),
            "model_selection_json"
        ),
        model = col_expr(&columns, Some("model"), "model"),
        session = session_provider_expr,
        worktree = col_expr(&columns, Some("worktree_path"), "worktree_path"),
        cwd = col_expr(&columns, Some("cwd"), "cwd"),
        created = col_expr(&columns, Some("created_at"), "created_at"),
        updated = col_expr(&columns, Some("updated_at"), "updated_at"),
        archived_at = col_expr(&columns, Some("archived_at"), "archived_at"),
        archived = col_expr(&columns, Some("archived"), "archived"),
        pinned_at = col_expr(&columns, Some("pinned_at"), "pinned_at"),
        pinned = col_expr(&columns, Some("pinned"), "pinned"),
        pin_order = col_expr(&columns, Some("pin_order_key"), "pin_order_key"),
        deleted = col_expr(&columns, Some("deleted_at"), "deleted_at"),
        table = quote_ident(V1_THREADS_TABLE),
        filter = deleted_filter,
        order = order,
        limit = MAX_THREADS + 1,
    );
    let rows = fetch_rows(tx, &sql, MAX_THREADS, V1_THREADS_TABLE)?;

    let mut drafts = Vec::new();
    let mut seen_ids = HashSet::new();
    for row in &rows {
        if marker_present(&row[15]) {
            continue;
        }
        let raw_id = text_at(row, 0, "thread_id")?;
        let id = required_id(raw_id, "thread_id")?;
        let label = format!("thread {id}");
        let project_id = required_id(text_at(row, 1, &label)?, &format!("project_id of {label}"))?;
        if deleted_projects.contains(&project_id) {
            continue;
        }
        if !seen_ids.insert(id.clone()) {
            bail!("duplicate thread id {id:?} in {V1_THREADS_TABLE}");
        }
        let title = thread_title(text_at(row, 2, &label)?, &id)?;

        let (selection_provider, selection_model) = match optional_trimmed(
            text_at(row, 3, &label)?,
            &format!("model_selection_json of {label}"),
            MAX_MODEL_SELECTION_BYTES,
        )? {
            Some(selection_text) => {
                let parsed: JsonValue =
                    serde_json::from_str(&selection_text).with_context(|| {
                        format!("model_selection_json of {label} contains invalid JSON")
                    })?;
                model_selection_fields(&parsed, &format!("model_selection_json of {label}"))?
            }
            None => (None, None),
        };
        let model_column = optional_trimmed(
            text_at(row, 4, &label)?,
            &format!("model of {label}"),
            MAX_MODEL_BYTES,
        )?;
        let model = selection_model.or(model_column);
        let session_provider = optional_trimmed(
            text_at(row, 5, &label)?,
            &format!("provider of {label}"),
            MAX_PROVIDER_BYTES,
        )?;
        let provider = selection_provider
            .or(session_provider)
            .or_else(|| model.as_deref().map(provider_for_model))
            .unwrap_or_else(|| "codex".to_string());

        let cwd = optional_trimmed(
            text_at(row, 6, &label)?,
            &format!("cwd of {label}"),
            MAX_PATH_BYTES,
        )?
        .or(optional_trimmed(
            text_at(row, 7, &label)?,
            &format!("cwd of {label}"),
            MAX_PATH_BYTES,
        )?);

        let archived = marker_present(&row[10]) || truthy_value(&row[11]);
        let pinned = marker_present(&row[12])
            || truthy_value(&row[13])
            || (!has_pinned_at
                && !has_pinned
                && optional_trimmed(
                    text_at(row, 14, &label)?,
                    &format!("pin_order_key of {label}"),
                    MAX_ID_BYTES,
                )?
                .is_some());

        let created = timestamp_at(row, 8, &format!("created_at of {label}"))?;
        let updated = timestamp_at(row, 9, &format!("updated_at of {label}"))?;
        drafts.push(finish_thread(
            LegacyThread {
                id,
                project_id,
                title,
                provider,
                model,
                cwd,
                archived,
                pinned,
                updated_at: 0,
                messages: Vec::new(),
            },
            created,
            updated,
        )?);
    }
    Ok(drafts)
}

fn read_v2_threads(
    tx: &Transaction<'_>,
    columns: HashSet<String>,
    deleted_projects: &HashSet<String>,
) -> Result<(Vec<ThreadDraft>, bool)> {
    let id_col = first_col(&columns, &["thread_id", "id"])
        .ok_or_else(|| anyhow!("{V2_THREADS_TABLE} has no thread_id/id column"))?;
    let project_col = first_col(&columns, &["project_id", "projectId", "project"])
        .ok_or_else(|| anyhow!("{V2_THREADS_TABLE} has no project_id column"))?;
    let title_col = first_col(&columns, &["title", "name"]);

    // Indexes: 0 id, 1 project, 2 title, 3 default_provider, 4 provider,
    // 5 provider_instance_id, 6 created_at, 7 updated_at, 8 archived_at,
    // 9 deleted_at, 10 payload_json, 11 pinned_at, 12 pinned,
    // 13 worktree_path, 14 cwd.
    let sql = format!(
        "SELECT \
            {id}, {project}, {title}, {default_provider}, {provider}, \
            {provider_instance}, {created}, {updated}, {archived_at}, {deleted_at}, \
            {payload}, {pinned_at}, {pinned}, {worktree}, {cwd} \
         FROM {table} AS t ORDER BY 1 ASC LIMIT {limit}",
        id = col_expr(&columns, Some(id_col), "thread_id"),
        project = col_expr(&columns, Some(project_col), "project_id"),
        title = col_expr(&columns, title_col, "title"),
        default_provider = col_expr(&columns, Some("default_provider"), "default_provider"),
        provider = col_expr(&columns, Some("provider"), "provider"),
        provider_instance = col_expr(
            &columns,
            Some("provider_instance_id"),
            "provider_instance_id"
        ),
        created = col_expr(&columns, Some("created_at"), "created_at"),
        updated = col_expr(&columns, Some("updated_at"), "updated_at"),
        archived_at = col_expr(&columns, Some("archived_at"), "archived_at"),
        deleted_at = col_expr(&columns, Some("deleted_at"), "deleted_at"),
        payload = col_expr(&columns, Some("payload_json"), "payload_json"),
        pinned_at = col_expr(&columns, Some("pinned_at"), "pinned_at"),
        pinned = col_expr(&columns, Some("pinned"), "pinned"),
        worktree = col_expr(&columns, Some("worktree_path"), "worktree_path"),
        cwd = col_expr(&columns, Some("cwd"), "cwd"),
        table = quote_ident(V2_THREADS_TABLE),
        limit = MAX_THREADS + 1,
    );
    let rows = fetch_rows(tx, &sql, MAX_THREADS, V2_THREADS_TABLE)?;
    let raw_rows = !rows.is_empty();

    let mut drafts = Vec::new();
    let mut seen_ids = HashSet::new();
    for row in &rows {
        // Column-level deletion needs no payload parse.
        if marker_present(&row[9]) {
            continue;
        }
        let id_from_column = nonblank(text_at(row, 0, "thread_id")?);
        let row_label = match &id_from_column {
            Some(id) => format!("thread {id}"),
            None => "thread row".to_string(),
        };
        let payload_text = text_at(row, 10, &row_label)?;
        let payload: JsonMap<String, JsonValue> = match payload_text {
            Some(text) if !text.trim().is_empty() => parse_json_object(
                &text,
                &format!("payload_json of {row_label}"),
                MAX_PAYLOAD_BYTES,
            )?,
            _ => JsonMap::new(),
        };
        if json_marker(&payload, &["deletedAt", "deleted_at"]) {
            continue;
        }

        let id = required_id(
            id_from_column
                .or_else(|| json_string_field(&payload, &["id", "threadId", "thread_id"])),
            "thread_id",
        )?;
        let label = format!("thread {id}");
        let project_id = required_id(
            nonblank(text_at(row, 1, &label)?)
                .or_else(|| json_string_field(&payload, &["projectId", "project_id"])),
            &format!("project_id of {label}"),
        )?;
        if deleted_projects.contains(&project_id) {
            continue;
        }
        if !seen_ids.insert(id.clone()) {
            bail!("duplicate thread id {id:?} in {V2_THREADS_TABLE}");
        }

        let title = thread_title(
            match text_at(row, 2, &label)? {
                Some(title) if !title.trim().is_empty() => Some(title),
                _ => json_string_field(&payload, &["title", "name"]),
            },
            &id,
        )?;

        let (selection_provider, mut model) = match payload
            .get("modelSelection")
            .or_else(|| payload.get("model_selection"))
        {
            Some(JsonValue::Null) | None => (None, None),
            Some(selection) => {
                model_selection_fields(selection, &format!("modelSelection of {label}"))?
            }
        };
        if model.is_none() {
            model = nonblank(json_string_field(&payload, &["model"]));
        }
        model = match model {
            Some(model) => {
                check_bounded(&model, &format!("model of {label}"), MAX_MODEL_BYTES)?;
                Some(model)
            }
            None => None,
        };

        let payload_provider = nonblank(json_string_field(
            &payload,
            &["providerInstanceId", "provider_instance_id"],
        ));
        let column_instance = optional_trimmed(
            text_at(row, 5, &label)?,
            &format!("provider of {label}"),
            MAX_PROVIDER_BYTES,
        )?;
        let column_default_provider = optional_trimmed(
            text_at(row, 3, &label)?,
            &format!("provider of {label}"),
            MAX_PROVIDER_BYTES,
        )?;
        let column_provider = optional_trimmed(
            text_at(row, 4, &label)?,
            &format!("provider of {label}"),
            MAX_PROVIDER_BYTES,
        )?;
        let payload_plain_provider = nonblank(json_string_field(&payload, &["provider"]));
        let provider = payload_provider
            .or(column_instance)
            .or(column_default_provider)
            .or(selection_provider)
            .or(column_provider)
            .or(payload_plain_provider)
            .or_else(|| model.as_deref().map(provider_for_model))
            .unwrap_or_else(|| "codex".to_string());

        let cwd = nonblank(json_string_field(
            &payload,
            &["worktreePath", "worktree_path"],
        ))
        .map(|path| path.trim().to_string())
        .filter(|path| !path.is_empty())
        .or(optional_trimmed(
            text_at(row, 13, &label)?,
            &format!("cwd of {label}"),
            MAX_PATH_BYTES,
        )?)
        .or(optional_trimmed(
            text_at(row, 14, &label)?,
            &format!("cwd of {label}"),
            MAX_PATH_BYTES,
        )?);
        if let Some(cwd) = &cwd {
            check_bounded(cwd, &format!("cwd of {label}"), MAX_PATH_BYTES)?;
        }

        let archived =
            marker_present(&row[8]) || json_marker(&payload, &["archivedAt", "archived_at"]);
        let pinned = marker_present(&row[11])
            || truthy_value(&row[12])
            || json_marker(&payload, &["pinnedAt", "pinned_at"])
            || json_truthy(&payload, &["pinned"]);

        let created = match timestamp_at(row, 6, &format!("created_at of {label}"))? {
            Some(created) => Some(created),
            None => json_timestamp(
                &payload,
                &["createdAt", "created_at"],
                &format!("created_at of {label}"),
            )?,
        };
        let updated = match timestamp_at(row, 7, &format!("updated_at of {label}"))? {
            Some(updated) => Some(updated),
            None => json_timestamp(
                &payload,
                &["updatedAt", "updated_at"],
                &format!("updated_at of {label}"),
            )?,
        };

        drafts.push(finish_thread(
            LegacyThread {
                id,
                project_id,
                title,
                provider,
                model,
                cwd,
                archived,
                pinned,
                updated_at: 0,
                messages: Vec::new(),
            },
            created,
            updated,
        )?);
    }
    Ok((drafts, raw_rows))
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

struct PendingMessage {
    role: String,
    text: String,
    created_at: i64,
    sort_id: String,
}

struct MessageBounds {
    total: usize,
    total_text_bytes: u64,
}

impl MessageBounds {
    fn new() -> Self {
        Self {
            total: 0,
            total_text_bytes: 0,
        }
    }

    fn account(&mut self, text: &str, label: &str) -> Result<()> {
        self.total += 1;
        if self.total > MAX_MESSAGES_TOTAL {
            bail!("{label} exceeds the hard limit of {MAX_MESSAGES_TOTAL} messages");
        }
        self.total_text_bytes = self.total_text_bytes.saturating_add(text.len() as u64);
        if self.total_text_bytes > MAX_TOTAL_MESSAGE_TEXT_BYTES {
            bail!(
                "{label} exceeds the hard limit of {MAX_TOTAL_MESSAGE_TEXT_BYTES} \
                 total message bytes"
            );
        }
        Ok(())
    }
}

fn assign_messages(drafts: &mut [ThreadDraft], mut pending: Vec<Vec<PendingMessage>>) {
    for (index, draft) in drafts.iter_mut().enumerate() {
        let mut messages = std::mem::take(&mut pending[index]);
        messages.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.sort_id.cmp(&b.sort_id))
        });
        draft.thread.messages = messages
            .into_iter()
            .map(|message| LegacyMessage {
                role: message.role,
                text: message.text,
                created_at: message.created_at,
            })
            .collect();
    }
}

fn draft_index_by_id(drafts: &[ThreadDraft]) -> HashMap<String, usize> {
    drafts
        .iter()
        .enumerate()
        .map(|(index, draft)| (draft.thread.id.clone(), index))
        .collect()
}

fn read_v1_messages(tx: &Transaction<'_>, drafts: &mut [ThreadDraft]) -> Result<()> {
    let Some(columns) = table_columns(tx, V1_MESSAGES_TABLE)? else {
        return Ok(());
    };
    let thread_col = first_col(&columns, &["thread_id", "threadId"])
        .ok_or_else(|| anyhow!("{V1_MESSAGES_TABLE} has no thread_id column"))?;
    let role_col = first_col(&columns, &["role"])
        .ok_or_else(|| anyhow!("{V1_MESSAGES_TABLE} has no role column"))?;
    let text_col = first_col(&columns, &["text"])
        .ok_or_else(|| anyhow!("{V1_MESSAGES_TABLE} has no text column"))?;
    let id_col = first_col(&columns, &["message_id", "id"]);
    let has_created = has_col(&columns, "created_at");

    let mut filters = vec![format!(
        "LOWER(TRIM(CAST(t.{} AS TEXT))) IN ('user', 'assistant')",
        quote_ident(role_col)
    )];
    if has_col(&columns, "deleted_at") {
        filters.push(format!("t.{} IS NULL", quote_ident("deleted_at")));
    }
    let mut orderings = vec![format!("t.{}", quote_ident(thread_col))];
    if has_created {
        orderings.push(format!("t.{}", quote_ident("created_at")));
    }
    if let Some(id_col) = id_col {
        orderings.push(format!("t.{}", quote_ident(id_col)));
    }

    // Indexes: 0 message_id, 1 thread_id, 2 role, 3 text, 4 created_at,
    // 5 updated_at, 6 deleted_at.
    let sql = format!(
        "SELECT {id}, {thread}, {role}, {text}, {created}, {updated}, {deleted} \
         FROM {table} AS t WHERE {filters} ORDER BY {order} LIMIT {limit}",
        id = col_expr(&columns, id_col, "message_id"),
        thread = col_expr(&columns, Some(thread_col), "thread_id"),
        role = col_expr(&columns, Some(role_col), "role"),
        text = col_expr(&columns, Some(text_col), "text"),
        created = col_expr(&columns, Some("created_at"), "created_at"),
        updated = col_expr(&columns, Some("updated_at"), "updated_at"),
        deleted = col_expr(&columns, Some("deleted_at"), "deleted_at"),
        table = quote_ident(V1_MESSAGES_TABLE),
        filters = filters.join(" AND "),
        order = orderings.join(", "),
        limit = MAX_MESSAGES_TOTAL + 1,
    );
    let rows = fetch_rows(tx, &sql, MAX_MESSAGES_TOTAL, V1_MESSAGES_TABLE)?;

    let index_by_id = draft_index_by_id(drafts);
    let mut pending: Vec<Vec<PendingMessage>> = (0..drafts.len()).map(|_| Vec::new()).collect();
    let mut bounds = MessageBounds::new();
    for row in &rows {
        if marker_present(&row[6]) {
            continue;
        }
        let thread_id = nonblank(text_at(row, 1, "message thread_id")?)
            .ok_or_else(|| anyhow!("{V1_MESSAGES_TABLE} row has no thread_id"))?;
        let Some(&index) = index_by_id.get(&thread_id) else {
            continue; // Message of a deleted/non-imported thread.
        };
        let label = format!("message in thread {thread_id}");
        let role_raw =
            nonblank(text_at(row, 2, &label)?).ok_or_else(|| anyhow!("{label} has no role"))?;
        let role = role_raw.trim().to_ascii_lowercase();
        if role != "user" && role != "assistant" {
            continue;
        }
        let text = text_at(row, 3, &label)?.ok_or_else(|| anyhow!("{label} has no text"))?;
        check_bounded(&text, &format!("text of {label}"), MAX_MESSAGE_TEXT_BYTES)?;
        if pending[index].len() >= MAX_MESSAGES_PER_THREAD {
            bail!(
                "{label} exceeds the hard limit of {MAX_MESSAGES_PER_THREAD} messages per thread"
            );
        }
        bounds.account(&text, &label)?;
        let created = timestamp_at(row, 4, &format!("created_at of {label}"))?;
        let updated = timestamp_at(row, 5, &format!("updated_at of {label}"))?;
        let created_at = created
            .or(updated)
            .ok_or_else(|| anyhow!("{label} has no usable created_at/updated_at timestamp"))?;
        let sort_id = text_at(row, 0, &label)?.unwrap_or_default();
        pending[index].push(PendingMessage {
            role,
            text,
            created_at,
            sort_id,
        });
    }
    assign_messages(drafts, pending);
    Ok(())
}

fn read_v2_messages(tx: &Transaction<'_>, drafts: &mut [ThreadDraft]) -> Result<()> {
    let Some(columns) = table_columns(tx, V2_MESSAGES_TABLE)? else {
        return Ok(());
    };
    let thread_col = first_col(&columns, &["thread_id", "threadId"])
        .ok_or_else(|| anyhow!("{V2_MESSAGES_TABLE} has no thread_id column"))?;
    let role_col = first_col(&columns, &["role"]);
    let id_col = first_col(&columns, &["message_id", "id"]);
    let has_created = has_col(&columns, "created_at");

    let mut filters: Vec<String> = Vec::new();
    if let Some(role_col) = role_col {
        filters.push(format!(
            "LOWER(TRIM(CAST(t.{} AS TEXT))) IN ('user', 'assistant')",
            quote_ident(role_col)
        ));
    }
    if has_col(&columns, "deleted_at") {
        filters.push(format!("t.{} IS NULL", quote_ident("deleted_at")));
    }
    let filter_sql = if filters.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", filters.join(" AND "))
    };
    let mut orderings = vec![format!("t.{}", quote_ident(thread_col))];
    if has_created {
        orderings.push(format!("t.{}", quote_ident("created_at")));
    }
    if let Some(id_col) = id_col {
        orderings.push(format!("t.{}", quote_ident(id_col)));
    }

    // Indexes: 0 message_id, 1 thread_id, 2 role, 3 created_at, 4 updated_at,
    // 5 payload_json, 6 deleted_at.
    let sql = format!(
        "SELECT {id}, {thread}, {role}, {created}, {updated}, {payload}, {deleted} \
         FROM {table} AS t {filters}ORDER BY {order} LIMIT {limit}",
        id = col_expr(&columns, id_col, "message_id"),
        thread = col_expr(&columns, Some(thread_col), "thread_id"),
        role = col_expr(&columns, role_col, "role"),
        created = col_expr(&columns, Some("created_at"), "created_at"),
        updated = col_expr(&columns, Some("updated_at"), "updated_at"),
        payload = col_expr(&columns, Some("payload_json"), "payload_json"),
        deleted = col_expr(&columns, Some("deleted_at"), "deleted_at"),
        table = quote_ident(V2_MESSAGES_TABLE),
        filters = filter_sql,
        order = orderings.join(", "),
        limit = MAX_MESSAGES_TOTAL + 1,
    );
    let rows = fetch_rows(tx, &sql, MAX_MESSAGES_TOTAL, V2_MESSAGES_TABLE)?;

    let index_by_id = draft_index_by_id(drafts);
    let mut pending: Vec<Vec<PendingMessage>> = (0..drafts.len()).map(|_| Vec::new()).collect();
    let mut bounds = MessageBounds::new();
    for row in &rows {
        if marker_present(&row[6]) {
            continue;
        }
        let thread_id = nonblank(text_at(row, 1, "message thread_id")?)
            .ok_or_else(|| anyhow!("{V2_MESSAGES_TABLE} row has no thread_id"))?;
        let Some(&index) = index_by_id.get(&thread_id) else {
            continue; // Message of a deleted/non-imported thread.
        };
        let label = format!("message in thread {thread_id}");

        let column_role = nonblank(text_at(row, 2, &label)?);
        // The payload is only parsed for messages of imported threads, so a
        // corrupt payload on an excluded thread cannot fail the import.
        let payload: JsonMap<String, JsonValue> = match text_at(row, 5, &label)? {
            Some(text) if !text.trim().is_empty() => parse_json_object(
                &text,
                &format!("payload_json of {label}"),
                MAX_PAYLOAD_BYTES,
            )?,
            _ => JsonMap::new(),
        };

        let role = match column_role {
            Some(role) => role.trim().to_ascii_lowercase(),
            None => nonblank(json_string_field(&payload, &["role"]))
                .map(|role| role.trim().to_ascii_lowercase())
                .ok_or_else(|| anyhow!("{label} has no role"))?,
        };
        if role != "user" && role != "assistant" {
            continue;
        }

        let text = json_text_field(&payload, &["text"])
            .or_else(|| json_text_field(&payload, &["content"]))
            .ok_or_else(|| anyhow!("{label} payload_json has no text"))?;
        check_bounded(&text, &format!("text of {label}"), MAX_MESSAGE_TEXT_BYTES)?;
        if pending[index].len() >= MAX_MESSAGES_PER_THREAD {
            bail!(
                "{label} exceeds the hard limit of {MAX_MESSAGES_PER_THREAD} messages per thread"
            );
        }
        bounds.account(&text, &label)?;

        let created = match timestamp_at(row, 3, &format!("created_at of {label}"))? {
            Some(created) => Some(created),
            None => json_timestamp(
                &payload,
                &["createdAt", "created_at"],
                &format!("created_at of {label}"),
            )?,
        };
        let updated = match timestamp_at(row, 4, &format!("updated_at of {label}"))? {
            Some(updated) => Some(updated),
            None => json_timestamp(
                &payload,
                &["updatedAt", "updated_at"],
                &format!("updated_at of {label}"),
            )?,
        };
        let created_at = created
            .or(updated)
            .ok_or_else(|| anyhow!("{label} has no usable created_at/updated_at timestamp"))?;
        let sort_id = text_at(row, 0, &label)?
            .or_else(|| json_string_field(&payload, &["id", "messageId", "message_id"]))
            .unwrap_or_default();
        pending[index].push(PendingMessage {
            role,
            text,
            created_at,
            sort_id,
        });
    }
    assign_messages(drafts, pending);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::path::PathBuf;

    fn create_db(name: &str, sql: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        let conn = Connection::open(&path).expect("create fixture db");
        conn.execute_batch(sql).expect("seed fixture db");
        drop(conn);
        (dir, path)
    }

    fn find_thread<'a>(db: &'a LegacyDb, id: &str) -> &'a LegacyThread {
        db.threads
            .iter()
            .find(|thread| thread.id == id)
            .unwrap_or_else(|| panic!("thread {id} not imported"))
    }

    #[test]
    fn reads_v1_layout_and_skips_deleted_and_non_chat_rows() {
        let (_dir, path) = create_db(
            "v1.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT NOT NULL,
              workspace_root TEXT NOT NULL, scripts_json TEXT NOT NULL DEFAULT '[]',
              created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT
            );
            INSERT INTO projection_projects VALUES
              ('p1', 'Project One', '/work/one', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL),
              ('p2', 'Gone', '/work/gone', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', '2026-02-01T00:00:00.000Z');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
              model_selection_json TEXT, runtime_mode TEXT NOT NULL DEFAULT 'full-access',
              interaction_mode TEXT NOT NULL DEFAULT 'default', branch TEXT,
              worktree_path TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
              archived_at TEXT, pinned_at TEXT, deleted_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'First', '{"instanceId":"codex","model":"gpt-5.4"}', 'full-access', 'default', NULL, '/work/one-wt',
               '2026-01-01T00:00:00.000Z', '2026-01-03T00:00:00.000Z', NULL, '2026-01-02T00:00:00.000Z', NULL),
              ('t2', 'p1', 'Second', '{"provider":"claudeAgent","model":"claude-sonnet"}', 'full-access', 'default', NULL, NULL,
               '2026-01-02T00:00:00.000Z', '2026-01-04T00:00:00.000Z', '2026-01-05T00:00:00.000Z', NULL, NULL),
              ('t-deleted', 'p1', 'Deleted', '{"provider":"codex","model":"gpt-5.4"}', 'full-access', 'default', NULL, NULL,
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, NULL, '2026-01-06T00:00:00.000Z'),
              ('t-in-deleted-project', 'p2', 'Hidden', '{"provider":"codex","model":"gpt-5.4"}', 'full-access', 'default', NULL, NULL,
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, NULL, NULL);
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, turn_id TEXT,
              role TEXT NOT NULL, text TEXT NOT NULL, is_streaming INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL, updated_at TEXT NOT NULL
            );
            INSERT INTO projection_thread_messages VALUES
              ('m2', 't1', NULL, 'assistant', 'answer', 0, '2026-01-01T00:01:00.000Z', '2026-01-01T00:01:00.000Z'),
              ('m1', 't1', NULL, 'user', 'question', 0, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z'),
              ('m3', 't1', NULL, 'system', 'system prompt', 0, '2026-01-01T00:02:00.000Z', '2026-01-01T00:02:00.000Z'),
              ('m4', 't1', NULL, 'tool', 'tool output', 0, '2026-01-01T00:03:00.000Z', '2026-01-01T00:03:00.000Z'),
              ('m5', 't-deleted', NULL, 'user', 'gone', 0, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            "#,
        );

        let db = read(&path).expect("read v1 db");
        assert_eq!(db.projects.len(), 1);
        assert_eq!(db.projects[0].id, "p1");
        assert_eq!(db.projects[0].title, "Project One");
        assert_eq!(db.projects[0].path, "/work/one");

        assert_eq!(db.threads.len(), 2);
        let first = find_thread(&db, "t1");
        assert_eq!(first.project_id, "p1");
        assert_eq!(first.provider, "codex");
        assert_eq!(first.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(first.cwd.as_deref(), Some("/work/one-wt"));
        assert!(!first.archived);
        assert!(first.pinned);
        // 2026-01-03T00:00:00Z
        assert_eq!(first.updated_at, 1_767_398_400);
        assert_eq!(first.messages.len(), 2);
        assert_eq!(first.messages[0].role, "user");
        assert_eq!(first.messages[0].text, "question");
        assert_eq!(first.messages[0].created_at, 1_767_225_600);
        assert_eq!(first.messages[1].role, "assistant");
        assert_eq!(first.messages[1].text, "answer");
        assert_eq!(first.messages[1].created_at, 1_767_225_660);

        let second = find_thread(&db, "t2");
        assert_eq!(second.provider, "claudeAgent");
        assert_eq!(second.model.as_deref(), Some("claude-sonnet"));
        assert_eq!(second.cwd, None);
        assert!(second.archived);
        assert!(!second.pinned);
    }

    #[test]
    fn reads_early_v1_schema_with_optional_columns() {
        let (_dir, path) = create_db(
            "v1-early.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'Early', '/work/early');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, model TEXT,
              pinned INTEGER, archived INTEGER, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'Claude thread', 'claude-sonnet-4-5', 1, 0,
               '2026-01-01T00:00:00.000Z', '2026-01-01T01:00:00.000Z'),
              ('t2', 'p1', 'Codex thread', 'gpt-5', 0, 1,
               '2026-01-02T00:00:00.000Z', '2026-01-02T01:00:00.000Z');
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
            );
            INSERT INTO projection_thread_messages VALUES
              ('m1', 't1', 'user', 'hi', '2026-01-01T00:00:00.000Z');
            "#,
        );

        let db = read(&path).expect("read early v1 db");
        let first = find_thread(&db, "t1");
        // Upstream migration 016's heuristic for bare model names.
        assert_eq!(first.provider, "claudeAgent");
        assert_eq!(first.model.as_deref(), Some("claude-sonnet-4-5"));
        assert!(first.pinned);
        assert!(!first.archived);
        assert_eq!(first.cwd, None);
        assert_eq!(first.messages.len(), 1);

        let second = find_thread(&db, "t2");
        assert_eq!(second.provider, "codex");
        assert!(second.archived);
        assert!(!second.pinned);
    }

    #[test]
    fn reads_v2_layout_from_columns_and_payload() {
        let (_dir, path) = create_db(
            "v2.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT NOT NULL,
              workspace_root TEXT NOT NULL, scripts_json TEXT NOT NULL DEFAULT '[]',
              created_at TEXT NOT NULL, updated_at TEXT NOT NULL, deleted_at TEXT
            );
            INSERT INTO projection_projects VALUES
              ('p1', 'Project One', '/work/one', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL),
              ('p2', 'Gone', '/work/gone', '[]', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', '2026-02-01T00:00:00.000Z');
            CREATE TABLE orchestration_v2_projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, title TEXT NOT NULL,
              default_provider TEXT NOT NULL, runtime_mode TEXT NOT NULL DEFAULT 'full-access',
              interaction_mode TEXT NOT NULL DEFAULT 'default', active_provider_thread_id TEXT,
              created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
              archived_at TEXT, deleted_at TEXT, payload_json TEXT NOT NULL
            );
            INSERT INTO orchestration_v2_projection_threads VALUES
              ('t1', 'p1', 'V2 thread', 'codex', 'full-access', 'default', NULL,
               '2026-02-01T00:00:00.000Z', '2026-02-02T00:00:00.000Z', NULL, NULL,
               '{"id":"t1","projectId":"p1","title":"V2 thread","providerInstanceId":"claude",'
               || '"modelSelection":{"instanceId":"claude","model":"sonnet-x"},'
               || '"worktreePath":"/wt2","pinnedAt":"2026-02-01T12:00:00.000Z",'
               || '"archivedAt":null,"deletedAt":null,'
               || '"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}'),
              ('t2', 'p1', 'Minimal payload', 'opencode', 'full-access', 'default', NULL,
               '2026-02-03T00:00:00.000Z', '2026-02-03T01:00:00.000Z', '2026-02-04T00:00:00.000Z', NULL, '{}'),
              ('t-col-deleted', 'p1', 'Old', 'codex', 'full-access', 'default', NULL,
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, '2026-02-01T00:00:00.000Z', '{}'),
              ('t-payload-deleted', 'p1', 'Old2', 'codex', 'full-access', 'default', NULL,
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z', NULL, NULL,
               '{"deletedAt":"2026-02-01T00:00:00.000Z"}');
            CREATE TABLE orchestration_v2_projection_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, run_id TEXT, node_id TEXT,
              role TEXT NOT NULL, streaming INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL
            );
            INSERT INTO orchestration_v2_projection_messages VALUES
              ('mm2', 't1', NULL, NULL, 'assistant', 0, '2026-02-01T00:01:00.000Z', '2026-02-01T00:01:00.000Z',
               '{"role":"assistant","text":"v2 answer","createdAt":"2026-02-01T00:01:00.000Z"}'),
              ('mm1', 't1', NULL, NULL, 'user', 0, '2026-02-01T00:00:00.000Z', '2026-02-01T00:00:00.000Z',
               '{"role":"user","text":"v2 question"}'),
              ('mm3', 't1', NULL, NULL, 'system', 0, '2026-02-01T00:02:00.000Z', '2026-02-01T00:02:00.000Z',
               '{"role":"system","text":"system prompt"}'),
              ('mm4', 't2', NULL, NULL, 'user', 0, '2026-02-03T00:00:00.000Z', '2026-02-03T00:00:00.000Z',
               '{"text":"minimal payload works"}');
            "#,
        );

        let db = read(&path).expect("read v2 db");
        assert_eq!(db.projects.len(), 1);
        assert_eq!(db.threads.len(), 2);

        let first = find_thread(&db, "t1");
        // Payload providerInstanceId/modelSelection win over the columns.
        assert_eq!(first.provider, "claude");
        assert_eq!(first.model.as_deref(), Some("sonnet-x"));
        assert_eq!(first.cwd.as_deref(), Some("/wt2"));
        assert!(first.pinned);
        assert!(!first.archived);
        // updated_at comes from the column (2026-02-02), not the payload.
        assert_eq!(first.updated_at, 1_769_990_400);
        assert_eq!(first.messages.len(), 2);
        assert_eq!(first.messages[0].text, "v2 question");
        assert_eq!(first.messages[1].text, "v2 answer");

        let second = find_thread(&db, "t2");
        assert_eq!(second.provider, "opencode");
        assert_eq!(second.model, None);
        assert_eq!(second.cwd, None);
        assert!(second.archived);
        assert!(!second.pinned);
        assert_eq!(second.messages.len(), 1);
        assert_eq!(second.messages[0].text, "minimal payload works");
    }

    #[test]
    fn v2_layout_wins_over_v1_but_empty_v2_falls_back() {
        let (_dir, path) = create_db(
            "both.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('v1-only', 'p1', 'V1 only', '{"provider":"codex","model":"gpt-5"}',
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
            );
            INSERT INTO projection_thread_messages VALUES
              ('m1', 'v1-only', 'user', 'from v1', '2026-01-01T00:00:00.000Z');
            CREATE TABLE orchestration_v2_projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              default_provider TEXT, created_at TEXT, updated_at TEXT,
              archived_at TEXT, deleted_at TEXT, payload_json TEXT
            );
            INSERT INTO orchestration_v2_projection_threads VALUES
              ('v2-thread', 'p1', 'V2', 'codex', '2026-02-01T00:00:00.000Z',
               '2026-02-01T00:00:00.000Z', NULL, NULL, '{}');
            "#,
        );
        let db = read(&path).expect("read combined db");
        assert_eq!(db.threads.len(), 1);
        assert_eq!(db.threads[0].id, "v2-thread");

        let (_dir2, path2) = create_db(
            "v2-empty.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('v1-only', 'p1', 'V1 only', '{"provider":"codex","model":"gpt-5"}',
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
            );
            INSERT INTO projection_thread_messages VALUES
              ('m1', 'v1-only', 'user', 'from v1', '2026-01-01T00:00:00.000Z');
            CREATE TABLE orchestration_v2_projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              default_provider TEXT, created_at TEXT, updated_at TEXT,
              archived_at TEXT, deleted_at TEXT, payload_json TEXT
            );
            "#,
        );
        let db = read(&path2).expect("read v2-empty db");
        assert_eq!(db.threads.len(), 1);
        assert_eq!(db.threads[0].id, "v1-only");
        assert_eq!(db.threads[0].messages[0].text, "from v1");
    }

    #[test]
    fn numeric_and_space_separated_timestamps_become_epoch_seconds() {
        let (_dir, path) = create_db(
            "numeric.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at, updated_at
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'T', '{"provider":"codex","model":"gpt-5"}',
               1767225600, '2026-01-02 03:04:05');
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT,
              created_at, updated_at
            );
            INSERT INTO projection_thread_messages VALUES
              ('m1', 't1', 'user', 'hi', 1767225600123, 1767225600123);
            "#,
        );

        let db = read(&path).expect("read numeric-timestamp db");
        let thread = find_thread(&db, "t1");
        // 2026-01-02 03:04:05 UTC
        assert_eq!(thread.updated_at, 1_767_323_045);
        // Millisecond epoch truncates to seconds.
        assert_eq!(thread.messages[0].created_at, 1_767_225_600);
    }

    #[test]
    fn explicit_file_is_required_and_left_untouched() {
        let (_dir, path) = create_db(
            "ro.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'T', '{"provider":"codex","model":"gpt-5"}',
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            "#,
        );
        let before = fs::read(&path).expect("read fixture bytes");
        let db = read(&path).expect("read db");
        assert_eq!(db.threads.len(), 1);
        let after = fs::read(&path).expect("re-read fixture bytes");
        assert_eq!(before, after);

        let missing =
            read(&_dir.path().join("missing.sqlite")).expect_err("missing file must be an error");
        assert!(format!("{missing:#}").contains("missing.sqlite"));

        let directory = read(_dir.path()).expect_err("directory must be an error");
        assert!(format!("{directory:#}").contains("not a regular file"));
    }

    #[test]
    fn garbage_and_table_less_files_are_clear_errors() {
        let (_dir, garbage) = create_db("not-a-db.sqlite", "");
        fs::write(&garbage, b"this is not sqlite").expect("write garbage");
        let err = read(&garbage).expect_err("garbage file must fail");
        assert!(format!("{err:#}").contains("not a database"), "{err:#}");

        let (_dir2, empty) = create_db(
            "empty.sqlite",
            "CREATE TABLE unrelated (id TEXT); INSERT INTO unrelated VALUES ('x');",
        );
        let err = read(&empty).expect_err("table-less db must fail");
        assert!(format!("{err:#}").contains("no supported"), "{err:#}");
    }

    #[test]
    fn malformed_timestamps_and_model_selection_are_errors() {
        let (_dir, path) = create_db(
            "bad-ts.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'T', '{"provider":"codex","model":"gpt-5"}',
               '2026-01-01T00:00:00.000Z', 'not-a-date');
            "#,
        );
        let err = read(&path).expect_err("malformed timestamp must fail");
        let message = format!("{err:#}");
        assert!(message.contains("t1"), "{message}");
        assert!(message.contains("updated_at"), "{message}");

        let (_dir2, path2) = create_db(
            "bad-json.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'T', '{not json',
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            "#,
        );
        let err = read(&path2).expect_err("malformed model_selection_json must fail");
        let message = format!("{err:#}");
        assert!(message.contains("model_selection_json"), "{message}");
        assert!(message.contains("t1"), "{message}");
    }

    #[test]
    fn oversized_message_text_hits_the_hard_bound() {
        let (_dir, path) = create_db(
            "oversize.sqlite",
            r#"
            CREATE TABLE projection_projects (
              project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT
            );
            INSERT INTO projection_projects VALUES ('p1', 'P', '/work');
            CREATE TABLE projection_threads (
              thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
              model_selection_json TEXT, created_at TEXT, updated_at TEXT
            );
            INSERT INTO projection_threads VALUES
              ('t1', 'p1', 'T', '{"provider":"codex","model":"gpt-5"}',
               '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            CREATE TABLE projection_thread_messages (
              message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, text TEXT, created_at TEXT
            );
            "#,
        );
        let conn = Connection::open(&path).expect("open fixture");
        let oversized = "a".repeat(MAX_MESSAGE_TEXT_BYTES + 1);
        conn.execute(
            "INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', ?1, '2026-01-01T00:00:00.000Z')",
            rusqlite::params![oversized],
        )
        .expect("insert oversized message");
        drop(conn);

        let err = read(&path).expect_err("oversized message must fail");
        assert!(
            format!("{err:#}").contains("exceeds the hard limit"),
            "{err:#}"
        );
    }
}
