//! The environment's own MCP servers (upstream `mcpServers` in
//! `ServerSettings`): T3 keeps them in its settings store, hands them to every
//! provider session, and edits them from Settings > Tools. This build stores
//! the same record in the same shape and reads it back for the page.
//!
//! T3 never writes a provider's config: `AgentMcpServers.ts` is read-only by
//! design, and its own servers are settings, not files. The shape below is
//! `packages/contracts/src/agentTools.ts`:
//!
//! ```json
//! { "name": { "enabled": true,
//!             "transport": { "type": "stdio", "command": "npx",
//!                            "args": ["-y", "server"],
//!                            "env": [{ "name": "K", "value": "v", "sensitive": false }] } } }
//! ```
//!
//! or `{ "type": "http", "url": "...", "headers": [...] }`.
//!
//! What is not built here: the run path that hands a configured server to a
//! provider session. A saved server is stored and listed; no run carries it
//! yet.

use serde_json::{Map, Value, json};

use crate::mcp_secrets::{ENVIRONMENT, SecretStore, secret_name};

pub(crate) const NAME_MAX_CHARS: usize = 48;
/// T3's own servers, which every session already gets.
const RESERVED_NAMES: [&str; 2] = ["t3-code", "t3-code-direct"];

/// T3's `McpServerName`: lowercase, starts with a letter, `-`/`_` allowed, at
/// most 48 characters, and never one of T3's own.
pub fn name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("A server needs a name.".to_string());
    }
    if name.chars().count() > NAME_MAX_CHARS {
        return Some(format!(
            "A server name is at most {NAME_MAX_CHARS} characters."
        ));
    }
    if !name.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        return Some("A server name starts with a lowercase letter.".to_string());
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Some("A server name holds only lowercase letters, digits, - and _.".to_string());
    }
    if RESERVED_NAMES.contains(&name) {
        return Some(format!("\"{name}\" is reserved for T3 Code."));
    }
    None
}

/// `${NAME}` / `${NAME:-default}` / `${env:NAME}` may supply a URL whole, as
/// T3 expands them before it connects.
fn expands_to_http(url: &str) -> bool {
    if url.starts_with("${") {
        return true;
    }
    let mut filled = String::with_capacity(url.len());
    let mut rest = url;
    while let Some(start) = rest.find("${") {
        filled.push_str(&rest[..start]);
        match rest[start..].find('}') {
            Some(end) => {
                filled.push('x');
                rest = &rest[start + end + 1..];
            }
            None => {
                filled.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    filled.push_str(rest);
    matches!(reqwest::Url::parse(&filled), Ok(parsed) if matches!(parsed.scheme(), "http" | "https"))
}

/// `env` or `headers`: T3's `McpServerVariable` rows, checked.
fn variables(value: Option<&Value>, label: &str) -> Result<Vec<Value>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(format!("{label} must be a list."));
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(format!("Every {label} needs a name."));
        }
        if name.contains(['=', ':']) || name.chars().any(char::is_whitespace) {
            return Err(format!("\"{name}\" cannot be a {label} name."));
        }
        let key = if label == "header" {
            name.to_ascii_lowercase()
        } else {
            name.clone()
        };
        if !seen.insert(key) {
            return Err(format!("\"{name}\" is listed twice."));
        }
        let value = item.get("value").and_then(Value::as_str).unwrap_or("");
        let sensitive = item
            .get("sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // An empty value beside the redacted mark is "keep the stored one":
        // the dialog can only send back what the read path showed it.
        let redacted = item
            .get("valueRedacted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if sensitive && value.is_empty() && !redacted {
            return Err(format!("\"{name}\" needs a value."));
        }
        let mut row = json!({ "name": name, "value": value, "sensitive": sensitive });
        // A renamed variable says where its value was saved, so the store can move
        // it instead of refusing the save (upstream's per-variable `storedAs`).
        if let Some(saved) = item.get("storedAs") {
            if saved.is_object() {
                row["storedAs"] = saved.clone();
            }
        }
        out.push(row);
    }
    Ok(out)
}

/// One transport, checked and normalised to T3's shape. A value marked
/// `sensitive` does not stay here: [`store_secrets`] takes it out of the row and
/// keeps it in the secret store.
pub(crate) fn transport(value: &Value) -> Result<Value, String> {
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("stdio");
    match kind {
        "stdio" => {
            let command = value
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if command.is_empty() {
                return Err("A stdio server needs a command.".to_string());
            }
            let args: Vec<Value> = value
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|arg| !arg.is_empty())
                        .map(|arg| json!(arg))
                        .collect()
                })
                .unwrap_or_default();
            let env = variables(value.get("env"), "variable")?;
            Ok(json!({ "type": "stdio", "command": command, "args": args, "env": env }))
        }
        "http" => {
            let url = value
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                return Err("An http server needs a URL.".to_string());
            }
            if !expands_to_http(&url) {
                return Err(format!("\"{url}\" is not an http or https URL."));
            }
            let headers = variables(value.get("headers"), "header")?;
            Ok(json!({ "type": "http", "url": url, "headers": headers }))
        }
        other => Err(format!(
            "\"{other}\" is not a transport this build speaks; use stdio or http."
        )),
    }
}

/// What a row shows for a server: its command line or URL, never a secret
/// (upstream `mcpServerTransportSummary`).
fn summary(transport: &Value) -> String {
    if transport.get("type").and_then(Value::as_str) == Some("stdio") {
        let command = transport
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("");
        let args: Vec<&str> = transport
            .get("args")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if args.is_empty() {
            command.to_string()
        } else {
            format!("{command} {}", args.join(" "))
        }
    } else {
        transport
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }
}

/// The environment's servers, as Settings > MCP draws them.
pub(crate) fn configured(settings: &Value) -> Vec<Value> {
    let Some(map) = settings.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut rows: Vec<Value> = map
        .iter()
        .filter_map(|(name, config)| {
            let config = config.as_object()?;
            let transport = config.get("transport")?;
            let enabled = config
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Some(json!({
                "name": name,
                "enabled": enabled,
                "transport": transport,
                "summary": summary(transport),
            }))
        })
        .collect();
    rows.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    rows
}

/// Apply one `{name, config}` change the way T3's `updateSettings` does: a
/// config sets the server, `null` removes it. Returns the new `mcpServers`
/// record for the caller to store.
///
/// A sensitive value never lands in that record: [`store_secrets`] moves it into
/// the secret store and leaves `{ "value": "", "valueRedacted": true }` behind,
/// the way upstream's `updateSettings` does. A rename carries `storedAs` (the
/// server's previous name) so the value moves with it.
pub(crate) fn apply(
    current: Option<&Value>,
    name: &str,
    config: Option<&Value>,
    secrets: &SecretStore,
) -> Result<Value, String> {
    let name = name.trim();
    if let Some(problem) = name_problem(name) {
        return Err(problem);
    }
    let mut map: Map<String, Value> = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match config {
        None => {
            let Some(previous) = map.remove(name) else {
                return Err(format!("No MCP server is named \"{name}\"."));
            };
            remove_server_secrets(secrets, name, previous.get("transport"));
        }
        Some(config) => {
            let Some(config) = config.as_object() else {
                return Err("A server needs a transport.".to_string());
            };
            let Some(raw) = config.get("transport") else {
                return Err("A server needs a transport.".to_string());
            };
            let mut transport = transport(raw)?;
            let stored_as = config
                .get("storedAs")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|old| !old.is_empty() && *old != name);
            let previous = map.get(name).and_then(|row| row.get("transport")).cloned();
            store_secrets(secrets, name, previous.as_ref(), &mut transport, stored_as)?;
            if let Some(old) = stored_as {
                // A rename: the value has moved and the old row is gone.
                remove_server_secrets(
                    secrets,
                    old,
                    map.get(old).and_then(|row| row.get("transport")),
                );
                map.remove(old);
            }
            let enabled = config
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            map.insert(
                name.to_string(),
                json!({ "enabled": enabled, "transport": transport }),
            );
        }
    }
    Ok(Value::Object(map))
}

/// One environment variable or header as the settings form holds it. A value the
/// secret store keeps comes back redacted, so the row remembers where it was
/// saved: the form can say the environment holds one instead of showing a blank
/// field, and a save that leaves it empty keeps it (upstream's `savedAs`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableDraft {
    pub name: String,
    pub value: String,
    pub sensitive: bool,
    /// The variable the environment saved this value under; the value itself is never sent.
    pub saved_as: Option<String>,
}

impl VariableDraft {
    /// A saved secret the user has not replaced: the server keeps it when it comes back empty.
    pub fn keeps_saved_value(&self) -> bool {
        self.saved_as.is_some() && self.value.is_empty()
    }
}

/// The rows a stored transport carries, as the form shows them.
pub fn variable_drafts(transport: &Value, key: &str) -> Vec<VariableDraft> {
    variables_of(Some(transport), key)
        .iter()
        .map(|item| {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let redacted = item.get("valueRedacted").and_then(Value::as_bool) == Some(true);
            VariableDraft {
                saved_as: redacted.then(|| name.clone()),
                name,
                value: item
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                sensitive: item
                    .get("sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }
        })
        .collect()
}

/// The rows to save, in T3's shape. A kept secret goes back as the empty, redacted
/// row the read showed; a renamed variable says where its value was saved
/// (`storedAs`), so the server moves it rather than asking for it again.
pub fn variables_json(saved_server: &str, server: &str, drafts: &[VariableDraft]) -> Vec<Value> {
    drafts
        .iter()
        .map(|draft| {
            let name = draft.name.trim();
            if !draft.keeps_saved_value() {
                return json!({
                    "name": name,
                    "value": draft.value,
                    "sensitive": draft.sensitive,
                });
            }
            let mut row = json!({
                "name": name,
                "value": "",
                "sensitive": true,
                "valueRedacted": true,
            });
            if let Some(saved_as) = draft.saved_as.as_deref().map(str::trim) {
                if saved_as != name {
                    row["storedAs"] = json!({ "server": saved_server, "variable": saved_as });
                }
            }
            row
        })
        .collect()
}

/// The first thing stopping a save, if any: upstream's `draftProblem` for the
/// variable rows. `kind` is the transport type; header names compare without case.
pub fn variable_problem(drafts: &[VariableDraft], kind: &str) -> Option<String> {
    let http = kind == "http";
    let mut seen: Vec<String> = Vec::new();
    for draft in drafts {
        let name = draft.name.trim();
        if name.is_empty() || name.contains('=') || name.contains(':') || name.chars().any(char::is_whitespace) {
            return Some(if http {
                "A header needs a name.".to_string()
            } else {
                "A variable needs a name.".to_string()
            });
        }
        let key = if http {
            name.to_lowercase()
        } else {
            name.to_string()
        };
        if seen.contains(&key) {
            return Some(format!("\"{name}\" is listed twice."));
        }
        seen.push(key);
        if draft.sensitive && draft.value.is_empty() && !draft.keeps_saved_value() {
            return Some(format!("\"{name}\" needs a value."));
        }
    }
    None
}

/// Where a row says its value was saved, upstream's `storedAs`: the server and
/// variable a renamed variable's secret lives under.
fn stored_as_of(object: &Map<String, Value>) -> (Option<String>, Option<String>) {
    let Some(saved) = object.get("storedAs").and_then(Value::as_object) else {
        return (None, None);
    };
    let server = saved
        .get("server")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let variable = saved
        .get("variable")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    (server, variable)
}

fn variables_of<'a>(transport: Option<&'a Value>, key: &str) -> &'a [Value] {
    transport
        .and_then(|transport| transport.get(key))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Move every sensitive value out of one transport and into the store, leaving
/// the redacted row upstream keeps. An empty value beside the redacted mark means
/// "keep the stored one" - a dialog can only send back what the read path showed
/// it - and a value the store does not have is refused rather than silently
/// dropped. A variable that is gone takes its secret with it.
fn store_secrets(
    secrets: &SecretStore,
    server: &str,
    previous: Option<&Value>,
    transport: &mut Value,
    stored_as: Option<&str>,
) -> Result<(), String> {
    for (key, kind) in [("env", "env"), ("headers", "header")] {
        let Some(entries) = transport.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for entry in entries.iter_mut() {
            let Some(object) = entry.as_object_mut() else {
                continue;
            };
            let variable = object
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let sensitive = object
                .get("sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let redacted = object
                .get("valueRedacted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !sensitive && !redacted {
                continue;
            }
            let name = secret_name(ENVIRONMENT, server, kind, &variable);
            let value = object
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !value.is_empty() {
                secrets.write(&name, &value)?;
            } else if secrets.read(&name).is_none() {
                // Where the value was saved before: this row's own `storedAs` (for
                // a renamed variable), or the server's previous name for a rename.
                let (row_server, row_variable) = stored_as_of(object);
                let mut carried = None;
                for (old_server, old_variable) in [
                    (row_server.as_deref(), row_variable.as_deref()),
                    (stored_as, Some(variable.as_str())),
                ] {
                    let Some(old_server) = old_server else { continue };
                    let old = secret_name(
                        ENVIRONMENT,
                        old_server,
                        kind,
                        old_variable.unwrap_or(variable.as_str()),
                    );
                    if let Some(value) = secrets.read(&old) {
                        secrets.write(&name, &value)?;
                        secrets.remove(&old);
                        carried = Some(());
                        break;
                    }
                }
                if carried.is_none() {
                    return Err(format!("\"{variable}\" needs a value."));
                }
            }
            object.remove("storedAs");
            object.insert("value".into(), Value::String(String::new()));
            object.insert("sensitive".into(), Value::Bool(true));
            object.insert("valueRedacted".into(), Value::Bool(true));
        }
    }
    for (key, kind) in [("env", "env"), ("headers", "header")] {
        let kept: Vec<String> = variables_of(Some(&*transport), key)
            .iter()
            .filter_map(|entry| entry.get("name").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        for entry in variables_of(previous, key) {
            let Some(variable) = entry.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !kept.iter().any(|name| name == variable) {
                secrets.remove(&secret_name(ENVIRONMENT, server, kind, variable));
            }
        }
    }
    Ok(())
}

/// Drop every secret a server's transport holds, for a whole-server removal.
fn remove_server_secrets(secrets: &SecretStore, server: &str, transport: Option<&Value>) {
    for (key, kind) in [("env", "env"), ("headers", "header")] {
        for entry in variables_of(transport, key) {
            if let Some(variable) = entry.get("name").and_then(Value::as_str) {
                secrets.remove(&secret_name(ENVIRONMENT, server, kind, variable));
            }
        }
    }
}

/// A whole `mcpServers` record written through the generic settings route goes
/// through the same extraction, so that route is no way around the store.
pub(crate) fn ingest_settings(
    current: Option<&Value>,
    next: &mut Value,
    secrets: &SecretStore,
) -> Result<(), String> {
    let Some(incoming) = next.as_object().cloned() else {
        return Err("The MCP servers record must be an object.".to_string());
    };
    let mut accumulated = Value::Object(Map::new());
    for (name, config) in &incoming {
        accumulated = apply(Some(&accumulated), name, Some(config), secrets)?;
    }
    let previous: Vec<String> = current
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    for name in previous {
        if incoming.contains_key(&name) {
            continue;
        }
        // The server is gone from the incoming record: take its secrets with it.
        // It is not in `accumulated`, so this cannot go through `apply` (that
        // refuses a removal of a server the record does not hold).
        let transport = current
            .and_then(|current| current.get(&name))
            .and_then(|row| row.get("transport"));
        remove_server_secrets(secrets, &name, transport);
    }
    *next = accumulated;
    Ok(())
}

/// Every client read passes through this (upstream `redactMcpServerSecrets`): a
/// sensitive variable keeps its name and its mark and loses its value, so the
/// settings file, the settings API and the page never show it.
/// [`session_servers`] is where the value comes back.
pub(crate) fn redact_secrets(settings: &mut Value) {
    let Some(map) = settings.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return;
    };
    for config in map.values_mut() {
        let Some(transport) = config.get_mut("transport") else {
            continue;
        };
        for key in ["env", "headers"] {
            let Some(entries) = transport.get_mut(key).and_then(Value::as_array_mut) else {
                continue;
            };
            for entry in entries {
                let marked = entry.get("sensitive").and_then(Value::as_bool) == Some(true)
                    || entry.get("valueRedacted").and_then(Value::as_bool) == Some(true);
                if !marked {
                    continue;
                }
                if let Some(object) = entry.as_object_mut() {
                    object.insert("value".into(), Value::String(String::new()));
                    object.insert("valueRedacted".into(), Value::Bool(true));
                }
            }
        }
    }
}

/// A variable row as a provider session wants it: `{name, value}`, with a
/// sensitive value read back out of the store - upstream's
/// `materializeSettingsSecrets` and `mcpServerVariableRecord`. A redacted row
/// whose secret the store does not have is dropped rather than sent empty: an
/// absent token is honest, an empty one is a wrong value. A later row of the
/// same name wins, as a record would.
fn variable_pairs(
    value: Option<&Value>,
    server: &str,
    kind: &str,
    secrets: &SecretStore,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let sensitive = item.get("sensitive").and_then(Value::as_bool) == Some(true)
            || item.get("valueRedacted").and_then(Value::as_bool) == Some(true);
        let value = if sensitive {
            let Some(stored) = secrets.read(&secret_name(ENVIRONMENT, server, kind, name)) else {
                continue;
            };
            stored
        } else {
            item.get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        out.retain(|pair| pair.get("name").and_then(Value::as_str) != Some(name));
        out.push(json!({ "name": name, "value": value }));
    }
    out
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &std::path::Path) -> bool {
    std::fs::metadata(path).map(|meta| meta.is_file()).unwrap_or(false)
}

/// Upstream hands ACP an absolute command (`resolveExecutable`): a bare name is
/// looked up on the agent's PATH, which the server's own variables may move,
/// and is sent as typed when it is not found.
fn resolve_command(command: &str, env: &[Value]) -> String {
    if command.is_empty() || command.contains('/') {
        return command.to_string();
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    for pair in env {
        if pair.get("name").and_then(Value::as_str) == Some("PATH") {
            path = pair
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
        }
    }
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(command);
        if is_executable(&candidate) {
            return candidate.to_string_lossy().into_owned();
        }
    }
    command.to_string()
}

/// The servers a provider session receives, in the shape upstream sends over
/// ACP (`acpUserMcpServers` in `packages/provider-acp/src/server/adapter.ts`):
/// enabled servers only, sorted by name; stdio as `{name, command, args, env}`
/// with no `type`, http as `{type: "http", name, url, headers}`; every variable
/// a `{name, value}` pair.
pub(crate) fn session_servers(settings: &Value, secrets: &SecretStore) -> Vec<Value> {
    let Some(map) = settings.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names: Vec<&String> = map.keys().collect();
    names.sort();
    let mut out = Vec::new();
    for name in names {
        let Some(config) = map.get(name).and_then(Value::as_object) else {
            continue;
        };
        let enabled = config
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !enabled {
            continue;
        }
        let Some(transport) = config.get("transport") else {
            continue;
        };
        if transport.get("type").and_then(Value::as_str) == Some("http") {
            out.push(json!({
                "type": "http",
                "name": name,
                "url": transport.get("url").and_then(Value::as_str).unwrap_or(""),
                "headers": variable_pairs(transport.get("headers"), name, "header", secrets),
            }));
            continue;
        }
        let env = variable_pairs(transport.get("env"), name, "env", secrets);
        let args: Vec<Value> = transport
            .get("args")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(Value::as_str).map(|arg| json!(arg)).collect())
            .unwrap_or_default();
        let command = transport
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push(json!({
            "name": name,
            "command": resolve_command(command, &env),
            "args": args,
            "env": env,
        }));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, SecretStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        (dir, store)
    }

    fn apply_stored(
        current: Option<&Value>,
        name: &str,
        config: Option<&Value>,
    ) -> Result<Value, String> {
        let (_dir, store) = temp_store();
        apply(current, name, config, &store)
    }

    fn session(settings: &Value) -> Vec<Value> {
        let (_dir, store) = temp_store();
        session_servers(settings, &store)
    }

    fn stdio(command: &str, args: &[&str], env: Value) -> Value {
        json!({ "enabled": true, "transport": {
            "type": "stdio", "command": command, "args": args, "env": env,
        } })
    }

    #[test]
    fn a_session_receives_the_enabled_servers_sorted_and_resolved() {
        let settings = json!({ "mcpServers": {
            "zeta": { "enabled": true, "transport": {
                "type": "stdio", "command": "sh", "args": ["-c", "true"],
                "env": [{ "name": "TOKEN", "value": "", "sensitive": true, "valueRedacted": true }],
            } },
            "alpha": { "enabled": false, "transport": {
                "type": "stdio", "command": "npx", "args": [],
            } },
            "docs": { "transport": { "type": "http", "url": "https://mcp.example.com/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t" }] } },
        } });
        let servers = session(&settings);
        assert_eq!(servers.len(), 2, "{servers:?}");
        assert_eq!(servers[0]["name"], json!("docs"));
        assert_eq!(servers[0]["type"], json!("http"));
        assert_eq!(servers[0]["url"], json!("https://mcp.example.com/mcp"));
        assert_eq!(servers[0]["headers"][0]["value"], json!("Bearer t"));
        assert_eq!(servers[1]["name"], json!("zeta"));
        assert!(
            servers[1].get("type").is_none(),
            "a stdio entry carries no type: {servers:?}"
        );
        assert_eq!(servers[1]["args"], json!(["-c", "true"]));
        assert!(
            servers[1]["command"]
                .as_str()
                .unwrap_or("")
                .ends_with("/sh"),
            "a bare command is looked up on PATH: {servers:?}"
        );
        assert_eq!(
            servers[1]["env"],
            json!([]),
            "a redacted, empty value was never materialised: {servers:?}"
        );
    }

    #[test]
    fn a_session_gets_nothing_when_nothing_is_configured() {
        assert!(session(&json!({})).is_empty());
        assert!(session(&json!({ "mcpServers": {} })).is_empty());
    }

    #[test]
    fn a_stdio_server_is_stored_in_t3_shape() {
        let next = apply_stored(
            None,
            "files",
            Some(&stdio(
                "  npx ",
                &["-y", "@modelcontextprotocol/server-filesystem", " "],
                json!([{ "name": "ROOT", "value": "/tmp", "sensitive": false }]),
            )),
        )
        .unwrap();
        assert_eq!(
            next,
            json!({ "files": { "enabled": true, "transport": {
                "type": "stdio",
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem"],
                "env": [{ "name": "ROOT", "value": "/tmp", "sensitive": false }],
            } } })
        );
        let rows = configured(&json!({ "mcpServers": next }));
        assert_eq!(rows[0]["summary"], "npx -y @modelcontextprotocol/server-filesystem");
    }

    #[test]
    fn an_http_server_keeps_its_headers_and_reports_its_url() {
        let next = apply_stored(
            None,
            "docs",
            Some(&json!({ "transport": {
                "type": "http",
                "url": "https://mcp.example.com/mcp",
                "headers": [
                    { "name": "Authorization", "value": "Bearer ${DOCS_TOKEN}", "sensitive": false },
                ],
            } })),
        )
        .unwrap();
        assert_eq!(next["docs"]["enabled"], json!(true));
        assert_eq!(next["docs"]["transport"]["headers"][0]["name"], json!("Authorization"));
        let rows = configured(&json!({ "mcpServers": next }));
        assert_eq!(rows[0]["summary"], "https://mcp.example.com/mcp");
        assert_eq!(rows[0]["transport"]["type"], json!("http"));
    }

    #[test]
    fn a_url_may_be_supplied_by_a_reference() {
        let next = apply_stored(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "${DOCS_URL}" } })),
        )
        .unwrap();
        assert_eq!(next["docs"]["transport"]["url"], json!("${DOCS_URL}"));
        assert!(apply_stored(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "ftp://example.com" } })),
        )
        .is_err());
    }

    #[test]
    fn names_follow_t3_rules() {
        for bad in ["", "Files", "9lives", "has space", "dot.name", "t3-code", "t3-code-direct"] {
            assert!(apply_stored(None, bad, Some(&stdio("npx", &[], json!([])))).is_err(), "{bad}");
        }
        let long = "a".repeat(NAME_MAX_CHARS + 1);
        assert!(apply_stored(None, &long, Some(&stdio("npx", &[], json!([])))).is_err());
        assert!(apply_stored(None, &"a".repeat(NAME_MAX_CHARS), Some(&stdio("npx", &[], json!([])))).is_ok());
    }

    #[test]
    fn a_bad_transport_is_refused_with_its_reason() {
        let missing_command = apply_stored(None, "files", Some(&stdio("  ", &[], json!([])))).unwrap_err();
        assert!(missing_command.contains("command"), "{missing_command}");
        let no_url = apply_stored(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": " " } })),
        )
        .unwrap_err();
        assert!(no_url.contains("URL"), "{no_url}");
        let sse = apply_stored(
            None,
            "old",
            Some(&json!({ "transport": { "type": "sse", "url": "https://x.example" } })),
        )
        .unwrap_err();
        assert!(sse.contains("sse"), "{sse}");
        let duplicate = apply_stored(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "https://x.example",
                "headers": [{ "name": "X-Key", "value": "a" }, { "name": "x-key", "value": "b" }] } })),
        )
        .unwrap_err();
        assert!(duplicate.contains("twice"), "{duplicate}");
        let empty_secret = apply_stored(
            None,
            "files",
            Some(&stdio("npx", &[], json!([{ "name": "TOKEN", "value": "", "sensitive": true }]))),
        )
        .unwrap_err();
        assert!(empty_secret.contains("TOKEN"), "{empty_secret}");
    }

    #[test]
    fn a_config_replaces_and_null_removes() {
        let first = apply_stored(None, "files", Some(&stdio("npx", &["-y", "one"], json!([])))).unwrap();
        let edited = apply_stored(
            Some(&first),
            "files",
            Some(&stdio("node", &["server.js"], json!([]))),
        )
        .unwrap();
        assert_eq!(edited["files"]["transport"]["command"], json!("node"));
        let removed = apply_stored(Some(&edited), "files", None).unwrap();
        assert_eq!(removed, json!({}));
        assert!(apply_stored(Some(&removed), "files", None).is_err());
    }

    #[test]
    fn a_sensitive_value_leaves_the_row_and_only_the_session_sees_it() {
        let (_dir, store) = temp_store();
        let next = apply(
            None,
            "docs",
            Some(&json!({ "transport": {
                "type": "http",
                "url": "https://mcp.example.com/mcp",
                "headers": [
                    { "name": "X-Tenant", "value": "acme" },
                    { "name": "Authorization", "value": "Bearer sk-live-2f9c41", "sensitive": true },
                ],
            } })),
            &store,
        )
        .unwrap();
        assert_eq!(next["docs"]["transport"]["headers"][1]["value"], json!(""));
        assert_eq!(
            next["docs"]["transport"]["headers"][1]["valueRedacted"],
            json!(true)
        );
        assert!(!next.to_string().contains("sk-live"), "{next}");
        // Every client read is redacted, so the settings object a caller sees
        // never holds the value.
        let mut settings = json!({ "mcpServers": next });
        redact_secrets(&mut settings);
        assert!(!settings.to_string().contains("sk-live"), "{settings}");
        assert_eq!(
            configured(&settings)[0]["transport"]["headers"][1]["value"],
            json!("")
        );
        // The session is where it materialises.
        let servers = session_servers(&settings, &store);
        assert_eq!(
            servers[0]["headers"][0],
            json!({ "name": "X-Tenant", "value": "acme" })
        );
        assert_eq!(
            servers[0]["headers"][1],
            json!({ "name": "Authorization", "value": "Bearer sk-live-2f9c41" })
        );
    }

    #[test]
    fn an_empty_redacted_row_keeps_the_stored_secret() {
        let (_dir, store) = temp_store();
        let first = apply(
            None,
            "files",
            Some(&stdio(
                "npx",
                &[],
                json!([{ "name": "TOKEN", "value": "s3cret", "sensitive": true }]),
            )),
            &store,
        )
        .unwrap();
        // A dialog can only send back what the read path showed it.
        let edited = apply(
            Some(&first),
            "files",
            Some(&stdio(
                "node",
                &[],
                json!([{ "name": "TOKEN", "value": "", "sensitive": true, "valueRedacted": true }]),
            )),
            &store,
        )
        .unwrap();
        assert_eq!(edited["files"]["transport"]["env"][0]["value"], json!(""));
        let servers = session_servers(&json!({ "mcpServers": edited }), &store);
        assert_eq!(servers[0]["env"][0]["value"], json!("s3cret"));
        // Empty without the mark is still refused: it is not a stored value.
        assert!(
            apply(
                Some(&edited),
                "files",
                Some(&stdio(
                    "node",
                    &[],
                    json!([{ "name": "TOKEN", "value": "", "sensitive": true }]),
                )),
                &store,
            )
            .is_err()
        );
    }

    #[test]
    fn removing_a_server_removes_its_secret() {
        let (dir, store) = temp_store();
        let name = secret_name(ENVIRONMENT, "docs", "header", "Authorization");
        let first = apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http",
                "url": "https://mcp.example.com/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t", "sensitive": true }] } })),
            &store,
        )
        .unwrap();
        assert!(store.read(&name).is_some());
        let removed = apply(Some(&first), "docs", None, &store).unwrap();
        assert_eq!(removed, json!({}));
        assert_eq!(store.read(&name), None);
        assert!(
            !dir.path()
                .join(crate::mcp_secrets::DIRECTORY)
                .join(format!("{name}.bin"))
                .exists()
        );
    }

    #[test]
    fn a_rename_carries_the_value_across() {
        let (_dir, store) = temp_store();
        let first = apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http",
                "url": "https://mcp.example.com/mcp",
                "headers": [{ "name": "Authorization", "value": "Bearer t", "sensitive": true }] } })),
            &store,
        )
        .unwrap();
        let renamed = apply(
            Some(&first),
            "docs2",
            Some(&json!({
                "storedAs": "docs",
                "transport": { "type": "http", "url": "https://mcp.example.com/mcp",
                    "headers": [{ "name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true }] },
            })),
            &store,
        )
        .unwrap();
        assert!(renamed.get("docs").is_none(), "{renamed}");
        assert_eq!(
            store.read(&secret_name(ENVIRONMENT, "docs", "header", "Authorization")),
            None
        );
        let servers = session_servers(&json!({ "mcpServers": renamed }), &store);
        assert_eq!(servers[0]["name"], json!("docs2"));
        assert_eq!(servers[0]["headers"][0]["value"], json!("Bearer t"));
    }

    #[test]
    fn a_redacted_row_whose_secret_is_missing_reaches_no_session() {
        let (_dir, store) = temp_store();
        let settings = json!({ "mcpServers": { "docs": { "enabled": true, "transport": {
            "type": "http", "url": "https://mcp.example.com/mcp",
            "headers": [{ "name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true }],
        } } } });
        let servers = session_servers(&settings, &store);
        assert_eq!(servers[0]["headers"], json!([]), "{servers:?}");
    }
}

#[cfg(test)]
mod form_draft_tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, SecretStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new(dir.path());
        (dir, store)
    }

    fn http_with(headers: Value) -> Value {
        json!({ "enabled": true, "transport": {
            "type": "http", "url": "https://mcp.example.com/mcp", "headers": headers,
        } })
    }

    fn header(name: &str, value: &str, sensitive: bool) -> Value {
        json!({ "name": name, "value": value, "sensitive": sensitive })
    }

    #[test]
    fn a_redacted_row_reads_as_saved_rather_than_blank() {
        let transport = json!({ "type": "http", "url": "https://mcp.example.com/mcp",
            "headers": [
                { "name": "X-Tenant", "value": "acme", "sensitive": false },
                { "name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true },
            ] });
        let drafts = variable_drafts(&transport, "headers");
        assert!(!drafts[0].keeps_saved_value());
        assert!(drafts[1].keeps_saved_value());
        assert_eq!(drafts[1].saved_as.as_deref(), Some("Authorization"));
        // A save that types nothing keeps it: the row goes back as it was read.
        let rows = variables_json("docs", "docs", &drafts);
        assert_eq!(
            rows[1],
            json!({ "name": "Authorization", "value": "", "sensitive": true, "valueRedacted": true })
        );
    }

    #[test]
    fn typing_over_a_saved_value_replaces_it() {
        let (_dir, store) = temp_store();
        let first = apply(
            None,
            "docs",
            Some(&http_with(json!([header("Authorization", "Bearer old", true)]))),
            &store,
        )
        .unwrap();
        let redacted = first["docs"]["transport"].clone();
        assert_eq!(redacted["headers"][0]["valueRedacted"], json!(true));
        let mut drafts = variable_drafts(&redacted, "headers");
        assert!(drafts[0].keeps_saved_value());
        drafts[0].value = "Bearer new".to_string();
        let second = apply(
            Some(&first),
            "docs",
            Some(&json!({ "enabled": true, "transport": {
                "type": "http", "url": "https://mcp.example.com/mcp",
                "headers": variables_json("docs", "docs", &drafts),
            } })),
            &store,
        )
        .unwrap();
        let servers = session_servers(&json!({ "mcpServers": second }), &store);
        assert_eq!(servers[0]["headers"][0]["value"], json!("Bearer new"));
    }

    #[test]
    fn a_renamed_variable_carries_its_saved_value() {
        let (_dir, store) = temp_store();
        let first = apply(
            None,
            "docs",
            Some(&http_with(json!([header("Authorization", "Bearer t", true)]))),
            &store,
        )
        .unwrap();
        let mut drafts = variable_drafts(&first["docs"]["transport"], "headers");
        drafts[0].name = "X-Auth".to_string();
        let rows = variables_json("docs", "docs", &drafts);
        assert_eq!(
            rows[0]["storedAs"],
            json!({ "server": "docs", "variable": "Authorization" })
        );
        let second = apply(
            Some(&first),
            "docs",
            Some(&json!({ "enabled": true, "transport": {
                "type": "http", "url": "https://mcp.example.com/mcp", "headers": rows,
            } })),
            &store,
        )
        .unwrap();
        // The old name is gone from the store, and the session gets the value.
        assert!(store
            .read(&secret_name(ENVIRONMENT, "docs", "header", "Authorization"))
            .is_none());
        let servers = session_servers(&json!({ "mcpServers": second }), &store);
        assert_eq!(servers[0]["headers"][0]["name"], json!("X-Auth"));
        assert_eq!(servers[0]["headers"][0]["value"], json!("Bearer t"));
    }

    #[test]
    fn a_form_refuses_what_upstream_refuses() {
        let drafts = |rows: Vec<VariableDraft>| rows;
        assert_eq!(
            variable_problem(&drafts(vec![]), "http"),
            None
        );
        assert_eq!(
            variable_problem(
                &drafts(vec![VariableDraft {
                    name: "  ".into(),
                    value: "x".into(),
                    sensitive: false,
                    saved_as: None,
                }]),
                "http"
            )
            .as_deref(),
            Some("A header needs a name.")
        );
        assert_eq!(
            variable_problem(
                &drafts(vec![
                    VariableDraft {
                        name: "X-Tenant".into(),
                        value: "a".into(),
                        sensitive: false,
                        saved_as: None,
                    },
                    VariableDraft {
                        name: "x-tenant".into(),
                        value: "b".into(),
                        sensitive: false,
                        saved_as: None,
                    },
                ]),
                "http"
            )
            .as_deref(),
            Some("\"x-tenant\" is listed twice.")
        );
        // A secret with no value and no stored one cannot be saved.
        assert_eq!(
            variable_problem(
                &drafts(vec![VariableDraft {
                    name: "API_KEY".into(),
                    value: String::new(),
                    sensitive: true,
                    saved_as: None,
                }]),
                "stdio"
            )
            .as_deref(),
            Some("\"API_KEY\" needs a value.")
        );
        // The same row with a stored value behind it is fine.
        assert_eq!(
            variable_problem(
                &drafts(vec![VariableDraft {
                    name: "API_KEY".into(),
                    value: String::new(),
                    sensitive: true,
                    saved_as: Some("API_KEY".into()),
                }]),
                "stdio"
            ),
            None
        );
    }
}
