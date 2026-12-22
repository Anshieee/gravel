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

pub(crate) const NAME_MAX_CHARS: usize = 48;
/// T3's own servers, which every session already gets.
const RESERVED_NAMES: [&str; 2] = ["t3-code", "t3-code-direct"];

/// T3's `McpServerName`: lowercase, starts with a letter, `-`/`_` allowed, at
/// most 48 characters, and never one of T3's own.
fn name_problem(name: &str) -> Option<String> {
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
        if sensitive && value.is_empty() {
            return Err(format!("\"{name}\" needs a value."));
        }
        out.push(json!({ "name": name, "value": value, "sensitive": sensitive }));
    }
    Ok(out)
}

/// One transport, checked and normalised to T3's shape. Values are stored as
/// typed: this build has no secret store, so a `sensitive` value sits in the
/// settings row rather than behind a vault.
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
pub(crate) fn apply(
    current: Option<&Value>,
    name: &str,
    config: Option<&Value>,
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
            if map.remove(name).is_none() {
                return Err(format!("No MCP server is named \"{name}\"."));
            }
        }
        Some(config) => {
            let Some(config) = config.as_object() else {
                return Err("A server needs a transport.".to_string());
            };
            let Some(raw) = config.get("transport") else {
                return Err("A server needs a transport.".to_string());
            };
            let transport = transport(raw)?;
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

/// A variable row as a provider session wants it: `{name, value}`. A value
/// that is redacted and empty was never materialised, so it is dropped -
/// upstream's `mcpServerVariableRecord`. A later row of the same name wins, as
/// a record would.
fn variable_pairs(value: Option<&Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let value = item.get("value").and_then(Value::as_str).unwrap_or("");
        let redacted = item
            .get("valueRedacted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if redacted && value.is_empty() {
            continue;
        }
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
pub(crate) fn session_servers(settings: &Value) -> Vec<Value> {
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
                "headers": variable_pairs(transport.get("headers")),
            }));
            continue;
        }
        let env = variable_pairs(transport.get("env"));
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
        let servers = session_servers(&settings);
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
        assert!(session_servers(&json!({})).is_empty());
        assert!(session_servers(&json!({ "mcpServers": {} })).is_empty());
    }

    #[test]
    fn a_stdio_server_is_stored_in_t3_shape() {
        let next = apply(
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
        let next = apply(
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
        let next = apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "${DOCS_URL}" } })),
        )
        .unwrap();
        assert_eq!(next["docs"]["transport"]["url"], json!("${DOCS_URL}"));
        assert!(apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "ftp://example.com" } })),
        )
        .is_err());
    }

    #[test]
    fn names_follow_t3_rules() {
        for bad in ["", "Files", "9lives", "has space", "dot.name", "t3-code", "t3-code-direct"] {
            assert!(apply(None, bad, Some(&stdio("npx", &[], json!([])))).is_err(), "{bad}");
        }
        let long = "a".repeat(NAME_MAX_CHARS + 1);
        assert!(apply(None, &long, Some(&stdio("npx", &[], json!([])))).is_err());
        assert!(apply(None, &"a".repeat(NAME_MAX_CHARS), Some(&stdio("npx", &[], json!([])))).is_ok());
    }

    #[test]
    fn a_bad_transport_is_refused_with_its_reason() {
        let missing_command = apply(None, "files", Some(&stdio("  ", &[], json!([])))).unwrap_err();
        assert!(missing_command.contains("command"), "{missing_command}");
        let no_url = apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": " " } })),
        )
        .unwrap_err();
        assert!(no_url.contains("URL"), "{no_url}");
        let sse = apply(
            None,
            "old",
            Some(&json!({ "transport": { "type": "sse", "url": "https://x.example" } })),
        )
        .unwrap_err();
        assert!(sse.contains("sse"), "{sse}");
        let duplicate = apply(
            None,
            "docs",
            Some(&json!({ "transport": { "type": "http", "url": "https://x.example",
                "headers": [{ "name": "X-Key", "value": "a" }, { "name": "x-key", "value": "b" }] } })),
        )
        .unwrap_err();
        assert!(duplicate.contains("twice"), "{duplicate}");
        let empty_secret = apply(
            None,
            "files",
            Some(&stdio("npx", &[], json!([{ "name": "TOKEN", "value": "", "sensitive": true }]))),
        )
        .unwrap_err();
        assert!(empty_secret.contains("TOKEN"), "{empty_secret}");
    }

    #[test]
    fn a_config_replaces_and_null_removes() {
        let first = apply(None, "files", Some(&stdio("npx", &["-y", "one"], json!([])))).unwrap();
        let edited = apply(
            Some(&first),
            "files",
            Some(&stdio("node", &["server.js"], json!([]))),
        )
        .unwrap();
        assert_eq!(edited["files"]["transport"]["command"], json!("node"));
        let removed = apply(Some(&edited), "files", None).unwrap();
        assert_eq!(removed, json!({}));
        assert!(apply(Some(&removed), "files", None).is_err());
    }
}
