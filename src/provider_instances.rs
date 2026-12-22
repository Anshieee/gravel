//! Provider instances: more than one account for one provider CLI.
//!
//! T3 stores a map of provider instances (`providerInstances` in server
//! settings; `packages/contracts/src/providerInstance.ts`), keyed by instance
//! id, each naming a driver and, optionally, the environment that driver must
//! run with. A second account is exactly that: the same `codex` binary with a
//! different `CODEX_HOME`, or the same `claude` binary with a different key.
//!
//! What this module owns: the stored map, its validation, and each instance's
//! own sign-in state - the driver's status command run *with that instance's
//! environment*, so a second account reports what it is rather than inheriting
//! the first account's answer.
//!
//! Editing an instance is the same write, and the read path blanks every
//! environment value, so an upsert carries a stored value over when the
//! incoming entry leaves it blank - see `carry_over_redacted`.
//!
//! A run picks an instance by the name the thread already stores: `resolve`
//! returns the driver and that instance's environment, and the run is spawned
//! with it, so a thread naming `codex-b` runs on `codex-b`'s own `CODEX_HOME`
//! rather than the default account's.

use serde_json::{json, Map, Value};

use crate::server::App;

/// T3's slug rule for instance ids (`ProviderInstanceId`).
const ID_MAX_CHARS: usize = 64;
/// T3's rule for environment variable names.
const ENV_NAME_MAX_CHARS: usize = 128;

pub(crate) fn valid_instance_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    id.len() <= ID_MAX_CHARS
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    name.len() <= ENV_NAME_MAX_CHARS && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The stored map, without the defaults merged over it: what a write must
/// preserve is what the file already says, not the whole default document.
fn stored_map(app: &App) -> Result<Map<String, Value>, String> {
    let mut stored = crate::ws::stored_server_settings(app)?;
    match stored.remove("providerInstances") {
        Some(Value::Object(map)) => Ok(map),
        Some(other) => Err(format!("stored providerInstances is not an object: {other}")),
        None => Ok(Map::new()),
    }
}

fn save_map(app: &App, map: &Map<String, Value>) -> Result<(), String> {
    let mut stored = crate::ws::stored_server_settings(app)?;
    stored.insert("providerInstances".to_string(), Value::Object(map.clone()));
    let text = serde_json::to_string(&Value::Object(stored)).map_err(|error| error.to_string())?;
    app.store
        .set_server_settings_json(&text)
        .map_err(|error| error.to_string())
}

/// The environment an instance asks its driver to run with.
///
/// A value that is a secret reference (a vault pointer this layer cannot read)
/// is left out rather than passed as an empty string: an empty `ANTHROPIC_API_KEY`
/// is a wrong value, and absent is the honest answer. `unreadable` names the
/// variables that were dropped so the caller can say so instead of guessing.
fn environment_of(instance: &Value) -> (Vec<(String, String)>, Vec<String>) {
    let mut env = Vec::new();
    let mut unreadable = Vec::new();
    let Some(entries) = instance.get("environment").and_then(Value::as_array) else {
        return (env, unreadable);
    };
    for entry in entries {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !valid_env_name(name) {
            continue;
        }
        match entry.get("value") {
            Some(Value::String(value)) if !value.is_empty() => {
                env.push((name.to_string(), value.clone()));
            }
            _ => {
                // Either a reference beside an empty value (T3 stores a
                // secret this way) or an explicitly redacted value.
                let referenced = entry.get("secret").is_some()
                    || entry.get("valueRedacted") == Some(&Value::Bool(true));
                if referenced {
                    unreadable.push(name.to_string());
                }
            }
        }
    }
    (env, unreadable)
}

/// Blank every environment value on the way out.
///
/// Nothing leaves the server with a value in it, so a screen can show that a
/// variable is set but never what it is set to. Its counterpart is
/// [`carry_over_redacted`]: what a screen sends back blank means "unchanged".
fn redact_environment(entries: Option<&mut Vec<Value>>) {
    let Some(entries) = entries else {
        return;
    };
    for entry in entries.iter_mut() {
        if let Value::Object(entry) = entry {
            if entry.contains_key("value") {
                entry.insert("value".into(), Value::String(String::new()));
                entry.insert("valueRedacted".into(), Value::Bool(true));
            }
        }
    }
}

/// Carry the stored value over an entry that came back redacted.
///
/// An upsert replaces the whole instance, so a dialog can only send back what
/// the read path showed it, and the read path shows every value as empty. A
/// write taken literally would replace a real `CODEX_HOME` with an empty
/// string and quietly move that account onto the default home: a working
/// account broken by an edit that only meant to change its label. So an empty
/// value on a variable name the stored instance already sets means
/// "unchanged", and the stored value is carried over. A variable the incoming
/// instance leaves out is still a removal (deleting a row is how a variable is
/// dropped), and a non-empty incoming value still wins.
fn carry_over_redacted(stored: Option<&Value>, incoming: &Value) -> Value {
    let mut incoming = incoming.clone();
    let stored_entries = stored
        .and_then(|stored| stored.get("environment"))
        .and_then(Value::as_array);
    let Some(entries) = incoming.get_mut("environment").and_then(Value::as_array_mut) else {
        return incoming;
    };
    for entry in entries.iter_mut() {
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        // A value the client typed wins even when it still carries the
        //  mark it was shown with: the mark says the field was
        // hidden, not that what came back is empty. Only an empty (or absent)
        // value means "unchanged".
        let blank = entry
            .get("value")
            .and_then(Value::as_str)
            .map(str::is_empty)
            .unwrap_or(true);
        if !blank {
            continue;
        }
        let Some(stored_value) = stored_entries
            .and_then(|entries| {
                entries.iter().find(|candidate| {
                    candidate.get("name").and_then(Value::as_str) == Some(name.as_str())
                })
            })
            .and_then(|candidate| candidate.get("value"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        if stored_value.is_empty() {
            continue;
        }
        if let Some(object) = entry.as_object_mut() {
            object.insert("value".into(), Value::String(stored_value.to_string()));
            object.remove("valueRedacted");
        }
    }
    incoming
}

fn driver_of(instance: &Value) -> Option<&str> {
    instance.get("driver").and_then(Value::as_str)
}

fn validate(id: &str, instance: &Value) -> Result<(), String> {
    if !valid_instance_id(id) {
        return Err(format!(
            "instance id `{id}` must start with a letter and use only letters, digits, '-' or '_' (64 characters at most)"
        ));
    }
    let Some(object) = instance.as_object() else {
        return Err("instance must be an object".to_string());
    };
    let Some(driver) = object.get("driver").and_then(Value::as_str) else {
        return Err("instance needs a `driver`".to_string());
    };
    if !crate::provider::providers().iter().any(|info| info.id == driver) {
        return Err(format!("`{driver}` is not a provider this build can run"));
    }
    if let Some(entries) = object.get("environment").and_then(Value::as_array) {
        for entry in entries {
            let name = entry.get("name").and_then(Value::as_str).unwrap_or_default();
            if !valid_env_name(name) {
                return Err(format!(
                    "environment variable name `{name}` must start with a letter or '_' and use only letters, digits or '_'"
                ));
            }
        }
    }
    Ok(())
}

/// One instance as the client sees it: what is stored, what it can run, and
/// what its own CLI says about its sign-in right now.
async fn instance_json(id: &str, instance: &Value) -> Value {
    let driver = driver_of(instance).unwrap_or_default().to_string();
    let (env, unreadable) = environment_of(instance);
    let info = crate::provider::providers().into_iter().find(|info| info.id == driver);
    let (auth, available) = match &info {
        Some(info) => (
            crate::provider::auth_with_env(info, &env).await,
            info.available,
        ),
        None => (
            crate::provider::ProviderAuth { state: "unknown", detail: String::new() },
            false,
        ),
    };
    let mut out = instance.clone();
    if let Value::Object(map) = &mut out {
        map.insert("id".into(), Value::String(id.to_string()));
        map.insert("driver".into(), Value::String(driver));
        map.insert("available".into(), Value::Bool(available));
        map.insert("auth".into(), serde_json::to_value(&auth).unwrap_or(Value::Null));
        // The names whose values this layer cannot read, so a screen can say
        // "the key is in the vault and this server cannot open it" rather than
        // draw a field that looks filled in.
        map.insert(
            "unreadableEnvironment".into(),
            serde_json::to_value(&unreadable).unwrap_or(Value::Null),
        );
        // Values never leave the server, sensitive or not: a second account's
        // key is as private as the first's.
        redact_environment(map.get_mut("environment").and_then(Value::as_array_mut));
    }
    out
}

/// Every stored instance with its live sign-in state.
pub async fn list_json(app: &App) -> Result<Value, String> {
    let map = stored_map(app)?;
    let mut out = Vec::new();
    for (id, instance) in &map {
        out.push(instance_json(id, instance).await);
    }
    Ok(Value::Array(out))
}

/// Create, update or remove one instance (T3's `ProviderInstanceMutation`).
pub async fn mutate(app: &App, body: &Value) -> Result<Value, String> {
    let operation = body
        .get("operation")
        .and_then(Value::as_str)
        .ok_or_else(|| "mutation needs an `operation`: create, upsert or remove".to_string())?;
    let id = body
        .get("instanceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "mutation needs an `instanceId`".to_string())?;
    if !valid_instance_id(id) {
        return Err(format!(
            "instance id `{id}` must start with a letter and use only letters, digits, '-' or '_' (64 characters at most)"
        ));
    }
    let mut map = stored_map(app)?;
    match operation {
        "remove" => {
            if map.remove(id).is_none() {
                return Err(format!("no instance `{id}`"));
            }
        }
        "create" | "upsert" => {
            let instance = body
                .get("instance")
                .ok_or_else(|| format!("`{operation}` needs an `instance`"))?;
            // What the client could see was redacted; what it could not see is
            // still stored. Carry that over before validating, so a write keeps
            // the account it was meant to edit.
            let instance = carry_over_redacted(map.get(id), instance);
            validate(id, &instance)?;
            if operation == "create" && map.contains_key(id) {
                return Err(format!("an instance `{id}` already exists"));
            }
            map.insert(id.to_string(), instance);
        }
        other => return Err(format!("unknown operation `{other}`")),
    }
    save_map(app, &map)?;
    // The write route answers with the map it just stored, so it blanks the
    // values the same way the read route does: a dialog that writes once must
    // not be handed the keys it was never allowed to read.
    let mut redacted = map.clone();
    for instance in redacted.values_mut() {
        redact_environment(instance.get_mut("environment").and_then(Value::as_array_mut));
    }
    Ok(json!({ "instanceId": id, "operation": operation, "providerInstances": redacted }))
}

/// What a provider name on a thread means.
///
/// T3's `defaultInstanceIdForDriver`: a thread's stored provider string names
/// an instance when one is stored under that id, and otherwise names a driver.
/// That is why a second account needs no schema change - the string a thread
/// already stores is the only place the choice lives.
pub struct Resolved {
    pub driver: String,
    pub env: Vec<(String, String)>,
    pub instance: Option<String>,
}

/// Resolve a provider name from a thread, a queue row or a one-off command.
///
/// A settings file this layer cannot parse must not stop a run on the default
/// account, so the fallback is the name itself; the settings page is where a
/// corrupt map gets reported.
pub fn resolve(app: &App, name: &str) -> Resolved {
    let map = stored_map(app).unwrap_or_default();
    if let Some(instance) = map.get(name) {
        let (env, _unreadable) = environment_of(instance);
        return Resolved {
            driver: driver_of(instance).unwrap_or_default().to_string(),
            env,
            instance: Some(name.to_string()),
        };
    }
    Resolved { driver: name.to_string(), env: Vec::new(), instance: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(label: &str, env: &[(&str, &str)]) -> Value {
        json!({
            "driver": "codex",
            "enabled": true,
            "displayName": label,
            "environment": env
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect::<Vec<_>>(),
        })
    }

    fn stored_value(instance: &Value, name: &str) -> Option<String> {
        instance
            .get("environment")
            .and_then(Value::as_array)
            .and_then(|entries| {
                entries
                    .iter()
                    .find(|entry| entry.get("name").and_then(Value::as_str) == Some(name))
            })
            .and_then(|entry| entry.get("value"))
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// The read path shows every value as empty, so this is the shape a dialog
    /// sends back for an account nobody touched.
    fn as_displayed(instance: &Value) -> Value {
        let mut shown = instance.clone();
        redact_environment(shown.get_mut("environment").and_then(Value::as_array_mut));
        shown
    }

    /// The trap this exists for: an edit that only changes the label must not
    /// blank a real CODEX_HOME.
    #[test]
    fn a_blank_value_keeps_the_stored_one() {
        let stored = instance("Work", &[("CODEX_HOME", "/home/you/.codex-work")]);
        let mut incoming = as_displayed(&stored);
        incoming["displayName"] = json!("Work account");
        let merged = carry_over_redacted(Some(&stored), &incoming);
        assert_eq!(
            stored_value(&merged, "CODEX_HOME").as_deref(),
            Some("/home/you/.codex-work")
        );
        assert_eq!(merged["displayName"], json!("Work account"));
        assert!(merged["environment"][0].get("valueRedacted").is_none());
    }

    #[test]
    fn a_typed_value_wins_over_the_stored_one() {
        let stored = instance("Work", &[("CODEX_HOME", "/home/you/.codex-work")]);
        let mut incoming = as_displayed(&stored);
        incoming["environment"][0]["value"] = json!("/home/you/.codex-other");
        let merged = carry_over_redacted(Some(&stored), &incoming);
        assert_eq!(
            stored_value(&merged, "CODEX_HOME").as_deref(),
            Some("/home/you/.codex-other")
        );
    }

    /// Deleting a row is how a variable is dropped, so a name the incoming
    /// instance leaves out stays gone even though the stored instance sets it.
    #[test]
    fn a_dropped_row_is_still_a_removal() {
        let stored = instance(
            "Work",
            &[("CODEX_HOME", "/home/you/.codex-work"), ("KEEP", "1")],
        );
        let mut incoming = as_displayed(&stored);
        incoming["environment"] = json!([{ "name": "CODEX_HOME", "value": "", "valueRedacted": true }]);
        let merged = carry_over_redacted(Some(&stored), &incoming);
        assert_eq!(stored_value(&merged, "KEEP"), None);
        assert_eq!(
            stored_value(&merged, "CODEX_HOME").as_deref(),
            Some("/home/you/.codex-work")
        );
    }

    #[test]
    fn a_new_variable_is_written_as_sent() {
        let stored = instance("Work", &[("CODEX_HOME", "/home/you/.codex-work")]);
        let mut incoming = as_displayed(&stored);
        incoming["environment"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "name": "EXTRA", "value": "on" }));
        let merged = carry_over_redacted(Some(&stored), &incoming);
        assert_eq!(stored_value(&merged, "EXTRA").as_deref(), Some("on"));
    }

    #[test]
    fn a_create_has_nothing_to_carry_over() {
        let incoming = json!({
            "driver": "codex",
            "environment": [{ "name": "CODEX_HOME", "value": "", "valueRedacted": true }],
        });
        let merged = carry_over_redacted(None, &incoming);
        assert_eq!(stored_value(&merged, "CODEX_HOME").as_deref(), Some(""));
    }

    #[test]
    fn the_read_path_blanks_every_value() {
        let stored = instance("Work", &[("CODEX_HOME", "/home/you/.codex-work")]);
        let shown = as_displayed(&stored);
        assert_eq!(shown["environment"][0]["value"], json!(""));
        assert_eq!(shown["environment"][0]["valueRedacted"], json!(true));
    }
}
