//! A small JavaScript/TypeScript interpreter for workflow definition files.
//!
//! Upstream runs workflow files on Node with Effect's durable workflow
//! engine: the body is a generator (`Effect.fn(function* () { ... })`) that
//! `yield*`s journaled primitives (`step`, `agent`, `ask`, ...). This module
//! executes the same files directly in Rust. It parses the erasable-TypeScript
//! subset workflow files use (type annotations, `as` casts, generics on
//! calls, interfaces — all stripped), evaluates bodies with a tree-walking
//! interpreter, and drives generators by executing every yielded Effect.
//!
//! Effects are values: `Effect.succeed`, combinators, and the `T3` primitives
//! build lazy [`Effect`] values; executing one goes through [`exec_effect`],
//! which journals through the [`WfHost`] the engine supplies (steps, waits,
//! agent turns, mail, pools, the shared store, forge calls). Replay after a
//! restart re-runs the body and every journaled primitive returns its stored
//! value without re-executing, exactly like upstream's journal.
//!
//! Deliberate subset limits (each surfaces as a clear load/run error rather
//! than silently misbehaving): no classes, no `fetch`, regex literals parse
//! but matching is unsupported, `Effect.all` runs sequentially, and async
//! functions are treated as plain functions (`await` executes its operand).

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use serde_json::{Value as Json, json};
use tokio_util::sync::CancellationToken;

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) enum Value {
    Undefined,
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Array(Arc<Mutex<Vec<Value>>>),
    Object(Arc<Mutex<Vec<(String, Value)>>>),
    Closure(Arc<Closure>),
    /// `Effect.fn(...)` result: calling it produces an Effect.
    EffectFn(Arc<Closure>),
    Builtin(String),
    HostClosure {
        op: String,
        captured: Vec<Value>,
    },
    Transformer {
        kind: String,
        f: Box<Value>,
    },
    Effect(Arc<Effect>),
    Generator(Arc<GenObj>),
    Schema(Arc<SchemaDef>),
    Regex(String, String),
    Date(i64),
    Map(Arc<Mutex<Vec<(Value, Value)>>>),
    Set(Arc<Mutex<Vec<Value>>>),
    Error {
        message: String,
        name: String,
    },
    WfDef(Arc<WfDef>),
}

pub(crate) struct Closure {
    pub(crate) params: Vec<Param>,
    pub(crate) body: Body,
    pub(crate) env: Arc<Env>,
    pub(crate) is_generator: bool,
    pub(crate) name: Option<String>,
}

#[derive(Clone)]
pub(crate) enum Body {
    Block(Vec<Stmt>),
    Expr(Box<Expr>),
}

#[derive(Clone)]
pub(crate) struct Param {
    pub(crate) pattern: Pattern,
    pub(crate) default: Option<Expr>,
}

pub(crate) struct GenObj {
    pub(crate) closure: Arc<Closure>,
    pub(crate) args: Vec<Value>,
}

pub(crate) struct WfDef {
    pub(crate) name: String,
    pub(crate) version: i64,
    pub(crate) payload: Arc<SchemaDef>,
    pub(crate) returns: Option<Arc<SchemaDef>>,
    pub(crate) resume_after_ms: Vec<i64>,
    pub(crate) triggers: Vec<Value>,
    pub(crate) asks: Vec<(String, String)>,
    pub(crate) concurrency: Option<i64>,
    pub(crate) on_end: Option<Value>,
    pub(crate) body: Value,
}

#[derive(Clone)]
pub(crate) enum SchemaDef {
    Str,
    Number,
    Bool,
    Void,
    NullLit,
    Json,
    Any,
    Struct(Vec<(String, SchemaDef, bool)>),
    Array(Box<SchemaDef>),
    Record(Box<SchemaDef>, Box<SchemaDef>),
    Union(Vec<SchemaDef>),
    NullOr(Box<SchemaDef>),
    UndefinedOr(Box<SchemaDef>),
    Optional(Box<SchemaDef>),
    Literals(Vec<Value>),
    Tuple(Vec<SchemaDef>),
}

pub(crate) enum Effect {
    Succeed(Value),
    Fail(Value),
    Die(String),
    Stop {
        reason: String,
        skipped: bool,
    },
    Never,
    Gen {
        closure: Arc<Closure>,
        args: Vec<Value>,
    },
    FlatMap(Box<Value>, Box<Value>),
    Map(Box<Value>, Box<Value>),
    Tap(Box<Value>, Box<Value>),
    CatchAll(Box<Value>, Box<Value>),
    CatchTag {
        eff: Box<Value>,
        tag: String,
        f: Box<Value>,
    },
    CatchCause(Box<Value>, Box<Value>),
    OrDie(Box<Value>),
    Ignore(Box<Value>),
    As(Box<Value>, Box<Value>),
    All(Vec<Value>),
    Retry {
        eff: Box<Value>,
        times: i64,
        schedule: Option<Value>,
    },
    Timeout {
        eff: Box<Value>,
        ms: f64,
        option: bool,
    },
    Delay(Box<Value>, f64),
    SleepMs(f64),
    Sync(Box<Value>),
    Suspend(Box<Value>),
    Host {
        op: String,
        args: Vec<Value>,
    },
    Prim(Arc<PrimCall>),
}

pub(crate) struct PrimCall {
    pub(crate) kind: String,
    pub(crate) fields: Vec<Value>,
}

impl Value {
    pub(crate) fn obj(props: Vec<(String, Value)>) -> Value {
        Value::Object(Arc::new(Mutex::new(props)))
    }

    pub(crate) fn str_obj(&self) -> Option<String> {
        match self {
            Value::Str(s) => Some(s.clone()),
            _ => None,
        }
    }

    pub(crate) fn truthy(&self) -> bool {
        match self {
            Value::Undefined | Value::Null | Value::Bool(false) => false,
            Value::Num(n) => *n != 0.0 && !n.is_nan(),
            Value::Str(s) => !s.is_empty(),
            _ => true,
        }
    }

    pub(crate) fn type_of(&self) -> &'static str {
        match self {
            Value::Undefined => "undefined",
            Value::Null => "object",
            Value::Bool(_) => "boolean",
            Value::Num(_) => "number",
            Value::Str(_) => "string",
            Value::Array(_) | Value::Object(_) | Value::Map(_) | Value::Set(_) | Value::Date(_)
            | Value::Regex(..) | Value::Error { .. } => "object",
            _ => "function",
        }
    }

    /// JS `String(value)` conversion, for the cases code relies on.
    pub(crate) fn js_string(&self) -> String {
        match self {
            Value::Undefined => "undefined".to_string(),
            Value::Null => "null".to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Num(n) => js_num_string(*n),
            Value::Str(s) => s.clone(),
            Value::Array(items) => items
                .lock()
                .map(|items| {
                    items
                        .iter()
                        .map(|v| match v {
                            Value::Null | Value::Undefined => String::new(),
                            other => other.js_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .unwrap_or_default(),
            Value::Object(_) => "[object Object]".to_string(),
            Value::Date(ms) => format_iso_ms(*ms),
            Value::Error { message, .. } => message.clone(),
            Value::Regex(p, f) => format!("/{p}/{f}"),
            Value::Map(_) => "[object Map]".to_string(),
            Value::Set(_) => "[object Set]".to_string(),
            other => format!("[{}]", other.type_of()),
        }
    }

    pub(crate) fn get(&self, key: &str) -> Value {
        match self {
            Value::Object(props) => props
                .lock()
                .ok()
                .and_then(|props| {
                    props
                        .iter()
                        .rev()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                })
                .unwrap_or(Value::Undefined),
            Value::Array(items) => {
                if key == "length" {
                    Value::Num(items.lock().map(|v| v.len() as f64).unwrap_or(0.0))
                } else if let Ok(index) = key.parse::<usize>() {
                    items
                        .lock()
                        .ok()
                        .and_then(|items| items.get(index).cloned())
                        .unwrap_or(Value::Undefined)
                } else {
                    Value::Undefined
                }
            }
            Value::Str(s) => {
                if key == "length" {
                    Value::Num(s.chars().count() as f64)
                } else if let Ok(index) = key.parse::<usize>() {
                    s.chars()
                        .nth(index)
                        .map(|c| Value::Str(c.to_string()))
                        .unwrap_or(Value::Undefined)
                } else {
                    Value::Undefined
                }
            }
            Value::Error { message, name } => match key {
                "message" => Value::Str(message.clone()),
                "name" => Value::Str(name.clone()),
                _ => Value::Undefined,
            },
            Value::WfDef(def) => match key {
                "name" => Value::Str(def.name.clone()),
                "version" => Value::Num(def.version as f64),
                _ => Value::Undefined,
            },
            Value::Effect(_) if key == "pipe" => Value::Builtin("Effect.pipeMethod".to_string()),
            Value::Schema(_) if key == "pipe" => Value::Builtin("Schema.pipeMethod".to_string()),
            Value::Closure(_) | Value::EffectFn(_) => {
                if key == "name" {
                    match self {
                        Value::Closure(c) => {
                            Value::Str(c.name.clone().unwrap_or_default())
                        }
                        Value::EffectFn(c) => Value::Str(c.name.clone().unwrap_or_default()),
                        _ => Value::Undefined,
                    }
                } else {
                    Value::Undefined
                }
            }
            Value::Builtin(name) if key == "try" && matches!(name.as_str(), "T3.step" | "T3.agent") => {
                Value::Builtin(format!("{name}.try"))
            }
            _ => Value::Undefined,
        }
    }

    pub(crate) fn set_prop(&self, key: &str, value: Value) {
        match self {
            Value::Object(props) => {
                if let Ok(mut props) = props.lock() {
                    if let Some(slot) = props.iter_mut().rev().find(|(k, _)| k == key) {
                        slot.1 = value;
                    } else {
                        props.push((key.to_string(), value));
                    }
                }
            }
            Value::Array(items) => {
                if let Ok(mut items) = items.lock() {
                    if key == "length" {
                        if let Value::Num(n) = value {
                            items.resize(n as usize, Value::Undefined);
                        }
                    } else if let Ok(index) = key.parse::<usize>() {
                        if index >= items.len() {
                            items.resize(index + 1, Value::Undefined);
                        }
                        items[index] = value;
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn to_json(&self) -> Result<Json, String> {
        Ok(match self {
            Value::Undefined => Json::Null,
            Value::Null => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Num(n) => serde_json::Number::from_f64(*n)
                .map(Json::Number)
                .unwrap_or(Json::Null),
            Value::Str(s) => Json::String(s.clone()),
            Value::Array(items) => Json::Array(
                items
                    .lock()
                    .map_err(|_| "lock poisoned".to_string())?
                    .iter()
                    .map(|v| v.to_json())
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Value::Object(props) => {
                let props = props.lock().map_err(|_| "lock poisoned".to_string())?;
                let mut map = serde_json::Map::new();
                for (key, value) in props.iter() {
                    if matches!(value, Value::Undefined) {
                        continue;
                    }
                    map.insert(key.clone(), value.to_json()?);
                }
                Json::Object(map)
            }
            Value::Date(ms) => Json::String(format_iso_ms(*ms)),
            Value::Map(entries) => {
                let entries = entries.lock().map_err(|_| "lock poisoned".to_string())?;
                let mut map = serde_json::Map::new();
                for (k, v) in entries.iter() {
                    map.insert(k.js_string(), v.to_json()?);
                }
                Json::Object(map)
            }
            Value::Set(items) => Json::Array(
                items
                    .lock()
                    .map_err(|_| "lock poisoned".to_string())?
                    .iter()
                    .map(|v| v.to_json())
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Value::Error { message, .. } => Json::String(message.clone()),
            other => {
                return Err(format!(
                    "value of type {} is not JSON",
                    other.type_of()
                ));
            }
        })
    }

    pub(crate) fn from_json(value: &Json) -> Value {
        match value {
            Json::Null => Value::Null,
            Json::Bool(b) => Value::Bool(*b),
            Json::Number(n) => Value::Num(n.as_f64().unwrap_or(0.0)),
            Json::String(s) => Value::Str(s.clone()),
            Json::Array(items) => {
                Value::Array(Arc::new(Mutex::new(items.iter().map(Value::from_json).collect())))
            }
            Json::Object(map) => Value::obj(
                map.iter()
                    .map(|(k, v)| (k.clone(), Value::from_json(v)))
                    .collect(),
            ),
        }
    }

    pub(crate) fn as_object_props(&self) -> Option<Vec<(String, Value)>> {
        match self {
            Value::Object(props) => props.lock().ok().map(|p| p.clone()),
            _ => None,
        }
    }

    pub(crate) fn opt_str(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
}

pub(crate) fn js_num_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == n.trunc() && n.abs() < 1e21 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

pub(crate) fn text_of(value: &Value) -> String {
    match value {
        Value::Str(s) => {
            let cut: String = s.chars().take(300).collect();
            cut
        }
        Value::Error { message, .. } => message.chars().take(300).collect(),
        Value::Object(_) => match value.get("message") {
            Value::Str(m) => m.chars().take(300).collect(),
            _ => value.js_string(),
        },
        other => other.js_string(),
    }
}

pub(crate) fn err_obj(message: impl Into<String>, name: &str) -> Value {
    Value::Error {
        message: message.into(),
        name: name.to_string(),
    }
}

/// Strict equality (`===`).
pub(crate) fn strict_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Undefined, Value::Undefined) => true,
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Num(x), Value::Num(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Date(x), Value::Date(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => Arc::ptr_eq(x, y),
        (Value::Object(x), Value::Object(y)) => Arc::ptr_eq(x, y),
        (Value::Closure(x), Value::Closure(y)) => Arc::ptr_eq(x, y),
        (Value::Builtin(x), Value::Builtin(y)) => x == y,
        (Value::Map(x), Value::Map(y)) => Arc::ptr_eq(x, y),
        (Value::Set(x), Value::Set(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Time helpers (ISO-8601 UTC with millisecond precision, lexicographic order)
// ---------------------------------------------------------------------------

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { y + 1 } else { y }, month, day)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub(crate) fn format_iso_ms(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3_600_000,
        (rem % 3_600_000) / 60_000,
        (rem % 60_000) / 1000,
        rem % 1000
    )
}

pub(crate) fn parse_iso_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let num = |start: usize, len: usize| -> Option<i64> {
        text.get(start..start + len)
            .and_then(|s| s.parse::<i64>().ok())
    };
    let year = num(0, 4)?;
    let month = num(5, 2)? as u32;
    let day = num(8, 2)? as u32;
    let hour = num(11, 2)?;
    let min = num(14, 2)?;
    let sec = num(17, 2)?;
    let millis = if bytes.get(19) == Some(&b'.') {
        let frac: String = text[20..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let mut frac = frac;
        while frac.len() < 3 {
            frac.push('0');
        }
        frac[..3].parse::<i64>().ok()?
    } else {
        0
    };
    let days = days_from_civil(year, month, day);
    Some(((days * 86_400 + hour * 3600 + min * 60 + sec) * 1000) + millis)
}

/// Local time components (hour, minute, weekday Sun=0) for an epoch-ms instant.
pub(crate) fn local_parts(ms: i64) -> (u32, u32, i64) {
    #[cfg(unix)]
    {
        let secs = (ms / 1000) as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe {
            libc::localtime_r(&secs, &mut tm);
        }
        return (
            tm.tm_hour.max(0) as u32,
            tm.tm_min.max(0) as u32,
            tm.tm_wday as i64,
        );
    }
    #[allow(unreachable_code)]
    (0, 0, 0)
}

/// The next daily-slot instant at/after `from_ms` (local HH:MM, optional
/// weekday filter Sun=0), by local calendar stepping.
pub(crate) fn next_daily_ms(from_ms: i64, hour: u32, minute: u32, weekdays: &[i64]) -> i64 {
    #[cfg(unix)]
    {
        let mut candidate_day = from_ms.div_euclid(86_400_000) - 1;
        for _ in 0..10 {
            // Local midnight of candidate_day (UTC days) is approximate; refine
            // by asking local parts of a probe instant and stepping in seconds.
            let probe = candidate_day * 86_400_000;
            let (_, _, _) = local_parts(probe);
            let slot = probe + offset_to_time_of_day(probe, hour, minute);
            let (_, _, wd) = local_parts(slot);
            if slot >= from_ms && (weekdays.is_empty() || weekdays.contains(&wd)) {
                return slot;
            }
            candidate_day += 1;
        }
        return from_ms;
    }
    #[allow(unreachable_code)]
    from_ms
}

#[cfg(unix)]
fn offset_to_time_of_day(probe_ms: i64, hour: u32, minute: u32) -> i64 {
    let (h, m, _) = local_parts(probe_ms);
    let cur = h as i64 * 3600 + m as i64 * 60;
    let target = hour as i64 * 3600 + minute as i64 * 60;
    let mut delta = (target - cur) * 1000 - (probe_ms % 60_000);
    if delta < 0 {
        delta += 86_400_000;
    }
    // Probe may sit before local midnight boundary; one correction pass with
    // the refined instant's local parts keeps the slot on the right day.
    let refined = probe_ms + delta;
    let (rh, rm, _) = local_parts(refined + 30_000);
    let rcur = rh as i64 * 3600 + rm as i64 * 60;
    delta += (target - rcur) * 1000;
    delta
}

pub(crate) fn parse_duration_ms(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut total = 0.0f64;
    let mut negative = false;
    if bytes.get(i) == Some(&b'-') {
        negative = true;
        i += 1;
    }
    let mut any = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut digit = false;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            digit = digit || bytes[i].is_ascii_digit();
            i += 1;
        }
        if !digit {
            return None;
        }
        let amount: f64 = text[start..i].parse().ok()?;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let ustart = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if ustart == i {
            return None;
        }
        let unit = text[ustart..i].to_ascii_lowercase();
        let factor = match unit.as_str() {
            "ns" | "nano" | "nanos" | "nanosecond" | "nanoseconds" => 1e-6,
            "us" | "micro" | "micros" | "microsecond" | "microseconds" => 1e-3,
            "ms" | "milli" | "millis" | "millisecond" | "milliseconds" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            "w" | "week" | "weeks" => 604_800_000.0,
            _ => return None,
        };
        total += amount * factor;
        any = true;
    }
    if !any || !total.is_finite() {
        return None;
    }
    Some(if negative { -total } else { total })
}

pub(crate) fn duration_ms_of(value: &Value) -> Option<f64> {
    match value {
        Value::Num(n) => Some(*n),
        Value::Str(s) => parse_duration_ms(s),
        Value::Object(_) => value
            .get("millis")
            .as_num()
            .or_else(|| value.get("_millis").as_num()),
        _ => None,
    }
}

pub(crate) fn format_duration_ms(ms: f64) -> String {
    let units: [(f64, &str); 6] = [
        (604_800_000.0, "week"),
        (86_400_000.0, "day"),
        (3_600_000.0, "hour"),
        (60_000.0, "minute"),
        (1_000.0, "second"),
        (1.0, "millis"),
    ];
    let mut rest = ms.abs().round();
    let mut parts = Vec::new();
    for (factor, name) in units {
        if rest >= factor {
            let count = (rest / factor).floor();
            rest -= count * factor;
            let label = if name == "millis" {
                "millis".to_string()
            } else if count == 1.0 {
                name.to_string()
            } else {
                format!("{name}s")
            };
            parts.push(format!("{} {label}", js_num_string(count)));
        }
    }
    if parts.is_empty() {
        parts.push(format!("{} millis", js_num_string(rest)));
    }
    format!("{}{}", if ms < 0.0 { "-" } else { "" }, parts.join(" "))
}

pub(crate) trait ValueNum {
    fn as_num(&self) -> Option<f64>;
}
impl ValueNum for Value {
    fn as_num(&self) -> Option<f64> {
        match self {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Schema validation
// ---------------------------------------------------------------------------

pub(crate) fn schema_of(value: &Value) -> Option<Arc<SchemaDef>> {
    match value {
        Value::Schema(s) => Some(s.clone()),
        _ => None,
    }
}

pub(crate) fn validate_value(value: &Value, schema: &SchemaDef) -> Result<(), String> {
    match schema {
        SchemaDef::Any | SchemaDef::Json => Ok(()),
        SchemaDef::Str => match value {
            Value::Str(_) => Ok(()),
            _ => Err(format!("expected a string, got {}", value.type_of())),
        },
        SchemaDef::Number => match value {
            Value::Num(n) if n.is_finite() => Ok(()),
            _ => Err("expected a finite number".to_string()),
        },
        SchemaDef::Bool => match value {
            Value::Bool(_) => Ok(()),
            _ => Err(format!("expected a boolean, got {}", value.type_of())),
        },
        SchemaDef::Void => match value {
            Value::Undefined | Value::Null => Ok(()),
            _ => Err("expected void".to_string()),
        },
        SchemaDef::NullLit => match value {
            Value::Null | Value::Undefined => Ok(()),
            _ => Err("expected null".to_string()),
        },
        SchemaDef::Optional(inner) => match value {
            Value::Undefined => Ok(()),
            _ => validate_value(value, inner),
        },
        SchemaDef::UndefinedOr(inner) => match value {
            Value::Undefined => Ok(()),
            _ => validate_value(value, inner),
        },
        SchemaDef::NullOr(inner) => match value {
            Value::Null => Ok(()),
            _ => validate_value(value, inner),
        },
        SchemaDef::Struct(fields) => match value {
            Value::Object(_) => {
                for (name, field_schema, optional) in fields {
                    let field = value.get(name);
                    if matches!(field, Value::Undefined) {
                        if *optional {
                            continue;
                        }
                        return Err(format!("missing field \"{name}\""));
                    }
                    validate_value(&field, field_schema)
                        .map_err(|e| format!("field \"{name}\": {e}"))?;
                }
                Ok(())
            }
            _ => Err(format!("expected an object, got {}", value.type_of())),
        },
        SchemaDef::Array(item) => match value {
            Value::Array(items) => {
                let items = items.lock().map_err(|_| "lock poisoned".to_string())?;
                for (index, entry) in items.iter().enumerate() {
                    validate_value(entry, item)
                        .map_err(|e| format!("[{index}]: {e}"))?;
                }
                Ok(())
            }
            _ => Err(format!("expected an array, got {}", value.type_of())),
        },
        SchemaDef::Record(_, val) => match value {
            Value::Object(props) => {
                let props = props.lock().map_err(|_| "lock poisoned".to_string())?;
                for (key, entry) in props.iter() {
                    validate_value(entry, val).map_err(|e| format!("\"{key}\": {e}"))?;
                }
                Ok(())
            }
            _ => Err(format!("expected an object, got {}", value.type_of())),
        },
        SchemaDef::Union(options) => {
            if options
                .iter()
                .any(|option| validate_value(value, option).is_ok())
            {
                Ok(())
            } else {
                Err("value matches no member of the union".to_string())
            }
        }
        SchemaDef::Literals(literals) => {
            if literals.iter().any(|lit| strict_eq(lit, value)) {
                Ok(())
            } else {
                Err(format!("expected one of the literals, got {}", value.js_string()))
            }
        }
        SchemaDef::Tuple(items) => match value {
            Value::Array(entries) => {
                let entries = entries.lock().map_err(|_| "lock poisoned".to_string())?;
                if entries.len() != items.len() {
                    return Err(format!(
                        "expected a tuple of {}, got {}",
                        items.len(),
                        entries.len()
                    ));
                }
                for (entry, item_schema) in entries.iter().zip(items) {
                    validate_value(entry, item_schema)?;
                }
                Ok(())
            }
            _ => Err(format!("expected an array, got {}", value.type_of())),
        },
    }
}

/// A JSON-Schema-shaped summary of a schema, for prompts and records.
pub(crate) fn schema_to_json_schema(schema: &SchemaDef) -> Json {
    match schema {
        SchemaDef::Any | SchemaDef::Json => json!({}),
        SchemaDef::Str => json!({ "type": "string" }),
        SchemaDef::Number => json!({ "type": "number" }),
        SchemaDef::Bool => json!({ "type": "boolean" }),
        SchemaDef::Void | SchemaDef::NullLit => json!({ "type": "null" }),
        SchemaDef::Optional(inner) | SchemaDef::UndefinedOr(inner) => {
            schema_to_json_schema(inner)
        }
        SchemaDef::NullOr(inner) => {
            json!({ "anyOf": [schema_to_json_schema(inner), { "type": "null" }] })
        }
        SchemaDef::Struct(fields) => {
            let mut properties = serde_json::Map::new();
            let mut required = Vec::new();
            for (name, field_schema, optional) in fields {
                properties.insert(name.clone(), schema_to_json_schema(field_schema));
                if !optional {
                    required.push(Json::String(name.clone()));
                }
            }
            json!({ "type": "object", "properties": properties, "required": required })
        }
        SchemaDef::Array(item) => json!({ "type": "array", "items": schema_to_json_schema(item) }),
        SchemaDef::Record(_, val) => {
            json!({ "type": "object", "additionalProperties": schema_to_json_schema(val) })
        }
        SchemaDef::Union(options) => json!({
            "anyOf": options.iter().map(schema_to_json_schema).collect::<Vec<_>>()
        }),
        SchemaDef::Literals(literals) => json!({
            "enum": literals.iter().filter_map(|v| v.to_json().ok()).collect::<Vec<_>>()
        }),
        SchemaDef::Tuple(items) => json!({
            "type": "array",
            "items": items.iter().map(schema_to_json_schema).collect::<Vec<_>>()
        }),
    }
}

// ---------------------------------------------------------------------------
// Environments and flow control
// ---------------------------------------------------------------------------

pub(crate) struct Env {
    vars: Mutex<HashMap<String, Value>>,
    parent: Option<Arc<Env>>,
    function_scope: bool,
}

impl Env {
    fn new(parent: Option<Arc<Env>>, function_scope: bool) -> Arc<Env> {
        Arc::new(Env {
            vars: Mutex::new(HashMap::new()),
            parent,
            function_scope,
        })
    }

    fn get(&self, name: &str) -> Option<Value> {
        if let Ok(vars) = self.vars.lock() {
            if let Some(value) = vars.get(name) {
                return Some(value.clone());
            }
        }
        self.parent.as_ref().and_then(|p| p.get(name))
    }

    fn declare(&self, name: &str, value: Value) {
        if let Ok(mut vars) = self.vars.lock() {
            vars.insert(name.to_string(), value);
        }
    }

    fn declare_var(&self, name: &str, value: Value) {
        if self.function_scope {
            self.declare(name, value);
        } else if let Some(parent) = &self.parent {
            parent.declare_var(name, value);
        } else {
            self.declare(name, value);
        }
    }

    fn assign(&self, name: &str, value: Value) -> bool {
        if let Ok(mut vars) = self.vars.lock() {
            if vars.contains_key(name) {
                vars.insert(name.to_string(), value);
                return true;
            }
        }
        match &self.parent {
            Some(parent) => parent.assign(name, value),
            None => false,
        }
    }
}

pub(crate) enum Flow {
    Return(Value),
    Throw(Value),
    Die(String),
    Pause {
        step: String,
        reason: String,
        held: bool,
    },
    Stop {
        reason: String,
        skipped: bool,
    },
    Cancelled,
    Break(Option<String>),
    Continue(Option<String>),
}

pub(crate) type IResult<T> = Result<T, Flow>;

pub(crate) fn flow_text(flow: &Flow) -> String {
    match flow {
        Flow::Throw(value) => text_of(value),
        Flow::Die(message) => message.clone(),
        Flow::Pause { reason, .. } => reason.clone(),
        Flow::Stop { reason, .. } => reason.clone(),
        Flow::Cancelled => "cancelled".to_string(),
        Flow::Return(value) => value.js_string(),
        Flow::Break(_) => "break".to_string(),
        Flow::Continue(_) => "continue".to_string(),
    }
}

/// Per-execution context shared by the interpreter and the host.
pub(crate) struct RunCtx {
    pub(crate) run_id: String,
    pub(crate) workflow: String,
    pub(crate) host: Arc<dyn WfHost>,
    pub(crate) cancel: CancellationToken,
    pub(crate) claimed: Mutex<HashSet<String>>,
    pub(crate) in_step: Mutex<Option<String>>,
    pub(crate) journal_cache: Mutex<HashMap<String, Value>>,
    pub(crate) pools_held: Mutex<HashMap<String, String>>,
    pub(crate) gen_depth: Mutex<i32>,
    pub(crate) ops: Mutex<u64>,
    pub(crate) collect_yields: Mutex<Option<Arc<Mutex<Vec<Value>>>>>,
    pub(crate) load_collector: Option<Arc<Mutex<Vec<Value>>>>,
    pub(crate) load_dir: Mutex<std::path::PathBuf>,
    pub(crate) modules: Arc<Mutex<HashMap<std::path::PathBuf, Value>>>,
    pub(crate) module_stack: Mutex<Vec<std::path::PathBuf>>,
    pub(crate) exports_sink: Mutex<Option<Arc<Mutex<Vec<(String, Value)>>>>>,
    unseeded_random: Mutex<u64>,
}

impl RunCtx {
    pub(crate) fn new(
        run_id: String,
        workflow: String,
        host: Arc<dyn WfHost>,
        cancel: CancellationToken,
    ) -> Arc<RunCtx> {
        Arc::new(RunCtx {
            run_id,
            workflow,
            host,
            cancel,
            claimed: Mutex::new(HashSet::new()),
            in_step: Mutex::new(None),
            journal_cache: Mutex::new(HashMap::new()),
            pools_held: Mutex::new(HashMap::new()),
            gen_depth: Mutex::new(0),
            ops: Mutex::new(0),
            collect_yields: Mutex::new(None),
            load_collector: None,
            load_dir: Mutex::new(std::path::PathBuf::new()),
            modules: Arc::new(Mutex::new(HashMap::new())),
            module_stack: Mutex::new(Vec::new()),
            exports_sink: Mutex::new(None),
            unseeded_random: Mutex::new(now_ms() as u64 ^ 0x9e37_79b9_7f4a_7c15),
        })
    }

    fn load(
        collector: Arc<Mutex<Vec<Value>>>,
        dir: std::path::PathBuf,
        modules: Arc<Mutex<HashMap<std::path::PathBuf, Value>>>,
    ) -> Arc<RunCtx> {
        Arc::new(RunCtx {
            run_id: String::new(),
            workflow: String::new(),
            host: Arc::new(NullHost),
            cancel: CancellationToken::new(),
            claimed: Mutex::new(HashSet::new()),
            in_step: Mutex::new(None),
            journal_cache: Mutex::new(HashMap::new()),
            pools_held: Mutex::new(HashMap::new()),
            gen_depth: Mutex::new(0),
            ops: Mutex::new(0),
            collect_yields: Mutex::new(None),
            load_collector: Some(collector),
            load_dir: Mutex::new(dir),
            modules,
            module_stack: Mutex::new(Vec::new()),
            exports_sink: Mutex::new(None),
            unseeded_random: Mutex::new(now_ms() as u64),
        })
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    fn tick(&self) -> IResult<()> {
        let mut ops = self.ops.lock().map_err(|_| Flow::Die("lock poisoned".into()))?;
        *ops += 1;
        if *ops > 50_000_000 {
            return Err(Flow::Die(
                "The workflow body exceeded its execution budget (too many operations); \
                 it likely loops without waiting."
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn random(&self) -> f64 {
        let mut seed = self.unseeded_random.lock().unwrap_or_else(|e| e.into_inner());
        // xorshift64*
        let mut x = *seed;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *seed = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
        (v >> 11) as f64 / (1u64 << 53) as f64
    }

    pub(crate) fn claim(&self, name: &str, internal: bool) -> IResult<()> {
        if name == "onEnd" && !internal {
            return Err(Flow::Die(format!(
                "\"onEnd\" is the name of workflow {}'s cleanup step. Name this step something else.",
                self.workflow
            )));
        }
        if name.starts_with("@pool:") && !internal {
            return Err(Flow::Die(format!(
                "Names starting with \"@pool:\" are kept for the steps that queue for a place in a pool. Name \"{name}\" in workflow {} something else.",
                self.workflow
            )));
        }
        let mut claimed = self.claimed.lock().map_err(|_| Flow::Die("lock poisoned".into()))?;
        if claimed.contains(name) {
            return Err(Flow::Die(format!(
                "Two steps in workflow {} are named \"{name}\". Names are unique in a run.",
                self.workflow
            )));
        }
        claimed.insert(name.to_string());
        Ok(())
    }

    fn claim_numbered(&self, base: &str) -> String {
        let mut n = 0usize;
        loop {
            let candidate = format!("{base}/{n}");
            if !self
                .claimed
                .lock()
                .map(|claimed| claimed.contains(&candidate))
                .unwrap_or(false)
            {
                return candidate;
            }
            n += 1;
        }
    }

    pub(crate) fn in_step_name(&self) -> Option<String> {
        self.in_step.lock().ok().and_then(|v| v.clone())
    }
}

/// Host services the engine supplies to the interpreter. `call` receives the
/// run context, an op name, and already-evaluated arguments.
pub(crate) trait WfHost: Send + Sync {
    fn call<'a>(
        &'a self,
        ctx: &'a RunCtx,
        op: &'a str,
        args: &'a [Value],
    ) -> BoxFut<'a, IResult<Value>>;
}

struct NullHost;

impl WfHost for NullHost {
    fn call<'a>(
        &'a self,
        _ctx: &'a RunCtx,
        op: &'a str,
        _args: &'a [Value],
    ) -> BoxFut<'a, IResult<Value>> {
        let op = op.to_string();
        Box::pin(async move {
            Err(Flow::Die(format!(
                "Workflow service \"{op}\" is not available while definition files load."
            )))
        })
    }
}

async fn host_call(ctx: &RunCtx, op: &str, args: &[Value]) -> IResult<Value> {
    ctx.host.call(ctx, op, args).await
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Ident(String),
    Num(f64),
    Str(String),
    Template(Vec<TplPart>),
    Regex(String, String),
    Punct(String),
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
enum TplPart {
    Text(String),
    Expr(String),
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    line: usize,
}

struct Lexer {
    bytes: Vec<u8>,
    text: String,
    pos: usize,
    line: usize,
}

impl Lexer {
    fn new(text: &str) -> Lexer {
        Lexer {
            bytes: text.as_bytes().to_vec(),
            text: text.to_string(),
            pos: 0,
            line: 1,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek2(&self) -> Option<u8> {
        self.bytes.get(self.pos + 1).copied()
    }

    fn slice(&self, start: usize, end: usize) -> String {
        self.text[start..end.min(self.text.len())].to_string()
    }

    fn skip_space_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(b'\n') => {
                    self.line += 1;
                    self.pos += 1;
                }
                Some(b) if b.is_ascii_whitespace() => self.pos += 1,
                Some(b'/') if self.peek2() == Some(b'/') => {
                    while let Some(b) = self.peek() {
                        if b == b'\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                Some(b'/') if self.peek2() == Some(b'*') => {
                    self.pos += 2;
                    while self.pos < self.bytes.len() {
                        if self.peek() == Some(b'*') && self.peek2() == Some(b'/') {
                            self.pos += 2;
                            break;
                        }
                        if self.peek() == Some(b'\n') {
                            self.line += 1;
                        }
                        self.pos += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn lex_string(&mut self, quote: u8) -> Result<String, String> {
        let start = self.pos;
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'\\' => {
                    self.pos += 1;
                    let esc = self.peek().unwrap_or(b' ');
                    self.pos += 1;
                    match esc {
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'v' => out.push('\u{b}'),
                        b'0' => out.push('\0'),
                        b'x' => {
                            let hex = self.text.get(self.pos..self.pos + 2).unwrap_or("");
                            if let Ok(v) = u32::from_str_radix(hex, 16) {
                                if let Some(c) = char::from_u32(v) {
                                    out.push(c);
                                }
                                self.pos += 2;
                            }
                        }
                        b'u' => {
                            if self.peek() == Some(b'{') {
                                self.pos += 1;
                                let begin = self.pos;
                                while self.peek().is_some_and(|c| c != b'}') {
                                    self.pos += 1;
                                }
                                let hex = self.slice(begin, self.pos);
                                if let Ok(v) = u32::from_str_radix(&hex, 16) {
                                    if let Some(c) = char::from_u32(v) {
                                        out.push(c);
                                    }
                                }
                                if self.peek() == Some(b'}') {
                                    self.pos += 1;
                                }
                            } else {
                                let hex = self.text.get(self.pos..self.pos + 4).unwrap_or("");
                                if let Ok(v) = u32::from_str_radix(hex, 16) {
                                    if let Some(c) = char::from_u32(v) {
                                        out.push(c);
                                    }
                                    self.pos += 4;
                                }
                            }
                        }
                        b'\n' => self.line += 1,
                        other => {
                            // Push the full UTF-8 char.
                            let ch_len = utf8_len(other);
                            let s = self.slice(self.pos - 1, self.pos - 1 + ch_len);
                            out.push_str(&s);
                        }
                    }
                }
                x if x == quote => {
                    self.pos += 1;
                    let _ = start;
                    return Ok(out);
                }
                b'\n' => return Err("unterminated string".to_string()),
                _ => {
                    let len = utf8_len(b);
                    let s = self.slice(self.pos, self.pos + len);
                    out.push_str(&s);
                    self.pos += len;
                }
            }
        }
        Err("unterminated string".to_string())
    }

    fn lex_template(&mut self) -> Result<Vec<TplPart>, String> {
        self.pos += 1; // backtick
        let mut parts = Vec::new();
        let mut text = String::new();
        loop {
            match self.peek() {
                None => return Err("unterminated template literal".to_string()),
                Some(b'`') => {
                    self.pos += 1;
                    if !text.is_empty() || parts.is_empty() {
                        parts.push(TplPart::Text(text));
                    }
                    return Ok(parts);
                }
                Some(b'\\') => {
                    self.pos += 1;
                    let esc = self.peek().unwrap_or(b' ');
                    self.pos += 1;
                    match esc {
                        b'n' => text.push('\n'),
                        b'r' => text.push('\r'),
                        b't' => text.push('\t'),
                        b'`' => text.push('`'),
                        b'$' => text.push('$'),
                        other => {
                            let len = utf8_len(other);
                            text.push_str(&self.slice(self.pos - 1, self.pos - 1 + len));
                        }
                    }
                }
                Some(b'$') if self.peek2() == Some(b'{') => {
                    if !text.is_empty() {
                        parts.push(TplPart::Text(std::mem::take(&mut text)));
                    }
                    self.pos += 2;
                    let expr_start = self.pos;
                    let mut depth = 1i32;
                    while self.pos < self.bytes.len() {
                        match self.peek() {
                            Some(b'\n') => {
                                self.line += 1;
                                self.pos += 1;
                            }
                            Some(b'{') => {
                                depth += 1;
                                self.pos += 1;
                            }
                            Some(b'}') => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                                self.pos += 1;
                            }
                            Some(q @ (b'"' | b'\'')) => {
                                self.pos += 1;
                                while let Some(c) = self.peek() {
                                    if c == b'\\' {
                                        self.pos += 2;
                                        continue;
                                    }
                                    self.pos += 1;
                                    if c == q {
                                        break;
                                    }
                                }
                            }
                            Some(b'`') => {
                                self.pos += 1;
                                while let Some(c) = self.peek() {
                                    if c == b'\\' {
                                        self.pos += 2;
                                        continue;
                                    }
                                    if c == b'`' {
                                        self.pos += 1;
                                        break;
                                    }
                                    if c == b'\n' {
                                        self.line += 1;
                                    }
                                    self.pos += 1;
                                }
                            }
                            Some(_) => self.pos += 1,
                            None => break,
                        }
                    }
                    let expr_src = self.slice(expr_start, self.pos);
                    parts.push(TplPart::Expr(expr_src));
                    if self.peek() == Some(b'}') {
                        self.pos += 1;
                    }
                }
                Some(b'\n') => {
                    self.line += 1;
                    text.push('\n');
                    self.pos += 1;
                }
                Some(b) => {
                    let len = utf8_len(b);
                    text.push_str(&self.slice(self.pos, self.pos + len));
                    self.pos += len;
                }
            }
        }
    }

    fn lex_regex(&mut self) -> Result<Tok, String> {
        self.pos += 1; // /
        let start = self.pos;
        let mut in_class = false;
        while let Some(b) = self.peek() {
            match b {
                b'\\' => self.pos += 2,
                b'[' => {
                    in_class = true;
                    self.pos += 1;
                }
                b']' => {
                    in_class = false;
                    self.pos += 1;
                }
                b'/' if !in_class => {
                    let pattern = self.slice(start, self.pos);
                    self.pos += 1;
                    let fstart = self.pos;
                    while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                        self.pos += 1;
                    }
                    return Ok(Tok::Regex(pattern, self.slice(fstart, self.pos)));
                }
                b'\n' => return Err("unterminated regular expression".to_string()),
                _ => self.pos += 1,
            }
        }
        Err("unterminated regular expression".to_string())
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else {
        2
    }
}

fn lex_all(text: &str) -> Result<Vec<Token>, String> {
    let mut lexer = Lexer::new(text);
    let mut tokens = Vec::new();
    let mut prev_allows_regex = true;
    loop {
        lexer.skip_space_and_comments();
        let line = lexer.line;
        let Some(b) = lexer.peek() else {
            tokens.push(Token {
                tok: Tok::Eof,
                line,
            });
            break;
        };
        let tok = if b == b'"' || b == b'\'' {
            let s = lexer.lex_string(b).map_err(|e| format!("line {line}: {e}"))?;
            prev_allows_regex = false;
            Tok::Str(s)
        } else if b == b'`' {
            let parts = lexer
                .lex_template()
                .map_err(|e| format!("line {line}: {e}"))?;
            prev_allows_regex = false;
            Tok::Template(parts)
        } else if b == b'/' && prev_allows_regex {
            let t = lexer.lex_regex().map_err(|e| format!("line {line}: {e}"))?;
            prev_allows_regex = false;
            t
        } else if b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80 {
            let start = lexer.pos;
            while let Some(c) = lexer.peek() {
                if c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80 {
                    // Advance by one UTF-8 char.
                    lexer.pos += utf8_len(c);
                } else {
                    break;
                }
            }
            let word = lexer.slice(start, lexer.pos);
            prev_allows_regex = matches!(
                word.as_str(),
                "return"
                    | "typeof"
                    | "case"
                    | "in"
                    | "of"
                    | "new"
                    | "delete"
                    | "void"
                    | "instanceof"
                    | "do"
                    | "else"
                    | "yield"
                    | "await"
                    | "throw"
            );
            Tok::Ident(word)
        } else if b.is_ascii_digit() || (b == b'.' && lexer.peek2().is_some_and(|c| c.is_ascii_digit())) {
            let start = lexer.pos;
            if b == b'0' && matches!(lexer.peek2(), Some(b'x' | b'X' | b'b' | b'o')) {
                lexer.pos += 2;
                while lexer.peek().is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_') {
                    lexer.pos += 1;
                }
            } else {
                while let Some(c) = lexer.peek() {
                    if c.is_ascii_alphanumeric() || c == b'.' || c == b'_' {
                        lexer.pos += 1;
                    } else {
                        break;
                    }
                }
            }
            let raw = lexer.slice(start, lexer.pos);
            let cleaned: String = raw.trim_end_matches('n').chars().filter(|c| *c != '_').collect();
            let value = parse_number_token(&cleaned).map_err(|e| format!("line {line}: {e}"))?;
            prev_allows_regex = false;
            Tok::Num(value)
        } else {
            // Punctuation, longest match first.
            let rest = &lexer.text[lexer.pos..];
            let puncts = [
                ">>>=", "===", "!==", ">>>", "<<=", ">>=", "**=", "&&=", "||=", "??=", "...",
                "=>", "==", "!=", "<=", ">=", "&&", "||", "??", "++", "--", "+=", "-=", "*=",
                "/=", "%=", "<<", ">>", "**", "?.", "&=", "|=", "^=",
            ];
            let mut matched: Option<&str> = None;
            for p in puncts {
                if rest.starts_with(p) {
                    // `?.` followed by a digit is a conditional, not optional chain.
                    if p == "?." && rest[2..].starts_with(|c: char| c.is_ascii_digit()) {
                        continue;
                    }
                    matched = Some(p);
                    break;
                }
            }
            let text = matched
                .map(str::to_string)
                .unwrap_or_else(|| (b as char).to_string());
            lexer.pos += text.len();
            prev_allows_regex = !matches!(
                text.as_str(),
                ")" | "]" | "}" | "++" | "--"
            );
            Tok::Punct(text)
        };
        tokens.push(Token { tok, line });
    }
    Ok(tokens)
}

fn parse_number_token(raw: &str) -> Result<f64, String> {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .map_err(|_| format!("bad number {raw}"));
    }
    if let Some(bin) = raw.strip_prefix("0b") {
        return i64::from_str_radix(bin, 2)
            .map(|v| v as f64)
            .map_err(|_| format!("bad number {raw}"));
    }
    if let Some(oct) = raw.strip_prefix("0o") {
        return i64::from_str_radix(oct, 8)
            .map(|v| v as f64)
            .map_err(|_| format!("bad number {raw}"));
    }
    raw.parse::<f64>().map_err(|_| format!("bad number {raw}"))
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Pattern {
    Ident(String),
    Object(Vec<ObjPatternProp>),
    Array(Vec<Option<Pattern>>, Option<Box<Pattern>>),
    Rest(Box<Pattern>),
    Default(Box<Pattern>, Box<Expr>),
    Member(Box<Expr>),
}

#[derive(Clone)]
struct ObjPatternProp {
    key: String,
    target: Pattern,
}

#[derive(Clone)]
enum Expr {
    Lit(Value),
    Ident(String),
    This,
    Array(Vec<ArrayElem>),
    Object(Vec<ObjectProp>),
    Template(Vec<TplPart>),
    Regex(String, String),
    Member {
        object: Box<Expr>,
        prop: Box<Expr>,
        computed: bool,
        optional: bool,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        optional: bool,
    },
    New {
        callee: Box<Expr>,
        args: Vec<Expr>,
    },
    Func {
        params: Vec<Param>,
        body: Body,
        is_generator: bool,
        is_async: bool,
        name: Option<String>,
    },
    Unary(String, Box<Expr>),
    Binary(String, Box<Expr>, Box<Expr>),
    Logical(String, Box<Expr>, Box<Expr>),
    Conditional(Box<Expr>, Box<Expr>, Box<Expr>),
    Assign(String, Box<Expr>, Box<Expr>),
    Update(String, bool, Box<Expr>),
    Yield(Box<Expr>, bool),
    Await(Box<Expr>),
    Sequence(Vec<Expr>),
    Spread(Box<Expr>),
}

#[derive(Clone)]
enum ArrayElem {
    Expr(Expr),
    Spread(Expr),
    Hole,
}

#[derive(Clone)]
enum ObjectProp {
    KeyValue(String, Expr),
    Spread(Expr),
    Method(String, Expr),
}

#[derive(Clone)]
enum Stmt {
    Block(Vec<Stmt>),
    VarDecl(Vec<(Pattern, Option<Expr>)>, bool),
    Expr(Expr),
    Return(Option<Expr>),
    If(Box<Expr>, Box<Stmt>, Option<Box<Stmt>>),
    While(Box<Expr>, Box<Stmt>),
    DoWhile(Box<Stmt>, Box<Expr>),
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        update: Option<Expr>,
        body: Box<Stmt>,
    },
    ForOf {
        decl: bool,
        pattern: Pattern,
        iter: Expr,
        body: Box<Stmt>,
    },
    ForIn {
        decl: bool,
        pattern: Pattern,
        obj: Expr,
        body: Box<Stmt>,
    },
    Break(Option<String>),
    Continue(Option<String>),
    Throw(Expr),
    Try {
        body: Vec<Stmt>,
        catch_param: Option<Pattern>,
        catch_body: Vec<Stmt>,
        finally_body: Option<Vec<Stmt>>,
    },
    Switch {
        disc: Expr,
        cases: Vec<(Option<Expr>, Vec<Stmt>)>,
    },
    FuncDecl {
        name: String,
        params: Vec<Param>,
        body: Vec<Stmt>,
        is_generator: bool,
        is_async: bool,
    },
    Import {
        spec: String,
        bindings: Vec<(String, String)>,
        namespace: Option<String>,
        default: Option<String>,
    },
    ExportDefault(Expr),
    ExportDecl(Box<Stmt>),
    ExportNamed(Vec<(String, String)>),
    Labeled(String, Box<Stmt>),
    Empty,
}

// ---------------------------------------------------------------------------
// Parser (recursive descent; TypeScript annotations are skipped)
// ---------------------------------------------------------------------------

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Parser {
        Parser { tokens, pos: 0 }
    }

    fn cur(&self) -> &Tok {
        &self.tokens[self.pos.min(self.tokens.len() - 1)].tok
    }

    fn cur_line(&self) -> usize {
        self.tokens[self.pos.min(self.tokens.len() - 1)].line
    }

    fn peek(&self, ahead: usize) -> &Tok {
        let index = (self.pos + ahead).min(self.tokens.len() - 1);
        &self.tokens[index].tok
    }

    fn bump(&mut self) -> Token {
        let token = self.tokens[self.pos.min(self.tokens.len() - 1)].clone();
        if self.pos < self.tokens.len() - 1 {
            self.pos += 1;
        }
        token
    }

    fn at_punct(&self, p: &str) -> bool {
        matches!(self.cur(), Tok::Punct(s) if s == p)
    }

    fn at_ident(&self, name: &str) -> bool {
        matches!(self.cur(), Tok::Ident(s) if s == name)
    }

    fn eat_punct(&mut self, p: &str) -> bool {
        if self.at_punct(p) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn eat_ident(&mut self, name: &str) -> bool {
        if self.at_ident(name) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_punct(&mut self, p: &str) -> Result<(), String> {
        if self.eat_punct(p) {
            Ok(())
        } else {
            Err(format!(
                "line {}: expected \"{p}\", found {}",
                self.cur_line(),
                describe(self.cur())
            ))
        }
    }

    fn eat_semi(&mut self) {
        // Tolerate missing semicolons at line boundaries (ASI-lite): the
        // grammar below usually consumes the next construct correctly anyway.
        let _ = self.eat_punct(";");
    }

    fn expect_ident(&mut self) -> Result<String, String> {
        match self.cur().clone() {
            Tok::Ident(s) => {
                self.bump();
                Ok(s)
            }
            _ => Err(format!(
                "line {}: expected a name, found {}",
                self.cur_line(),
                describe(self.cur())
            )),
        }
    }

    /// Skip a TypeScript type annotation (the current token is just past `:`).
    fn skip_type(&mut self) -> Result<(), String> {
        let mut depth_angle = 0i32;
        let mut depth_bracket = 0i32;
        loop {
            match self.cur() {
                Tok::Eof => break,
                Tok::Punct(p) => match p.as_str() {
                    "<" => depth_angle += 1,
                    ">" => {
                        if depth_angle == 0 {
                            break;
                        }
                        depth_angle -= 1;
                    }
                    ">>" => {
                        if depth_angle < 2 {
                            break;
                        }
                        depth_angle -= 2;
                    }
                    ">>>" => {
                        if depth_angle < 3 {
                            break;
                        }
                        depth_angle -= 3;
                    }
                    "[" | "(" | "{" => depth_bracket += 1,
                    "]" | ")" | "}" => {
                        if depth_bracket == 0 {
                            break;
                        }
                        depth_bracket -= 1;
                    }
                    "," | "=" | ";" | "=>" if depth_angle == 0 && depth_bracket == 0 => break,
                    _ => {}
                },
                _ => {}
            }
            self.bump();
        }
        Ok(())
    }

    fn skip_generics(&mut self) -> Result<(), String> {
        // Current token is `<`.
        let mut depth = 0i32;
        loop {
            match self.cur() {
                Tok::Eof => return Err("unterminated type arguments".to_string()),
                Tok::Punct(p) if p == "<" => depth += 1,
                Tok::Punct(p) if p == ">" => {
                    depth -= 1;
                    self.bump();
                    if depth == 0 {
                        return Ok(());
                    }
                    continue;
                }
                Tok::Punct(p) if p == ">>" => {
                    depth -= 2;
                    self.bump();
                    if depth <= 0 {
                        return Ok(());
                    }
                    continue;
                }
                Tok::Punct(p) if p == ">>>" => {
                    depth -= 3;
                    self.bump();
                    if depth <= 0 {
                        return Ok(());
                    }
                    continue;
                }
                _ => {}
            }
            self.bump();
        }
    }

    fn parse_program(&mut self) -> Result<Vec<Stmt>, String> {
        let mut statements = Vec::new();
        while !matches!(self.cur(), Tok::Eof) {
            statements.push(self.parse_statement(true)?);
        }
        Ok(statements)
    }

    fn parse_block_statements(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect_punct("{")?;
        let mut statements = Vec::new();
        while !self.at_punct("}") {
            if matches!(self.cur(), Tok::Eof) {
                return Err("unterminated block".to_string());
            }
            statements.push(self.parse_statement(false)?);
        }
        self.expect_punct("}")?;
        Ok(statements)
    }

    fn parse_statement(&mut self, top_level: bool) -> Result<Stmt, String> {
        let line = self.cur_line();
        if self.eat_punct(";") {
            return Ok(Stmt::Empty);
        }
        if self.at_punct("{") {
            return Ok(Stmt::Block(self.parse_block_statements()?));
        }
        if self.at_ident("const") || self.at_ident("let") || self.at_ident("var") {
            let is_const = self.at_ident("const");
            self.bump();
            let decls = self.parse_var_declarators(is_const)?;
            self.eat_semi();
            return Ok(Stmt::VarDecl(decls, is_const));
        }
        if self.at_ident("function") || (self.at_ident("async") && matches!(self.peek(1), Tok::Ident(s) if s == "function")) {
            let f = self.parse_function_decl()?;
            return Ok(f);
        }
        if self.at_ident("class") {
            return Err(format!(
                "line {line}: classes are not supported by this workflow runtime"
            ));
        }
        if self.at_ident("return") {
            self.bump();
            if self.at_punct(";") || self.at_punct("}") || matches!(self.cur(), Tok::Eof) {
                self.eat_semi();
                return Ok(Stmt::Return(None));
            }
            let value = self.parse_expression()?;
            self.eat_semi();
            return Ok(Stmt::Return(Some(value)));
        }
        if self.at_ident("if") {
            self.bump();
            self.expect_punct("(")?;
            let cond = self.parse_expression()?;
            self.expect_punct(")")?;
            let then = self.parse_statement(false)?;
            let otherwise = if self.eat_ident("else") {
                Some(Box::new(self.parse_statement(false)?))
            } else {
                None
            };
            return Ok(Stmt::If(Box::new(cond), Box::new(then), otherwise));
        }
        if self.at_ident("while") {
            self.bump();
            self.expect_punct("(")?;
            let cond = self.parse_expression()?;
            self.expect_punct(")")?;
            let body = self.parse_statement(false)?;
            return Ok(Stmt::While(Box::new(cond), Box::new(body)));
        }
        if self.at_ident("do") {
            self.bump();
            let body = self.parse_statement(false)?;
            if !self.eat_ident("while") {
                return Err(format!("line {line}: expected `while` after `do` body"));
            }
            self.expect_punct("(")?;
            let cond = self.parse_expression()?;
            self.expect_punct(")")?;
            self.eat_semi();
            return Ok(Stmt::DoWhile(Box::new(body), Box::new(cond)));
        }
        if self.at_ident("for") {
            return self.parse_for();
        }
        if self.at_ident("break") || self.at_ident("continue") {
            let is_break = self.at_ident("break");
            self.bump();
            let label = match self.cur().clone() {
                Tok::Ident(s) if !matches!(s.as_str(), "else" | "catch" | "finally") => {
                    self.bump();
                    Some(s)
                }
                _ => None,
            };
            self.eat_semi();
            return Ok(if is_break {
                Stmt::Break(label)
            } else {
                Stmt::Continue(label)
            });
        }
        if self.at_ident("throw") {
            self.bump();
            let value = self.parse_expression()?;
            self.eat_semi();
            return Ok(Stmt::Throw(value));
        }
        if self.at_ident("try") {
            self.bump();
            let body = self.parse_block_statements()?;
            let mut catch_param = None;
            let mut catch_body = Vec::new();
            if self.eat_ident("catch") {
                if self.eat_punct("(") {
                    catch_param = Some(self.parse_pattern()?);
                    self.skip_type_if_colon()?;
                    self.expect_punct(")")?;
                }
                catch_body = self.parse_block_statements()?;
            }
            let finally_body = if self.eat_ident("finally") {
                Some(self.parse_block_statements()?)
            } else {
                None
            };
            return Ok(Stmt::Try {
                body,
                catch_param,
                catch_body,
                finally_body,
            });
        }
        if self.at_ident("switch") {
            self.bump();
            self.expect_punct("(")?;
            let disc = self.parse_expression()?;
            self.expect_punct(")")?;
            self.expect_punct("{")?;
            let mut cases = Vec::new();
            while !self.at_punct("}") {
                if self.eat_ident("case") {
                    let value = self.parse_expression()?;
                    self.expect_punct(":")?;
                    cases.push((Some(value), Vec::new()));
                } else if self.eat_ident("default") {
                    self.expect_punct(":")?;
                    cases.push((None, Vec::new()));
                } else if matches!(self.cur(), Tok::Eof) {
                    return Err("unterminated switch".to_string());
                } else {
                    let stmt = self.parse_statement(false)?;
                    if let Some(last) = cases.last_mut() {
                        last.1.push(stmt);
                    } else {
                        return Err(format!("line {line}: statement before first case"));
                    }
                }
            }
            self.expect_punct("}")?;
            return Ok(Stmt::Switch { disc, cases });
        }
        if top_level && self.at_ident("import") {
            return self.parse_import();
        }
        if top_level && self.at_ident("export") {
            self.bump();
            if self.eat_ident("default") {
                let value = self.parse_assignment_expr()?;
                self.eat_semi();
                return Ok(Stmt::ExportDefault(value));
            }
            if self.at_punct("{") {
                self.bump();
                let mut named = Vec::new();
                while !self.at_punct("}") {
                    let first = self.expect_ident()?;
                    let second = if self.eat_ident("as") {
                        self.expect_ident()?
                    } else {
                        first.clone()
                    };
                    named.push((first, second));
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("}")?;
                // `export { x } from "..."` is accepted but re-export is by value only.
                if self.eat_ident("from") {
                    match self.cur().clone() {
                        Tok::Str(_) => {
                            self.bump();
                        }
                        _ => return Err(format!("line {line}: expected module string")),
                    }
                }
                self.eat_semi();
                return Ok(Stmt::ExportNamed(named));
            }
            if self.at_ident("const") || self.at_ident("let") || self.at_ident("var") {
                let is_const = self.at_ident("const");
                self.bump();
                let decls = self.parse_var_declarators(is_const)?;
                self.eat_semi();
                // Record exported names on the decl statements via ExportDecl wrapper;
                // the interpreter registers names from the pattern idents.
                return Ok(Stmt::ExportDecl(Box::new(Stmt::VarDecl(decls, is_const))));
            }
            if self.at_ident("function")
                || (self.at_ident("async") && matches!(self.peek(1), Tok::Ident(s) if s == "function"))
            {
                let f = self.parse_function_decl()?;
                return Ok(Stmt::ExportDecl(Box::new(f)));
            }
            if self.at_ident("interface") || self.at_ident("type") {
                // Type-only export: skip the whole declaration.
                self.skip_type_declaration()?;
                return Ok(Stmt::Empty);
            }
            return Err(format!("line {line}: unsupported export form"));
        }
        if self.at_ident("interface") {
            self.skip_type_declaration()?;
            return Ok(Stmt::Empty);
        }
        if self.at_ident("type") {
            // `type X = ...` declaration vs expression statement starting with
            // the identifier `type`: only treat as declaration when followed
            // by a name and `=` or `<`.
            let follows = matches!(self.peek(1), Tok::Ident(_))
                && (matches!(self.peek(2), Tok::Punct(p) if p == "=" || p == "<"));
            if follows {
                self.skip_type_declaration()?;
                return Ok(Stmt::Empty);
            }
        }
        // Labeled statement: `name: stmt` (but not a conditional).
        if let Tok::Ident(name) = self.cur().clone() {
            if matches!(self.peek(1), Tok::Punct(p) if p == ":") {
                self.bump();
                self.bump();
                let inner = self.parse_statement(false)?;
                return Ok(Stmt::Labeled(name, Box::new(inner)));
            }
        }
        let expr = self.parse_expression()?;
        self.eat_semi();
        Ok(Stmt::Expr(expr))
    }

    fn skip_type_if_colon(&mut self) -> Result<(), String> {
        if self.eat_punct(":") {
            self.skip_type()?;
        }
        Ok(())
    }

    fn skip_type_declaration(&mut self) -> Result<(), String> {
        // `interface`/`type` keyword already current. Skip to the closing
        // brace of the body or the terminating `;` at depth 0.
        let keyword = match self.cur().clone() {
            Tok::Ident(s) => s,
            _ => String::new(),
        };
        self.bump();
        if keyword == "interface" {
            // name [extends ...] { ... }
            let mut seen_brace = false;
            let mut depth = 0i32;
            loop {
                match self.cur() {
                    Tok::Eof => break,
                    Tok::Punct(p) if p == "{" => {
                        seen_brace = true;
                        depth += 1;
                        self.bump();
                    }
                    Tok::Punct(p) if p == "}" => {
                        depth -= 1;
                        self.bump();
                        if seen_brace && depth <= 0 {
                            break;
                        }
                    }
                    _ => { self.bump(); }
                }
            }
            return Ok(());
        }
        // type alias: skip to `;` at depth 0 or a following statement keyword
        // at depth 0 when no semicolon (ASI).
        let mut depth = 0i32;
        loop {
            match self.cur() {
                Tok::Eof => break,
                Tok::Punct(p) if p == ";" && depth == 0 => {
                    self.bump();
                    break;
                }
                Tok::Punct(p) if matches!(p.as_str(), "{" | "(" | "[") => {
                    depth += 1;
                    self.bump();
                }
                Tok::Punct(p) if matches!(p.as_str(), "}" | ")" | "]") => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    self.bump();
                }
                Tok::Ident(w)
                    if depth == 0
                        && matches!(
                            w.as_str(),
                            "const" | "let" | "var" | "function" | "export" | "import" | "return"
                        ) =>
                {
                    break;
                }
                _ => { self.bump(); }
            }
        }
        Ok(())
    }

    fn parse_import(&mut self) -> Result<Stmt, String> {
        self.bump(); // import
        let mut default = None;
        let mut namespace = None;
        let mut bindings: Vec<(String, String)> = Vec::new();
        if let Tok::Str(spec) = self.cur().clone() {
            self.bump();
            self.eat_semi();
            return Ok(Stmt::Import {
                spec,
                bindings,
                namespace,
                default,
            });
        }
        if self.at_punct("*") {
            self.bump();
            if !self.eat_ident("as") {
                return Err("expected `as` in namespace import".to_string());
            }
            namespace = Some(self.expect_ident()?);
        } else if self.at_punct("{") {
            bindings = self.parse_import_list()?;
        } else {
            default = Some(self.expect_ident()?);
            if self.eat_punct(",") {
                if self.at_punct("*") {
                    self.bump();
                    if !self.eat_ident("as") {
                        return Err("expected `as` in namespace import".to_string());
                    }
                    namespace = Some(self.expect_ident()?);
                } else if self.at_punct("{") {
                    bindings = self.parse_import_list()?;
                }
            }
        }
        if !self.eat_ident("from") {
            return Err("expected `from` in import".to_string());
        }
        let spec = match self.cur().clone() {
            Tok::Str(s) => {
                self.bump();
                s
            }
            _ => return Err("expected module string in import".to_string()),
        };
        self.eat_semi();
        Ok(Stmt::Import {
            spec,
            bindings,
            namespace,
            default,
        })
    }

    fn parse_import_list(&mut self) -> Result<Vec<(String, String)>, String> {
        self.expect_punct("{")?;
        let mut bindings = Vec::new();
        while !self.at_punct("}") {
            if self.eat_ident("type") {
                // `import { type X }` — type-only binding, skipped.
                let _ = self.expect_ident();
            } else {
                let imported = self.expect_ident()?;
                let local = if self.eat_ident("as") {
                    self.expect_ident()?
                } else {
                    imported.clone()
                };
                bindings.push((imported, local));
            }
            if !self.eat_punct(",") {
                break;
            }
        }
        self.expect_punct("}")?;
        Ok(bindings)
    }

    fn parse_for(&mut self) -> Result<Stmt, String> {
        self.bump(); // for
        let _ = self.eat_ident("await");
        self.expect_punct("(")?;
        let mut decl = false;
        let mut is_const = false;
        let init_stmt: Option<Box<Stmt>> = if self.at_punct(";") {
            None
        } else if self.at_ident("const") || self.at_ident("let") || self.at_ident("var") {
            decl = true;
            is_const = self.at_ident("const");
            self.bump();
            // `for (const x of ...)` / `for (const k in ...)` have a single
            // declarator without initializer.
            let pattern = self.parse_pattern()?;
            self.skip_type_if_colon()?;
            if self.eat_ident("of") {
                let iter = self.parse_expression()?;
                self.expect_punct(")")?;
                let body = self.parse_statement(false)?;
                return Ok(Stmt::ForOf {
                    decl,
                    pattern,
                    iter,
                    body: Box::new(body),
                });
            }
            if self.eat_ident("in") {
                let obj = self.parse_expression()?;
                self.expect_punct(")")?;
                let body = self.parse_statement(false)?;
                return Ok(Stmt::ForIn {
                    decl,
                    pattern,
                    obj,
                    body: Box::new(body),
                });
            }
            let mut first = Some((pattern, None));
            if self.eat_punct("=") {
                let value = self.parse_assignment_expr()?;
                first = Some((first.unwrap().0, Some(value)));
            }
            let mut decls = vec![first.unwrap()];
            while self.eat_punct(",") {
                let p = self.parse_pattern()?;
                self.skip_type_if_colon()?;
                let init = if self.eat_punct("=") {
                    Some(self.parse_assignment_expr()?)
                } else {
                    None
                };
                decls.push((p, init));
            }
            Some(Box::new(Stmt::VarDecl(decls, is_const)))
        } else {
            // Could be `for (x of ...)` with a bare pattern/expression.
            let expr = self.parse_expression_no_in()?;
            if self.eat_ident("of") {
                let iter = self.parse_expression()?;
                self.expect_punct(")")?;
                let body = self.parse_statement(false)?;
                let pattern = expr_to_pattern(expr);
                return Ok(Stmt::ForOf {
                    decl: false,
                    pattern,
                    iter,
                    body: Box::new(body),
                });
            }
            if self.eat_ident("in") {
                let obj = self.parse_expression()?;
                self.expect_punct(")")?;
                let body = self.parse_statement(false)?;
                let pattern = expr_to_pattern(expr);
                return Ok(Stmt::ForIn {
                    decl: false,
                    pattern,
                    obj,
                    body: Box::new(body),
                });
            }
            Some(Box::new(Stmt::Expr(expr)))
        };
        self.expect_punct(";")?;
        let cond = if self.at_punct(";") {
            None
        } else {
            Some(self.parse_expression()?)
        };
        self.expect_punct(";")?;
        let update = if self.at_punct(")") {
            None
        } else {
            Some(self.parse_expression()?)
        };
        self.expect_punct(")")?;
        let body = self.parse_statement(false)?;
        Ok(Stmt::For {
            init: init_stmt,
            cond,
            update,
            body: Box::new(body),
        })
    }

    fn parse_var_declarators(&mut self, _is_const: bool) -> Result<Vec<(Pattern, Option<Expr>)>, String> {
        let mut decls = Vec::new();
        loop {
            let pattern = self.parse_pattern()?;
            self.skip_type_if_colon()?;
            let init = if self.eat_punct("=") {
                Some(self.parse_assignment_expr()?)
            } else {
                None
            };
            decls.push((pattern, init));
            if !self.eat_punct(",") {
                break;
            }
        }
        Ok(decls)
    }

    fn parse_pattern(&mut self) -> Result<Pattern, String> {
        if self.eat_punct("...") {
            return Ok(Pattern::Rest(Box::new(self.parse_pattern()?)));
        }
        if self.at_punct("{") {
            self.bump();
            let mut props = Vec::new();
            while !self.at_punct("}") {
                if self.eat_punct("...") {
                    let target = self.parse_pattern()?;
                    props.push(ObjPatternProp {
                        key: "...".to_string(),
                        target,
                    });
                } else {
                    let key = match self.cur().clone() {
                        Tok::Ident(s) | Tok::Str(s) => {
                            self.bump();
                            s
                        }
                        Tok::Num(n) => {
                            self.bump();
                            js_num_string(n)
                        }
                        Tok::Punct(p) if p == "[" => {
                            // computed key in pattern: unsupported, treat as
                            // dynamic by consuming the expression source.
                            return Err("computed destructuring keys are not supported".to_string());
                        }
                        _ => {
                            return Err(format!(
                                "line {}: expected a property name in pattern",
                                self.cur_line()
                            ));
                        }
                    };
                    let target = if self.eat_punct(":") {
                        let mut inner = self.parse_pattern()?;
                        if self.eat_punct("=") {
                            let default = self.parse_assignment_expr()?;
                            inner = Pattern::Default(Box::new(inner), Box::new(default));
                        }
                        inner
                    } else {
                        let mut inner = Pattern::Ident(key.clone());
                        if self.eat_punct("=") {
                            let default = self.parse_assignment_expr()?;
                            inner = Pattern::Default(Box::new(inner), Box::new(default));
                        }
                        inner
                    };
                    props.push(ObjPatternProp { key, target });
                }
                if !self.eat_punct(",") {
                    break;
                }
            }
            self.expect_punct("}")?;
            let mut pattern = Pattern::Object(props);
            if self.eat_punct("=") {
                let default = self.parse_assignment_expr()?;
                pattern = Pattern::Default(Box::new(pattern), Box::new(default));
            }
            return Ok(pattern);
        }
        if self.at_punct("[") {
            self.bump();
            let mut items = Vec::new();
            let mut rest = None;
            while !self.at_punct("]") {
                if self.eat_punct(",") {
                    items.push(None);
                    continue;
                }
                if self.eat_punct("...") {
                    rest = Some(Box::new(self.parse_pattern()?));
                    break;
                }
                let mut item = self.parse_pattern()?;
                if self.eat_punct("=") {
                    let default = self.parse_assignment_expr()?;
                    item = Pattern::Default(Box::new(item), Box::new(default));
                }
                items.push(Some(item));
                if !self.eat_punct(",") {
                    break;
                }
            }
            self.expect_punct("]")?;
            let mut pattern = Pattern::Array(items, rest);
            if self.eat_punct("=") {
                let default = self.parse_assignment_expr()?;
                pattern = Pattern::Default(Box::new(pattern), Box::new(default));
            }
            return Ok(pattern);
        }
        let name = self.expect_ident()?;
        let mut pattern = Pattern::Ident(name);
        if self.eat_punct("=") {
            let default = self.parse_assignment_expr()?;
            pattern = Pattern::Default(Box::new(pattern), Box::new(default));
        }
        Ok(pattern)
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, String> {
        self.expect_punct("(")?;
        let mut params = Vec::new();
        while !self.at_punct(")") {
            // TS parameter modifiers.
            while matches!(self.cur(), Tok::Ident(s) if matches!(s.as_str(), "public" | "private" | "protected" | "readonly" | "override")) {
                // Only a modifier when followed by a name pattern start.
                self.bump();
            }
            let pattern = self.parse_pattern()?;
            let _ = self.eat_punct("?");
            self.skip_type_if_colon()?;
            let default = if matches!(pattern, Pattern::Default(..)) {
                // parse_pattern already consumed `= default` for idents;
                // object/array patterns handled there too. Extract:
                match pattern {
                    Pattern::Default(inner, expr) => {
                        params.push(Param {
                            pattern: *inner,
                            default: Some(*expr),
                        });
                        if !self.eat_punct(",") {
                            break;
                        }
                        continue;
                    }
                    _ => unreachable!(),
                }
            } else if self.eat_punct("=") {
                Some(self.parse_assignment_expr()?)
            } else {
                None
            };
            params.push(Param { pattern, default });
            if !self.eat_punct(",") {
                break;
            }
        }
        self.expect_punct(")")?;
        Ok(params)
    }

    fn parse_function_decl(&mut self) -> Result<Stmt, String> {
        let is_async = self.eat_ident("async");
        if !self.eat_ident("function") {
            return Err("expected `function`".to_string());
        }
        let is_generator = self.eat_punct("*");
        if self.at_punct("<") {
            self.skip_generics()?;
        }
        let name = if matches!(self.cur(), Tok::Ident(_)) {
            self.expect_ident()?
        } else {
            String::new()
        };
        let params = self.parse_params()?;
        self.skip_type_if_colon()?; // return type
        let body = self.parse_block_statements()?;
        Ok(Stmt::FuncDecl {
            name,
            params,
            body,
            is_generator,
            is_async,
        })
    }

    fn parse_function_expr(&mut self, is_async: bool, name: Option<String>) -> Result<Expr, String> {
        // `function` keyword current.
        self.bump();
        let is_generator = self.eat_punct("*");
        if self.at_punct("<") {
            self.skip_generics()?;
        }
        let fname = if matches!(self.cur(), Tok::Ident(_)) && !self.at_punct("(") {
            Some(self.expect_ident()?)
        } else {
            name
        };
        let params = self.parse_params()?;
        self.skip_type_if_colon()?;
        let body = self.parse_block_statements()?;
        Ok(Expr::Func {
            params,
            body: Body::Block(body),
            is_generator,
            is_async,
            name: fname,
        })
    }

    fn parse_expression(&mut self) -> Result<Expr, String> {
        self.parse_expression_no_in()
    }

    fn parse_expression_no_in(&mut self) -> Result<Expr, String> {
        let first = self.parse_assignment_expr()?;
        if !self.at_punct(",") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_punct(",") {
            items.push(self.parse_assignment_expr()?);
        }
        Ok(Expr::Sequence(items))
    }

    fn parse_assignment_expr(&mut self) -> Result<Expr, String> {
        // Arrow detection.
        if let Some(arrow) = self.try_parse_arrow(false)? {
            return Ok(arrow);
        }
        let left = self.parse_conditional()?;
        // `expr as Type` / `expr satisfies Type` casts (postfix, lowest here)
        loop {
            if self.at_ident("as") || self.at_ident("satisfies") {
                self.bump();
                self.skip_type()?;
                continue;
            }
            break;
        }
        let op = match self.cur() {
            Tok::Punct(p)
                if matches!(
                    p.as_str(),
                    "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "**=" | "&&=" | "||=" | "??="
                        | "<<=" | ">>=" | ">>>=" | "&=" | "|=" | "^="
                ) =>
            {
                p.clone()
            }
            _ => return Ok(left),
        };
        self.bump();
        let right = self.parse_assignment_expr()?;
        Ok(Expr::Assign(op, Box::new(left), Box::new(right)))
    }

    fn try_parse_arrow(&mut self, _unused: bool) -> Result<Option<Expr>, String> {
        // async arrow: `async (...) =>`, `async x =>`
        let saved = self.pos;
        let mut is_async = false;
        if self.at_ident("async")
            && !matches!(self.peek(1), Tok::Punct(p) if p == "(" && false)
        {
            // Peek: async followed by '(' ... ')' '=>' or ident '=>'
            let next = self.peek(1).clone();
            let plausible = match &next {
                Tok::Ident(_) => matches!(self.peek(2), Tok::Punct(p) if p == "=>"),
                Tok::Punct(p) if p == "(" => {
                    // scan to matching ')'
                    let mut depth = 0i32;
                    let mut i = self.pos + 1;
                    let mut found = false;
                    while i < self.tokens.len() {
                        match &self.tokens[i].tok {
                            Tok::Punct(s) if s == "(" => depth += 1,
                            Tok::Punct(s) if s == ")" => {
                                depth -= 1;
                                if depth == 0 {
                                    found = matches!(self.tokens.get(i + 1).map(|t| &t.tok), Some(Tok::Punct(s)) if s == "=>" || s == ":");
                                    break;
                                }
                            }
                            Tok::Eof => break,
                            _ => {}
                        }
                        i += 1;
                    }
                    found
                }
                _ => false,
            };
            if plausible {
                is_async = true;
                self.bump();
            }
        }
        // Single-ident arrow.
        if let Tok::Ident(name) = self.cur().clone() {
            if !matches!(name.as_str(), "function" | "class" | "new" | "typeof" | "delete" | "void" | "yield" | "await" | "async" | "return" | "if" | "for" | "while" | "switch" | "catch" | "throw") {
                if matches!(self.peek(1), Tok::Punct(p) if p == "=>") {
                    self.bump();
                    self.bump();
                    let body = self.parse_arrow_body()?;
                    return Ok(Some(Expr::Func {
                        params: vec![Param {
                            pattern: Pattern::Ident(name),
                            default: None,
                        }],
                        body,
                        is_generator: false,
                        is_async,
                        name: None,
                    }));
                }
                // `x: Type =>` single param annotated (rare)
                if matches!(self.peek(1), Tok::Punct(p) if p == ":") {
                    let save2 = self.pos;
                    self.bump();
                    self.bump();
                    let _ = self.skip_type();
                    if self.eat_punct("=>") {
                        let body = self.parse_arrow_body()?;
                        return Ok(Some(Expr::Func {
                            params: vec![Param {
                                pattern: Pattern::Ident(name),
                                default: None,
                            }],
                            body,
                            is_generator: false,
                            is_async,
                            name: None,
                        }));
                    }
                    self.pos = save2;
                }
            }
        }
        // Parenthesized params.
        if self.at_punct("(") {
            // Find matching ')' and check following token.
            let mut depth = 0i32;
            let mut i = self.pos;
            let mut close: Option<usize> = None;
            while i < self.tokens.len() {
                match &self.tokens[i].tok {
                    Tok::Punct(s) if s == "(" => depth += 1,
                    Tok::Punct(s) if s == ")" => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(i);
                            break;
                        }
                    }
                    Tok::Eof => break,
                    _ => {}
                }
                i += 1;
            }
            if let Some(close_index) = close {
                let after = self.tokens.get(close_index + 1).map(|t| &t.tok);
                let is_arrow = match after {
                    Some(Tok::Punct(s)) if s == "=>" => true,
                    Some(Tok::Punct(s)) if s == ":" => {
                        // return-type annotation then `=>`: scan ahead
                        let mut j = close_index + 1;
                        let mut d_angle = 0i32;
                        let mut d_brack = 0i32;
                        let mut result = false;
                        while j < self.tokens.len() {
                            match &self.tokens[j].tok {
                                Tok::Punct(s) if s == "<" => d_angle += 1,
                                Tok::Punct(s) if s == ">" => d_angle -= 1,
                                Tok::Punct(s) if matches!(s.as_str(), "[" | "(" | "{") => d_brack += 1,
                                Tok::Punct(s) if matches!(s.as_str(), "]" | ")" | "}") => {
                                    if d_brack == 0 {
                                        break;
                                    }
                                    d_brack -= 1;
                                }
                                Tok::Punct(s) if s == "=>" && d_angle == 0 && d_brack == 0 => {
                                    result = true;
                                    break;
                                }
                                Tok::Eof => break,
                                _ => {}
                            }
                            j += 1;
                        }
                        result
                    }
                    _ => false,
                };
                if is_arrow {
                    let params = self.parse_params()?;
                    self.skip_type_if_colon()?;
                    self.expect_punct("=>")?;
                    let body = self.parse_arrow_body()?;
                    return Ok(Some(Expr::Func {
                        params,
                        body,
                        is_generator: false,
                        is_async,
                        name: None,
                    }));
                }
            }
        }
        self.pos = saved;
        Ok(None)
    }

    fn parse_arrow_body(&mut self) -> Result<Body, String> {
        if self.at_punct("{") {
            Ok(Body::Block(self.parse_block_statements()?))
        } else {
            Ok(Body::Expr(Box::new(self.parse_assignment_expr()?)))
        }
    }

    fn parse_conditional(&mut self) -> Result<Expr, String> {
        let expr = self.parse_binary(0)?;
        if self.eat_punct("?") {
            let then = self.parse_assignment_expr()?;
            self.expect_punct(":")?;
            let otherwise = self.parse_assignment_expr()?;
            return Ok(Expr::Conditional(
                Box::new(expr),
                Box::new(then),
                Box::new(otherwise),
            ));
        }
        Ok(expr)
    }

    fn binary_op(&self) -> Option<(String, u8, bool)> {
        // (operator, precedence, logical)
        match self.cur() {
            Tok::Punct(p) => {
                let known: Option<(u8, bool)> = match p.as_str() {
                    "??" => Some((1, true)),
                    "||" => Some((2, true)),
                    "&&" => Some((3, true)),
                    "|" => Some((4, false)),
                    "^" => Some((5, false)),
                    "&" => Some((6, false)),
                    "==" | "!=" | "===" | "!==" => Some((7, false)),
                    "<" | ">" | "<=" | ">=" => Some((8, false)),
                    "<<" | ">>" | ">>>" => Some((9, false)),
                    "+" | "-" => Some((10, false)),
                    "*" | "/" | "%" => Some((11, false)),
                    "**" => Some((12, false)),
                    _ => None,
                };
                known.map(|(prec, logical)| (p.clone(), prec, logical))
            }
            Tok::Ident(w) if w == "in" || w == "instanceof" => Some((w.clone(), 8, false)),
            _ => None,
        }
    }

    fn parse_binary(&mut self, min_prec: u8) -> Result<Expr, String> {
        let mut left = self.parse_unary()?;
        loop {
            let Some((op, prec, logical)) = self.binary_op() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.bump();
            let next_min = if op == "**" { prec } else { prec + 1 };
            let right = self.parse_binary(next_min)?;
            left = if logical {
                Expr::Logical(op, Box::new(left), Box::new(right))
            } else {
                Expr::Binary(op, Box::new(left), Box::new(right))
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.at_ident("yield") {
            self.bump();
            let delegate = self.eat_punct("*");
            // Operand is an assignment expression; `yield` alone yields undefined.
            if self.at_punct(";")
                || self.at_punct(",")
                || self.at_punct(")")
                || self.at_punct("]")
                || self.at_punct("}")
                || matches!(self.cur(), Tok::Eof)
            {
                return Ok(Expr::Yield(Box::new(Expr::Lit(Value::Undefined)), delegate));
            }
            let operand = self.parse_assignment_expr()?;
            return Ok(Expr::Yield(Box::new(operand), delegate));
        }
        if self.at_ident("await") {
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::Await(Box::new(operand)));
        }
        if self.at_ident("typeof") || self.at_ident("void") || self.at_ident("delete") {
            let op = match self.cur().clone() {
                Tok::Ident(s) => s,
                _ => unreachable!(),
            };
            self.bump();
            let operand = self.parse_unary()?;
            return Ok(Expr::Unary(op, Box::new(operand)));
        }
        if let Tok::Punct(p) = self.cur() {
            if matches!(p.as_str(), "!" | "~" | "-" | "+" | "++" | "--") {
                let op = p.clone();
                let prefix = op == "++" || op == "--";
                self.bump();
                let operand = self.parse_unary()?;
                if prefix {
                    return Ok(Expr::Update(op, true, Box::new(operand)));
                }
                return Ok(Expr::Unary(op, Box::new(operand)));
            }
        }
        let primary = self.parse_primary()?;
        self.parse_postfix(primary)
    }

    fn parse_postfix(&mut self, mut expr: Expr) -> Result<Expr, String> {
        loop {
            if self.at_punct(".") {
                self.bump();
                let name = match self.cur().clone() {
                    Tok::Ident(s) => {
                        self.bump();
                        s
                    }
                    Tok::Num(n) => {
                        self.bump();
                        js_num_string(n)
                    }
                    _ => return Err(format!("line {}: expected a property name", self.cur_line())),
                };
                expr = Expr::Member {
                    object: Box::new(expr),
                    prop: Box::new(Expr::Lit(Value::Str(name))),
                    computed: false,
                    optional: false,
                };
                continue;
            }
            if self.at_punct("?.") {
                self.bump();
                if self.at_punct("(") {
                    let args = self.parse_call_args()?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        optional: true,
                    };
                    continue;
                }
                if self.at_punct("[") {
                    self.bump();
                    let prop = self.parse_expression()?;
                    self.expect_punct("]")?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        prop: Box::new(prop),
                        computed: true,
                        optional: true,
                    };
                    continue;
                }
                let name = self.expect_ident()?;
                expr = Expr::Member {
                    object: Box::new(expr),
                    prop: Box::new(Expr::Lit(Value::Str(name))),
                    computed: false,
                    optional: true,
                };
                continue;
            }
            if self.at_punct("[") {
                self.bump();
                let prop = self.parse_expression()?;
                self.expect_punct("]")?;
                expr = Expr::Member {
                    object: Box::new(expr),
                    prop: Box::new(prop),
                    computed: true,
                    optional: false,
                };
                continue;
            }
            if self.at_punct("(") {
                // Generic call `foo<T>(...)`: `<` right after a callee name
                // or member, followed by `(`, is type arguments when what
                // follows the matching `>` is `(`.
                let args = self.parse_call_args()?;
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args,
                    optional: false,
                };
                continue;
            }
            if self.at_punct("<")
                && matches!(expr, Expr::Ident(_) | Expr::Member { .. })
            {
                // Possible generic arguments: scan ahead.
                let saved = self.pos;
                if self.skip_generics().is_ok() && self.at_punct("(") {
                    let args = self.parse_call_args()?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        optional: false,
                    };
                    continue;
                }
                self.pos = saved;
            }
            if self.at_punct("!") {
                // Non-null assertion (but not `!=` which lexes as one token).
                self.bump();
                continue;
            }
            if self.at_punct("++") || self.at_punct("--") {
                let op = match self.cur().clone() {
                    Tok::Punct(s) => s,
                    _ => unreachable!(),
                };
                self.bump();
                expr = Expr::Update(op, false, Box::new(expr));
                continue;
            }
            if self.at_punct("`") || matches!(self.cur(), Tok::Template(_)) {
                // Tagged template: treat the template text as the single arg.
                let template = self.parse_unary()?;
                expr = Expr::Call {
                    callee: Box::new(expr),
                    args: vec![template],
                    optional: false,
                };
                continue;
            }
            break;
        }
        Ok(expr)
    }

    fn parse_call_args(&mut self) -> Result<Vec<Expr>, String> {
        self.expect_punct("(")?;
        let mut args = Vec::new();
        while !self.at_punct(")") {
            if self.eat_punct("...") {
                let value = self.parse_assignment_expr()?;
                args.push(Expr::Spread(Box::new(value)));
            } else {
                args.push(self.parse_assignment_expr()?);
            }
            if !self.eat_punct(",") {
                break;
            }
        }
        self.expect_punct(")")?;
        Ok(args)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.cur().clone() {
            Tok::Num(n) => {
                self.bump();
                Ok(Expr::Lit(Value::Num(n)))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Expr::Lit(Value::Str(s)))
            }
            Tok::Template(parts) => {
                self.bump();
                Ok(Expr::Template(parts))
            }
            Tok::Regex(pattern, flags) => {
                self.bump();
                Ok(Expr::Regex(pattern, flags))
            }
            Tok::Ident(name) => match name.as_str() {
                "true" => {
                    self.bump();
                    Ok(Expr::Lit(Value::Bool(true)))
                }
                "false" => {
                    self.bump();
                    Ok(Expr::Lit(Value::Bool(false)))
                }
                "null" => {
                    self.bump();
                    Ok(Expr::Lit(Value::Null))
                }
                "undefined" => {
                    self.bump();
                    Ok(Expr::Lit(Value::Undefined))
                }
                "this" => {
                    self.bump();
                    Ok(Expr::This)
                }
                "function" => self.parse_function_expr(false, None),
                "async" => {
                    if matches!(self.peek(1), Tok::Ident(s) if s == "function") {
                        self.bump();
                        self.parse_function_expr(true, None)
                    } else {
                        self.bump();
                        Ok(Expr::Ident(name))
                    }
                }
                "new" => {
                    self.bump();
                    let primary = self.parse_primary()?;
                    let callee = self.parse_postfix(primary)?;
                    let args = if self.at_punct("(") {
                        self.parse_call_args()?
                    } else {
                        Vec::new()
                    };
                    Ok(Expr::New {
                        callee: Box::new(callee),
                        args,
                    })
                }
                _ => {
                    self.bump();
                    Ok(Expr::Ident(name))
                }
            },
            Tok::Punct(p) if p == "(" => {
                self.bump();
                if self.at_punct(")") {
                    self.bump();
                    return Ok(Expr::Lit(Value::Undefined));
                }
                let expr = self.parse_expression()?;
                self.expect_punct(")")?;
                Ok(expr)
            }
            Tok::Punct(p) if p == "[" => {
                self.bump();
                let mut elems = Vec::new();
                while !self.at_punct("]") {
                    if self.eat_punct(",") {
                        elems.push(ArrayElem::Hole);
                        continue;
                    }
                    if self.eat_punct("...") {
                        let value = self.parse_assignment_expr()?;
                        elems.push(ArrayElem::Spread(value));
                    } else {
                        elems.push(ArrayElem::Expr(self.parse_assignment_expr()?));
                    }
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("]")?;
                Ok(Expr::Array(elems))
            }
            Tok::Punct(p) if p == "{" => {
                self.bump();
                let mut props = Vec::new();
                while !self.at_punct("}") {
                    if self.eat_punct("...") {
                        let value = self.parse_assignment_expr()?;
                        props.push(ObjectProp::Spread(value));
                    } else {
                        // get/set/method/async modifiers.
                        let mut is_method = false;
                        let prop_name = match self.cur().clone() {
                            Tok::Ident(s) => {
                                self.bump();
                                if (s == "get" || s == "set" || s == "async")
                                    && matches!(self.cur(), Tok::Ident(_) | Tok::Str(_))
                                {
                                    match self.bump().tok {
                                        Tok::Ident(n) => {
                                            is_method = true;
                                            n
                                        }
                                        Tok::Str(n) => {
                                            is_method = true;
                                            n
                                        }
                                        _ => s,
                                    }
                                } else {
                                    s
                                }
                            }
                            Tok::Str(s) => {
                                self.bump();
                                s
                            }
                            Tok::Num(n) => {
                                self.bump();
                                js_num_string(n)
                            }
                            Tok::Punct(p) if p == "[" => {
                                self.bump();
                                let _key_expr = self.parse_expression()?;
                                self.expect_punct("]")?;
                                // Computed keys are evaluated dynamically at
                                // runtime only through Method entries; a plain
                                // computed key-value pair loses the key expr.
                                // Encode as a method-like entry is wrong, so
                                // keep the literal key empty.
                                String::new()
                            }
                            _ => {
                                return Err(format!(
                                    "line {}: expected an object key",
                                    self.cur_line()
                                ));
                            }
                        };
                        if self.at_punct("(") || self.at_punct("<") {
                            if self.at_punct("<") {
                                self.skip_generics()?;
                            }
                            let params = self.parse_params()?;
                            self.skip_type_if_colon()?;
                            let body = self.parse_block_statements()?;
                            let method_name = prop_name.clone();
                            props.push(ObjectProp::Method(
                                prop_name,
                                Expr::Func {
                                    params,
                                    body: Body::Block(body),
                                    is_generator: false,
                                    is_async: is_method,
                                    name: Some(method_name),
                                },
                            ));
                        } else if self.eat_punct(":") {
                            let value = self.parse_assignment_expr()?;
                            props.push(ObjectProp::KeyValue(prop_name, value));
                        } else {
                            // Shorthand `{ x }` or `{ x = default }`.
                            let target = Expr::Ident(prop_name.clone());
                            let value = if self.eat_punct("=") {
                                let default = self.parse_assignment_expr()?;
                                Expr::Conditional(
                                    Box::new(Expr::Binary(
                                        "!==".to_string(),
                                        Box::new(target.clone()),
                                        Box::new(Expr::Lit(Value::Undefined)),
                                    )),
                                    Box::new(target),
                                    Box::new(default),
                                )
                            } else {
                                target
                            };
                            props.push(ObjectProp::KeyValue(prop_name, value));
                        }
                    }
                    if !self.eat_punct(",") {
                        break;
                    }
                }
                self.expect_punct("}")?;
                Ok(Expr::Object(props))
            }
            Tok::Punct(p) if p == "<" => {
                // Generic arrow `<T>(x) => ...` in .ts files.
                let saved = self.pos;
                if self.skip_generics().is_ok() {
                    if let Some(arrow) = self.try_parse_arrow(false)? {
                        return Ok(arrow);
                    }
                }
                self.pos = saved;
                Err(format!("line {}: unexpected \"<\"", self.cur_line()))
            }
            other => Err(format!(
                "line {}: unexpected {}",
                self.cur_line(),
                describe(&other)
            )),
        }
    }
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Eof => "end of input".to_string(),
        Tok::Ident(s) => format!("`{s}`"),
        Tok::Num(n) => js_num_string(*n),
        Tok::Str(s) => format!("\"{s}\""),
        Tok::Punct(p) => format!("\"{p}\""),
        Tok::Template(_) => "a template literal".to_string(),
        Tok::Regex(p, _) => format!("/{p}/"),
    }
}

fn expr_to_pattern(expr: Expr) -> Pattern {
    match expr {
        Expr::Ident(name) => Pattern::Ident(name),
        Expr::Member { .. } => Pattern::Member(Box::new(expr)),
        _ => Pattern::Ident(String::new()),
    }
}

// ---------------------------------------------------------------------------
// Interpreter
// ---------------------------------------------------------------------------

fn builtin(name: &str) -> Value {
    Value::Builtin(name.to_string())
}

fn host_closure(op: &str, captured: Vec<Value>) -> Value {
    Value::HostClosure {
        op: op.to_string(),
        captured,
    }
}

fn effect_host(op: &str, args: Vec<Value>) -> Value {
    Value::Effect(Arc::new(Effect::Host {
        op: op.to_string(),
        args,
    }))
}

fn prim(kind: &str, fields: Vec<Value>) -> Value {
    Value::Effect(Arc::new(Effect::Prim(Arc::new(PrimCall {
        kind: kind.to_string(),
        fields,
    }))))
}

fn obj_get_str(value: &Value, key: &str) -> Option<String> {
    match value.get(key) {
        Value::Str(s) => Some(s),
        _ => None,
    }
}

fn check_options(
    what: &str,
    options: &Value,
    allowed: &[&str],
) -> IResult<()> {
    if matches!(options, Value::Undefined | Value::Null) {
        return Ok(());
    }
    let Some(props) = options.as_object_props() else {
        return Ok(());
    };
    let unknown: Vec<String> = props
        .iter()
        .map(|(k, _)| k.clone())
        .filter(|k| !allowed.contains(&k.as_str()))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let listed = |keys: &[String]| {
        keys.iter()
            .map(|k| format!("`{k}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(Flow::Die(format!(
        "{what} does not take {}. It takes {}.",
        listed(&unknown),
        listed(&allowed.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    )))
}

fn option_some(value: Value) -> Value {
    Value::obj(vec![
        ("_tag".to_string(), Value::Str("Some".to_string())),
        ("value".to_string(), value),
    ])
}

fn option_none() -> Value {
    Value::obj(vec![("_tag".to_string(), Value::Str("None".to_string()))])
}

fn is_option_none(value: &Value) -> bool {
    matches!(value.get("_tag"), Value::Str(ref s) if s == "None")
}

fn is_option_some(value: &Value) -> bool {
    matches!(value.get("_tag"), Value::Str(ref s) if s == "Some")
}

fn undefined_or_null(value: &Value) -> bool {
    matches!(value, Value::Undefined | Value::Null)
}

fn json_text(value: &Value) -> String {
    value
        .to_json()
        .map(|j| j.to_string())
        .unwrap_or_else(|_| "null".to_string())
}

/// Evaluate an expression. `this` is the receiver for method bodies.
fn eval<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    expr: &'a Expr,
) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        ctx.tick()?;
        match expr {
            Expr::Lit(value) => Ok(value.clone()),
            Expr::Ident(name) => match env.get(name) {
                Some(value) => Ok(value),
                None => Err(Flow::Throw(err_obj(
                    format!("{name} is not defined"),
                    "ReferenceError",
                ))),
            },
            Expr::This => Ok(this.clone()),
            Expr::Template(parts) => {
                let mut out = String::new();
                for part in parts {
                    match part {
                        TplPart::Text(text) => out.push_str(text),
                        TplPart::Expr(source) => {
                            let mut parser =
                                Parser::new(lex_all(source).map_err(Flow::Die)?);
                            let inner = parser.parse_expression().map_err(Flow::Die)?;
                            let value = eval(ctx, env, this, &inner).await?;
                            out.push_str(&value.js_string());
                        }
                    }
                }
                Ok(Value::Str(out))
            }
            Expr::Regex(pattern, flags) => Ok(Value::Regex(pattern.clone(), flags.clone())),
            Expr::Array(elems) => {
                let mut out: Vec<Value> = Vec::new();
                for elem in elems {
                    match elem {
                        ArrayElem::Hole => out.push(Value::Undefined),
                        ArrayElem::Expr(e) => out.push(eval(ctx, env, this, e).await?),
                        ArrayElem::Spread(e) => {
                            let value = eval(ctx, env, this, e).await?;
                            collect_iterable(ctx, &value).await?
                                .into_iter()
                                .for_each(|v| out.push(v));
                        }
                    }
                }
                Ok(Value::Array(Arc::new(Mutex::new(out))))
            }
            Expr::Object(props) => {
                let object = Value::Object(Arc::new(Mutex::new(Vec::new())));
                for prop in props {
                    match prop {
                        ObjectProp::KeyValue(key, e) => {
                            let value = eval(ctx, env, this, e).await?;
                            object.set_prop(key, value);
                        }
                        ObjectProp::Spread(e) => {
                            let value = eval(ctx, env, this, e).await?;
                            if let Some(entries) = value.as_object_props() {
                                for (key, entry) in entries {
                                    object.set_prop(&key, entry);
                                }
                            } else if let Value::Array(items) = &value {
                                if let Ok(items) = items.lock() {
                                    for (index, entry) in items.iter().enumerate() {
                                        object.set_prop(&index.to_string(), entry.clone());
                                    }
                                }
                            }
                        }
                        ObjectProp::Method(name, e) => {
                            let value = eval(ctx, env, this, e).await?;
                            object.set_prop(name, value);
                        }
                    }
                }
                Ok(object)
            }
            Expr::Member {
                object,
                prop,
                computed,
                optional,
            } => {
                let target = eval(ctx, env, this, object).await?;
                if *optional && matches!(target, Value::Null | Value::Undefined) {
                    return Ok(Value::Undefined);
                }
                let key_value = if *computed {
                    eval(ctx, env, this, prop).await?
                } else {
                    eval(ctx, env, this, prop).await?
                };
                let key = match &key_value {
                    Value::Str(s) => s.clone(),
                    other => other.js_string(),
                };
                Ok(member_get(&target, &key))
            }
            Expr::Call {
                callee,
                args,
                optional,
            } => eval_call(ctx, env, this, callee, args, *optional).await,
            Expr::New { callee, args } => {
                let evaluated_args = eval_args(ctx, env, this, args).await?;
                let target = eval(ctx, env, this, callee).await?;
                construct(ctx, &target, &evaluated_args).await
            }
            Expr::Func {
                params,
                body,
                is_generator,
                is_async,
                name,
            } => Ok(Value::Closure(Arc::new(Closure {
                params: params.clone(),
                body: body.clone(),
                env: env.clone(),
                is_generator: *is_generator,
                name: name.clone(),
            }))),
            Expr::Unary(op, operand) => {
                match op.as_str() {
                    "typeof" => {
                        // typeof on an undeclared name must not throw.
                        if let Expr::Ident(name) = operand.as_ref() {
                            if env.get(name).is_none() {
                                return Ok(Value::Str("undefined".to_string()));
                            }
                        }
                        let value = eval(ctx, env, this, operand).await?;
                        Ok(Value::Str(value.type_of().to_string()))
                    }
                    "void" => {
                        let _ = eval(ctx, env, this, operand).await?;
                        Ok(Value::Undefined)
                    }
                    "delete" => {
                        let _ = eval(ctx, env, this, operand).await?;
                        Ok(Value::Bool(true))
                    }
                    "!" => {
                        let value = eval(ctx, env, this, operand).await?;
                        Ok(Value::Bool(!value.truthy()))
                    }
                    "~" => {
                        let value = eval(ctx, env, this, operand).await?;
                        Ok(Value::Num(!(to_number(&value) as i64) as f64))
                    }
                    "-" => {
                        let value = eval(ctx, env, this, operand).await?;
                        Ok(Value::Num(-to_number(&value)))
                    }
                    "+" => {
                        let value = eval(ctx, env, this, operand).await?;
                        Ok(Value::Num(to_number(&value)))
                    }
                    _ => Err(Flow::Die(format!("unsupported unary operator {op}"))),
                }
            }
            Expr::Binary(op, left, right) => {
                let a = eval(ctx, env, this, left).await?;
                let b = eval(ctx, env, this, right).await?;
                binary_op(op, &a, &b)
            }
            Expr::Logical(op, left, right) => match op.as_str() {
                "&&" => {
                    let a = eval(ctx, env, this, left).await?;
                    if !a.truthy() {
                        Ok(a)
                    } else {
                        eval(ctx, env, this, right).await
                    }
                }
                "||" => {
                    let a = eval(ctx, env, this, left).await?;
                    if a.truthy() {
                        Ok(a)
                    } else {
                        eval(ctx, env, this, right).await
                    }
                }
                "??" => {
                    let a = eval(ctx, env, this, left).await?;
                    if matches!(a, Value::Null | Value::Undefined) {
                        eval(ctx, env, this, right).await
                    } else {
                        Ok(a)
                    }
                }
                _ => Err(Flow::Die(format!("unsupported logical operator {op}"))),
            },
            Expr::Conditional(cond, then, otherwise) => {
                let value = eval(ctx, env, this, cond).await?;
                if value.truthy() {
                    eval(ctx, env, this, then).await
                } else {
                    eval(ctx, env, this, otherwise).await
                }
            }
            Expr::Assign(op, target, value_expr) => {
                if op == "=" {
                    let value = eval(ctx, env, this, value_expr).await?;
                    assign_target(ctx, env, this, target, value.clone()).await?;
                    return Ok(value);
                }
                let current = eval(ctx, env, this, target).await?;
                let rhs = eval(ctx, env, this, value_expr).await?;
                let combined = match op.as_str() {
                    "+=" => binary_op("+", &current, &rhs)?,
                    "-=" => binary_op("-", &current, &rhs)?,
                    "*=" => binary_op("*", &current, &rhs)?,
                    "/=" => binary_op("/", &current, &rhs)?,
                    "%=" => binary_op("%", &current, &rhs)?,
                    "**=" => binary_op("**", &current, &rhs)?,
                    "&&=" => {
                        if current.truthy() {
                            rhs
                        } else {
                            current
                        }
                    }
                    "||=" => {
                        if current.truthy() {
                            current
                        } else {
                            rhs
                        }
                    }
                    "??=" => {
                        if matches!(current, Value::Null | Value::Undefined) {
                            rhs
                        } else {
                            current
                        }
                    }
                    _ => binary_op(op.trim_end_matches('='), &current, &rhs)?,
                };
                assign_target(ctx, env, this, target, combined.clone()).await?;
                Ok(combined)
            }
            Expr::Update(op, prefix, target) => {
                let current = eval(ctx, env, this, target).await?;
                let next = Value::Num(to_number(&current) + if op == "++" { 1.0 } else { -1.0 });
                assign_target(ctx, env, this, target, next.clone()).await?;
                Ok(if *prefix { next } else { current })
            }
            Expr::Yield(operand, _delegate) => {
                if ctx.gen_depth.lock().map(|d| *d).unwrap_or(0) == 0 {
                    return Err(Flow::Throw(err_obj(
                        "yield used outside a generator function",
                        "SyntaxError",
                    )));
                }
                let value = eval(ctx, env, this, operand).await?;
                let result = match &value {
                    Value::Effect(effect) => exec_effect(ctx, effect).await?,
                    Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await?,
                    other => other.clone(),
                };
                if let Ok(Some(sink)) = ctx.collect_yields.lock().map(|g| g.clone()) {
                    if let Ok(mut values) = sink.lock() {
                        values.push(result.clone());
                    }
                }
                Ok(result)
            }
            Expr::Await(operand) => {
                let value = eval(ctx, env, this, operand).await?;
                match &value {
                    Value::Effect(effect) => exec_effect(ctx, effect).await,
                    Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await,
                    other => Ok(other.clone()),
                }
            }
            Expr::Sequence(items) => {
                let mut last = Value::Undefined;
                for item in items {
                    last = eval(ctx, env, this, item).await?;
                }
                Ok(last)
            }
            Expr::Spread(inner) => eval(ctx, env, this, inner).await,
        }
    })
}

fn to_number(value: &Value) -> f64 {
    match value {
        Value::Num(n) => *n,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Null => 0.0,
        Value::Str(s) => s.trim().parse::<f64>().unwrap_or(f64::NAN),
        Value::Date(ms) => *ms as f64,
        Value::Array(items) => {
            let len = items.lock().map(|i| i.len()).unwrap_or(0);
            if len == 1 {
                to_number(&value.get("0"))
            } else if len == 0 {
                0.0
            } else {
                f64::NAN
            }
        }
        _ => f64::NAN,
    }
}

fn binary_op(op: &str, a: &Value, b: &Value) -> IResult<Value> {
    Ok(match op {
        "===" => Value::Bool(strict_eq(a, b)),
        "!==" => Value::Bool(!strict_eq(a, b)),
        "==" => Value::Bool(loose_eq(a, b)),
        "!=" => Value::Bool(!loose_eq(a, b)),
        "+" => {
            if matches!(a, Value::Str(_)) || matches!(b, Value::Str(_)) {
                Value::Str(format!("{}{}", a.js_string(), b.js_string()))
            } else {
                Value::Num(to_number(a) + to_number(b))
            }
        }
        "-" => Value::Num(to_number(a) - to_number(b)),
        "*" => Value::Num(to_number(a) * to_number(b)),
        "/" => Value::Num(to_number(a) / to_number(b)),
        "%" => Value::Num(to_number(a) % to_number(b)),
        "**" => Value::Num(to_number(a).powf(to_number(b))),
        "<" | ">" | "<=" | ">=" => {
            let ordered = compare_values(a, b);
            let result = match ordered {
                None => false,
                Some(std::cmp::Ordering::Less) => matches!(op, "<" | "<="),
                Some(std::cmp::Ordering::Equal) => matches!(op, "<=" | ">="),
                Some(std::cmp::Ordering::Greater) => matches!(op, ">" | ">="),
            };
            Value::Bool(result)
        }
        "&" => Value::Num((to_number(a) as i64 & to_number(b) as i64) as f64),
        "|" => Value::Num((to_number(a) as i64 | to_number(b) as i64) as f64),
        "^" => Value::Num((to_number(a) as i64 ^ to_number(b) as i64) as f64),
        "<<" => Value::Num(((to_number(a) as i64) << (to_number(b) as u32 & 31)) as f64),
        ">>" => Value::Num(((to_number(a) as i64) >> (to_number(b) as u32 & 31)) as f64),
        ">>>" => Value::Num(
            (((to_number(a) as u64) >> (to_number(b) as u32 & 31)) & 0xFFFF_FFFF) as f64,
        ),
        "in" => {
            let key = b.js_string();
            Value::Bool(match a {
                Value::Object(_) | Value::Array(_) => !matches!(a.get(&key), Value::Undefined)
                    || a.as_object_props()
                        .is_some_and(|props| props.iter().any(|(k, _)| k == &key)),
                _ => false,
            })
        }
        "instanceof" => Value::Bool(match b {
            Value::Builtin(name) => matches!(
                (name.as_str(), a),
                ("Array", Value::Array(_))
                    | ("Date", Value::Date(_))
                    | ("Map", Value::Map(_))
                    | ("Set", Value::Set(_))
                    | ("Error", Value::Error { .. })
                    | ("String", Value::Str(_))
                    | ("Number", Value::Num(_))
                    | ("Boolean", Value::Bool(_))
            ),
            _ => false,
        }),
        _ => return Err(Flow::Die(format!("unsupported operator {op}"))),
    })
}

fn loose_eq(a: &Value, b: &Value) -> bool {
    if strict_eq(a, b) {
        return true;
    }
    let a_nullish = matches!(a, Value::Null | Value::Undefined);
    let b_nullish = matches!(b, Value::Null | Value::Undefined);
    if a_nullish && b_nullish {
        return true;
    }
    if a_nullish || b_nullish {
        return false;
    }
    match (a, b) {
        (Value::Num(_), Value::Str(_)) | (Value::Str(_), Value::Num(_)) => {
            to_number(a) == to_number(b)
        }
        (Value::Bool(_), _) | (_, Value::Bool(_)) => to_number(a) == to_number(b),
        _ => false,
    }
}

fn compare_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        _ => {
            let (x, y) = (to_number(a), to_number(b));
            if x.is_nan() || y.is_nan() {
                None
            } else {
                x.partial_cmp(&y)
            }
        }
    }
}

fn member_get(target: &Value, key: &str) -> Value {
    match target {
        Value::Null | Value::Undefined => Value::Undefined,
        Value::Effect(_) if key == "pipe" => builtin("Effect.pipeMethod"),
        Value::Schema(_) if key == "pipe" => builtin("Schema.pipeMethod"),
        Value::Schema(_) if key == "check" => builtin("Schema.checkMethod"),
        _ => target.get(key),
    }
}

async fn collect_iterable(ctx: &RunCtx, value: &Value) -> IResult<Vec<Value>> {
    match value {
        Value::Array(items) => Ok(items.lock().map(|i| i.clone()).unwrap_or_default()),
        Value::Str(s) => Ok(s.chars().map(|c| Value::Str(c.to_string())).collect()),
        Value::Set(items) => Ok(items.lock().map(|i| i.clone()).unwrap_or_default()),
        Value::Map(entries) => Ok(entries
            .lock()
            .map(|e| {
                e.iter()
                    .map(|(k, v)| {
                        Value::Array(Arc::new(Mutex::new(vec![k.clone(), v.clone()])))
                    })
                    .collect()
            })
            .unwrap_or_default()),
        Value::Generator(gen_obj) => {
            let sink = Arc::new(Mutex::new(Vec::new()));
            let previous = {
                let mut guard = ctx.collect_yields.lock().map_err(poison)?;
                guard.replace(sink.clone())
            };
            let result = drive_generator(ctx, gen_obj).await;
            {
                let mut guard = ctx.collect_yields.lock().map_err(poison)?;
                *guard = previous;
            }
            result?;
            Ok(sink.lock().map(|v| v.clone()).unwrap_or_default())
        }
        Value::Object(_) => {
            // `[Symbol.iterator]` objects are not modelled; a plain object
            // spread in an array literal is a TypeError in JS. Be lenient
            // and yield nothing so destructuring defaults apply.
            Ok(Vec::new())
        }
        _ => Err(Flow::Throw(err_obj(
            format!("{} is not iterable", value.js_string()),
            "TypeError",
        ))),
    }
}

fn poison<E>(_: E) -> Flow {
    Flow::Die("lock poisoned".to_string())
}

async fn eval_args<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    args: &'a [Expr],
) -> IResult<Vec<Value>> {
    let mut out = Vec::new();
    for arg in args {
        if let Expr::Spread(inner) = arg {
            let value = eval(ctx, env, this, inner).await?;
            out.extend(collect_iterable(ctx, &value).await?);
        } else {
            out.push(eval(ctx, env, this, arg).await?);
        }
    }
    Ok(out)
}

async fn assign_target(
    ctx: &RunCtx,
    env: &Arc<Env>,
    this: &Value,
    target: &Expr,
    value: Value,
) -> IResult<()> {
    match target {
        Expr::Ident(name) => {
            if env.assign(name, value.clone()) {
                Ok(())
            } else {
                // Sloppy-mode-ish fallback: declare in the current env so
                // workflow code assigning undeclared names still works.
                env.declare(name, value);
                Ok(())
            }
        }
        Expr::Member {
            object,
            prop,
            computed,
            ..
        } => {
            let target_value = eval(ctx, env, this, object).await?;
            let key_value = eval(ctx, env, this, prop).await?;
            let key = match &key_value {
                Value::Str(s) => s.clone(),
                other => other.js_string(),
            };
            let _ = computed;
            target_value.set_prop(&key, value);
            Ok(())
        }
        _ => Err(Flow::Throw(err_obj(
            "Invalid assignment target".to_string(),
            "SyntaxError",
        ))),
    }
}

fn bind_pattern<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    pattern: &'a Pattern,
    value: &'a Value,
    declare_var: bool,
) -> BoxFut<'a, IResult<()>> {
    Box::pin(async move {
        match pattern {
            Pattern::Ident(name) => {
                if !name.is_empty() {
                    if declare_var {
                        env.declare_var(name, value.clone());
                    } else {
                        env.declare(name, value.clone());
                    }
                }
                Ok(())
            }
            Pattern::Rest(inner) => bind_pattern(ctx, env, this, inner, value, declare_var).await,
            Pattern::Default(inner, default) => {
                let actual = if matches!(value, Value::Undefined) {
                    eval_in_env(ctx, env, this, default).await?
                } else {
                    value.clone()
                };
                bind_pattern(ctx, env, this, inner, &actual, declare_var).await
            }
            Pattern::Object(props) => {
                let mut used: HashSet<String> = HashSet::new();
                for prop in props {
                    if prop.key == "..." {
                        let rest_props: Vec<(String, Value)> = value
                            .as_object_props()
                            .unwrap_or_default()
                            .into_iter()
                            .filter(|(k, _)| !used.contains(k))
                            .collect();
                        let rest = Value::obj(rest_props);
                        bind_pattern(ctx, env, this, &prop.target, &rest, declare_var).await?;
                        continue;
                    }
                    used.insert(prop.key.clone());
                    let field = member_get(value, &prop.key);
                    bind_pattern(ctx, env, this, &prop.target, &field, declare_var).await?;
                }
                Ok(())
            }
            Pattern::Array(items, rest) => {
                let values = collect_iterable(ctx, value).await.unwrap_or_default();
                for (index, item) in items.iter().enumerate() {
                    if let Some(item) = item {
                        let entry = values.get(index).cloned().unwrap_or(Value::Undefined);
                        bind_pattern(ctx, env, this, item, &entry, declare_var).await?;
                    }
                }
                if let Some(rest) = rest {
                    let tail: Vec<Value> = values
                        .into_iter()
                        .skip(items.len())
                        .collect();
                    let arr = Value::Array(Arc::new(Mutex::new(tail)));
                    bind_pattern(ctx, env, this, rest, &arr, declare_var).await?;
                }
                Ok(())
            }
            Pattern::Member(_) => Ok(()),
        }
    })
}

fn eval_in_env<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    expr: &'a Expr,
) -> BoxFut<'a, IResult<Value>> {
    eval(ctx, env, this, expr)
}

fn assign_pattern<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    pattern: &'a Pattern,
    value: &'a Value,
) -> BoxFut<'a, IResult<()>> {
    Box::pin(async move {
    match pattern {
        Pattern::Ident(name) => {
            if env.assign(name, value.clone()) {
                Ok(())
            } else {
                env.declare(name, value.clone());
                Ok(())
            }
        }
        Pattern::Default(inner, _) => assign_pattern(ctx, env, this, inner, value).await,
        Pattern::Object(props) => {
            for prop in props {
                if prop.key != "..." {
                    let field = member_get(value, &prop.key);
                    assign_pattern(ctx, env, this, &prop.target, &field).await?;
                }
            }
            Ok(())
        }
        Pattern::Array(items, rest) => {
            let values = collect_iterable(ctx, value).await.unwrap_or_default();
            for (index, item) in items.iter().enumerate() {
                if let Some(item) = item {
                    let entry = values.get(index).cloned().unwrap_or(Value::Undefined);
                    assign_pattern(ctx, env, this, item, &entry).await?;
                }
            }
            if let Some(rest) = rest {
                let tail = Value::Array(Arc::new(Mutex::new(
                    values.into_iter().skip(items.len()).collect(),
                )));
                assign_pattern(ctx, env, this, rest, &tail).await?;
            }
            Ok(())
        }
        Pattern::Rest(inner) => assign_pattern(ctx, env, this, inner, value).await,
        Pattern::Member(expr) => assign_target(ctx, env, this, expr, value.clone()).await,
    }
    })
}

// Statements -----------------------------------------------------------------

fn exec_stmts<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    stmts: &'a [Stmt],
) -> BoxFut<'a, IResult<()>> {
    Box::pin(async move {
        // Hoist function declarations in this block.
        for stmt in stmts {
            if let Stmt::FuncDecl {
                name,
                params,
                body,
                is_generator,
                ..
            } = stmt
            {
                if !name.is_empty() {
                    let value = Value::Closure(Arc::new(Closure {
                        params: params.clone(),
                        body: Body::Block(body.clone()),
                        env: env.clone(),
                        is_generator: *is_generator,
                        name: Some(name.clone()),
                    }));
                    env.declare(name, value);
                }
            }
        }
        for stmt in stmts {
            exec_stmt(ctx, env, this, stmt).await?;
        }
        Ok(())
    })
}

fn exec_block<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    stmts: &'a [Stmt],
) -> BoxFut<'a, IResult<()>> {
    Box::pin(async move {
        let child = Env::new(Some(env.clone()), false);
        exec_stmts(ctx, &child, this, stmts).await
    })
}

fn exec_stmt<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    stmt: &'a Stmt,
) -> BoxFut<'a, IResult<()>> {
    Box::pin(async move {
        ctx.tick()?;
        match stmt {
            Stmt::Empty => Ok(()),
            Stmt::Block(stmts) => exec_block(ctx, env, this, stmts).await,
            Stmt::VarDecl(decls, _) => {
                for (pattern, init) in decls {
                    let value = match init {
                        Some(e) => eval(ctx, env, this, e).await?,
                        None => Value::Undefined,
                    };
                    bind_pattern(ctx, env, this, pattern, &value, false).await?;
                }
                Ok(())
            }
            Stmt::Expr(e) => {
                eval(ctx, env, this, e).await?;
                Ok(())
            }
            Stmt::Return(value) => {
                let value = match value {
                    Some(e) => eval(ctx, env, this, e).await?,
                    None => Value::Undefined,
                };
                Err(Flow::Return(value))
            }
            Stmt::If(cond, then, otherwise) => {
                let value = eval(ctx, env, this, cond).await?;
                if value.truthy() {
                    exec_stmt(ctx, env, this, then).await
                } else if let Some(otherwise) = otherwise {
                    exec_stmt(ctx, env, this, otherwise).await
                } else {
                    Ok(())
                }
            }
            Stmt::While(cond, body) => {
                loop {
                    let value = eval(ctx, env, this, cond).await?;
                    if !value.truthy() {
                        break;
                    }
                    match exec_stmt(ctx, env, this, body).await {
                        Ok(()) => {}
                        Err(Flow::Break(_)) => break,
                        Err(Flow::Continue(_)) => continue,
                        Err(other) => return Err(other),
                    }
                }
                Ok(())
            }
            Stmt::DoWhile(body, cond) => {
                loop {
                    match exec_stmt(ctx, env, this, body).await {
                        Ok(()) => {}
                        Err(Flow::Break(_)) => break,
                        Err(Flow::Continue(_)) => {}
                        Err(other) => return Err(other),
                    }
                    let value = eval(ctx, env, this, cond).await?;
                    if !value.truthy() {
                        break;
                    }
                }
                Ok(())
            }
            Stmt::For {
                init,
                cond,
                update,
                body,
            } => {
                let loop_env = Env::new(Some(env.clone()), false);
                if let Some(init) = init {
                    exec_stmt(ctx, &loop_env, this, init).await?;
                }
                loop {
                    if let Some(cond) = cond {
                        let value = eval(ctx, &loop_env, this, cond).await?;
                        if !value.truthy() {
                            break;
                        }
                    }
                    match exec_stmt(ctx, &loop_env, this, body).await {
                        Ok(()) => {}
                        Err(Flow::Break(_)) => break,
                        Err(Flow::Continue(_)) => {}
                        Err(other) => return Err(other),
                    }
                    if let Some(update) = update {
                        eval(ctx, &loop_env, this, update).await?;
                    }
                }
                Ok(())
            }
            Stmt::ForOf {
                decl,
                pattern,
                iter,
                body,
            } => {
                let iterable = eval(ctx, env, this, iter).await?;
                let items = collect_iterable(ctx, &iterable).await?;
                for item in items {
                    let iter_env = Env::new(Some(env.clone()), false);
                    if *decl {
                        bind_pattern(ctx, &iter_env, this, pattern, &item, false).await?;
                    } else {
                        assign_pattern(ctx, &iter_env, this, pattern, &item).await?;
                    }
                    match exec_stmt(ctx, &iter_env, this, body).await {
                        Ok(()) => {}
                        Err(Flow::Break(_)) => break,
                        Err(Flow::Continue(_)) => continue,
                        Err(other) => return Err(other),
                    }
                }
                Ok(())
            }
            Stmt::ForIn {
                decl,
                pattern,
                obj,
                body,
            } => {
                let target = eval(ctx, env, this, obj).await?;
                let keys: Vec<String> = match &target {
                    Value::Array(items) => items
                        .lock()
                        .map(|i| (0..i.len()).map(|n| n.to_string()).collect())
                        .unwrap_or_default(),
                    Value::Object(_) => target
                        .as_object_props()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(k, _)| k)
                        .collect(),
                    _ => Vec::new(),
                };
                for key in keys {
                    let iter_env = Env::new(Some(env.clone()), false);
                    let item = Value::Str(key);
                    if *decl {
                        bind_pattern(ctx, &iter_env, this, pattern, &item, false).await?;
                    } else {
                        assign_pattern(ctx, &iter_env, this, pattern, &item).await?;
                    }
                    match exec_stmt(ctx, &iter_env, this, body).await {
                        Ok(()) => {}
                        Err(Flow::Break(_)) => break,
                        Err(Flow::Continue(_)) => continue,
                        Err(other) => return Err(other),
                    }
                }
                Ok(())
            }
            Stmt::Break(label) => Err(Flow::Break(label.clone())),
            Stmt::Continue(label) => Err(Flow::Continue(label.clone())),
            Stmt::Throw(e) => {
                let value = eval(ctx, env, this, e).await?;
                Err(Flow::Throw(value))
            }
            Stmt::Try {
                body,
                catch_param,
                catch_body,
                finally_body,
            } => {
                let mut pending: Option<Flow> = None;
                match exec_block(ctx, env, this, body).await {
                    Ok(()) => {}
                    Err(flow) => {
                        let catchable = matches!(flow, Flow::Throw(_));
                        if catchable && (!catch_body.is_empty() || catch_param.is_some()) {
                            let error_value = match &flow {
                                Flow::Throw(v) => v.clone(),
                                _ => Value::Undefined,
                            };
                            let catch_env = Env::new(Some(env.clone()), false);
                            if let Some(param) = catch_param {
                                bind_pattern(
                                    ctx,
                                    &catch_env,
                                    this,
                                    param,
                                    &error_value,
                                    false,
                                )
                                .await?;
                            }
                            match exec_block(ctx, &catch_env, this, catch_body).await {
                                Ok(()) => {}
                                Err(next) => pending = Some(next),
                            }
                        } else {
                            pending = Some(flow);
                        }
                    }
                }
                if let Some(finally) = finally_body {
                    match exec_block(ctx, env, this, finally).await {
                        Ok(()) => {}
                        Err(flow) => pending = Some(flow),
                    }
                }
                match pending {
                    Some(flow) => Err(flow),
                    None => Ok(()),
                }
            }
            Stmt::Switch { disc, cases } => {
                let disc_value = eval(ctx, env, this, disc).await?;
                let mut start: Option<usize> = None;
                let mut default_at: Option<usize> = None;
                for (index, (case, _)) in cases.iter().enumerate() {
                    match case {
                        Some(e) => {
                            let case_value = eval(ctx, env, this, e).await?;
                            if strict_eq(&disc_value, &case_value) {
                                start = Some(index);
                                break;
                            }
                        }
                        None => default_at = Some(index),
                    }
                }
                let start = start.or(default_at);
                if let Some(start) = start {
                    let mut broke = false;
                    for (_, stmts) in cases.iter().skip(start) {
                        match exec_stmts(ctx, env, this, stmts).await {
                            Ok(()) => {}
                            Err(Flow::Break(_)) => {
                                broke = true;
                                break;
                            }
                            Err(other) => return Err(other),
                        }
                    }
                    let _ = broke;
                }
                Ok(())
            }
            Stmt::FuncDecl { .. } => Ok(()), // hoisted by exec_stmts
            Stmt::Import {
                spec,
                bindings,
                namespace,
                default,
            } => exec_import(ctx, env, spec, bindings, namespace, default).await,
            Stmt::ExportDefault(e) => {
                let value = eval(ctx, env, this, e).await?;
                record_export(ctx, "default".to_string(), value);
                Ok(())
            }
            Stmt::ExportDecl(inner) => {
                exec_stmt(ctx, env, this, inner).await?;
                if let Stmt::VarDecl(decls, _) = inner.as_ref() {
                    for (pattern, _) in decls {
                        for name in pattern_names(pattern) {
                            if let Some(value) = env.get(&name) {
                                record_export(ctx, name, value);
                            }
                        }
                    }
                }
                if let Stmt::FuncDecl { name, .. } = inner.as_ref() {
                    if let Some(value) = env.get(name) {
                        record_export(ctx, name.clone(), value);
                    }
                }
                Ok(())
            }
            Stmt::ExportNamed(named) => {
                for (local, exported) in named {
                    let value = env.get(local).unwrap_or(Value::Undefined);
                    record_export(ctx, exported.clone(), value);
                }
                Ok(())
            }
            Stmt::Labeled(_, inner) => exec_stmt(ctx, env, this, inner).await,
        }
    })
}

fn pattern_names(pattern: &Pattern) -> Vec<String> {
    match pattern {
        Pattern::Ident(name) => vec![name.clone()],
        Pattern::Object(props) => props
            .iter()
            .flat_map(|p| pattern_names(&p.target))
            .collect(),
        Pattern::Array(items, rest) => {
            let mut names: Vec<String> = items
                .iter()
                .filter_map(|i| i.as_ref())
                .flat_map(pattern_names)
                .collect();
            if let Some(rest) = rest {
                names.extend(pattern_names(rest));
            }
            names
        }
        Pattern::Rest(inner) | Pattern::Default(inner, _) => pattern_names(inner),
        Pattern::Member(_) => Vec::new(),
    }
}

fn record_export(ctx: &RunCtx, name: String, value: Value) {
    let sink = ctx
        .exports_sink
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(sink) = sink {
        if let Ok(mut exports) = sink.lock() {
            if let Some(slot) = exports.iter_mut().find(|(k, _)| k == &name) {
                slot.1 = value;
            } else {
                exports.push((name, value));
            }
        }
    }
}

async fn exec_import(
    ctx: &RunCtx,
    env: &Arc<Env>,
    spec: &str,
    bindings: &[(String, String)],
    namespace: &Option<String>,
    default: &Option<String>,
) -> IResult<()> {
    let module = load_module_by_spec(ctx, spec).await?;
    let undefined = Value::Undefined;
    for (imported, local) in bindings {
        let value = member_get(&module, imported);
        env.declare(local, if matches!(value, Value::Undefined) {
            undefined.clone()
        } else {
            value
        });
    }
    if let Some(name) = namespace {
        env.declare(name, module.clone());
    }
    if let Some(name) = default {
        env.declare(name, member_get(&module, "default"));
    }
    Ok(())
}

async fn load_module_by_spec(ctx: &RunCtx, spec: &str) -> IResult<Value> {
    let dir = ctx.load_dir.lock().map(|d| d.clone()).unwrap_or_default();
    if let Some(stripped) = spec.strip_prefix("node:") {
        return Ok(node_stub(stripped));
    }
    if !spec.starts_with('.') && !spec.starts_with('/') {
        return Err(Flow::Die(format!(
            "Workflow files must not import \"{spec}\": take what you need from the T3, Effect, Schema, Option, Duration and Schedule globals instead."
        )));
    }
    let base = if spec.starts_with('/') {
        std::path::PathBuf::from(spec)
    } else {
        dir.join(spec)
    };
    let resolved = resolve_module_path(&base)
        .ok_or_else(|| Flow::Die(format!("Could not find the workflow module \"{spec}\"")))?;
    Ok(load_module_file(ctx, &resolved).await?)
}

fn resolve_module_path(base: &std::path::Path) -> Option<std::path::PathBuf> {
    if base.is_file() {
        return Some(base.to_path_buf());
    }
    for ext in ["ts", "mts", "js", "mjs"] {
        let candidate = base.with_extension(ext);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    for name in ["index.ts", "index.mts", "index.js", "index.mjs"] {
        let candidate = base.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn node_stub(name: &str) -> Value {
    let method = |props: &mut Vec<(String, Value)>, key: &str| {
        props.push((
            key.to_string(),
            host_closure(&format!("nodeStub:{name}:{key}"), Vec::new()),
        ));
    };
    let mut props: Vec<(String, Value)> = Vec::new();
    match name {
        "fs" | "fs/promises" => {
            for key in [
                "readFileSync", "writeFileSync", "existsSync", "readdirSync", "statSync",
                "mkdirSync", "rmSync", "readFile", "writeFile", "readdir", "stat", "access",
            ] {
                method(&mut props, key);
            }
        }
        "crypto" => {
            for key in ["randomUUID", "randomBytes", "createHash", "randomInt"] {
                method(&mut props, key);
            }
        }
        "path" => {
            for key in ["join", "resolve", "basename", "dirname", "extname", "parse"] {
                method(&mut props, key);
            }
        }
        "os" => {
            for key in ["homedir", "tmpdir", "platform", "hostname"] {
                method(&mut props, key);
            }
        }
        "url" => {
            method(&mut props, "pathToFileURL");
            method(&mut props, "fileURLToPath");
        }
        _ => {}
    }
    Value::obj(props)
}

/// Load and evaluate one module file; returns its namespace object. Uses the
/// shared module cache on `ctx` (keyed by canonical path).
pub(crate) async fn load_module_file(ctx: &RunCtx, path: &std::path::Path) -> IResult<Value> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(cache) = ctx.modules.lock() {
        if let Some(value) = cache.get(&canonical) {
            return Ok(value.clone());
        }
    }
    if ctx
        .module_stack
        .lock()
        .map(|s| s.contains(&canonical))
        .unwrap_or(false)
    {
        return Ok(Value::obj(Vec::new()));
    }
    let source = std::fs::read_to_string(path)
        .map_err(|e| Flow::Die(format!("Could not read {}: {e}", path.display())))?;
    let tokens = lex_all(&source).map_err(Flow::Die)?;
    let mut parser = Parser::new(tokens);
    let statements = parser.parse_program().map_err(Flow::Die)?;
    let parent = path.parent().map(std::path::Path::to_path_buf).unwrap_or_default();
    let previous_dir = {
        let mut guard = ctx.load_dir.lock().map_err(poison)?;
        std::mem::replace(&mut *guard, parent)
    };
    let exports: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let previous_exports = {
        let mut guard = ctx.exports_sink.lock().map_err(poison)?;
        guard.replace(exports.clone())
    };
    ctx.module_stack
        .lock()
        .map_err(poison)?
        .push(canonical.clone());
    let env = Env::new(Some(global_env()), true);
    let result = exec_stmts(ctx, &env, &Value::Undefined, &statements).await;
    if let Ok(mut stack) = ctx.module_stack.lock() {
        stack.retain(|p| p != &canonical);
    }
    if let Ok(mut guard) = ctx.exports_sink.lock() {
        *guard = previous_exports;
    }
    if let Ok(mut guard) = ctx.load_dir.lock() {
        *guard = previous_dir;
    }
    result?;
    let props = exports.lock().map(|e| e.clone()).unwrap_or_default();
    let namespace = Value::obj(props);
    if let Ok(mut cache) = ctx.modules.lock() {
        cache.insert(canonical, namespace.clone());
    }
    Ok(namespace)
}

/// The globals every module starts from: `T3`, `Effect`, `Schema`, `Option`,
/// `Duration`, `Schedule` plus the JS standard library entry points.
pub(crate) fn global_env() -> Arc<Env> {
    let env = Env::new(None, true);
    env.declare("T3", t3_object());
    env.declare("Effect", effect_object());
    env.declare("Schema", schema_object());
    env.declare("Option", option_object());
    env.declare("Duration", duration_object());
    env.declare("Schedule", schedule_object());
    env.declare("console", console_object());
    env.declare("JSON", json_object());
    env.declare("Math", math_object());
    env.declare("Object", object_ctor_object());
    env.declare("Array", array_ctor_object());
    env.declare("String", builtin("std.String"));
    env.declare("Number", builtin("std.Number"));
    env.declare("Boolean", builtin("std.Boolean"));
    env.declare("Date", builtin("std.Date"));
    env.declare("Map", builtin("std.Map"));
    env.declare("Set", builtin("std.Set"));
    env.declare("Error", builtin("std.Error"));
    env.declare("TypeError", builtin("std.TypeError"));
    env.declare("RangeError", builtin("std.RangeError"));
    env.declare("SyntaxError", builtin("std.SyntaxError"));
    env.declare("Promise", builtin("std.Promise"));
    env.declare("parseInt", builtin("std.parseInt"));
    env.declare("parseFloat", builtin("std.parseFloat"));
    env.declare("isNaN", builtin("std.isNaN"));
    env.declare("isFinite", builtin("std.isFinite"));
    env.declare("encodeURIComponent", builtin("std.encodeURIComponent"));
    env.declare("decodeURIComponent", builtin("std.decodeURIComponent"));
    env.declare("encodeURI", builtin("std.encodeURI"));
    env.declare("decodeURI", builtin("std.decodeURI"));
    env.declare("setTimeout", builtin("std.setTimeout"));
    env.declare("setInterval", builtin("std.setInterval"));
    env.declare("clearTimeout", builtin("std.clearTimeout"));
    env.declare("fetch", builtin("std.fetch"));
    env.declare(
        "globalThis",
        Value::obj(vec![
            ("T3".to_string(), t3_object()),
            ("Effect".to_string(), effect_object()),
            ("Schema".to_string(), schema_object()),
            ("Option".to_string(), option_object()),
        ]),
    );
    env
}

pub(crate) fn tick_test_schema(name: &str) -> Arc<SchemaDef> {
    let _ = name;
    Arc::new(SchemaDef::Struct(vec![(
        "scheduledAt".to_string(),
        SchemaDef::Str,
        false,
    )]))
}

pub(crate) fn webhook_request_schema() -> Arc<SchemaDef> {
    Arc::new(SchemaDef::Struct(vec![
        ("method".to_string(), SchemaDef::Str, false),
        (
            "headers".to_string(),
            SchemaDef::Record(Box::new(SchemaDef::Str), Box::new(SchemaDef::Str)),
            false,
        ),
        ("query".to_string(), SchemaDef::Str, false),
        ("body".to_string(), SchemaDef::Str, false),
    ]))
}

pub(crate) fn issue_schema() -> Arc<SchemaDef> {
    let s = || SchemaDef::Str;
    Arc::new(SchemaDef::Struct(vec![
        ("key".to_string(), s(), true),
        ("displayKey".to_string(), s(), true),
        ("title".to_string(), s(), true),
        ("url".to_string(), s(), true),
        ("state".to_string(), s(), true),
        ("projectId".to_string(), s(), true),
        ("projectTitle".to_string(), s(), true),
        ("tracker".to_string(), s(), true),
        ("host".to_string(), s(), true),
        ("scope".to_string(), s(), true),
        ("body".to_string(), SchemaDef::Optional(Box::new(s())), true),
        (
            "labels".to_string(),
            SchemaDef::Array(Box::new(SchemaDef::Str)),
            true,
        ),
        ("createdAt".to_string(), s(), true),
        ("updatedAt".to_string(), s(), true),
    ]))
}

pub(crate) fn pull_request_schema() -> Arc<SchemaDef> {
    let s = || SchemaDef::Str;
    Arc::new(SchemaDef::Struct(vec![
        ("url".to_string(), s(), true),
        ("title".to_string(), s(), true),
        ("state".to_string(), s(), true),
        ("number".to_string(), SchemaDef::Number, true),
        ("projectId".to_string(), s(), true),
        ("host".to_string(), s(), true),
        ("repository".to_string(), s(), true),
        ("provider".to_string(), s(), true),
        ("headBranch".to_string(), s(), true),
        ("baseBranch".to_string(), s(), true),
        ("isDraft".to_string(), SchemaDef::Bool, true),
        ("createdAt".to_string(), s(), true),
        ("updatedAt".to_string(), s(), true),
        (
            "labels".to_string(),
            SchemaDef::Array(Box::new(SchemaDef::Str)),
            true,
        ),
    ]))
}

fn t3_object() -> Value {
    Value::obj(vec![
        ("workflow".to_string(), builtin("T3.workflow")),
        ("step".to_string(), builtin("T3.step")),
        ("agent".to_string(), builtin("T3.agent")),
        ("ask".to_string(), builtin("T3.ask")),
        ("wait".to_string(), builtin("T3.wait")),
        ("sleep".to_string(), builtin("T3.sleep")),
        ("title".to_string(), builtin("T3.title")),
        ("tags".to_string(), builtin("T3.tags")),
        ("subject".to_string(), builtin("T3.subject")),
        ("stop".to_string(), builtin("T3.stop")),
        ("skip".to_string(), builtin("T3.skip")),
        ("invoke".to_string(), builtin("T3.invoke")),
        ("within".to_string(), builtin("T3.within")),
        ("store".to_string(), store_object()),
        ("signal".to_string(), builtin("T3.signal")),
        ("signalAll".to_string(), builtin("T3.signalAll")),
        ("start".to_string(), builtin("T3.start")),
        ("runs".to_string(), builtin("T3.runs")),
        ("cancel".to_string(), builtin("T3.cancel")),
        ("withdraw".to_string(), builtin("T3.withdraw")),
        ("issues".to_string(), issues_object_find()),
        ("pullRequests".to_string(), pull_requests_object_find()),
        ("every".to_string(), builtin("T3.every")),
        ("daily".to_string(), builtin("T3.daily")),
        ("webhook".to_string(), builtin("T3.webhook")),
        ("Tick".to_string(), Value::Schema(tick_test_schema("Tick"))),
        (
            "WebhookRequest".to_string(),
            Value::Schema(webhook_request_schema()),
        ),
        ("Issue".to_string(), Value::Schema(issue_schema())),
        ("IssueDetail".to_string(), Value::Schema(issue_schema())),
        (
            "PullRequest".to_string(),
            Value::Schema(pull_request_schema()),
        ),
        (
            "PullRequestStanding".to_string(),
            Value::Schema(Arc::new(SchemaDef::Struct(vec![
                ("state".to_string(), SchemaDef::Str, false),
                ("checks".to_string(), SchemaDef::Str, false),
                ("mergeability".to_string(), SchemaDef::Str, false),
                ("url".to_string(), SchemaDef::Str, false),
            ]))),
        ),
    ])
}

fn store_object() -> Value {
    Value::obj(vec![
        ("entry".to_string(), builtin("T3.store.entry")),
        ("entries".to_string(), builtin("T3.store.entries")),
        ("transaction".to_string(), builtin("T3.store.transaction")),
    ])
}

fn issues_object_find() -> Value {
    Value::obj(vec![
        (
            "list".to_string(),
            host_closure("forge_issues_list", Vec::new()),
        ),
        (
            "read".to_string(),
            host_closure("forge_issues_read", Vec::new()),
        ),
        (
            "comment".to_string(),
            host_closure("forge_issues_comment", Vec::new()),
        ),
        (
            "setState".to_string(),
            host_closure("forge_issues_set_state", Vec::new()),
        ),
        (
            "create".to_string(),
            host_closure("forge_issues_create", Vec::new()),
        ),
        ("opened".to_string(), builtin("T3.issues.opened")),
    ])
}

fn pull_requests_object_find() -> Value {
    Value::obj(vec![
        (
            "list".to_string(),
            host_closure("forge_pr_list", Vec::new()),
        ),
        (
            "read".to_string(),
            host_closure("forge_pr_read", Vec::new()),
        ),
        (
            "comment".to_string(),
            host_closure("forge_pr_comment", Vec::new()),
        ),
        (
            "act".to_string(),
            host_closure("forge_pr_act", Vec::new()),
        ),
        ("wait".to_string(), builtin("T3.pullRequests.wait")),
        ("opened".to_string(), builtin("T3.pullRequests.opened")),
    ])
}

fn effect_object() -> Value {
    Value::obj(vec![
        ("succeed".to_string(), builtin("Effect.succeed")),
        ("fail".to_string(), builtin("Effect.fail")),
        ("die".to_string(), builtin("Effect.die")),
        (
            "void".to_string(),
            Value::Effect(Arc::new(Effect::Succeed(Value::Undefined))),
        ),
        ("never".to_string(), Value::Effect(Arc::new(Effect::Never))),
        ("gen".to_string(), builtin("Effect.gen")),
        ("fn".to_string(), builtin("Effect.fn")),
        ("fnUntraced".to_string(), builtin("Effect.fn")),
        ("flatMap".to_string(), builtin("Effect.flatMap")),
        ("map".to_string(), builtin("Effect.map")),
        ("tap".to_string(), builtin("Effect.tap")),
        ("andThen".to_string(), builtin("Effect.andThen")),
        ("catchAll".to_string(), builtin("Effect.catchAll")),
        ("catchTag".to_string(), builtin("Effect.catchTag")),
        ("catch".to_string(), builtin("Effect.catchAll")),
        ("catchAllCause".to_string(), builtin("Effect.catchCause")),
        ("catchCause".to_string(), builtin("Effect.catchCause")),
        ("orDie".to_string(), builtin("Effect.orDie")),
        ("ignore".to_string(), builtin("Effect.ignore")),
        ("as".to_string(), builtin("Effect.as")),
        ("asVoid".to_string(), builtin("Effect.asVoid")),
        ("all".to_string(), builtin("Effect.all")),
        ("retry".to_string(), builtin("Effect.retry")),
        ("timeout".to_string(), builtin("Effect.timeout")),
        ("timeoutOption".to_string(), builtin("Effect.timeoutOption")),
        ("delay".to_string(), builtin("Effect.delay")),
        ("sleep".to_string(), builtin("Effect.sleep")),
        ("sync".to_string(), builtin("Effect.sync")),
        ("suspend".to_string(), builtin("Effect.suspend")),
        ("try".to_string(), builtin("Effect.try")),
        ("promise".to_string(), builtin("Effect.promise")),
        ("runSync".to_string(), builtin("Effect.runSync")),
        ("runPromise".to_string(), builtin("Effect.runPromise")),
        ("void".to_string(), Value::Effect(Arc::new(Effect::Succeed(Value::Undefined)))),
    ])
}

fn schema_object() -> Value {
    let def = |d: SchemaDef| Value::Schema(Arc::new(d));
    Value::obj(vec![
        ("String".to_string(), def(SchemaDef::Str)),
        ("Number".to_string(), def(SchemaDef::Number)),
        ("Boolean".to_string(), def(SchemaDef::Bool)),
        ("Void".to_string(), def(SchemaDef::Void)),
        ("Null".to_string(), def(SchemaDef::NullLit)),
        ("Json".to_string(), def(SchemaDef::Json)),
        ("Unknown".to_string(), def(SchemaDef::Any)),
        ("Any".to_string(), def(SchemaDef::Any)),
        ("Object".to_string(), def(SchemaDef::Any)),
        ("Undefined".to_string(), def(SchemaDef::Void)),
        ("Struct".to_string(), builtin("Schema.Struct")),
        ("Array".to_string(), builtin("Schema.Array")),
        ("Record".to_string(), builtin("Schema.Record")),
        ("Union".to_string(), builtin("Schema.Union")),
        ("Literals".to_string(), builtin("Schema.Literals")),
        ("NullOr".to_string(), builtin("Schema.NullOr")),
        ("UndefinedOr".to_string(), builtin("Schema.UndefinedOr")),
        ("optional".to_string(), builtin("Schema.optional")),
        ("Tuple".to_string(), builtin("Schema.Tuple")),
        ("isSchema".to_string(), builtin("Schema.isSchema")),
        ("toJsonSchemaDocument".to_string(), builtin("Schema.toJsonSchemaDocument")),
    ])
}

fn option_object() -> Value {
    Value::obj(vec![
        ("some".to_string(), builtin("Option.some")),
        ("none".to_string(), option_none()),
        ("isNone".to_string(), builtin("Option.isNone")),
        ("isSome".to_string(), builtin("Option.isSome")),
        ("getOrUndefined".to_string(), builtin("Option.getOrUndefined")),
        ("getOrNull".to_string(), builtin("Option.getOrNull")),
        ("getOrElse".to_string(), builtin("Option.getOrElse")),
        ("map".to_string(), builtin("Option.map")),
        ("flatMap".to_string(), builtin("Option.flatMap")),
        ("filter".to_string(), builtin("Option.filter")),
        ("fromNullable".to_string(), builtin("Option.fromNullable")),
        ("all".to_string(), builtin("Option.all")),
    ])
}

fn duration_object() -> Value {
    Value::obj(vec![
        ("millis".to_string(), builtin("Duration.millis")),
        ("seconds".to_string(), builtin("Duration.seconds")),
        ("minutes".to_string(), builtin("Duration.minutes")),
        ("hours".to_string(), builtin("Duration.hours")),
        ("days".to_string(), builtin("Duration.days")),
        ("weeks".to_string(), builtin("Duration.weeks")),
        ("fromInput".to_string(), builtin("Duration.fromInput")),
        ("toMillis".to_string(), builtin("Duration.millis")),
        ("isFinite".to_string(), builtin("Duration.isFinite")),
        ("decode".to_string(), builtin("Duration.millis")),
    ])
}

fn schedule_object() -> Value {
    Value::obj(vec![
        ("exponential".to_string(), builtin("Schedule.exponential")),
        ("spaced".to_string(), builtin("Schedule.spaced")),
        ("recurs".to_string(), builtin("Schedule.recurs")),
        ("forever".to_string(), builtin("Schedule.forever")),
        ("fixed".to_string(), builtin("Schedule.fixed")),
    ])
}

fn console_object() -> Value {
    Value::obj(vec![
        ("log".to_string(), builtin("console.log")),
        ("info".to_string(), builtin("console.log")),
        ("warn".to_string(), builtin("console.warn")),
        ("error".to_string(), builtin("console.error")),
        ("debug".to_string(), builtin("console.log")),
        ("trace".to_string(), builtin("console.log")),
    ])
}

fn json_object() -> Value {
    Value::obj(vec![
        ("stringify".to_string(), builtin("JSON.stringify")),
        ("parse".to_string(), builtin("JSON.parse")),
    ])
}

fn math_object() -> Value {
    Value::obj(
        [
            "floor", "ceil", "round", "trunc", "abs", "max", "min", "pow", "sqrt", "log", "exp",
            "sin", "cos", "tan", "sign", "hypot", "imul", "clz32", "random",
        ]
        .iter()
        .map(|name| (name.to_string(), builtin(&format!("Math.{name}"))))
        .collect(),
    )
}

fn object_ctor_object() -> Value {
    let ctor = builtin("std.Object");
    Value::obj(vec![
        ("keys".to_string(), builtin("Object.keys")),
        ("values".to_string(), builtin("Object.values")),
        ("entries".to_string(), builtin("Object.entries")),
        ("assign".to_string(), builtin("Object.assign")),
        ("fromEntries".to_string(), builtin("Object.fromEntries")),
        ("freeze".to_string(), builtin("std.identity")),
        ("create".to_string(), builtin("Object.create")),
        ("getPrototypeOf".to_string(), builtin("std.identity")),
        ("hasOwn".to_string(), builtin("Object.hasOwn")),
    ])
    // `ctor` is shadowed by the Object value itself when used as a function;
    // member access above carries the statics. (Kept for reference.)
    .also(ctor)
}

trait Also: Sized {
    fn also(self, _other: Value) -> Self {
        self
    }
}
impl Also for Value {}

fn array_ctor_object() -> Value {
    Value::obj(vec![
        ("isArray".to_string(), builtin("Array.isArray")),
        ("from".to_string(), builtin("Array.from")),
        ("of".to_string(), builtin("std.Array.of")),
    ])
}

// Calls ----------------------------------------------------------------------

fn eval_call<'a>(
    ctx: &'a RunCtx,
    env: &'a Arc<Env>,
    this: &'a Value,
    callee: &'a Expr,
    args: &'a [Expr],
    optional: bool,
) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        // Method call shape: receiver evaluated first so `obj?.m()` short-circuits.
        if let Expr::Member {
            object,
            prop,
            computed,
            optional: member_optional,
        } = callee
        {
            let receiver = eval(ctx, env, this, object).await?;
            if (*member_optional || optional) && matches!(receiver, Value::Null | Value::Undefined)
            {
                return Ok(Value::Undefined);
            }
            let key_value = eval(ctx, env, this, prop).await?;
            let key = match &key_value {
                Value::Str(s) => s.clone(),
                other => other.js_string(),
            };
            let _ = computed;
            let evaluated = eval_args(ctx, env, this, args).await?;
            // Receiver methods first (arrays, strings, dates, effects...).
            if let Some(result) = call_method(ctx, env, &receiver, &key, &evaluated).await {
                return result;
            }
            let target = member_get(&receiver, &key);
            return call_value(ctx, &target, &receiver, &evaluated).await;
        }
        let target = eval(ctx, env, this, callee).await?;
        if optional && matches!(target, Value::Null | Value::Undefined) {
            return Ok(Value::Undefined);
        }
        let evaluated = eval_args(ctx, env, this, args).await?;
        call_value(ctx, &target, this, &evaluated).await
    })
}

fn call_value<'a>(
    ctx: &'a RunCtx,
    callee: &'a Value,
    this: &'a Value,
    args: &'a [Value],
) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        match callee {
            Value::Closure(closure) => call_closure_value(ctx, closure, this, args).await,
            Value::EffectFn(closure) => {
                if closure.is_generator {
                    Ok(Value::Effect(Arc::new(Effect::Gen {
                        closure: closure.clone(),
                        args: args.to_vec(),
                    })))
                } else {
                    let result = call_closure_value(ctx, closure, this, args).await?;
                    Ok(match result {
                        effect @ Value::Effect(_) => effect,
                        other => Value::Effect(Arc::new(Effect::Succeed(other))),
                    })
                }
            }
            Value::Builtin(name) => call_builtin(ctx, name, this, args).await,
            Value::HostClosure { op, captured } => {
                let mut all = captured.clone();
                all.extend(args.iter().cloned());
                Ok(effect_host(op, all))
            }
            Value::Transformer { .. } => Err(Flow::Die(
                "An Effect combinator transformer was called as a function outside `.pipe(...)`."
                    .to_string(),
            )),
            Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await,
            Value::WfDef(_) => Err(Flow::Throw(err_obj(
                "A workflow definition is not callable; pass it to invoke/start".to_string(),
                "TypeError",
            ))),
            other => Err(Flow::Throw(err_obj(
                format!("{} is not a function", describe_value(other)),
                "TypeError",
            ))),
        }
    })
}

fn describe_value(value: &Value) -> String {
    match value {
        Value::Undefined => "undefined".to_string(),
        Value::Null => "null".to_string(),
        Value::Str(_) => "a string".to_string(),
        Value::Num(_) => "a number".to_string(),
        Value::Bool(_) => "a boolean".to_string(),
        _ => "value".to_string(),
    }
}

/// Call a plain closure (generator closures return a Generator value).
async fn call_closure_value(
    ctx: &RunCtx,
    closure: &Arc<Closure>,
    this: &Value,
    args: &[Value],
) -> IResult<Value> {
    if closure.is_generator {
        return Ok(Value::Generator(Arc::new(GenObj {
            closure: closure.clone(),
            args: args.to_vec(),
        })));
    }
    let env = Env::new(Some(closure.env.clone()), true);
    bind_params(ctx, &env, this, &closure.params, args).await?;
    env.declare("arguments", Value::Array(Arc::new(Mutex::new(args.to_vec()))));
    if let Some(name) = &closure.name {
        env.declare(name, Value::Closure(Arc::new(Closure {
            params: closure.params.clone(),
            body: closure.body.clone(),
            env: closure.env.clone(),
            is_generator: closure.is_generator,
            name: closure.name.clone(),
        })));
    }
    let saved_depth = {
        let mut guard = ctx.gen_depth.lock().map_err(poison)?;
        let old = *guard;
        *guard = 0;
        old
    };
    let result = match &closure.body {
        Body::Block(stmts) => match exec_stmts(ctx, &env, this, stmts).await {
            Ok(()) => Ok(Value::Undefined),
            Err(Flow::Return(value)) => Ok(value),
            Err(other) => Err(other),
        },
        Body::Expr(expr) => eval(ctx, &env, this, expr).await,
    };
    if let Ok(mut guard) = ctx.gen_depth.lock() {
        *guard = saved_depth;
    }
    result
}

async fn bind_params(
    ctx: &RunCtx,
    env: &Arc<Env>,
    this: &Value,
    params: &[Param],
    args: &[Value],
) -> IResult<()> {
    for (index, param) in params.iter().enumerate() {
        if let Pattern::Rest(inner) = &param.pattern {
            let tail: Vec<Value> = args.iter().skip(index).cloned().collect();
            let arr = Value::Array(Arc::new(Mutex::new(tail)));
            bind_pattern(ctx, env, this, inner, &arr, false).await?;
            continue;
        }
        let mut value = args.get(index).cloned().unwrap_or(Value::Undefined);
        if matches!(value, Value::Undefined) {
            if let Some(default) = &param.default {
                value = eval(ctx, env, this, default).await?;
            }
        }
        bind_pattern(ctx, env, this, &param.pattern, &value, false).await?;
    }
    Ok(())
}

fn drive_generator<'a>(ctx: &'a RunCtx, gen_obj: &'a GenObj) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        let closure = &gen_obj.closure;
        let env = Env::new(Some(closure.env.clone()), true);
        let undefined = Value::Undefined;
        bind_params(ctx, &env, &undefined, &closure.params, &gen_obj.args).await?;
        env.declare(
            "arguments",
            Value::Array(Arc::new(Mutex::new(gen_obj.args.clone()))),
        );
        {
            let mut guard = ctx.gen_depth.lock().map_err(poison)?;
            *guard += 1;
        }
        let result = match &closure.body {
            Body::Block(stmts) => match exec_stmts(ctx, &env, &undefined, stmts).await {
                Ok(()) => Ok(Value::Undefined),
                Err(Flow::Return(value)) => Ok(value),
                Err(other) => Err(other),
            },
            Body::Expr(expr) => eval(ctx, &env, &undefined, expr).await,
        };
        if let Ok(mut guard) = ctx.gen_depth.lock() {
            *guard -= 1;
        }
        result
    })
}

/// Execute a workflow body (or `onEnd`) value: an Effect, an `Effect.fn`
/// function, a plain function returning an Effect, a generator function, or
/// a plain value.
pub(crate) async fn execute_body(
    ctx: &RunCtx,
    body: &Value,
    args: &[Value],
) -> IResult<Value> {
    match body {
        Value::Effect(effect) => exec_effect(ctx, effect).await,
        Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await,
        Value::EffectFn(_) | Value::Closure(_) | Value::Builtin(_) | Value::HostClosure { .. } => {
            let called = call_value(ctx, body, &Value::Undefined, args).await?;
            exec_value_effect(ctx, &called).await
        }
        other => Ok(other.clone()),
    }
}

/// Evaluate a stored closure value (used by the engine for trigger key
/// functions and `onEnd`).
pub(crate) async fn call_stored(
    ctx: &RunCtx,
    callee: &Value,
    this: &Value,
    args: &[Value],
) -> IResult<Value> {
    match callee {
        Value::Closure(closure) => call_closure_value(ctx, closure, this, args).await,
        Value::EffectFn(closure) => {
            let effect = call_value(ctx, callee, this, args).await?;
            match &effect {
                Value::Effect(raw) => exec_effect(ctx, raw).await,
                other => Ok(other.clone()),
            }
        }
        _ => {
            let result = call_value(ctx, callee, this, args).await?;
            match &result {
                Value::Effect(raw) => exec_effect(ctx, raw).await,
                Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await,
                other => Ok(other.clone()),
            }
        }
    }
}

async fn construct(
    ctx: &RunCtx,
    target: &Value,
    args: &[Value],
) -> IResult<Value> {
    match target {
        Value::Builtin(name) => match name.as_str() {
            "std.Date" => {
                let ms = match args.first() {
                    None | Some(Value::Undefined) => now_ms(),
                    Some(Value::Date(v)) => *v,
                    Some(Value::Str(s)) => parse_iso_ms(s).unwrap_or(0),
                    Some(other) => to_number(other) as i64,
                };
                Ok(Value::Date(ms))
            }
            "std.Map" => Ok(Value::Map(Arc::new(Mutex::new(Vec::new())))),
            "std.Set" => Ok(Value::Set(Arc::new(Mutex::new(Vec::new())))),
            "std.Error" | "std.TypeError" | "std.RangeError" | "std.SyntaxError" => {
                let message = args
                    .first()
                    .map(|v| v.js_string())
                    .unwrap_or_default();
                let err_name = name.strip_prefix("std.").unwrap_or("Error");
                Ok(err_obj(message, err_name))
            }
            "std.Array" | "Array" => Ok(Value::Array(Arc::new(Mutex::new(args.to_vec())))),
            "std.String" => Ok(Value::Str(
                args.first().map(|v| v.js_string()).unwrap_or_default(),
            )),
            "std.Number" => Ok(Value::Num(
                args.first().map(to_number).unwrap_or(0.0),
            )),
            "std.Boolean" => Ok(Value::Bool(
                args.first().map(|v| v.truthy()).unwrap_or(false),
            )),
            "std.Promise" => Err(Flow::Die(
                "Promises are not supported by this workflow runtime; use Effects and steps."
                    .to_string(),
            )),
            _ => Err(Flow::Throw(err_obj(
                format!("{name} is not a constructor"),
                "TypeError",
            ))),
        },
        Value::Closure(closure) => {
            // Emulate `new` on a plain function with a fresh object as this.
            let fresh = Value::obj(Vec::new());
            let result = call_closure_value(ctx, closure, &fresh, args).await?;
            Ok(match result {
                Value::Undefined => fresh,
                other => other,
            })
        }
        Value::EffectFn(closure) => {
            let fresh = Value::obj(Vec::new());
            let result = call_closure_value(ctx, closure, &fresh, args).await?;
            Ok(match result {
                Value::Undefined => fresh,
                other => other,
            })
        }
        other => Err(Flow::Throw(err_obj(
            format!("{} is not a constructor", describe_value(other)),
            "TypeError",
        ))),
    }
}

// Effect execution -----------------------------------------------------------

fn exec_effect<'a>(ctx: &'a RunCtx, eff: &'a Effect) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        if ctx.cancelled() {
            // Cleanup (onEnd) runs with a fresh token, so this only fires
            // for genuinely cancelled runs.
            return Err(Flow::Cancelled);
        }
        match eff {
            Effect::Succeed(value) => Ok(value.clone()),
            Effect::Fail(value) => Err(Flow::Throw(value.clone())),
            Effect::Die(message) => Err(Flow::Die(message.clone())),
            Effect::Stop { reason, skipped } => Err(Flow::Stop {
                reason: reason.clone(),
                skipped: *skipped,
            }),
            Effect::Never => loop {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                if ctx.cancelled() {
                    return Err(Flow::Cancelled);
                }
            },
            Effect::Gen { closure, args } => {
                let gen_obj = GenObj {
                    closure: closure.clone(),
                    args: args.clone(),
                };
                drive_generator(ctx, &gen_obj).await
            }
            Effect::FlatMap(eff_value, f) => {
                let value = exec_value_effect(ctx, eff_value).await?;
                call_and_exec(ctx, f, &[value]).await
            }
            Effect::Map(eff_value, f) => {
                let value = exec_value_effect(ctx, eff_value).await?;
                exec_mapped(ctx, f, value).await
            }
            Effect::Tap(eff_value, f) => {
                let value = exec_value_effect(ctx, eff_value).await?;
                call_and_exec(ctx, f, &[value.clone()]).await?;
                Ok(value)
            }
            Effect::CatchAll(eff_value, f) => {
                match exec_value_effect(ctx, eff_value).await {
                    Ok(value) => Ok(value),
                    Err(Flow::Throw(error)) => {
                        call_and_exec(ctx, f, &[error]).await
                    }
                    Err(other) => Err(other),
                }
            }
            Effect::CatchTag { eff: eff_value, tag, f } => {
                match exec_value_effect(ctx, eff_value).await {
                    Ok(value) => Ok(value),
                    Err(Flow::Throw(error)) => {
                        if error_tag(&error).as_deref() == Some(tag.as_str()) {
                            call_and_exec(ctx, f, &[error]).await
                        } else {
                            Err(Flow::Throw(error))
                        }
                    }
                    Err(Flow::Stop { reason, skipped }) => {
                        let error = Value::obj(vec![
                            ("_tag".to_string(), Value::Str("WorkflowStop".to_string())),
                            ("reason".to_string(), Value::Str(reason.clone())),
                            (
                                "skipped".to_string(),
                                Value::Bool(skipped),
                            ),
                            ("message".to_string(), Value::Str(reason)),
                        ]);
                        if tag == "WorkflowStop" {
                            call_and_exec(ctx, f, &[error]).await
                        } else {
                            Err(Flow::Stop {
                                reason: error_text_of(&error),
                                skipped,
                            })
                        }
                    }
                    Err(other) => Err(other),
                }
            }
            Effect::CatchCause(eff_value, f) => {
                match exec_value_effect(ctx, eff_value).await {
                    Ok(value) => Ok(value),
                    Err(flow) => {
                        let cause = cause_value(&flow);
                        call_and_exec(ctx, f, &[cause]).await
                    }
                }
            }
            Effect::OrDie(eff_value) => match exec_value_effect(ctx, eff_value).await {
                Err(Flow::Throw(error)) => Err(Flow::Die(text_of(&error))),
                other => other,
            },
            Effect::Ignore(eff_value) => match exec_value_effect(ctx, eff_value).await {
                Ok(_) => Ok(Value::Undefined),
                Err(Flow::Throw(_)) | Err(Flow::Die(_)) => Ok(Value::Undefined),
                Err(other) => Err(other),
            },
            Effect::As(eff_value, value) => {
                exec_value_effect(ctx, eff_value).await?;
                Ok((**value).clone())
            }
            Effect::All(effects) => {
                let mut out = Vec::new();
                for effect in effects {
                    out.push(exec_value_effect(ctx, effect).await?);
                }
                Ok(Value::Array(Arc::new(Mutex::new(out))))
            }
            Effect::Retry {
                eff: eff_value,
                times,
                schedule,
            } => {
                let mut attempt = 0i64;
                loop {
                    match exec_value_effect(ctx, eff_value).await {
                        Ok(value) => return Ok(value),
                        Err(flow) => {
                            if attempt >= *times || !matches!(flow, Flow::Throw(_) | Flow::Die(_)) {
                                return Err(flow);
                            }
                            let delay = schedule_delay(schedule.as_ref(), attempt);
                            attempt += 1;
                            sleep_cancel(ctx, delay).await?;
                        }
                    }
                }
            }
            Effect::Timeout { eff: eff_value, ms, option } => {
                let fut = exec_value_effect(ctx, eff_value);
                match tokio::time::timeout(
                    std::time::Duration::from_millis((*ms).max(0.0) as u64),
                    fut,
                )
                .await
                {
                    Ok(result) => match result {
                        Ok(value) => {
                            if *option {
                                Ok(option_some(value))
                            } else {
                                Ok(value)
                            }
                        }
                        Err(flow) => Err(flow),
                    },
                    Err(_) => {
                        if *option {
                            Ok(option_none())
                        } else {
                            Err(Flow::Throw(err_obj(
                                format!("Timed out after {}", format_duration_ms(*ms)),
                                "TimeoutException",
                            )))
                        }
                    }
                }
            }
            Effect::Delay(eff_value, ms) => {
                sleep_cancel(ctx, *ms).await?;
                exec_value_effect(ctx, eff_value).await
            }
            Effect::SleepMs(ms) => {
                sleep_cancel(ctx, *ms).await?;
                Ok(Value::Undefined)
            }
            Effect::Sync(thunk) => call_stored(ctx, thunk, &Value::Undefined, &[]).await,
            Effect::Suspend(thunk) => {
                let next = call_stored(ctx, thunk, &Value::Undefined, &[]).await?;
                exec_value_effect(ctx, &next).await
            }
            Effect::Host { op, args } => exec_host_effect(ctx, op, args).await,
            Effect::Prim(call) => exec_prim(ctx, call).await,
        }
    })
}

fn error_text_of(value: &Value) -> String {
    text_of(value)
}

fn error_tag(value: &Value) -> Option<String> {
    match value.get("_tag") {
        Value::Str(s) => Some(s.clone()),
        _ => None,
    }
}

fn cause_value(flow: &Flow) -> Value {
    match flow {
        Flow::Throw(error) => Value::obj(vec![
            ("_tag".to_string(), Value::Str("Fail".to_string())),
            ("failure".to_string(), error.clone()),
        ]),
        Flow::Die(message) => Value::obj(vec![
            ("_tag".to_string(), Value::Str("Die".to_string())),
            (
                "failure".to_string(),
                err_obj(message.clone(), "Error"),
            ),
        ]),
        other => Value::obj(vec![
            ("_tag".to_string(), Value::Str("Fail".to_string())),
            (
                "failure".to_string(),
                err_obj(flow_text(other), "Error"),
            ),
        ]),
    }
}

fn exec_value_effect<'a>(ctx: &'a RunCtx, value: &'a Value) -> BoxFut<'a, IResult<Value>> {
    Box::pin(async move {
        match value {
            Value::Effect(effect) => exec_effect(ctx, effect).await,
            Value::Generator(gen_obj) => drive_generator(ctx, gen_obj).await,
            other => Ok(other.clone()),
        }
    })
}

async fn exec_mapped(ctx: &RunCtx, f: &Value, value: Value) -> IResult<Value> {
    let mapped = call_stored(ctx, f, &Value::Undefined, &[value]).await?;
    exec_value_effect(ctx, &mapped).await
}

/// Call a callback and execute its result if it is an Effect (the normal
/// shape for combinator handlers).
async fn call_and_exec(ctx: &RunCtx, f: &Value, args: &[Value]) -> IResult<Value> {
    let result = call_stored(ctx, f, &Value::Undefined, args).await?;
    exec_value_effect(ctx, &result).await
}

/// A closure that ignores its argument and returns `value` (used to sequence
/// effects whose result is discarded).
fn closure_returning(value: Value) -> Value {
    let env = Env::new(None, true);
    env.declare("__andThenNext", value);
    Value::Closure(Arc::new(Closure {
        params: vec![Param {
            pattern: Pattern::Ident("_".to_string()),
            default: None,
        }],
        body: Body::Expr(Box::new(Expr::Ident("__andThenNext".to_string()))),
        env,
        is_generator: false,
        name: None,
    }))
}

pub(crate) fn schedule_delay(schedule: Option<&Value>, attempt: i64) -> f64 {
    let Some(schedule) = schedule else {
        return 0.0;
    };
    let kind = schedule.opt_str("kind").unwrap_or_default();
    let base = schedule
        .get("baseMs")
        .as_num()
        .unwrap_or(1000.0);
    match kind.as_str() {
        "exponential" => (base * 2f64.powi(attempt as i32)).min(3_600_000.0),
        "spaced" | "fixed" => base,
        _ => base,
    }
}

pub(crate) async fn sleep_cancel(ctx: &RunCtx, ms: f64) -> IResult<()> {
    if ms <= 0.0 {
        return Ok(());
    }
    tokio::select! {
        _ = ctx.cancel.cancelled() => Err(Flow::Cancelled),
        _ = tokio::time::sleep(std::time::Duration::from_millis(ms as u64)) => Ok(()),
    }
}

async fn exec_host_effect(ctx: &RunCtx, op: &str, args: &[Value]) -> IResult<Value> {
    // Step services are only available inside step/onEnd code.
    const STEP_SERVICES: [&str; 21] = [
        "store_get",
        "store_set",
        "store_delete",
        "store_list",
        "store_entry_update",
        "store_entries",
        "signal_send",
        "signal_all",
        "step_start",
        "runs_list",
        "runs_cancel",
        "withdraw",
        "forge_issues_list",
        "forge_issues_read",
        "forge_issues_comment",
        "forge_issues_set_state",
        "forge_issues_create",
        "forge_pr_list",
        "forge_pr_read",
        "forge_pr_comment",
        "forge_pr_act",
    ];
    if ctx.in_step_name().is_none() && STEP_SERVICES.contains(&op) {
        return Err(Flow::Die(format!(
            "The workflow service behind \"{op}\" may only be used inside `step` or `onEnd`, not directly in the body."
        )));
    }
    if ctx.cancelled() && !matches!(op, "store_get" | "store_list") {
        return Err(Flow::Cancelled);
    }
    let result = host_call(ctx, op, args).await?;
    // Entry reads validate against their schema here, where the schema value
    // is still an interpreter value.
    if op == "store_get" {
        let key = args.first().map(|v| v.js_string()).unwrap_or_default();
        let schema = args.get(1).and_then(schema_of);
        let found = result.get("found").truthy();
        if found {
            let value = result.get("value");
            if let Some(schema) = &schema {
                validate_value(&value, schema).map_err(|e| {
                    Flow::Throw(err_obj(
                        format!("The stored value at {key} does not fit its schema: {e}"),
                        "StoreValueError",
                    ))
                })?;
            }
            return Ok(option_some(value));
        }
        return Ok(option_none());
    }
    Ok(result)
}

// Primitives -----------------------------------------------------------------

fn journal_action(kind: &str, name: &str) -> String {
    format!("{kind}/{name}")
}

async fn journal_get(ctx: &RunCtx, action: &str) -> IResult<Option<Value>> {
    if let Ok(cache) = ctx.journal_cache.lock() {
        if let Some(value) = cache.get(action) {
            return Ok(Some(value.clone()));
        }
    }
    let result = host_call(
        ctx,
        "journal_get",
        &[Value::Str(action.to_string())],
    )
    .await?;
    Ok(if result.get("found").truthy() {
        let value = result.get("value");
        if let Ok(mut cache) = ctx.journal_cache.lock() {
            cache.insert(action.to_string(), value.clone());
        }
        Some(value)
    } else {
        None
    })
}

async fn journal_put(ctx: &RunCtx, action: &str, value: &Value) -> IResult<()> {
    let json = value.to_json().map_err(|e| {
        Flow::Die(format!("The result is not JSON: {e}."))
    })?;
    host_call(
        ctx,
        "journal_put",
        &[Value::Str(action.to_string()), Value::from_json(&json)],
    )
    .await?;
    if let Ok(mut cache) = ctx.journal_cache.lock() {
        cache.insert(action.to_string(), value.clone());
    }
    Ok(())
}

async fn step_started(ctx: &RunCtx, name: &str, kind: &str) -> IResult<()> {
    host_call(
        ctx,
        "step_started",
        &[Value::Str(name.to_string()), Value::Str(kind.to_string())],
    )
    .await?;
    Ok(())
}

async fn step_ended(
    ctx: &RunCtx,
    name: &str,
    status: &str,
    detail: Option<&str>,
) -> IResult<()> {
    host_call(
        ctx,
        "step_ended",
        &[
            Value::Str(name.to_string()),
            Value::Str(status.to_string()),
            detail.map(|s| Value::Str(s.to_string())).unwrap_or(Value::Null),
        ],
    )
    .await?;
    Ok(())
}

async fn step_result(ctx: &RunCtx, name: &str, value: &Value, said: Option<&str>) -> IResult<()> {
    host_call(
        ctx,
        "step_result",
        &[
            Value::Str(name.to_string()),
            value.clone(),
            said.map(|s| Value::Str(s.to_string())).unwrap_or(Value::Null),
        ],
    )
    .await?;
    Ok(())
}

async fn run_status(ctx: &RunCtx, status: &str, detail: Option<&str>) -> IResult<()> {
    host_call(
        ctx,
        "run_status",
        &[
            Value::Str(status.to_string()),
            detail.map(|s| Value::Str(s.to_string())).unwrap_or(Value::Null),
        ],
    )
    .await?;
    Ok(())
}

async fn exec_prim(ctx: &RunCtx, call: &PrimCall) -> IResult<Value> {
    match call.kind.as_str() {
        "step" | "step.try" => {
            let name = call.fields[0].js_string();
            let options = call.fields[1].clone();
            let code = call.fields[2].clone();
            prim_step(ctx, &name, &options, &code, call.kind == "step.try").await
        }
        "agent" | "agent.try" => {
            let name = call.fields[0].js_string();
            let options = call.fields[1].clone();
            prim_agent(ctx, &name, &options, call.kind == "agent.try").await
        }
        "ask" => {
            let name = call.fields[0].js_string();
            let options = call.fields[1].clone();
            prim_ask(ctx, &name, &options).await
        }
        "wait" => {
            let name = call.fields[0].js_string();
            let options = call.fields[1].clone();
            prim_wait(ctx, &name, &options).await
        }
        "prWait" => {
            let name = call.fields[0].js_string();
            let pr = call.fields[1].clone();
            let options = call.fields[2].clone();
            prim_pr_wait(ctx, &name, &pr, &options).await
        }
        "sleep" => {
            let name = call.fields[0].js_string();
            let duration = duration_ms_of(&call.fields[1]).ok_or_else(|| {
                Flow::Die(format!(
                    "sleep(\"{name}\") cannot read {} as a duration. Write one such as \"5 minutes\".",
                    call.fields[1].js_string()
                ))
            })?;
            if !duration.is_finite() {
                return Err(Flow::Die(format!(
                    "sleep(\"{name}\") needs a finite duration. Use wait(...) to wait without a timeout."
                )));
            }
            prim_sleep(ctx, &name, duration).await
        }
        "title" => prim_title(ctx, &call.fields[0].js_string()).await,
        "tags" => prim_tags(ctx, &call.fields[0]).await,
        "subject" => prim_subject(ctx, &call.fields[0]).await,
        "invoke" => {
            let name = call.fields[0].js_string();
            let def = call.fields[1].clone();
            let payload = call.fields[2].clone();
            let options = call.fields[3].clone();
            prim_invoke(ctx, &name, &def, &payload, &options).await
        }
        "within" => {
            let pool = call.fields[0].js_string();
            let limit = call.fields[1].get("limit").as_num().unwrap_or(1.0) as i64;
            let body = call.fields[2].clone();
            prim_within(ctx, &pool, limit, &body).await
        }
        "storeTx" => {
            // No cross-key atomicity in this runtime (recorded as a gap):
            // the effect simply runs with step services available.
            let inner = call.fields[0].clone();
            exec_value_effect(ctx, &inner).await
        }
        "storeUpdate" => {
            // fields: [key, schema, fn]
            let key = call.fields[0].clone();
            let schema = call.fields[1].clone();
            let f = call.fields[2].clone();
            let entry = store_entry_object(&key, &schema);
            let get_effect = entry.get("get");
            let current = exec_value_effect(ctx, &get_effect).await?;
            let next = call_stored(ctx, &f, &Value::Undefined, &[current.clone()]).await?;
            if matches!(next, Value::Undefined) {
                host_call(ctx, "store_delete", &[key]).await?;
                Ok(option_none())
            } else {
                if let Some(schema) = schema_of(&schema) {
                    validate_value(&next, &schema).map_err(|e| {
                        Flow::Throw(err_obj(
                            format!(
                                "The stored value at {} does not fit its schema: {e}",
                                key.js_string()
                            ),
                            "StoreValueError",
                        ))
                    })?;
                }
                host_call(
                    ctx,
                    "store_set",
                    &[key, next.clone(), schema.clone()],
                )
                .await?;
                Ok(option_some(next))
            }
        }
        "storeEntries" => {
            // fields: [prefix, schema]
            let prefix = call.fields[0].js_string();
            let schema = call.fields[1].clone();
            let rows = host_call(
                ctx,
                "store_list",
                &[Value::Str(prefix.clone())],
            )
            .await?;
            let items = match &rows {
                Value::Array(items) => items.lock().map(|i| i.clone()).unwrap_or_default(),
                _ => Vec::new(),
            };
            let schema_def = schema_of(&schema);
            let mut out = Vec::new();
            for item in items {
                let key = item.get("key").js_string();
                let value = item.get("value");
                if let Some(def) = &schema_def {
                    validate_value(&value, def).map_err(|e| {
                        Flow::Throw(err_obj(
                            format!("The stored value at {key} does not fit its schema: {e}"),
                            "StoreValueError",
                        ))
                    })?;
                }
                out.push(Value::obj(vec![
                    ("key".to_string(), Value::Str(key)),
                    ("value".to_string(), value),
                ]));
            }
            Ok(Value::Array(Arc::new(Mutex::new(out))))
        }
        _ => Err(Flow::Die(format!(
            "Unknown workflow primitive \"{}\"",
            call.kind
        ))),
    }
}

fn retry_of(options: &Value) -> (i64, Option<Value>) {
    let retry = options.get("retry");
    if matches!(retry, Value::Undefined | Value::Null) {
        return (0, None);
    }
    let times = retry.get("times").as_num().unwrap_or(0.0) as i64;
    let schedule = match retry.get("schedule") {
        Value::Undefined => None,
        other => Some(other),
    };
    (times.max(0), schedule)
}

async fn run_step_code(
    ctx: &RunCtx,
    name: &str,
    code: &Value,
) -> IResult<Value> {
    let previous = {
        let mut guard = ctx.in_step.lock().map_err(poison)?;
        guard.replace(name.to_string())
    };
    let result = exec_value_effect(ctx, code).await;
    {
        let mut guard = ctx.in_step.lock().map_err(poison)?;
        *guard = previous;
    }
    result
}

async fn prim_step(
    ctx: &RunCtx,
    name: &str,
    options: &Value,
    code: &Value,
    try_mode: bool,
) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(format!(
            "`step` may only be used in a workflow body, not inside a step."
        )));
    }
    check_options(
        &format!("step(\"{name}\")"),
        options,
        &["returns", "retry"],
    )?;
    ctx.claim(name, false)?;
    let action = journal_action("step", name);
    if let Some(stored) = journal_get(ctx, &action).await? {
        return Ok(stored);
    }
    let returns = schema_of_option(options, "returns");
    let (times, schedule) = retry_of(options);
    let mut attempt = 0i64;
    loop {
        step_started(ctx, name, "step").await?;
        let executed = run_step_code(ctx, name, code).await;
        match executed {
            Ok(value) => {
                if let Some(schema) = &returns {
                    validate_value(&value, schema).map_err(|e| {
                        Flow::Die(format!(
                            "{name}: the result does not fit its returns: {e}"
                        ))
                    })?;
                }
                if value.to_json().is_err() {
                    return Err(Flow::Die(format!(
                        "{name}: the result is not JSON and cannot be stored"
                    )));
                }
                step_ended(ctx, name, "completed", None).await?;
                let _ = step_result(ctx, name, &value, None).await;
                let stored = if try_mode {
                    Value::obj(vec![
                        ("outcome".to_string(), Value::Str("done".to_string())),
                        ("value".to_string(), value),
                    ])
                } else {
                    value.clone()
                };
                journal_put(ctx, &action, &stored).await?;
                return Ok(stored);
            }
            Err(Flow::Cancelled) => return Err(Flow::Cancelled),
            Err(Flow::Pause { .. }) => return Err(Flow::Pause {
                step: name.to_string(),
                reason: "nested step failure".to_string(),
                held: false,
            }),
            Err(flow) => {
                let reason = match &flow {
                    Flow::Stop { reason, .. } => {
                        format!("{reason} (stop inside a step fails the step)")
                    }
                    Flow::Throw(value) => text_of(value),
                    Flow::Die(message) => message.clone(),
                    other => flow_text(other),
                };
                if attempt < times {
                    let delay = schedule_delay(schedule.as_ref(), attempt);
                    attempt += 1;
                    sleep_cancel(ctx, delay).await?;
                    continue;
                }
                step_ended(ctx, name, "failed", Some(&reason)).await?;
                if try_mode {
                    let stored = Value::obj(vec![
                        ("outcome".to_string(), Value::Str("failed".to_string())),
                        ("reason".to_string(), Value::Str(reason)),
                    ]);
                    journal_put(ctx, &action, &stored).await?;
                    return Ok(stored);
                }
                return Err(Flow::Pause {
                    step: name.to_string(),
                    reason,
                    held: false,
                });
            }
        }
    }
}

fn schema_of_option(options: &Value, key: &str) -> Option<Arc<SchemaDef>> {
    match options.get(key) {
        Value::Undefined => None,
        other => schema_of(&other),
    }
}

const AGENT_OPTIONS: [&str; 13] = [
    "brief",
    "returns",
    "model",
    "project",
    "environment",
    "thread",
    "issue",
    "timeout",
    "quiet",
    "title",
    "workspace",
    "runtimeMode",
    "interactionMode",
];

const NEW_THREAD_OPTIONS: [&str; 7] = [
    "project",
    "environment",
    "model",
    "title",
    "workspace",
    "runtimeMode",
    "interactionMode",
];

async fn prim_agent(
    ctx: &RunCtx,
    name: &str,
    options: &Value,
    try_mode: bool,
) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`agent` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    check_options(&format!("agent(\"{name}\")"), options, &AGENT_OPTIONS)?;
    let brief = options.opt_str("brief").ok_or_else(|| {
        Flow::Die(format!("agent(\"{name}\") needs a `brief`."))
    })?;
    let thread_opt = options.get("thread");
    let continues = !matches!(thread_opt, Value::Undefined | Value::Null);
    if continues {
        let shaping: Vec<&str> = NEW_THREAD_OPTIONS
            .iter()
            .filter(|key| !matches!(options.get(key), Value::Undefined))
            .copied()
            .collect();
        if !shaping.is_empty() {
            return Err(Flow::Die(format!(
                "agent(\"{name}\") continues `thread`, which keeps how it started. Drop {}.",
                shaping
                    .iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    ctx.claim(name, false)?;
    let action = journal_action("agent", name);
    if let Some(stored) = journal_get(ctx, &action).await? {
        return Ok(stored);
    }
    let returns_schema = schema_of_option(options, "returns");
    let timeout_ms = options
        .get("timeout")
        .as_num()
        .or_else(|| duration_ms_of(&options.get("timeout")));
    let quiet_ms = if returns_schema.is_some() {
        options
            .get("quiet")
            .as_num()
            .or_else(|| duration_ms_of(&options.get("quiet")))
    } else {
        None
    };
    let base_thread: Option<Value> = if continues { Some(thread_opt) } else { None };
    let mut round = 0i64;
    let mut problem = String::new();
    let mut died = false;
    let mut start_failed: Option<String> = None;
    loop {
        // Start (journaled per round so a restart reattaches to the same thread).
        let start_action = format!("agent/{name}/{round}/start");
        let turn = match journal_get(ctx, &start_action).await? {
            Some(turn) => turn,
            None => {
                step_started(ctx, name, "agent").await?;
                let thread_value = if round == 0 {
                    base_thread.clone().unwrap_or(Value::Undefined)
                } else {
                    // Round 2+ after a died turn: a continued thread stays
                    // continued; a fresh one starts fresh.
                    base_thread.clone().unwrap_or(Value::Undefined)
                };
                let output_schema_json = returns_schema
                    .as_ref()
                    .map(|s| Value::Str(schema_to_json_schema(s).to_string()));
                let spec = Value::obj(vec![
                    (
                        "key".to_string(),
                        Value::Str(format!("{}/{name}/{round}", ctx.run_id)),
                    ),
                    (
                        "title".to_string(),
                        Value::Str(
                            options
                                .opt_str("title")
                                .unwrap_or_else(|| format!("{}: {name}", ctx.workflow)),
                        ),
                    ),
                    ("brief".to_string(), Value::Str(brief.clone())),
                    (
                        "project".to_string(),
                        options.get("project"),
                    ),
                    ("thread".to_string(), thread_value),
                    ("model".to_string(), options.get("model")),
                    (
                        "runtimeMode".to_string(),
                        options.get("runtimeMode"),
                    ),
                    ("workspace".to_string(), options.get("workspace")),
                    (
                        "environment".to_string(),
                        options.get("environment"),
                    ),
                    ("issue".to_string(), options.get("issue")),
                    (
                        "outputSchemaJson".to_string(),
                        output_schema_json.unwrap_or(Value::Null),
                    ),
                ]);
                let turn = host_call(ctx, "agent_start", &[spec]).await?;
                // Record the thread on the step right away.
                let thread_id = turn.get("threadId").js_string();
                if !thread_id.is_empty() {
                    let _ = host_call(
                        ctx,
                        "step_thread",
                        &[Value::Str(name.to_string()), Value::Str(thread_id)],
                    )
                    .await;
                }
                journal_put(ctx, &start_action, &turn).await?;
                turn
            }
        };
        let failed = turn.opt_str("failed");
        let thread_id = turn.get("threadId").js_string();
        let started_at = turn.get("startedAt").as_num().unwrap_or(now_ms() as f64);
        if let Some(failed) = failed {
            start_failed = Some(format!("the agent could not be started: {failed}"));
            problem = start_failed.clone().unwrap_or_default();
            died = false;
            break;
        }
        // Corrections loop on this turn/thread.
        let mut settled: Option<Value> = None;
        let mut correction = 0i64;
        let mut current_prompt: Option<String> = None;
        loop {
            let remaining_timeout = timeout_ms.map(|limit| {
                let left = started_at + limit - now_ms() as f64;
                left.max(0.0)
            });
            run_status(ctx, "waiting", Some(&format!("agent {name}"))).await?;
            let awaited = host_call(
                ctx,
                "agent_await",
                &[
                    Value::Str(thread_id.clone()),
                    remaining_timeout
                        .map(|v| Value::Num(v))
                        .unwrap_or(Value::Null),
                    quiet_ms.map(|v| Value::Num(v)).unwrap_or(Value::Null),
                    current_prompt
                        .clone()
                        .map(Value::Str)
                        .unwrap_or(Value::Null),
                ],
            )
            .await?;
            let ending = awaited.opt_str("ending").unwrap_or_default();
            let reply = awaited.opt_str("reply").unwrap_or_default();
            let detail = awaited.opt_str("detail").unwrap_or_default();
            if ending != "completed" {
                died = ending == "failed";
                problem = format!(
                    "the agent's turn was {}: {detail}",
                    if ending == "stopped" { "stopped" } else { "cut short" }
                );
                break;
            }
            if returns_schema.is_none() {
                settled = Some(Value::obj(vec![
                    ("value".to_string(), Value::Str(reply.clone())),
                    (
                        "thread".to_string(),
                        thread_ref(&thread_id),
                    ),
                    ("said".to_string(), Value::Str(reply)),
                ]));
                break;
            }
            // With a returns schema: parse and validate the reply.
            let schema = returns_schema.clone().expect("returns checked");
            match extract_json_output(&reply) {
                Some(json_value) => {
                    let candidate = Value::from_json(&json_value);
                    match validate_value(&candidate, &schema) {
                        Ok(()) => {
                            settled = Some(Value::obj(vec![
                                ("value".to_string(), candidate),
                                (
                                    "thread".to_string(),
                                    thread_ref(&thread_id),
                                ),
                                ("said".to_string(), Value::Str(reply)),
                            ]));
                            break;
                        }
                        Err(error) => {
                            problem = format!(
                                "the agent's result did not fit: {error}"
                            );
                        }
                    }
                }
                None => {
                    problem = "the agent did not return a result: its turn ended with none accepted".to_string();
                }
            }
            if correction >= 2 {
                break;
            }
            correction += 1;
            let correction_prompt = if problem.contains("did not return") {
                "Your turn ended without an accepted result. Do not redo the work: reply with only the JSON result of what you did, nothing else.".to_string()
            } else {
                format!(
                    "The result you replied with does not fit: {problem}\nDo not redo the work: reply again with only a corrected JSON result."
                )
            };
            // Send the correction as a new turn on the same thread.
            match host_call(
                ctx,
                "agent_send",
                &[
                    Value::Str(thread_id.clone()),
                    Value::Str(correction_prompt),
                ],
            )
            .await
            {
                Ok(_) => {
                    current_prompt = None;
                    continue;
                }
                Err(flow) => {
                    if matches!(flow, Flow::Cancelled) {
                        return Err(flow);
                    }
                    problem = format!(
                        "{problem}, and it could not be asked again: {}",
                        flow_text(&flow)
                    );
                    break;
                }
            }
        }
        if let Some(done) = settled {
            let value = done.get("value");
            let said = done.opt_str("said");
            step_ended(ctx, name, "completed", None).await?;
            let _ = step_result(
                ctx,
                name,
                &value,
                said.as_deref(),
            )
            .await;
            run_status(ctx, "running", None).await?;
            let stored = if try_mode {
                Value::obj(vec![
                    ("outcome".to_string(), Value::Str("done".to_string())),
                    ("value".to_string(), value),
                    (
                        "thread".to_string(),
                        done.get("thread"),
                    ),
                ])
            } else {
                Value::obj(vec![
                    ("value".to_string(), value),
                    ("thread".to_string(), done.get("thread")),
                ])
            };
            journal_put(ctx, &action, &stored).await?;
            return Ok(stored);
        }
        // Died turns are tried once more (upstream retries a died turn once).
        if died && round % 2 == 0 {
            // Stop any lingering turn first.
            let _ = host_call(
                ctx,
                "agent_interrupt",
                &[Value::Str(thread_id.clone())],
            )
            .await;
            round += 1;
            continue;
        }
        break;
    }
    // Failure settlement.
    if try_mode {
        step_ended(ctx, name, "failed", Some(&problem)).await?;
        let mut fields = vec![
            ("outcome".to_string(), Value::Str("failed".to_string())),
            ("reason".to_string(), Value::Str(problem.clone())),
        ];
        if start_failed.is_none() {
            // Thread may exist even on failure; keep it for the caller.
            if let Some(turn) = journal_get(ctx, &format!("agent/{name}/{round}/start")).await? {
                let tid = turn.get("threadId").js_string();
                if !tid.is_empty() {
                    fields.push(("thread".to_string(), thread_ref(&tid)));
                }
            }
        }
        let stored = Value::obj(fields);
        journal_put(ctx, &action, &stored).await?;
        return Ok(stored);
    }
    step_ended(ctx, name, "failed", Some(&problem)).await?;
    Err(Flow::Pause {
        step: name.to_string(),
        reason: problem,
        // A start failure resumes on its own; a turn that died or gave up
        // waits for a person, like upstream.
        held: start_failed.is_none(),
    })
}

fn thread_ref(thread_id: &str) -> Value {
    Value::obj(vec![(
        "threadId".to_string(),
        Value::Str(thread_id.to_string()),
    )])
}

/// Extract a JSON value from an agent reply: the whole reply if it parses,
/// else the last fenced block, else the outermost {...} / [...] span.
fn extract_json_output(reply: &str) -> Option<Json> {
    let trimmed = reply.trim();
    if let Ok(value) = serde_json::from_str::<Json>(trimmed) {
        return Some(value);
    }
    // Last fenced code block.
    let mut last_fence: Option<String> = None;
    let mut current: Option<String> = None;
    for line in trimmed.lines() {
        if line.trim_start().starts_with("```") {
            if let Some(block) = current.take() {
                last_fence = Some(block);
            } else {
                current = Some(String::new());
            }
            continue;
        }
        if let Some(block) = &mut current {
            block.push_str(line);
            block.push('\n');
        }
    }
    if let Some(block) = last_fence {
        if let Ok(value) = serde_json::from_str::<Json>(&block) {
            return Some(value);
        }
    }
    // Outermost balanced span.
    for (open, close) in [('{', '}'), ('[', ']')] {
        if let Some(start) = trimmed.find(open) {
            let mut depth = 0i32;
            let mut in_str = false;
            let mut escaped = false;
            for (index, ch) in trimmed[start..].char_indices() {
                if escaped {
                    escaped = false;
                    continue;
                }
                match ch {
                    '\\' if in_str => escaped = true,
                    '"' => in_str = !in_str,
                    c if c == open && !in_str => depth += 1,
                    c if c == close && !in_str => {
                        depth -= 1;
                        if depth == 0 {
                            let span = &trimmed[start..start + index + ch.len_utf8()];
                            if let Ok(value) = serde_json::from_str::<Json>(span) {
                                return Some(value);
                            }
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    None
}

async fn prim_sleep(ctx: &RunCtx, name: &str, duration_ms: f64) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`sleep` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    ctx.claim(name, false)?;
    let action = journal_action("sleep", name);
    if journal_get(ctx, &action).await?.is_some() {
        return Ok(Value::Undefined);
    }
    step_started(ctx, name, "sleep").await?;
    // Persist the wake instant on the step so a restart keeps the deadline.
    let existing = host_call(
        ctx,
        "step_detail_get",
        &[Value::Str(name.to_string())],
    )
    .await
    .ok()
    .and_then(|v| v.opt_str("detail"))
    .and_then(|d| parse_iso_ms(&d));
    let deadline = match existing {
        Some(ms) => ms,
        None => {
            let ms = now_ms() + duration_ms as i64;
            let _ = host_call(
                ctx,
                "step_detail",
                &[
                    Value::Str(name.to_string()),
                    Value::Str(format_iso_ms(ms)),
                ],
            )
            .await;
            ms
        }
    };
    run_status(ctx, "waiting", Some(&format!("sleep {name}"))).await?;
    host_call(
        ctx,
        "sleep_until",
        &[Value::Num(deadline as f64)],
    )
    .await?;
    step_ended(ctx, name, "completed", None).await?;
    run_status(ctx, "running", None).await?;
    journal_put(ctx, &action, &Value::Null).await?;
    Ok(Value::Undefined)
}

/// Shared wait machinery for `wait`, `ask`, queue places, and child waits.
/// Returns Some(value) when woken with a value, None on timeout/withdraw.
struct WaitSpec {
    kind: &'static str,
    channel: Option<String>,
    schema: Option<Arc<SchemaDef>>,
    request: Option<Value>,
    deadline_ms: Option<i64>,
    watch: Option<Value>,
}

async fn prim_wait_as(
    ctx: &RunCtx,
    name: &str,
    spec: &WaitSpec,
    journaled_action: &str,
) -> IResult<Option<Value>> {
    if let Some(stored) = journal_get(ctx, journaled_action).await? {
        let expired = stored.get("expired").truthy();
        return Ok(if expired {
            None
        } else {
            Some(stored.get("value"))
        });
    }
    step_started(ctx, name, spec.kind).await?;
    let mut excluded: Vec<String> = Vec::new();
    loop {
        // Open (or re-open after a restart, keeping the stored deadline).
        let opened = host_call(
            ctx,
            "wait_open",
            &[
                Value::Str(name.to_string()),
                Value::Str(spec.kind.to_string()),
                spec.channel
                    .clone()
                    .map(Value::Str)
                    .unwrap_or(Value::Null),
                spec.request.clone().unwrap_or(Value::Null),
                spec.schema
                    .as_ref()
                    .map(|s| Value::Schema(s.clone()))
                    .unwrap_or(Value::Null),
                spec.deadline_ms
                    .map(|v| Value::Num(v as f64))
                    .unwrap_or(Value::Null),
                spec.watch.clone().unwrap_or(Value::Null),
            ],
        )
        .await?;
        let deadline = opened
            .get("deadline")
            .as_num()
            .map(|v| v as i64)
            .or(spec.deadline_ms);
        run_status(
            ctx,
            "waiting",
            Some(if spec.kind == "queue" {
                name
            } else {
                name
            }),
        )
        .await?;
        // Ask the host for the next mail item (blocking until one arrives,
        // the deadline passes, the wait is withdrawn, or the run is cancelled).
        let outcome = host_call(
            ctx,
            "wait_next",
            &[
                Value::Str(name.to_string()),
                Value::Array(Arc::new(Mutex::new(
                    wait_addresses(ctx, spec.channel.as_deref(), name)
                        .into_iter()
                        .map(|a| match a {
                            WaitAddr::Run => Value::obj(vec![
                                ("kind".to_string(), Value::Str("run".to_string())),
                                (
                                    "runId".to_string(),
                                    Value::Str(ctx.run_id.clone()),
                                ),
                                (
                                    "wait".to_string(),
                                    Value::Str(name.to_string()),
                                ),
                            ]),
                            WaitAddr::Channel(channel) => Value::obj(vec![
                                ("kind".to_string(), Value::Str("channel".to_string())),
                                (
                                    "workflow".to_string(),
                                    Value::Str(ctx.workflow.clone()),
                                ),
                                (
                                    "channel".to_string(),
                                    Value::Str(channel),
                                ),
                            ]),
                        })
                        .collect(),
                ))),
                Value::Array(Arc::new(Mutex::new(
                    excluded.iter().cloned().map(Value::Str).collect(),
                ))),
                deadline
                    .map(|v| Value::Num(v as f64))
                    .unwrap_or(Value::Null),
            ],
        )
        .await?;
        match outcome.opt_str("outcome").as_deref() {
            Some("mail") => {
                let mail_id = outcome.get("id").js_string();
                let value = outcome.get("value");
                let sender = outcome.get("sender");
                // Stamp answers for questions.
                let stamped = if spec.kind == "ask" {
                    stamp_answer(&value, &sender)
                } else {
                    value.clone()
                };
                if let Some(schema) = &spec.schema {
                    if let Err(error) = validate_value(&stamped, schema) {
                        let address_kind =
                            outcome.opt_str("addressKind").unwrap_or_default();
                        if address_kind == "run" {
                            let _ = host_call(
                                ctx,
                                "mail_delete",
                                &[Value::Str(mail_id)],
                            )
                            .await;
                        } else {
                            excluded.push(mail_id.clone());
                        }
                        let _ = host_call(
                            ctx,
                            "step_detail",
                            &[
                                Value::Str(name.to_string()),
                                Value::Str(format!(
                                    "It was signalled with a value it cannot read, and waits again: {error}"
                                )),
                            ],
                        )
                        .await;
                        continue;
                    }
                }
                let _ = host_call(
                    ctx,
                    "mail_deliver",
                    &[Value::Str(mail_id)],
                )
                .await;
                let _ = host_call(
                    ctx,
                    "wait_close",
                    &[Value::Str(name.to_string())],
                )
                .await;
                step_ended(ctx, name, "completed", None).await?;
                let _ = step_result(ctx, name, &stamped, None).await;
                run_status(ctx, "running", None).await?;
                let woke = Value::obj(vec![
                    ("expired".to_string(), Value::Bool(false)),
                    ("value".to_string(), stamped.clone()),
                ]);
                journal_put(ctx, journaled_action, &woke).await?;
                return Ok(Some(stamped));
            }
            Some("withdrawn") => {
                let withdrawn = outcome.get("withdrawn");
                let _ = host_call(
                    ctx,
                    "wait_close",
                    &[Value::Str(name.to_string())],
                )
                .await;
                step_ended(
                    ctx,
                    name,
                    "completed",
                    Some(&withdrawn_detail(&withdrawn)),
                )
                .await;
                let _ = step_result(
                    ctx,
                    name,
                    &Value::obj(vec![(
                        "withdrawn".to_string(),
                        withdrawn.clone(),
                    )]),
                    None,
                )
                .await;
                run_status(ctx, "running", None).await?;
                let woke = Value::obj(vec![
                    ("expired".to_string(), Value::Bool(true)),
                    ("value".to_string(), Value::Null),
                    ("withdrawn".to_string(), withdrawn),
                ]);
                journal_put(ctx, journaled_action, &woke).await?;
                return Ok(None);
            }
            Some("expired") => {
                let _ = host_call(
                    ctx,
                    "wait_close",
                    &[Value::Str(name.to_string())],
                )
                .await;
                step_ended(ctx, name, "completed", Some("timed out")).await?;
                run_status(ctx, "running", None).await?;
                let woke = Value::obj(vec![
                    ("expired".to_string(), Value::Bool(true)),
                    ("value".to_string(), Value::Null),
                ]);
                journal_put(ctx, journaled_action, &woke).await?;
                return Ok(None);
            }
            _ => {
                // Cancelled surfaces from the host as Flow::Cancelled already;
                // anything else is a defect.
                return Err(Flow::Die(format!(
                    "wait \"{name}\" ended unexpectedly: {}",
                    outcome.js_string()
                )));
            }
        }
    }
}

fn withdrawn_detail(withdrawn: &Value) -> String {
    let by = withdrawn.opt_str("by").unwrap_or_default();
    match withdrawn.get("reason") {
        Value::Null | Value::Undefined => format!("withdrawn by {by}"),
        other => format!("withdrawn by {by}: {}", other.js_string()),
    }
}

fn stamp_answer(value: &Value, sender: &Value) -> Value {
    let Some(props) = value.as_object_props() else {
        return value.clone();
    };
    let mut out: Vec<(String, Value)> = props
        .into_iter()
        .filter(|(k, _)| !matches!(k.as_str(), "answeredBy" | "answeredBySession" | "answeredAt"))
        .collect();
    if let Value::Str(by) = sender.get("answeredBy") {
        if !by.is_empty() {
            out.push(("answeredBy".to_string(), Value::Str(by)));
        }
    }
    if let Value::Str(session) = sender.get("answeredBySession") {
        if !session.is_empty() {
            out.push(("answeredBySession".to_string(), Value::Str(session)));
        }
    }
    match sender.get("answeredAt") {
        Value::Str(at) if !at.is_empty() => {
            out.push(("answeredAt".to_string(), Value::Str(at)));
        }
        _ => out.push((
            "answeredAt".to_string(),
            Value::Str(format_iso_ms(now_ms())),
        )),
    }
    Value::obj(out)
}

enum WaitAddr {
    Run,
    Channel(String),
}

fn wait_addresses(_ctx: &RunCtx, channel: Option<&str>, _name: &str) -> Vec<WaitAddr> {
    let mut out = vec![WaitAddr::Run];
    if let Some(channel) = channel {
        out.push(WaitAddr::Channel(channel.to_string()));
    }
    out
}

async fn prim_wait(ctx: &RunCtx, name: &str, options: &Value) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`wait` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    check_options(&format!("wait(\"{name}\")"), options, &["returns", "timeout", "channel"])?;
    ctx.claim(name, false)?;
    let schema = schema_of_option(options, "returns");
    let timeout = options
        .get("timeout")
        .as_num()
        .or_else(|| duration_ms_of(&options.get("timeout")));
    let deadline = timeout.map(|ms| now_ms() + ms as i64);
    let result = prim_wait_as(
        ctx,
        name,
        &WaitSpec {
            kind: "wait",
            channel: options.opt_str("channel"),
            schema,
            request: None,
            deadline_ms: deadline,
            watch: None,
        },
        &journal_action("wait", name),
    )
    .await?;
    Ok(match result {
        Some(value) => option_some(value),
        None => option_none(),
    })
}

async fn prim_ask(ctx: &RunCtx, name: &str, options: &Value) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`ask` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    check_options(
        &format!("ask(\"{name}\")"),
        options,
        &["title", "choices", "kind", "data", "links", "timeout"],
    )?;
    let title = options.opt_str("title").unwrap_or_default();
    let choices_value = options.get("choices");
    let raw_choices: Vec<Value> = match &choices_value {
        Value::Array(items) => items.lock().map(|i| i.clone()).unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut values: Vec<String> = Vec::new();
    let mut details: Vec<Value> = Vec::new();
    let mut need_reason: Vec<String> = Vec::new();
    for choice in &raw_choices {
        match choice {
            Value::Str(s) => values.push(s.clone()),
            Value::Object(_) => {
                let value = choice.opt_str("value").unwrap_or_default();
                let description = choice.opt_str("description");
                let require_reason = choice.get("requireReason").truthy();
                values.push(value.clone());
                let mut detail = vec![(
                    "value".to_string(),
                    Value::Str(value.clone()),
                )];
                if let Some(description) = &description {
                    if !description.trim().is_empty() {
                        detail.push((
                            "description".to_string(),
                            Value::Str(description.clone()),
                        ));
                    }
                }
                if require_reason {
                    detail.push(("requireReason".to_string(), Value::Bool(true)));
                    need_reason.push(value);
                }
                details.push(Value::obj(detail));
            }
            other => {
                return Err(Flow::Die(format!(
                    "ask(\"{name}\")'s choices are text or `{{ value, description?, requireReason? }}`, not {}.",
                    other.js_string()
                )));
            }
        }
    }
    if values.is_empty() {
        return Err(Flow::Die(format!(
            "ask(\"{name}\") needs choices to offer."
        )));
    }
    let links_value = options.get("links");
    let mut links: Vec<Value> = Vec::new();
    if let Value::Array(items) = &links_value {
        if let Ok(items) = items.lock() {
            for link in items.iter() {
                let label = link.opt_str("label").unwrap_or_default();
                let url = link.opt_str("url").unwrap_or_default();
                if !(url.starts_with("https://") || url.starts_with("http://")) {
                    return Err(Flow::Die(format!(
                        "ask(\"{name}\")'s links are `{{ label, url }}` each with an http or https url."
                    )));
                }
                links.push(Value::obj(vec![
                    ("label".to_string(), Value::Str(label)),
                    ("url".to_string(), Value::Str(url)),
                ]));
            }
        }
    }
    ctx.claim(name, false)?;
    // Build the answer schema: choice among values; reason required for some.
    let literals = values
        .iter()
        .map(|v| Value::Str(v.clone()))
        .collect::<Vec<_>>();
    let answer_schema = Arc::new(SchemaDef::Struct(vec![
        (
            "choice".to_string(),
            SchemaDef::Literals(literals),
            false,
        ),
        (
            "reason".to_string(),
            SchemaDef::Optional(Box::new(SchemaDef::Str)),
            true,
        ),
        (
            "answeredBy".to_string(),
            SchemaDef::Optional(Box::new(SchemaDef::Str)),
            true,
        ),
        (
            "answeredBySession".to_string(),
            SchemaDef::Optional(Box::new(SchemaDef::Str)),
            true,
        ),
        (
            "answeredAt".to_string(),
            SchemaDef::Optional(Box::new(SchemaDef::Str)),
            true,
        ),
    ]));
    let mut request_props = vec![
        ("title".to_string(), Value::Str(title)),
        (
            "choices".to_string(),
            Value::Array(Arc::new(Mutex::new(
                values.iter().cloned().map(Value::Str).collect(),
            ))),
        ),
    ];
    let described: Vec<Value> = details.clone();
    if !described.is_empty() {
        request_props.push((
            "choiceDetails".to_string(),
            Value::Array(Arc::new(Mutex::new(described))),
        ));
    }
    if !links.is_empty() {
        request_props.push((
            "links".to_string(),
            Value::Array(Arc::new(Mutex::new(links))),
        ));
    }
    if let Some(kind) = options.opt_str("kind") {
        request_props.push(("kind".to_string(), Value::Str(kind)));
    }
    let data = options.get("data");
    if !matches!(data, Value::Undefined) {
        request_props.push(("data".to_string(), data));
    }
    let timeout = options
        .get("timeout")
        .as_num()
        .or_else(|| duration_ms_of(&options.get("timeout")));
    let deadline = timeout.map(|ms| now_ms() + ms as i64);
    let schema_for_validation = answer_schema.clone();
    let result = prim_wait_as(
        ctx,
        name,
        &WaitSpec {
            kind: "ask",
            channel: None,
            schema: Some(schema_for_validation),
            request: Some(Value::obj(request_props)),
            deadline_ms: deadline,
            watch: None,
        },
        &journal_action("wait", name),
    )
    .await?;
    Ok(match result {
        Some(value) => {
            // requireReason is validated by the wait schema loosely; enforce
            // the plain rule upstream names to the answerer.
            let choice = value.opt_str("choice").unwrap_or_default();
            let reason_ok = !need_reason.contains(&choice)
                || value
                    .opt_str("reason")
                    .is_some_and(|r| !r.trim().is_empty());
            if !reason_ok {
                // The wait already closed; treat as if it reopened here by
                // pausing with the reason (the person was told by the
                // answer path validation on the server side normally).
                return Err(Flow::Die(format!(
                    "\"{choice}\" needs a reason. Send one with the answer."
                )));
            }
            option_some(value)
        }
        None => option_none(),
    })
}

async fn prim_pr_wait(
    ctx: &RunCtx,
    name: &str,
    pr: &Value,
    options: &Value,
) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`pullRequests.wait` may only be used in a workflow body, not inside a step."
                .to_string(),
        ));
    }
    check_options(&format!("pullRequests.wait(\"{name}\")"), options, &["until", "timeout"])?;
    ctx.claim(name, false)?;
    let action = journal_action("wait", name);
    if let Some(stored) = journal_get(ctx, &action).await? {
        return Ok(if stored.get("expired").truthy() {
            option_none()
        } else {
            option_some(stored.get("value"))
        });
    }
    step_started(ctx, name, "wait").await?;
    let until = options.opt_str("until").unwrap_or_else(|| "checks".to_string());
    let timeout = options
        .get("timeout")
        .as_num()
        .or_else(|| duration_ms_of(&options.get("timeout")));
    let deadline = timeout.map(|ms| now_ms() + ms as i64);
    run_status(ctx, "waiting", Some(name)).await?;
    let standing = host_call(
        ctx,
        "pr_wait_poll",
        &[
            pr.clone(),
            Value::Str(until),
            deadline.map(|v| Value::Num(v as f64)).unwrap_or(Value::Null),
        ],
    )
    .await?;
    let expired = standing.get("expired").truthy();
    let _ = host_call(ctx, "wait_close", &[Value::Str(name.to_string())]).await;
    step_ended(
        ctx,
        name,
        "completed",
        if expired { Some("timed out") } else { None },
    )
    .await?;
    if !expired {
        let _ = step_result(ctx, name, &standing.get("standing"), None).await;
    }
    run_status(ctx, "running", None).await?;
    let woke = Value::obj(vec![
        ("expired".to_string(), Value::Bool(expired)),
        (
            "value".to_string(),
            if expired {
                Value::Null
            } else {
                standing.get("standing")
            },
        ),
    ]);
    journal_put(ctx, &action, &woke).await?;
    Ok(if expired {
        option_none()
    } else {
        option_some(standing.get("standing"))
    })
}

async fn prim_title(ctx: &RunCtx, text: &str) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`title` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    let name = ctx.claim_numbered("title");
    ctx.claim(&name, true)?;
    let cut: String = text.chars().take(200).collect();
    if journal_get(ctx, &name).await?.is_none() {
        host_call(ctx, "run_title", &[Value::Str(cut.clone())]).await?;
        journal_put(ctx, &name, &Value::Str(cut)).await?;
    }
    Ok(Value::Undefined)
}

async fn prim_tags(ctx: &RunCtx, values: &Value) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`tags` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    let items: Vec<Value> = match values {
        Value::Array(items) => items.lock().map(|i| i.clone()).unwrap_or_default(),
        _ => {
            return Err(Flow::Die(
                "tags takes one list of words, as in tags([\"pr\", \"backlog\"]).".to_string(),
            ));
        }
    };
    let mut tags: Vec<String> = Vec::new();
    for item in &items {
        match item {
            Value::Str(s) if !s.trim().is_empty() => {
                if !tags.contains(s) {
                    tags.push(s.clone());
                }
            }
            _ => {
                return Err(Flow::Die(
                    "tags takes one list of words, as in tags([\"pr\", \"backlog\"]).".to_string(),
                ));
            }
        }
    }
    let name = ctx.claim_numbered("tags");
    ctx.claim(&name, true)?;
    if journal_get(ctx, &name).await?.is_none() {
        host_call(
            ctx,
            "run_tags",
            &[Value::Array(Arc::new(Mutex::new(
                tags.iter().cloned().map(Value::Str).collect(),
            )))],
        )
        .await?;
        journal_put(
            ctx,
            &name,
            &Value::Array(Arc::new(Mutex::new(
                tags.iter().cloned().map(Value::Str).collect(),
            ))),
        )
        .await?;
    }
    Ok(Value::Undefined)
}

async fn prim_subject(ctx: &RunCtx, value: &Value) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`subject` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    let name = ctx.claim_numbered("subject");
    ctx.claim(&name, true)?;
    if journal_get(ctx, &name).await?.is_none() {
        host_call(ctx, "run_subject", &[value.clone()]).await?;
        journal_put(ctx, &name, value).await?;
    }
    Ok(Value::Undefined)
}

async fn prim_invoke(
    ctx: &RunCtx,
    name: &str,
    def_value: &Value,
    payload: &Value,
    options: &Value,
) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`invoke` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    check_options(&format!("invoke(\"{name}\")"), options, &["key"])?;
    let def = match def_value {
        Value::WfDef(def) => def.clone(),
        _ => {
            return Err(Flow::Die(format!(
                "invoke takes the workflow definition, not its name: invoke(\"{name}\", …) was given {}. Pass what workflow(…) returned.",
                def_value.js_string()
            )));
        }
    };
    ctx.claim(name, false)?;
    // Start step (journaled).
    let start_name = format!("{name}/start");
    ctx.claim(&start_name, true)?;
    let start_action = journal_action("step", &start_name);
    let child_id = match journal_get(ctx, &start_action).await? {
        Some(stored) => stored.js_string(),
        None => {
            step_started(ctx, &start_name, "step").await?;
            let key = options
                .opt_str("key")
                .unwrap_or_else(|| format!("{}/{name}", ctx.run_id));
            let started = host_call(
                ctx,
                "run_start",
                &[
                    Value::Str(def.name.clone()),
                    Value::Num(def.version as f64),
                    payload.clone(),
                    Value::Str(key),
                    Value::obj(vec![
                        ("runId".to_string(), Value::Str(ctx.run_id.clone())),
                        ("wait".to_string(), Value::Str(name.to_string())),
                    ]),
                    Value::Null,
                ],
            )
            .await?;
            let child = started.opt_str("runId").unwrap_or_default();
            step_ended(ctx, &start_name, "completed", None).await?;
            let _ = step_result(
                ctx,
                &start_name,
                &Value::Str(child.clone()),
                None,
            )
            .await;
            journal_put(ctx, &start_action, &Value::Str(child.clone())).await?;
            child
        }
    };
    // Wait for the child (journaled as wait/<name> like upstream).
    let action = journal_action("wait", name);
    let ended = match journal_get(ctx, &action).await? {
        Some(stored) => stored,
        None => {
            step_started(ctx, name, "wait").await?;
            run_status(ctx, "waiting", Some(name)).await?;
            let outcome = host_call(
                ctx,
                "child_wait",
                &[Value::Str(child_id.clone())],
            )
            .await?;
            step_ended(ctx, name, "completed", None).await?;
            let _ = step_result(ctx, name, &outcome, None).await;
            run_status(ctx, "running", None).await?;
            journal_put(ctx, &action, &outcome).await?;
            outcome
        }
    };
    let outcome_kind = ended.opt_str("outcome").unwrap_or_default();
    if outcome_kind != "completed" {
        return Ok(Value::obj(vec![
            ("outcome".to_string(), Value::Str(outcome_kind)),
            (
                "reason".to_string(),
                Value::Str(ended.opt_str("reason").unwrap_or_default()),
            ),
        ]));
    }
    let child_value = ended.get("value");
    if let Some(schema) = &def.returns {
        validate_value(&child_value, schema).map_err(|e| {
            Flow::Pause {
                step: name.to_string(),
                reason: e,
                held: false,
            }
        })?;
    }
    Ok(Value::obj(vec![
        ("outcome".to_string(), Value::Str("completed".to_string())),
        ("value".to_string(), child_value),
    ]))
}

async fn prim_within(ctx: &RunCtx, pool: &str, limit: i64, body: &Value) -> IResult<Value> {
    if ctx.in_step_name().is_some() {
        return Err(Flow::Die(
            "`within` may only be used in a workflow body, not inside a step.".to_string(),
        ));
    }
    if pool.trim().is_empty() {
        return Err(Flow::Die(
            "within takes the pool's name first, as in within(\"builders\", { limit: 4 }, …)."
                .to_string(),
        ));
    }
    if limit < 1 {
        return Err(Flow::Die(format!(
            "within(\"{pool}\") takes a whole number of places of 1 or more, as in {{ limit: 4 }}."
        )));
    }
    {
        let held = ctx.pools_held.lock().map_err(poison)?;
        if held.contains_key(pool) {
            let outer = held.get(pool).cloned().unwrap_or_default();
            return Err(Flow::Die(format!(
                "within(\"{pool}\") in workflow {} is called inside {}. A run cannot wait for a place in a pool it already holds one in: it could wait for itself. Take the inner one out, or name it another pool.",
                ctx.workflow,
                if outer == "concurrency" {
                    format!("its concurrency, which is the pool \"{pool}\"")
                } else {
                    format!("within(\"{pool}\")")
                }
            )));
        }
    }
    // Numbered queue step name.
    let mut index = 1usize;
    let step_name = loop {
        let candidate = if index == 1 {
            format!("@pool:{pool}")
        } else {
            format!("@pool:{pool}#{index}")
        };
        let taken = ctx
            .claimed
            .lock()
            .map(|c| c.contains(&candidate))
            .unwrap_or(false);
        if !taken {
            break candidate;
        }
        index += 1;
    };
    ctx.claim(&step_name, true)?;
    let action = journal_action("wait", &step_name);
    let replayed = journal_get(ctx, &action).await?.is_some();
    if !replayed {
        step_started(ctx, &step_name, "queue").await?;
        let _ = host_call(
            ctx,
            "step_detail",
            &[
                Value::Str(step_name.clone()),
                Value::Str(pool.to_string()),
            ],
        )
        .await;
        run_status(ctx, "waiting", Some(&format!("queue {pool}"))).await?;
    }
    // Acquire (prioritised on replay/resume).
    host_call(
        ctx,
        "pool_acquire",
        &[
            Value::Str(step_name.clone()),
            Value::Str(pool.to_string()),
            Value::Num(limit as f64),
            Value::Bool(replayed),
        ],
    )
    .await?;
    if !replayed {
        step_ended(ctx, &step_name, "completed", None).await?;
        run_status(ctx, "running", None).await?;
        journal_put(
            ctx,
            &action,
            &Value::obj(vec![
                ("expired".to_string(), Value::Bool(false)),
                ("value".to_string(), Value::Null),
            ]),
        )
        .await?;
    }
    {
        let mut held = ctx.pools_held.lock().map_err(poison)?;
        held.insert(pool.to_string(), "within".to_string());
    }
    let result = exec_value_effect(ctx, body).await;
    {
        let mut held = ctx.pools_held.lock().map_err(poison)?;
        held.remove(pool);
    }
    match &result {
        Err(Flow::Pause { .. }) | Err(Flow::Stop { .. }) | Err(Flow::Cancelled) => {
            // The drive releases the run's places on pause/end/cancel.
            return result;
        }
        _ => {}
    }
    let _ = host_call(
        ctx,
        "pool_release",
        &[Value::Str(step_name.clone())],
    )
    .await;
    result
}

fn store_entry_object(key: &Value, schema: &Value) -> Value {
    Value::obj(vec![
        (
            "get".to_string(),
            effect_host("store_get", vec![key.clone(), schema.clone()]),
        ),
        (
            "set".to_string(),
            prim_store_setter(key.clone(), schema.clone()),
        ),
        (
            "delete".to_string(),
            host_closure("store_delete", vec![key.clone()]),
        ),
        (
            "update".to_string(),
            host_closure(
                "store_entry_update",
                vec![key.clone(), schema.clone()],
            ),
        ),
        ("key".to_string(), key.clone()),
    ])
}

fn prim_store_setter(key: Value, schema: Value) -> Value {
    // Calling set(value) yields an Effect that validates then writes; the
    // validation happens in exec_host_effect for store_set.
    host_closure("store_set", vec![key, schema])
}

// Builtin dispatch -----------------------------------------------------------

async fn call_builtin(
    ctx: &RunCtx,
    name: &str,
    this: &Value,
    args: &[Value],
) -> IResult<Value> {
    let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Undefined);
    match name {
        // Effect constructors
        "Effect.succeed" => Ok(Value::Effect(Arc::new(Effect::Succeed(arg(0))))),
        "Effect.fail" => Ok(Value::Effect(Arc::new(Effect::Fail(arg(0))))),
        "Effect.die" => Ok(Value::Effect(Arc::new(Effect::Die(text_of(&arg(0)))))),
        "Effect.gen" => match arg(0) {
            Value::Closure(closure) if closure.is_generator => {
                Ok(Value::Effect(Arc::new(Effect::Gen {
                    closure,
                    args: Vec::new(),
                })))
            }
            Value::Closure(closure) => Err(Flow::Die(
                "Effect.gen takes a generator function.".to_string(),
            )),
            _ => Err(Flow::Die("Effect.gen takes a generator function.".to_string())),
        },
        "Effect.fn" => {
            let closure = match (&args.first(), &args.get(1)) {
                (Some(Value::Closure(c)), _) => c.clone(),
                (_, Some(Value::Closure(c))) => c.clone(),
                _ => {
                    return Err(Flow::Die(
                        "Effect.fn takes a generator function.".to_string(),
                    ));
                }
            };
            Ok(Value::EffectFn(closure))
        }
        "Effect.flatMap" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::FlatMap(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Ok(Value::Transformer {
                    kind: "flatMap".to_string(),
                    f: Box::new(arg(0)),
                })
            }
        }
        "Effect.map" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::Map(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Ok(Value::Transformer {
                    kind: "map".to_string(),
                    f: Box::new(arg(0)),
                })
            }
        }
        "Effect.tap" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::Tap(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Ok(Value::Transformer {
                    kind: "tap".to_string(),
                    f: Box::new(arg(0)),
                })
            }
        }
        "Effect.andThen" => {
            if args.len() >= 2 {
                let first = arg(0);
                let second = arg(1);
                match &second {
                    Value::Effect(_) | Value::Generator(_) => Ok(Value::Effect(Arc::new(
                        Effect::FlatMap(Box::new(first), Box::new(closure_returning(second))),
                    ))),
                    // A function receives the previous value (data-last style
                    // also supported through the transformer below).
                    _ => Ok(Value::Effect(Arc::new(Effect::FlatMap(
                        Box::new(first),
                        Box::new(second),
                    )))),
                }
            } else {
                // One argument: in a pipe this is either an effect to run
                // next (value ignored) or a function of the previous value.
                match &arg(0) {
                    Value::Effect(_) | Value::Generator(_) => Ok(Value::Transformer {
                        kind: "andThenEffect".to_string(),
                        f: Box::new(arg(0)),
                    }),
                    _ => Ok(Value::Transformer {
                        kind: "andThen".to_string(),
                        f: Box::new(arg(0)),
                    }),
                }
            }
        }
        "Effect.catchAll" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::CatchAll(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Ok(Value::Transformer {
                    kind: "catchAll".to_string(),
                    f: Box::new(arg(0)),
                })
            }
        }
        "Effect.catchCause" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::CatchCause(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Ok(Value::Transformer {
                    kind: "catchCause".to_string(),
                    f: Box::new(arg(0)),
                })
            }
        }
        "Effect.catchTag" => {
            if args.len() >= 3 {
                Ok(Value::Effect(Arc::new(Effect::CatchTag {
                    eff: Box::new(arg(0)),
                    tag: arg(1).js_string(),
                    f: Box::new(arg(2)),
                })))
            } else if args.len() == 2 {
                // catchTag(tag)(f) curried form used in pipes.
                Ok(Value::Transformer {
                    kind: format!("catchTag:{}", arg(0).js_string()),
                    f: Box::new(arg(1)),
                })
            } else {
                Err(Flow::Die("Effect.catchTag needs an effect, a tag, and a handler.".to_string()))
            }
        }
        "Effect.orDie" => {
            if args.is_empty() {
                Ok(Value::Transformer {
                    kind: "orDie".to_string(),
                    f: Box::new(Value::Undefined),
                })
            } else {
                Ok(Value::Effect(Arc::new(Effect::OrDie(Box::new(arg(0))))))
            }
        }
        "Effect.ignore" => {
            if args.is_empty() {
                Ok(Value::Transformer {
                    kind: "ignore".to_string(),
                    f: Box::new(Value::Undefined),
                })
            } else {
                Ok(Value::Effect(Arc::new(Effect::Ignore(Box::new(arg(0))))))
            }
        }
        "Effect.as" => {
            if args.len() >= 2 {
                Ok(Value::Effect(Arc::new(Effect::As(
                    Box::new(arg(0)),
                    Box::new(arg(1)),
                ))))
            } else {
                Err(Flow::Die("Effect.as needs an effect and a value.".to_string()))
            }
        }
        "Effect.asVoid" => {
            if args.is_empty() {
                Ok(Value::Transformer {
                    kind: "asVoid".to_string(),
                    f: Box::new(Value::Undefined),
                })
            } else {
                Ok(Value::Effect(Arc::new(Effect::As(
                    Box::new(arg(0)),
                    Box::new(Value::Undefined),
                ))))
            }
        }
        "Effect.all" => {
            let items: Vec<Value> = match arg(0) {
                Value::Array(items) => items.lock().map(|i| i.clone()).unwrap_or_default(),
                other => vec![other],
            };
            Ok(Value::Effect(Arc::new(Effect::All(items))))
        }
        "Effect.retry" => {
            let (times, schedule) = match arg(1) {
                Value::Num(n) => (n as i64, None),
                Value::Object(_) => {
                    let opts = arg(1);
                    (
                        opts.get("times").as_num().unwrap_or(0.0) as i64,
                        match opts.get("schedule") {
                            Value::Undefined => None,
                            other => Some(other),
                        },
                    )
                }
                _ => (0, None),
            };
            Ok(Value::Effect(Arc::new(Effect::Retry {
                eff: Box::new(arg(0)),
                times,
                schedule,
            })))
        }
        "Effect.timeout" | "Effect.timeoutOption" => {
            let ms = duration_ms_of(&arg(1)).unwrap_or(0.0);
            Ok(Value::Effect(Arc::new(Effect::Timeout {
                eff: Box::new(arg(0)),
                ms,
                option: name.ends_with("Option"),
            })))
        }
        "Effect.delay" => {
            if args.len() >= 2 {
                let ms = duration_ms_of(&arg(1)).unwrap_or(0.0);
                Ok(Value::Effect(Arc::new(Effect::Delay(Box::new(arg(0)), ms))))
            } else {
                Ok(Value::Transformer {
                    kind: format!("delay:{}", duration_ms_of(&arg(0)).unwrap_or(0.0)),
                    f: Box::new(Value::Undefined),
                })
            }
        }
        "Effect.sleep" => {
            let ms = duration_ms_of(&arg(0)).ok_or_else(|| {
                Flow::Die(format!(
                    "Effect.sleep cannot read {} as a duration.",
                    arg(0).js_string()
                ))
            })?;
            Ok(Value::Effect(Arc::new(Effect::SleepMs(ms))))
        }
        "Effect.sync" => Ok(Value::Effect(Arc::new(Effect::Sync(Box::new(arg(0)))))),
        "Effect.suspend" => Ok(Value::Effect(Arc::new(Effect::Suspend(Box::new(arg(0)))))),
        "Effect.try" => {
            let opts = arg(0);
            let try_fn = opts.get("try");
            match try_fn {
                Value::Closure(_) | Value::EffectFn(_) => Ok(Value::Effect(Arc::new(
                    Effect::Suspend(Box::new(try_fn)),
                ))),
                other => Err(Flow::Die(format!(
                    "Effect.try needs a `try` function, not {}.",
                    other.js_string()
                ))),
            }
        }
        "Effect.promise" => Err(Flow::Die(
            "Effect.promise is not supported by this workflow runtime; use a step with synchronous host services instead."
                .to_string(),
        )),
        "Effect.runSync" | "Effect.runPromise" => {
            // Running an effect at the top level of a step definition is a
            // user error upstream too; surface it clearly.
            Err(Flow::Die(
                "Effects run inside workflow bodies and steps in this runtime; Effect.runSync/runPromise are not available."
                    .to_string(),
            ))
        }
        "Effect.pipeMethod" => {
            // Handled in call_method for Effect receivers; reaching here
            // means pipe was called on a non-Effect value.
            Err(Flow::Throw(err_obj(
                "pipe is only available on Effects".to_string(),
                "TypeError",
            )))
        }
        "Schema.pipeMethod" | "Schema.checkMethod" => Ok(this.clone()),
        // Schema constructors
        "Schema.Struct" => {
            let obj = arg(0);
            let mut fields = Vec::new();
            if let Some(props) = obj.as_object_props() {
                for (key, value) in props {
                    let (def, optional) = match schema_of(&value) {
                        Some(def) => match def.as_ref() {
                            SchemaDef::Optional(inner) => ((**inner).clone(), true),
                            SchemaDef::UndefinedOr(inner) => ((**inner).clone(), true),
                            other => (other.clone(), false),
                        },
                        None => (SchemaDef::Any, false),
                    };
                    fields.push((key, def, optional));
                }
            }
            Ok(Value::Schema(Arc::new(SchemaDef::Struct(fields))))
        }
        "Schema.Array" => {
            let inner = schema_of(&arg(0)).map(|s| (*s).clone()).unwrap_or(SchemaDef::Any);
            Ok(Value::Schema(Arc::new(SchemaDef::Array(Box::new(inner)))))
        }
        "Schema.Record" => {
            let value_schema = schema_of(&arg(1)).map(|s| (*s).clone()).unwrap_or(SchemaDef::Any);
            Ok(Value::Schema(Arc::new(SchemaDef::Record(
                Box::new(SchemaDef::Str),
                Box::new(value_schema),
            ))))
        }
        "Schema.Union" => {
            let mut options = Vec::new();
            let collect = |v: &Value, out: &mut Vec<SchemaDef>| {
                if let Value::Array(items) = v {
                    if let Ok(items) = items.lock() {
                        for item in items.iter() {
                            if let Some(def) = schema_of(item) {
                                out.push((*def).clone());
                            }
                        }
                        return;
                    }
                }
                if let Some(def) = schema_of(v) {
                    out.push((*def).clone());
                }
            };
            for a in args {
                collect(a, &mut options);
            }
            Ok(Value::Schema(Arc::new(SchemaDef::Union(options))))
        }
        "Schema.Literals" => {
            let mut literals = Vec::new();
            for a in args {
                match a {
                    Value::Array(items) => {
                        if let Ok(items) = items.lock() {
                            literals.extend(items.iter().cloned());
                        }
                    }
                    other => literals.push(other.clone()),
                }
            }
            Ok(Value::Schema(Arc::new(SchemaDef::Literals(literals))))
        }
        "Schema.NullOr" => {
            let inner = schema_of(&arg(0)).map(|s| (*s).clone()).unwrap_or(SchemaDef::Any);
            Ok(Value::Schema(Arc::new(SchemaDef::NullOr(Box::new(inner)))))
        }
        "Schema.UndefinedOr" => {
            let inner = schema_of(&arg(0)).map(|s| (*s).clone()).unwrap_or(SchemaDef::Any);
            Ok(Value::Schema(Arc::new(SchemaDef::UndefinedOr(Box::new(inner)))))
        }
        "Schema.optional" => {
            let inner = schema_of(&arg(0)).map(|s| (*s).clone()).unwrap_or(SchemaDef::Any);
            Ok(Value::Schema(Arc::new(SchemaDef::Optional(Box::new(inner)))))
        }
        "Schema.Tuple" => {
            let mut items = Vec::new();
            for a in args {
                match a {
                    Value::Array(list) => {
                        if let Ok(list) = list.lock() {
                            for item in list.iter() {
                                if let Some(def) = schema_of(item) {
                                    items.push((*def).clone());
                                }
                            }
                        }
                    }
                    other => {
                        if let Some(def) = schema_of(other) {
                            items.push((*def).clone());
                        }
                    }
                }
            }
            Ok(Value::Schema(Arc::new(SchemaDef::Tuple(items))))
        }
        "Schema.isSchema" => Ok(Value::Bool(schema_of(&arg(0)).is_some())),
        "Schema.toJsonSchemaDocument" => {
            let schema = schema_of(&arg(0)).unwrap_or(Arc::new(SchemaDef::Any));
            Ok(Value::from_json(&json!({
                "schema": schema_to_json_schema(&schema),
                "definitions": {}
            })))
        }
        // Option
        "Option.some" => Ok(option_some(arg(0))),
        "Option.isNone" => Ok(Value::Bool(is_option_none(&arg(0)))),
        "Option.isSome" => Ok(Value::Bool(is_option_some(&arg(0)))),
        "Option.getOrUndefined" => Ok(value_or_undefined(&arg(0))),
        "Option.getOrNull" => Ok(value_or_null(&arg(0))),
        "Option.getOrElse" => {
            let value = &arg(0);
            if is_option_some(value) {
                Ok(value.get("value"))
            } else {
                call_stored(ctx, &arg(1), &Value::Undefined, &[]).await
            }
        }
        "Option.map" => {
            let value = arg(0);
            if is_option_some(&value) {
                let mapped = call_stored(ctx, &arg(1), &Value::Undefined, &[value.get("value")]).await?;
                Ok(option_some(mapped))
            } else {
                Ok(option_none())
            }
        }
        "Option.flatMap" => {
            let value = arg(0);
            if is_option_some(&value) {
                call_stored(ctx, &arg(1), &Value::Undefined, &[value.get("value")]).await
            } else {
                Ok(option_none())
            }
        }
        "Option.filter" => {
            let value = arg(0);
            if is_option_some(&value) {
                let keep = call_stored(
                    ctx,
                    &arg(1),
                    &Value::Undefined,
                    &[value.get("value")],
                )
                .await?;
                Ok(if keep.truthy() { value } else { option_none() })
            } else {
                Ok(option_none())
            }
        }
        "Option.fromNullable" => Ok(if matches!(arg(0), Value::Null | Value::Undefined) {
            option_none()
        } else {
            option_some(arg(0))
        }),
        "Option.all" => Ok(option_none()),
        // Duration / Schedule
        "Duration.millis" => Ok(Value::Num(to_number(&arg(0)))),
        "Duration.seconds" => Ok(Value::Num(to_number(&arg(0)) * 1000.0)),
        "Duration.minutes" => Ok(Value::Num(to_number(&arg(0)) * 60_000.0)),
        "Duration.hours" => Ok(Value::Num(to_number(&arg(0)) * 3_600_000.0)),
        "Duration.days" => Ok(Value::Num(to_number(&arg(0)) * 86_400_000.0)),
        "Duration.weeks" => Ok(Value::Num(to_number(&arg(0)) * 604_800_000.0)),
        "Duration.fromInput" => match duration_ms_of(&arg(0)) {
            Some(ms) => Ok(Value::Num(ms)),
            None => Ok(Value::Undefined),
        },
        "Duration.isFinite" => Ok(Value::Bool(
            duration_ms_of(&arg(0)).is_some_and(|ms| ms.is_finite()),
        )),
        "Schedule.exponential" => Ok(schedule_value(
            "exponential",
            duration_ms_of(&arg(0)).unwrap_or(1000.0),
        )),
        "Schedule.spaced" => Ok(schedule_value(
            "spaced",
            duration_ms_of(&arg(0)).unwrap_or(1000.0),
        )),
        "Schedule.fixed" => Ok(schedule_value(
            "fixed",
            duration_ms_of(&arg(0)).unwrap_or(1000.0),
        )),
        "Schedule.recurs" => Ok(schedule_value("recurs", 0.0)),
        "Schedule.forever" => Ok(schedule_value("forever", 0.0)),
        // console / JSON / Math / std
        "console.log" | "console.warn" | "console.error" => {
            let text = args
                .iter()
                .map(|a| match a {
                    Value::Str(s) => s.clone(),
                    other => other.js_string(),
                })
                .collect::<Vec<_>>()
                .join(" ");
            if name == "console.error" {
                tracing::error!(target: "workflow", "{text}");
            } else if name == "console.warn" {
                tracing::warn!(target: "workflow", "{text}");
            } else {
                tracing::info!(target: "workflow", "{text}");
            }
            Ok(Value::Undefined)
        }
        "JSON.stringify" => {
            let value = arg(0);
            if matches!(value, Value::Undefined) {
                return Ok(Value::Undefined);
            }
            match value.to_json() {
                Ok(json) => Ok(Value::Str(json.to_string())),
                Err(e) => Err(Flow::Throw(err_obj(e, "TypeError"))),
            }
        }
        "JSON.parse" => {
            let text = arg(0).js_string();
            match serde_json::from_str::<Json>(&text) {
                Ok(json) => Ok(Value::from_json(&json)),
                Err(e) => Err(Flow::Throw(err_obj(
                    format!("JSON.parse failed: {e}"),
                    "SyntaxError",
                ))),
            }
        }
        _ if name.starts_with("Math.") => math_builtin(ctx, &name[5..], args),
        "Object.keys" => Ok(string_array(value_keys(&arg(0)))),
        "Object.values" => Ok(Value::Array(Arc::new(Mutex::new(
            value_keys(&arg(0))
                .into_iter()
                .map(|k| arg(0).get(&k))
                .collect(),
        )))),
        "Object.entries" => Ok(Value::Array(Arc::new(Mutex::new(
            value_keys(&arg(0))
                .into_iter()
                .map(|k| {
                    Value::Array(Arc::new(Mutex::new(vec![
                        Value::Str(k.clone()),
                        arg(0).get(&k),
                    ])))
                })
                .collect(),
        )))),
        "Object.assign" => {
            let target = arg(0);
            for source in args.iter().skip(1) {
                if let Some(props) = source.as_object_props() {
                    for (k, v) in props {
                        target.set_prop(&k, v);
                    }
                }
            }
            Ok(target)
        }
        "Object.fromEntries" => {
            let object = Value::obj(Vec::new());
            if let Value::Array(items) = &arg(0) {
                if let Ok(items) = items.lock() {
                    for item in items.iter() {
                        if let Value::Array(pair) = item {
                            if let Ok(pair) = pair.lock() {
                                if pair.len() >= 2 {
                                    object.set_prop(&pair[0].js_string(), pair[1].clone());
                                }
                            }
                        }
                    }
                }
            }
            Ok(object)
        }
        "Object.create" => Ok(Value::obj(Vec::new())),
        "Object.hasOwn" => Ok(Value::Bool(!matches!(
            arg(0).get(&arg(1).js_string()),
            Value::Undefined
        ))),
        "Array.isArray" => Ok(Value::Bool(matches!(arg(0), Value::Array(_)))),
        "Array.from" => {
            let items = collect_iterable(ctx, &arg(0)).await.unwrap_or_default();
            let mapped = if args.len() > 1 {
                let mut out = Vec::new();
                for (index, item) in items.iter().enumerate() {
                    out.push(
                        call_stored(
                            ctx,
                            &arg(1),
                            &Value::Undefined,
                            &[item.clone(), Value::Num(index as f64)],
                        )
                        .await?,
                    );
                }
                out
            } else {
                items
            };
            Ok(Value::Array(Arc::new(Mutex::new(mapped))))
        }
        "std.identity" => Ok(arg(0)),
        "std.Array.of" => Ok(Value::Array(Arc::new(Mutex::new(args.to_vec())))),
        "std.String" => Ok(Value::Str(arg(0).js_string())),
        "std.Number" => Ok(Value::Num(to_number(&arg(0)))),
        "std.Boolean" => Ok(Value::Bool(arg(0).truthy())),
        "std.Date" => Ok(Value::Date(match arg(0) {
            Value::Undefined => now_ms(),
            Value::Date(ms) => ms,
            Value::Str(ref s) => parse_iso_ms(s).unwrap_or(0),
            other => to_number(&other) as i64,
        })),
        "std.Map" => Ok(Value::Map(Arc::new(Mutex::new(Vec::new())))),
        "std.Set" => Ok(Value::Set(Arc::new(Mutex::new(Vec::new())))),
        "std.Error" | "std.TypeError" | "std.RangeError" | "std.SyntaxError" => {
            let err_name = name.strip_prefix("std.").unwrap_or("Error");
            Ok(err_obj(arg(0).js_string(), err_name))
        }
        "std.Promise" => Err(Flow::Die(
            "Promises are not supported by this workflow runtime; use steps with host services instead."
                .to_string(),
        )),
        "std.parseInt" => {
            let text = arg(0).js_string();
            let radix = arg(1).as_num().unwrap_or(10.0) as u32;
            let digits: String = text
                .trim_start()
                .trim_start_matches(['-', '+'])
                .chars()
                .take_while(|c| c.to_digit(radix.max(2)).is_some())
                .collect();
            let sign = if text.trim_start().starts_with('-') {
                -1.0
            } else {
                1.0
            };
            Ok(Value::Num(
                i64::from_str_radix(&digits, radix.max(2))
                    .map(|v| sign * v as f64)
                    .unwrap_or(f64::NAN),
            ))
        }
        "std.parseFloat" => Ok(Value::Num(arg(0).js_string().trim().parse::<f64>().unwrap_or(f64::NAN))),
        "std.isNaN" => Ok(Value::Bool(to_number(&arg(0)).is_nan())),
        "std.isFinite" => Ok(Value::Bool(to_number(&arg(0)).is_finite())),
        "std.encodeURIComponent" => Ok(Value::Str(percent_encode(&arg(0).js_string(), true))),
        "std.decodeURIComponent" => Ok(Value::Str(percent_decode(&arg(0).js_string()))),
        "std.encodeURI" => Ok(Value::Str(percent_encode(&arg(0).js_string(), false))),
        "std.decodeURI" => Ok(Value::Str(percent_decode(&arg(0).js_string()))),
        "std.setTimeout" | "std.setInterval" => {
            // No event loop to fire timers with; return an id and never run
            // the callback (observable only if code depends on it firing,
            // which would hang upstream-style waiting too).
            Ok(Value::Num(0.0))
        }
        "std.clearTimeout" => Ok(Value::Undefined),
        "std.fetch" => Err(Flow::Die(
            "fetch is not available in this server's workflow runtime. Use a step with the built-in services (store, issues, pullRequests, runs) instead."
                .to_string(),
        )),
        // T3 primitives that build effects
        "T3.step" => {
            check_options(&format!("step(\"{}\")", arg(0).js_string()), &arg(1), &["returns", "retry"])?;
            Ok(prim("step", vec![arg(0), arg(1), arg(2)]))
        }
        "T3.step.try" => Ok(prim("step.try", vec![arg(0), arg(1), arg(2)])),
        "T3.agent" => Ok(prim("agent", vec![arg(0), arg(1)])),
        "T3.agent.try" => Ok(prim("agent.try", vec![arg(0), arg(1)])),
        "T3.ask" => Ok(prim("ask", vec![arg(0), arg(1)])),
        "T3.wait" => Ok(prim("wait", vec![arg(0), arg(1)])),
        "T3.pullRequests.wait" => Ok(prim("prWait", vec![arg(0), arg(1), arg(2)])),
        "T3.sleep" => Ok(prim("sleep", vec![arg(0), arg(1)])),
        "T3.title" => {
            if args.len() > 1 {
                return Err(Flow::Die(
                    "title takes only the text, as in title(`Release ${name}`), and no step name."
                        .to_string(),
                ));
            }
            Ok(prim("title", vec![Value::Str(arg(0).js_string())]))
        }
        "T3.tags" => Ok(prim("tags", vec![arg(0)])),
        "T3.subject" => Ok(prim("subject", vec![arg(0)])),
        "T3.stop" => Ok(Value::Effect(Arc::new(Effect::Stop {
            reason: arg(0).js_string(),
            skipped: false,
        }))),
        "T3.skip" => Ok(Value::Effect(Arc::new(Effect::Stop {
            reason: arg(0).js_string(),
            skipped: true,
        }))),
        "T3.invoke" => Ok(prim(
            "invoke",
            vec![arg(0), arg(1), arg(2), arg(3)],
        )),
        "T3.within" => {
            let pool = arg(0).js_string();
            if pool.trim().is_empty() {
                return Err(Flow::Die(
                    "within takes the pool's name first, as in within(\"builders\", { limit: 4 }, …)."
                        .to_string(),
                ));
            }
            check_options(&format!("within(\"{pool}\")"), &arg(1), &["limit"])?;
            let limit = arg(1).get("limit").as_num().unwrap_or(f64::NAN);
            if !limit.is_finite() || limit.fract() != 0.0 || limit < 1.0 {
                return Err(Flow::Die(format!(
                    "within(\"{pool}\") takes a whole number of places of 1 or more, as in {{ limit: 4 }}."
                )));
            }
            Ok(prim("within", vec![arg(0), arg(1), arg(2)]))
        }
        "T3.workflow" => builtin_workflow(ctx, args),
        "T3.every" => builtin_every(&arg(0)),
        "T3.daily" => builtin_daily(args),
        "T3.webhook" => builtin_webhook(args),
        "T3.issues.opened" => builtin_opened("issues", args),
        "T3.pullRequests.opened" => builtin_opened("pullRequests", args),
        // Step services (return Effects; exec_host_effect checks context)
        "T3.signal" => Ok(effect_host(
            "signal_send",
            vec![arg(0), arg(1), arg(2)],
        )),
        "T3.signalAll" => Ok(effect_host(
            "signal_all",
            vec![arg(0), arg(1)],
        )),
        "T3.start" => Ok(effect_host("step_start", vec![arg(0), arg(1), arg(2)])),
        "T3.runs" => Ok(effect_host("runs_list", vec![arg(0)])),
        "T3.cancel" => Ok(effect_host("runs_cancel", vec![arg(0), arg(1)])),
        "T3.withdraw" => Ok(effect_host("withdraw", vec![arg(0)])),
        "T3.store.entry" => Ok(store_entry_object(&arg(0), &arg(1))),
        "T3.store.entries" => Ok(prim(
            "storeEntries",
            vec![arg(0), arg(1)],
        )),
        "T3.store.transaction" => Ok(prim("storeTx", vec![arg(0)])),
        _ => Err(Flow::Die(format!(
            "The workflow runtime does not provide \"{name}\" yet."
        ))),
    }
}

fn value_or_undefined(value: &Value) -> Value {
    if is_option_some(value) {
        value.get("value")
    } else {
        Value::Undefined
    }
}

fn value_or_null(value: &Value) -> Value {
    if is_option_some(value) {
        value.get("value")
    } else {
        Value::Null
    }
}

fn schedule_value(kind: &str, base_ms: f64) -> Value {
    Value::obj(vec![
        ("kind".to_string(), Value::Str(kind.to_string())),
        ("baseMs".to_string(), Value::Num(base_ms)),
        ("_tag".to_string(), Value::Str("Schedule".to_string())),
    ])
}

fn value_keys(value: &Value) -> Vec<String> {
    match value {
        Value::Object(_) => value
            .as_object_props()
            .unwrap_or_default()
            .into_iter()
            .map(|(k, _)| k)
            .collect(),
        Value::Array(items) => items
            .lock()
            .map(|i| (0..i.len()).map(|n| n.to_string()).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn string_array(items: Vec<String>) -> Value {
    Value::Array(Arc::new(Mutex::new(
        items.into_iter().map(Value::Str).collect(),
    )))
}

fn math_builtin(_ctx: &RunCtx, op: &str, args: &[Value]) -> IResult<Value> {
    let n = |i: usize| args.get(i).map(to_number).unwrap_or(f64::NAN);
    Ok(Value::Num(match op {
        "floor" => n(0).floor(),
        "ceil" => n(0).ceil(),
        "round" => n(0).round(),
        "trunc" => n(0).trunc(),
        "abs" => n(0).abs(),
        "max" => args.iter().map(to_number).fold(f64::NEG_INFINITY, f64::max),
        "min" => args.iter().map(to_number).fold(f64::INFINITY, f64::min),
        "pow" => n(0).powf(n(1)),
        "sqrt" => n(0).sqrt(),
        "log" => n(0).ln(),
        "exp" => n(0).exp(),
        "sin" => n(0).sin(),
        "cos" => n(0).cos(),
        "tan" => n(0).tan(),
        "sign" => {
            if n(0) > 0.0 {
                1.0
            } else if n(0) < 0.0 {
                -1.0
            } else {
                0.0
            }
        }
        "hypot" => args.iter().map(|a| to_number(a).powi(2)).sum::<f64>().sqrt(),
        "imul" => (n(0) as i64).wrapping_mul(n(1) as i64) as f64,
        "clz32" => {
            let v = n(0) as u32;
            if v == 0 {
                32.0
            } else {
                v.leading_zeros() as f64
            }
        }
        "random" => _ctx_random(_ctx),
        _ => f64::NAN,
    }))
}

fn _ctx_random(ctx: &RunCtx) -> f64 {
    ctx.random()
}

fn percent_encode(text: &str, component: bool) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!component && matches!(byte, b';' | b'/' | b'?' | b':' | b'@' | b'&' | b'=' | b'+' | b'$' | b',' | b'#' | b'!' | b'\'' | b'(' | b')' | b'*'));
        if unreserved {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// Triggers and workflow() ----------------------------------------------------

fn builtin_workflow(ctx: &RunCtx, args: &[Value]) -> IResult<Value> {
    let name = args.first().map(|v| v.js_string()).unwrap_or_default();
    let options = args.get(1).cloned().unwrap_or(Value::Undefined);
    let body = args.get(2).cloned().unwrap_or(Value::Undefined);
    check_options(
        &format!("workflow(\"{name}\")"),
        &options,
        &[
            "version",
            "payload",
            "returns",
            "resumeAfter",
            "triggers",
            "asks",
            "concurrency",
            "onEnd",
        ],
    )?;
    let version = options.get("version").as_num().ok_or_else(|| {
        Flow::Die(format!(
            "workflow(\"{name}\") needs a `version`."
        ))
    })? as i64;
    let payload = options.get("payload");
    let payload_schema = schema_of(&payload).ok_or_else(|| {
        Flow::Die(format!(
            "workflow(\"{name}\") needs a `payload` schema, as in {{ payload: Schema.Struct({{}}) }}."
        ))
    })?;
    let returns_schema = match options.get("returns") {
        Value::Undefined => None,
        other => Some(schema_of(&other).ok_or_else(|| {
            Flow::Die(format!(
                "workflow(\"{name}\")'s `returns` must be a schema."
            ))
        })?),
    };
    let mut resume_after_ms: Vec<i64> = vec![5 * 60_000, 20 * 60_000, 80 * 60_000];
    if let Value::Array(items) = &options.get("resumeAfter") {
        if let Ok(items) = items.lock() {
            resume_after_ms = Vec::new();
            for item in items.iter() {
                let ms = duration_ms_of(item).ok_or_else(|| {
                    Flow::Die(format!(
                        "workflow(\"{name}\")'s resumeAfter cannot read {} as a duration. Write one such as \"5 minutes\".",
                        item.js_string()
                    ))
                })?;
                resume_after_ms.push(ms as i64);
            }
        }
    }
    let mut triggers: Vec<Value> = Vec::new();
    if let Value::Array(items) = &options.get("triggers") {
        if let Ok(items) = items.lock() {
            triggers = items.clone();
        }
    }
    // Trigger shapes are validated by their constructors; duplicate hook
    // names / schedules are refused like upstream.
    {
        let mut seen: HashSet<String> = HashSet::new();
        for trigger in &triggers {
            let id = trigger
                .opt_str("id")
                .unwrap_or_else(|| trigger.js_string());
            if !seen.insert(id.clone()) {
                let message = if id.starts_with("webhook:") {
                    format!(
                        "workflow(\"{name}\") has two hooks named \"{}\". Give each its own name.",
                        id.strip_prefix("webhook:").unwrap_or_default()
                    )
                } else if id.starts_with("every:") || id.starts_with("daily:") {
                    format!(
                        "workflow(\"{name}\") lists the same schedule twice. List it once."
                    )
                } else {
                    format!(
                        "workflow(\"{name}\") lists the same trigger twice. List it once."
                    )
                };
                return Err(Flow::Die(message));
            }
        }
    }
    let mut asks: Vec<(String, String)> = Vec::new();
    if let Some(props) = options.get("asks").as_object_props() {
        for (kind, label) in props {
            match &label {
                Value::Str(s) if !kind.trim().is_empty() => asks.push((kind, s.clone())),
                _ => {
                    return Err(Flow::Die(format!(
                        "workflow(\"{name}\")'s asks gives the kind \"{kind}\" no label. Each kind takes one, as in asks: {{ feature: \"Feature wanted?\" }}."
                    )));
                }
            }
        }
    }
    let concurrency = match options.get("concurrency") {
        Value::Undefined => None,
        other => {
            let n = other.as_num().unwrap_or(f64::NAN);
            if !n.is_finite() || n.fract() != 0.0 || n < 1.0 {
                return Err(Flow::Die(format!(
                    "workflow(\"{name}\")'s concurrency takes a whole number of places of 1 or more, as in {{ limit: 4 }}."
                )));
            }
            Some(n as i64)
        }
    };
    let on_end = match options.get("onEnd") {
        Value::Undefined => None,
        other => Some(other),
    };
    let def = Arc::new(WfDef {
        name: name.clone(),
        version,
        payload: payload_schema,
        returns: returns_schema,
        resume_after_ms,
        triggers,
        asks,
        concurrency,
        on_end,
        body,
    });
    let handle = Value::WfDef(def);
    if let Some(collector) = &ctx.load_collector {
        if let Ok(mut defs) = collector.lock() {
            defs.push(handle.clone());
        }
    }
    Ok(handle)
}

fn builtin_every(arg: &Value) -> IResult<Value> {
    let label = format!("every({})", arg.js_string());
    let ms = duration_ms_of(arg).ok_or_else(|| {
        Flow::Die(format!(
            "{label} cannot read {} as a duration. Write one such as \"5 minutes\".",
            arg.js_string()
        ))
    })?;
    if !ms.is_finite() {
        return Err(Flow::Die(format!("{label} needs a finite interval.")));
    }
    if ms < 60_000.0 {
        return Err(Flow::Die(format!(
            "{label} is shorter than the shortest, one minute."
        )));
    }
    Ok(trigger_value(
        "schedule",
        &format!("every:{}", js_num_string(ms)),
        &format!("every {}", format_duration_ms(ms)),
        vec![
            ("everyMs".to_string(), Value::Num(ms)),
            ("scheduleType".to_string(), Value::Str("interval".to_string())),
        ],
    ))
}

fn builtin_daily(args: &[Value]) -> IResult<Value> {
    let raw = args.first().map(|v| v.js_string()).unwrap_or_default();
    let (hour, minute) = parse_time_of_day(&raw).ok_or_else(|| {
        Flow::Die(format!(
            "daily(\"{raw}\") needs a 24-hour time such as \"09:00\"."
        ))
    })?;
    let options = args.get(1).cloned().unwrap_or(Value::Undefined);
    check_options(&format!("daily(\"{raw}\")"), &options, &["weekdays"])?;
    let mut weekdays: Vec<i64> = Vec::new();
    if let Value::Array(items) = &options.get("weekdays") {
        if let Ok(items) = items.lock() {
            for item in items.iter() {
                let day = item.as_num().unwrap_or(f64::NAN) as i64;
                if !(0..=6).contains(&day) || item.as_num().map(|n| n.fract() != 0.0).unwrap_or(true) {
                    return Err(Flow::Die(
                        "daily's weekdays are 0 (Sunday) to 6 (Saturday).".to_string(),
                    ));
                }
                weekdays.push(day);
            }
        }
    }
    let mut days = weekdays.clone();
    days.sort_unstable();
    days.dedup();
    let days_id = if days.is_empty() || days.len() == 7 {
        "all".to_string()
    } else {
        days.iter()
            .map(|d| d.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let weekday_names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let suffix = if !days.is_empty() && days.len() < 7 {
        format!(
            " on {}",
            days.iter()
                .map(|d| weekday_names[*d as usize].to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    } else {
        String::new()
    };
    Ok(trigger_value(
        "schedule",
        &format!("daily:{hour:02}:{minute:02}:{days_id}"),
        &format!("daily at {hour:02}:{minute:02}{suffix}"),
        vec![
            ("timeOfDay".to_string(), Value::Str(format!("{hour:02}:{minute:02}"))),
            (
                "weekdays".to_string(),
                Value::Array(Arc::new(Mutex::new(
                    weekdays.iter().cloned().map(|d| Value::Num(d as f64)).collect(),
                ))),
            ),
            ("scheduleType".to_string(), Value::Str("fixed_time".to_string())),
        ],
    ))
}

fn parse_time_of_day(value: &str) -> Option<(u32, u32)> {
    let value = value.trim();
    let (hour, minute) = value.split_once(':')?;
    if minute.len() != 2 || hour.is_empty() || hour.len() > 2 {
        return None;
    }
    if !hour.bytes().all(|b| b.is_ascii_digit()) || !minute.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = hour.parse().ok()?;
    let minute: u32 = minute.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

fn builtin_webhook(args: &[Value]) -> IResult<Value> {
    let name = args.first().map(|v| v.js_string()).unwrap_or_default();
    if name.trim().is_empty() {
        return Err(Flow::Die(
            "webhook takes the hook's name first, as in webhook(\"push\").".to_string(),
        ));
    }
    let options = args.get(1).cloned().unwrap_or(Value::Undefined);
    check_options(&format!("webhook(\"{name}\")"), &options, &["key"])?;
    let mut extra = vec![("hookName".to_string(), Value::Str(name.clone()))];
    let key_fn = options.get("key");
    if !matches!(key_fn, Value::Undefined) {
        extra.push(("keyFn".to_string(), key_fn));
    }
    Ok(trigger_value(
        "webhook",
        &format!("webhook:{name}"),
        &format!("webhook {name}"),
        extra,
    ))
}

fn builtin_opened(kind: &str, args: &[Value]) -> IResult<Value> {
    let options = args.first().cloned().unwrap_or(Value::Undefined);
    let allowed: &[&str] = if kind == "issues" {
        &["project", "labels", "query"]
    } else {
        &["project", "query"]
    };
    check_options(kind, &options, allowed)?;
    let project = options.opt_str("project").ok_or_else(|| {
        Flow::Die(format!(
            "{kind}.opened takes the project it watches, as in {kind}.opened({{ project: \"demo\" }})."
        ))
    })?;
    let mut labels: Vec<String> = Vec::new();
    if let Value::Array(items) = &options.get("labels") {
        if let Ok(items) = items.lock() {
            for item in items.iter() {
                if let Value::Str(s) = item {
                    labels.push(s.clone());
                }
            }
        }
    }
    labels.sort();
    labels.dedup();
    let query = options.opt_str("query").unwrap_or_default();
    let id = serde_json::to_string(&json!([kind, project, labels, query])).unwrap_or_default();
    let mut extra = vec![
        ("project".to_string(), Value::Str(project.clone())),
        ("query".to_string(), Value::Str(query)),
        (
            "labels".to_string(),
            Value::Array(Arc::new(Mutex::new(
                labels.iter().cloned().map(Value::Str).collect(),
            ))),
        ),
    ];
    if kind == "issues" {
        extra.push(("kind".to_string(), Value::Str("issues".to_string())));
    } else {
        extra.push(("kind".to_string(), Value::Str("pullRequests".to_string())));
    }
    let text = format!(
        "new {} in {project}",
        if kind == "issues" { "issues" } else { "pull requests" }
    );
    Ok(trigger_value(kind, &id, &text, extra))
}

fn trigger_value(
    kind: &str,
    id: &str,
    text: &str,
    extra: Vec<(String, Value)>,
) -> Value {
    let mut props = vec![
        ("kind".to_string(), Value::Str(kind.to_string())),
        ("id".to_string(), Value::Str(id.to_string())),
        ("text".to_string(), Value::Str(text.to_string())),
        ("__trigger".to_string(), Value::Bool(true)),
    ];
    props.extend(extra);
    Value::obj(props)
}

// Receiver methods -----------------------------------------------------------

async fn call_method(
    ctx: &RunCtx,
    _env: &Arc<Env>,
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    // `.pipe(...)` on Effects and Schemas.
    if key == "pipe" {
        if let Value::Effect(effect) = receiver {
            let mut current: Value = Value::Effect(effect.clone());
            for transformer in args {
                current = match apply_transformer(ctx, &current, transformer).await {
                    Ok(value) => value,
                    Err(flow) => return Some(Err(flow)),
                };
            }
            return Some(Ok(current));
        }
        if matches!(receiver, Value::Schema(_)) {
            return Some(Ok(receiver.clone()));
        }
        return None;
    }
    if key == "check" && matches!(receiver, Value::Schema(_)) {
        return Some(Ok(receiver.clone()));
    }
    match receiver {
        Value::Array(_) => call_array_method(ctx, receiver, key, args).await,
        Value::Str(_) => call_string_method(receiver, key, args),
        Value::Num(_) => call_number_method(receiver, key, args),
        Value::Date(_) => call_date_method(receiver, key, args),
        Value::Map(_) => call_map_method(receiver, key, args),
        Value::Set(_) => call_set_method(receiver, key, args),
        Value::Error { .. } => {
            if key == "toString" {
                Some(Ok(Value::Str(receiver.js_string())))
            } else {
                None
            }
        }
        Value::Regex(_, _) => {
            if key == "test" || key == "exec" {
                Some(Err(Flow::Die(
                    "Regular-expression matching is not supported by this workflow runtime."
                        .to_string(),
                )))
            } else {
                None
            }
        }
        Value::Object(_) => {
            // Plain objects: method values are called generically. A few
            // Object.prototype staples are handled here.
            match key {
                "toString" => Some(Ok(Value::Str("[object Object]".to_string()))),
                "hasOwnProperty" => Some(Ok(Value::Bool(!matches!(
                    receiver.get(&args.first().map(|v| v.js_string()).unwrap_or_default()),
                    Value::Undefined
                )))),
                _ => None,
            }
        }
        _ => None,
    }
}

async fn apply_transformer(
    ctx: &RunCtx,
    current: &Value,
    transformer: &Value,
) -> IResult<Value> {
    let eff = current.clone();
    match transformer {
        Value::Transformer { kind, f } => {
            let out = match kind.as_str() {
                "map" => Value::Effect(Arc::new(Effect::Map(Box::new(eff), Box::new((**f).clone())))),
                "flatMap" => Value::Effect(Arc::new(Effect::FlatMap(
                    Box::new(eff),
                    Box::new((**f).clone()),
                ))),
                "tap" => Value::Effect(Arc::new(Effect::Tap(Box::new(eff), Box::new((**f).clone())))),
                "catchAll" => Value::Effect(Arc::new(Effect::CatchAll(
                    Box::new(eff),
                    Box::new((**f).clone()),
                ))),
                "catchCause" => Value::Effect(Arc::new(Effect::CatchCause(
                    Box::new(eff),
                    Box::new((**f).clone()),
                ))),
                "orDie" => Value::Effect(Arc::new(Effect::OrDie(Box::new(eff)))),
                "ignore" => Value::Effect(Arc::new(Effect::Ignore(Box::new(eff)))),
                "asVoid" => Value::Effect(Arc::new(Effect::As(
                    Box::new(eff),
                    Box::new(Value::Undefined),
                ))),
                "andThenEffect" => Value::Effect(Arc::new(Effect::FlatMap(
                    Box::new(eff),
                    Box::new(closure_returning((**f).clone())),
                ))),
                "andThen" => Value::Effect(Arc::new(Effect::FlatMap(
                    Box::new(eff),
                    Box::new((**f).clone()),
                ))),
                other if other.starts_with("catchTag:") => {
                    Value::Effect(Arc::new(Effect::CatchTag {
                        eff: Box::new(eff),
                        tag: other.strip_prefix("catchTag:").unwrap_or_default().to_string(),
                        f: Box::new((**f).clone()),
                    }))
                }
                other if other.starts_with("delay:") => {
                    let ms: f64 = other
                        .strip_prefix("delay:")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    Value::Effect(Arc::new(Effect::Delay(Box::new(eff), ms)))
                }
                _ => {
                    return Err(Flow::Die(format!(
                        "Unknown Effect transformer \"{kind}\" in pipe."
                    )));
                }
            };
            Ok(out)
        }
        Value::Effect(_) => {
            // pipe(effect) runs current then the passed effect.
            Ok(Value::Effect(Arc::new(Effect::FlatMap(
                Box::new(eff),
                Box::new(closure_returning(transformer.clone())),
            ))))
        }
        Value::Closure(_) | Value::EffectFn(_) => {
            // A plain function in a pipe is an Effect transformer: call it
            // with the current effect now.
            let next = call_stored(ctx, transformer, &Value::Undefined, &[eff]).await?;
            Ok(next)
        }
        _ => Err(Flow::Die(
            "pipe(...) takes Effect combinators such as Effect.map(...) or Effect.catchAll(...)."
                .to_string(),
        )),
    }
}

async fn call_array_method(
    ctx: &RunCtx,
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let items = match receiver {
        Value::Array(items) => items.clone(),
        _ => return None,
    };
    let snapshot = items.lock().map(|i| i.clone()).unwrap_or_default();
    const KNOWN: [&str; 31] = [
        "push", "pop", "shift", "unshift", "splice", "slice", "concat", "join", "indexOf",
        "includes", "reverse", "fill", "at", "flat", "toString", "keys", "values", "entries",
        "sort", "map", "filter", "find", "findIndex", "some", "every", "forEach", "reduce",
        "reduceRight", "flatMap", "findLast", "findLastIndex",
    ];
    if !KNOWN.contains(&key) {
        return None;
    }
    let result: IResult<Value> = async move {
        match key {
            "push" => {
                let mut guard = items.lock().map_err(poison)?;
                for arg in args {
                    guard.push(arg.clone());
                }
                Ok(Value::Num(guard.len() as f64))
            }
            "pop" => {
                let mut guard = items.lock().map_err(poison)?;
                Ok(guard.pop().unwrap_or(Value::Undefined))
            }
            "shift" => {
                let mut guard = items.lock().map_err(poison)?;
                Ok(if guard.is_empty() {
                    Value::Undefined
                } else {
                    guard.remove(0)
                })
            }
            "unshift" => {
                let mut guard = items.lock().map_err(poison)?;
                let len = guard.len();
                for (offset, arg) in args.iter().enumerate() {
                    guard.insert(offset, arg.clone());
                }
                Ok(Value::Num((len + args.len()) as f64))
            }
            "splice" => {
                let start = args.first().map(to_number).unwrap_or(0.0) as i64;
                let mut guard = items.lock().map_err(poison)?;
                let len = guard.len() as i64;
                let start = if start < 0 {
                    (len + start).max(0)
                } else {
                    start.min(len)
                } as usize;
                let delete_count = if args.len() > 1 {
                    (args[1].as_num().unwrap_or(0.0) as i64).clamp(0, len - start as i64) as usize
                } else {
                    guard.len() - start
                };
                let removed: Vec<Value> = guard.drain(start..start + delete_count).collect();
                for (offset, arg) in args.iter().skip(2).enumerate() {
                    guard.insert(start + offset, arg.clone());
                }
                Ok(Value::Array(Arc::new(Mutex::new(removed))))
            }
            "slice" => {
                let len = snapshot.len() as i64;
                let start_in = args.first().and_then(|v| v.as_num()).unwrap_or(0.0) as i64;
                let start = if start_in < 0 {
                    (len + start_in).max(0)
                } else {
                    start_in.min(len)
                } as usize;
                let end = match args.get(1).and_then(|v| v.as_num()) {
                    Some(e) if e < 0.0 => (len + e as i64).max(start as i64) as usize,
                    Some(e) => (e as i64).min(len) as usize,
                    None => snapshot.len(),
                };
                Ok(Value::Array(Arc::new(Mutex::new(
                    snapshot[start.min(end)..end].to_vec(),
                ))))
            }
            "concat" => {
                let mut out = snapshot.clone();
                for arg in args {
                    match arg {
                        Value::Array(other) => {
                            if let Ok(other) = other.lock() {
                                out.extend(other.iter().cloned());
                            }
                        }
                        other => out.push(other.clone()),
                    }
                }
                Ok(Value::Array(Arc::new(Mutex::new(out))))
            }
            "join" => {
                let sep = args
                    .first()
                    .map(|v| match v {
                        Value::Undefined => ",".to_string(),
                        other => other.js_string(),
                    })
                    .unwrap_or_else(|| ",".to_string());
                Ok(Value::Str(
                    snapshot
                        .iter()
                        .map(|v| match v {
                            Value::Null | Value::Undefined => String::new(),
                            other => other.js_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(&sep),
                ))
            }
            "indexOf" => {
                let needle = args.first().cloned().unwrap_or(Value::Undefined);
                Ok(Value::Num(
                    snapshot
                        .iter()
                        .position(|v| strict_eq(v, &needle))
                        .map(|i| i as f64)
                        .unwrap_or(-1.0),
                ))
            }
            "includes" => {
                let needle = args.first().cloned().unwrap_or(Value::Undefined);
                Ok(Value::Bool(snapshot.iter().any(|v| strict_eq(v, &needle))))
            }
            "reverse" => {
                let mut guard = items.lock().map_err(poison)?;
                guard.reverse();
                Ok(receiver.clone())
            }
            "fill" => {
                let value = args.first().cloned().unwrap_or(Value::Undefined);
                let mut guard = items.lock().map_err(poison)?;
                for slot in guard.iter_mut() {
                    *slot = value.clone();
                }
                Ok(receiver.clone())
            }
            "at" => {
                let index = args.first().map(to_number).unwrap_or(0.0) as i64;
                let len = snapshot.len() as i64;
                let at = if index < 0 { len + index } else { index };
                Ok(snapshot
                    .get(at.max(0) as usize)
                    .cloned()
                    .unwrap_or(Value::Undefined))
            }
            "flat" => {
                let depth = args.first().and_then(|v| v.as_num()).unwrap_or(1.0) as usize;
                fn flatten(values: &[Value], depth: usize, out: &mut Vec<Value>) {
                    for value in values {
                        if depth > 0 {
                            if let Value::Array(items) = value {
                                if let Ok(items) = items.lock() {
                                    flatten(&items, depth - 1, out);
                                    continue;
                                }
                            }
                        }
                        out.push(value.clone());
                    }
                }
                let mut out = Vec::new();
                flatten(&snapshot, depth, &mut out);
                Ok(Value::Array(Arc::new(Mutex::new(out))))
            }
            "toString" => Ok(Value::Str(receiver.js_string())),
            "keys" => Ok(Value::Array(Arc::new(Mutex::new(
                (0..snapshot.len()).map(|i| Value::Num(i as f64)).collect(),
            )))),
            "values" => Ok(Value::Array(Arc::new(Mutex::new(snapshot.clone())))),
            "entries" => Ok(Value::Array(Arc::new(Mutex::new(
                snapshot
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        Value::Array(Arc::new(Mutex::new(vec![
                            Value::Num(i as f64),
                            v.clone(),
                        ])))
                    })
                    .collect(),
            )))),
            "sort" => {
                // Default sort is by string conversion; comparator form
                // needs callback execution (handled below via the async path).
                if args.first().is_some() {
                    return Err(Flow::Die(
                        "Array.prototype.sort with a comparator is not supported here; sort a copy with string keys instead."
                            .to_string(),
                    ));
                }
                let mut guard = items.lock().map_err(poison)?;
                guard.sort_by(|a, b| a.js_string().cmp(&b.js_string()));
                Ok(receiver.clone())
            }
            "map" | "filter" | "find" | "findIndex" | "some" | "every" | "forEach" | "reduce"
            | "reduceRight" | "flatMap" | "findLast" | "findLastIndex" => {
                let f = args
                    .first()
                    .cloned()
                    .ok_or_else(|| Flow::Die(format!("Array.prototype.{key} needs a callback")))?;
                let this_arg = args.get(1).cloned().unwrap_or(Value::Undefined);
                let init = if key == "reduce" || key == "reduceRight" {
                    args.get(1).cloned()
                } else {
                    None
                };
                array_callback(ctx, receiver, &snapshot, key, &f, &this_arg, init).await
            }
            _ => Err(Flow::Die(format!(
                "Array.prototype.{key} is not supported by this workflow runtime"
            ))),
        }
    }
    .await;
    Some(result)
}

async fn array_callback(
    ctx: &RunCtx,
    receiver: &Value,
    snapshot: &[Value],
    key: &str,
    f: &Value,
    this_arg: &Value,
    init: Option<Value>,
) -> IResult<Value> {
    match key {
        "map" | "flatMap" => {
            let mut out = Vec::new();
            for (index, item) in snapshot.iter().enumerate() {
                let mapped = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if key == "flatMap" {
                    match &mapped {
                        Value::Array(items) => {
                            if let Ok(items) = items.lock() {
                                out.extend(items.iter().cloned());
                            }
                        }
                        other => out.push(other.clone()),
                    }
                } else {
                    out.push(mapped);
                }
            }
            Ok(Value::Array(Arc::new(Mutex::new(out))))
        }
        "filter" => {
            let mut out = Vec::new();
            for (index, item) in snapshot.iter().enumerate() {
                let keep = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if keep.truthy() {
                    out.push(item.clone());
                }
            }
            Ok(Value::Array(Arc::new(Mutex::new(out))))
        }
        "forEach" => {
            for (index, item) in snapshot.iter().enumerate() {
                call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
            }
            Ok(Value::Undefined)
        }
        "find" | "findLast" => {
            let indexed: Vec<(usize, &Value)> = if key == "find" {
                snapshot.iter().enumerate().collect()
            } else {
                snapshot.iter().enumerate().rev().collect()
            };
            for (index, item) in indexed {
                let hit = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[(*item).clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if hit.truthy() {
                    return Ok((*item).clone());
                }
            }
            Ok(Value::Undefined)
        }
        "findIndex" | "findLastIndex" => {
            let indexed: Vec<(usize, &Value)> = if key == "findIndex" {
                snapshot.iter().enumerate().collect()
            } else {
                snapshot.iter().enumerate().rev().collect()
            };
            for (index, item) in indexed {
                let hit = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[(*item).clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if hit.truthy() {
                    return Ok(Value::Num(index as f64));
                }
            }
            Ok(Value::Num(-1.0))
        }
        "some" => {
            for (index, item) in snapshot.iter().enumerate() {
                let hit = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if hit.truthy() {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        "every" => {
            for (index, item) in snapshot.iter().enumerate() {
                let hit = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
                if !hit.truthy() {
                    return Ok(Value::Bool(false));
                }
            }
            Ok(Value::Bool(true))
        }
        "reduce" | "reduceRight" => {
            let mut values: Vec<Value> = snapshot.to_vec();
            if key == "reduceRight" {
                values.reverse();
            }
            let (mut acc, start_index) = match init {
                Some(value) => (value, 0usize),
                None => match values.first() {
                    Some(first) => (first.clone(), 1usize),
                    None => {
                        return Err(Flow::Throw(err_obj(
                            "Reduce of empty array with no initial value".to_string(),
                            "TypeError",
                        )));
                    }
                },
            };
            for (offset, item) in values.iter().skip(start_index).enumerate() {
                let index = if key == "reduceRight" {
                    snapshot.len() - 1 - (start_index + offset)
                } else {
                    start_index + offset
                };
                acc = call_stored(
                    ctx,
                    f,
                    this_arg,
                    &[acc, item.clone(), Value::Num(index as f64), receiver.clone()],
                )
                .await?;
            }
            Ok(acc)
        }
        _ => Err(Flow::Die(format!("Array.prototype.{key} is not supported"))),
    }
}

fn call_string_method(
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let text = match receiver {
        Value::Str(s) => s.clone(),
        _ => return None,
    };
    let arg_str = |i: usize| args.get(i).map(|v| v.js_string()).unwrap_or_default();
    let arg_num = |i: usize| args.get(i).map(to_number).unwrap_or(f64::NAN);
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len() as i64;
    let slice_range = |start_in: f64, end_in: Option<f64>| -> (usize, usize) {
        let start = if start_in < 0.0 {
            (len + start_in as i64).max(0)
        } else {
            (start_in as i64).min(len)
        } as usize;
        let end = match end_in {
            Some(e) if e < 0.0 => (len + e as i64).max(start as i64) as usize,
            Some(e) => (e as i64).min(len) as usize,
            None => chars.len(),
        };
        (start, end.max(start))
    };
    let result: IResult<Value> = (|| match key {
        "toString" | "valueOf" => Ok(receiver.clone()),
        "charAt" => {
            let index = arg_num(0) as i64;
            Ok(Value::Str(
                if index < 0 || index >= len {
                    String::new()
                } else {
                    chars[index as usize].to_string()
                },
            ))
        }
        "charCodeAt" => {
            let index = arg_num(0) as i64;
            Ok(Value::Num(if index < 0 || index >= len {
                f64::NAN
            } else {
                chars[index as usize] as u32 as f64
            }))
        }
        "slice" | "substring" => {
            let start = arg_num(0);
            let end = if args.len() > 1 && !matches!(args[1], Value::Undefined) {
                Some(arg_num(1))
            } else {
                None
            };
            let (s, e) = slice_range(if start.is_nan() { 0.0 } else { start }, end);
            Ok(Value::Str(chars[s..e].iter().collect()))
        }
        "substr" => {
            let start = arg_num(0);
            let count = if args.len() > 1 { arg_num(1) } else { len as f64 };
            let (s, _) = slice_range(start, None);
            let end = (s + count.max(0.0) as usize).min(chars.len());
            Ok(Value::Str(chars[s..end].iter().collect()))
        }
        "toLowerCase" => Ok(Value::Str(text.to_lowercase())),
        "toUpperCase" => Ok(Value::Str(text.to_uppercase())),
        "trim" => Ok(Value::Str(text.trim().to_string())),
        "trimStart" => Ok(Value::Str(text.trim_start().to_string())),
        "trimEnd" => Ok(Value::Str(text.trim_end().to_string())),
        "includes" => Ok(Value::Bool(text.contains(&arg_str(0)))),
        "startsWith" => Ok(Value::Bool(text.starts_with(&arg_str(0)))),
        "endsWith" => Ok(Value::Bool(text.ends_with(&arg_str(0)))),
        "indexOf" => Ok(Value::Num(
            text.find(&arg_str(0)).map(|i| i as f64).unwrap_or(-1.0),
        )),
        "lastIndexOf" => Ok(Value::Num(
            text.rfind(&arg_str(0)).map(|i| i as f64).unwrap_or(-1.0),
        )),
        "split" => {
            let sep = arg_str(0);
            let parts: Vec<Value> = if sep.is_empty() {
                chars.iter().map(|c| Value::Str(c.to_string())).collect()
            } else if matches!(args.first(), Some(Value::Undefined) | None) {
                vec![Value::Str(text.clone())]
            } else {
                text.split(&sep).map(|s| Value::Str(s.to_string())).collect()
            };
            // limit
            let limited = if let Some(limit) = args.get(1).and_then(|v| v.as_num()) {
                if limit >= 0.0 {
                    parts.into_iter().take(limit as usize).collect()
                } else {
                    parts
                }
            } else {
                parts
            };
            Ok(Value::Array(Arc::new(Mutex::new(limited))))
        }
        "replace" | "replaceAll" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            let replacement = args.get(1).cloned().unwrap_or(Value::Undefined);
            match &needle {
                Value::Str(n) => {
                    let repl = replacement.js_string();
                    let out = if key == "replaceAll" {
                        text.replace(n, &repl)
                    } else {
                        text.replacen(n, &repl, 1)
                    };
                    Ok(Value::Str(out))
                }
                Value::Regex(pattern, _) => {
                    let _ = pattern;
                    Err(Flow::Die(
                        "Regular-expression replacement is not supported by this workflow runtime."
                            .to_string(),
                    ))
                }
                _ => Ok(Value::Str(text.clone())),
            }
        }
        "match" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            match &needle {
                Value::Str(n) => {
                    if let Some(at) = text.find(n) {
                        Ok(Value::Array(Arc::new(Mutex::new(vec![
                            Value::Str(n.clone()),
                        ]))))
                    } else {
                        Ok(Value::Null)
                    }
                }
                Value::Regex(..) => Err(Flow::Die(
                    "Regular-expression matching is not supported by this workflow runtime."
                        .to_string(),
                )),
                _ => Ok(Value::Null),
            }
        }
        "padStart" | "padEnd" => {
            let target = arg_num(0) as usize;
            let pad = if matches!(args.get(1), Some(Value::Str(_))) {
                arg_str(1)
            } else {
                " ".to_string()
            };
            if chars.len() >= target || pad.is_empty() {
                return Ok(receiver.clone());
            }
            let missing = target - chars.len();
            let filler: String = pad
                .chars()
                .cycle()
                .take(missing)
                .collect();
            Ok(Value::Str(if key == "padStart" {
                format!("{filler}{text}")
            } else {
                format!("{text}{filler}")
            }))
        }
        "repeat" => {
            let count = arg_num(0).max(0.0) as usize;
            Ok(Value::Str(text.repeat(count)))
        }
        "concat" => Ok(Value::Str(
            std::iter::once(text.clone())
                .chain(args.iter().map(|a| a.js_string()))
                .collect(),
        )),
        "at" => {
            let index = arg_num(0) as i64;
            let at = if index < 0 { len + index } else { index };
            Ok(Value::Str(
                if at < 0 || at >= len {
                    String::new()
                } else {
                    chars[at as usize].to_string()
                },
            ))
        }
        _ => Err(Flow::Die(format!(
            "String.prototype.{key} is not supported by this workflow runtime"
        ))),
    })();
    match result {
        Ok(v) => Some(Ok(v)),
        Err(flow) => Some(Err(flow)),
    }
}

fn call_number_method(
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let n = receiver.as_num()?;
    match key {
        "toFixed" => {
            let digits = args.first().map(to_number).unwrap_or(0.0) as usize;
            Some(Ok(Value::Str(format!("{n:.digits$}", digits = digits.min(100)))))
        }
        "toString" => Some(Ok(Value::Str(js_num_string(n)))),
        "toPrecision" => Some(Ok(Value::Str(js_num_string(n)))),
        _ => None,
    }
}

fn call_date_method(
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let ms = match receiver {
        Value::Date(ms) => *ms,
        _ => return None,
    };
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, weekday) = local_parts(ms);
    let utc_hour = (rem / 3_600_000) as i64;
    let utc_minute = ((rem % 3_600_000) / 60_000) as i64;
    let utc_second = ((rem % 60_000) / 1000) as i64;
    Some(Ok(Value::Num(match key {
        "getTime" | "valueOf" => ms as f64,
        "getFullYear" => year as f64,
        "getMonth" => month as f64 - 1.0,
        "getDate" => day as f64,
        "getDay" => {
            let (_, _, wd) = local_parts(ms);
            let _ = weekday;
            wd as f64
        }
        "getHours" => hour as f64,
        "getMinutes" => minute as f64,
        "getSeconds" => ((rem % 60_000) / 1000) as f64,
        "getMilliseconds" => (rem % 1000) as f64,
        "getUTCFullYear" => year as f64,
        "getUTCMonth" => month as f64 - 1.0,
        "getUTCDate" => day as f64,
        "getUTCDay" => {
            // 1970-01-01 was a Thursday (4).
            ((days + 4).rem_euclid(7)) as f64
        }
        "getUTCHours" => utc_hour as f64,
        "getUTCMinutes" => utc_minute as f64,
        "getUTCSeconds" => utc_second as f64,
        "toISOString" => {
            return Some(Ok(Value::Str(format_iso_ms(ms))));
        }
        "toString" | "toUTCString" => {
            let _ = args;
            return Some(Ok(Value::Str(format!(
                "{year:04}-{month:02}-{day:02}T{utc_hour:02}:{utc_minute:02}:{utc_second:02}.{:03}Z",
                rem % 1000
            ))));
        }
        _ => {
            return None;
        }
    })))
}

fn call_map_method(
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let entries = match receiver {
        Value::Map(entries) => entries.clone(),
        _ => return None,
    };
    match key {
        "get" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            let found = entries
                .lock()
                .ok()
                .and_then(|e| e.iter().find(|(k, _)| strict_eq(k, &needle)).map(|(_, v)| v.clone()));
            Some(Ok(found.unwrap_or(Value::Undefined)))
        }
        "set" => {
            if let Ok(mut guard) = entries.lock() {
                let k = args.first().cloned().unwrap_or(Value::Undefined);
                let v = args.get(1).cloned().unwrap_or(Value::Undefined);
                if let Some(slot) = guard.iter_mut().find(|(ek, _)| strict_eq(ek, &k)) {
                    slot.1 = v;
                } else {
                    guard.push((k, v));
                }
            }
            Some(Ok(receiver.clone()))
        }
        "has" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            Some(Ok(Value::Bool(
                entries
                    .lock()
                    .map(|e| e.iter().any(|(k, _)| strict_eq(k, &needle)))
                    .unwrap_or(false),
            )))
        }
        "delete" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            let removed = entries
                .lock()
                .map(|mut e| {
                    let before = e.len();
                    e.retain(|(k, _)| !strict_eq(k, &needle));
                    e.len() != before
                })
                .unwrap_or(false);
            Some(Ok(Value::Bool(removed)))
        }
        "clear" => {
            if let Ok(mut guard) = entries.lock() {
                guard.clear();
            }
            Some(Ok(Value::Undefined))
        }
        "keys" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            entries
                .lock()
                .map(|e| e.iter().map(|(k, _)| k.clone()).collect())
                .unwrap_or_default(),
        ))))),
        "values" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            entries
                .lock()
                .map(|e| e.iter().map(|(_, v)| v.clone()).collect())
                .unwrap_or_default(),
        ))))),
        "entries" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            entries
                .lock()
                .map(|e| {
                    e.iter()
                        .map(|(k, v)| {
                            Value::Array(Arc::new(Mutex::new(vec![k.clone(), v.clone()])))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        ))))),
        "forEach" => None, // callback form needs async; fall through to generic (property) path -> error
        _ => None,
    }
}

fn call_set_method(
    receiver: &Value,
    key: &str,
    args: &[Value],
) -> Option<IResult<Value>> {
    let items = match receiver {
        Value::Set(items) => items.clone(),
        _ => return None,
    };
    match key {
        "add" => {
            if let Ok(mut guard) = items.lock() {
                let value = args.first().cloned().unwrap_or(Value::Undefined);
                if !guard.iter().any(|v| strict_eq(v, &value)) {
                    guard.push(value);
                }
            }
            Some(Ok(receiver.clone()))
        }
        "has" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            Some(Ok(Value::Bool(
                items
                    .lock()
                    .map(|i| i.iter().any(|v| strict_eq(v, &needle)))
                    .unwrap_or(false),
            )))
        }
        "delete" => {
            let needle = args.first().cloned().unwrap_or(Value::Undefined);
            let removed = items
                .lock()
                .map(|mut guard| {
                    let before = guard.len();
                    guard.retain(|v| !strict_eq(v, &needle));
                    guard.len() != before
                })
                .unwrap_or(false);
            Some(Ok(Value::Bool(removed)))
        }
        "clear" => {
            if let Ok(mut guard) = items.lock() {
                guard.clear();
            }
            Some(Ok(Value::Undefined))
        }
        "values" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            items.lock().map(|i| i.clone()).unwrap_or_default(),
        ))))),
        "keys" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            items.lock().map(|i| i.clone()).unwrap_or_default(),
        ))))),
        "entries" => Some(Ok(Value::Array(Arc::new(Mutex::new(
            items
                .lock()
                .map(|i| {
                    i.iter()
                        .map(|v| Value::Array(Arc::new(Mutex::new(vec![v.clone(), v.clone()]))))
                        .collect()
                })
                .unwrap_or_default(),
        ))))),
        _ => None,
    }
}

// Definition loading (engine entry point) ------------------------------------

/// Load one definition file: evaluate its top level and collect every
/// `workflow(...)` handle it defined. Returns (defs, load problem).
pub(crate) async fn load_definition_file(
    path: &std::path::Path,
) -> Result<Vec<Value>, String> {
    let collector: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let modules: Arc<Mutex<HashMap<std::path::PathBuf, Value>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let dir = path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let ctx = RunCtx::load(collector.clone(), dir, modules);
    load_module_file(&ctx, path)
        .await
        .map_err(|f| flow_text(&f))?;
    let defs = collector.lock().map_err(|_| "lock poisoned".to_string())?.clone();
    if defs.is_empty() {
        // A file may also default-export a workflow handle without calling
        // workflow() in a collected position... workflow() always registers
        // into the collector, so empty means the file defines none.
        return Ok(defs);
    }
    Ok(defs)
}

/// Extract the typed definition record from a `workflow(...)` handle value.
pub(crate) fn def_of(value: &Value) -> Option<Arc<WfDef>> {
    match value {
        Value::WfDef(def) => Some(def.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EchoHost;
    impl WfHost for EchoHost {
        fn call<'a>(
            &'a self,
            _ctx: &'a RunCtx,
            op: &'a str,
            args: &'a [Value],
        ) -> BoxFut<'a, IResult<Value>> {
            let op = op.to_string();
            let args: Vec<Value> = args.to_vec();
            Box::pin(async move {
                match op.as_str() {
                    "journal_get" => Ok(Value::obj(vec![
                        ("found".to_string(), Value::Bool(false)),
                    ])),
                    "journal_put" | "step_started" | "step_ended" | "step_result"
                    | "step_detail" | "run_status" | "run_title" | "run_tags"
                    | "run_subject" | "step_thread" | "wait_close" => Ok(Value::Undefined),
                    "store_get" => {
                        let _ = &args;
                        Ok(Value::obj(vec![
                            ("found".to_string(), Value::Bool(false)),
                        ]))
                    }
                    "store_set" | "store_delete" => Ok(Value::Undefined),
                    _ => Err(Flow::Die(format!("echo host: unhandled {op}"))),
                }
            })
        }
    }

    fn eval_source_sync(source: &str) -> Result<Value, String> {
        let ctx = RunCtx::new(
            "test-run".to_string(),
            "test".to_string(),
            Arc::new(EchoHost),
            CancellationToken::new(),
        );
        let tokens = lex_all(source).map_err(|e| e)?;
        let mut parser = Parser::new(tokens);
        let expr = parser.parse_expression().map_err(|e| e)?;
        let env = Env::new(Some(global_env()), true);
        let undefined = Value::Undefined;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(async {
                let value = eval(&ctx, &env, &undefined, &expr).await;
                match value {
                    Ok(v) => Ok(v),
                    Err(flow) => Err(flow_text(&flow)),
                }
            })
    }

    fn exec_effect_sync(effect: &Value) -> Result<Value, String> {
        let ctx = RunCtx::new(
            "r".to_string(),
            "w".to_string(),
            Arc::new(EchoHost),
            CancellationToken::new(),
        );
        match effect {
            Value::Effect(raw) => tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(async {
                    match exec_effect(&ctx, raw).await {
                        Ok(v) => Ok(v),
                        Err(flow) => Err(flow_text(&flow)),
                    }
                }),
            other => Err(format!("expected effect, got {}", other.js_string())),
        }
    }

    #[test]
    fn evaluates_basics_templates_and_closures() {
        let value = eval_source_sync(
            "(() => { const f = (x) => `v=${x + 1}`; return [f(1), {a: [1,2,3].map(n => n * 2)}]; })()",
        )
        .expect("eval");
        let json = value.to_json().expect("json");
        assert_eq!(json[0], json!("v=2"));
        assert_eq!(json[1]["a"], json!([2.0, 4.0, 6.0]));
    }

    #[test]
    fn drives_generators_with_effects() {
        let source = "(() => { const run = Effect.gen(function* () { const v = yield* Effect.gen(function* () { return 41 + 1; }); return v; }); return run; })()";
        let effect = eval_source_sync(source).expect("eval effect");
        let out = exec_effect_sync(&effect);
        assert_eq!(out.map(|v| v.js_string()), Ok("42".to_string()));
    }

    #[test]
    fn parses_types_and_generics_away() {
        let value = eval_source_sync(
            "(() => { const id = (x: number): number => x * 2; const y = id(21) as number; return y; })()",
        )
        .expect("eval");
        assert_eq!(value.js_string(), "42");
    }

    #[test]
    fn validates_schemas() {
        let source = "(() => Schema.Struct({ name: Schema.String, n: Schema.optional(Schema.Number) }))()";
        let value = eval_source_sync(source).expect("schema");
        let schema = schema_of(&value).expect("schema def");
        assert!(validate_value(&Value::from_json(&json!({"name": "x"})), &schema).is_ok());
        assert!(validate_value(&Value::from_json(&json!({"n": 1})), &schema).is_err());
    }
}

