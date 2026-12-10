//! Discovery of MCP servers agents load from their own config files
//! (upstream `AgentMcpServers.ts`, read-only port): Claude's
//! `.claude.json`, Codex's `config.toml`, and the shared `mcpServers`
//! JSON shape used by Cursor/Grok Build, Kiro, Antigravity and fx.
//! Written secret values stay behind (`valuesToEnter`, blanked);
//! plain `${VAR}` references pass through untouched.

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::{Map, Value, json};

#[derive(Debug, Clone, PartialEq)]
struct Found {
    name: String,
    transport: Option<Value>,
    unsupported_sse: bool,
    values_to_enter: Vec<String>,
    dropped: Vec<String>,
    disabled: bool,
    project: Option<String>,
}

/// A plain `${VAR}` reference, optionally after an auth scheme, is not
/// a secret; anything else written in the file is (upstream REFERENCE).
fn is_reference(value: &str) -> bool {
    let text = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("Basic "))
        .or_else(|| value.strip_prefix("Token "))
        .unwrap_or(value);
    let Some(inner) = text
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let name = inner.strip_prefix("env:").unwrap_or(inner);
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && !inner.contains(":-")
}

fn record_variables(
    record: Option<&Map<String, Value>>,
    values_to_enter: &mut Vec<String>,
    label: impl Fn(&str) -> String,
) -> Vec<Value> {
    let Some(record) = record else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, value) in record {
        let Some(value) = value.as_str() else {
            continue;
        };
        if is_reference(value) {
            out.push(json!({ "name": name, "value": value, "sensitive": false }));
        } else {
            values_to_enter.push(label(name));
            out.push(json!({ "name": name, "value": "", "sensitive": true }));
        }
    }
    out
}

const JSON_ENTRY_KEYS: [&str; 10] = [
    "type",
    "command",
    "args",
    "env",
    "url",
    "serverUrl",
    "httpUrl",
    "headers",
    "disabled",
    "enabled",
];

fn json_entry(
    name: &str,
    entry: &Value,
    project: Option<String>,
) -> Option<Found> {
    let entry = entry.as_object()?;
    let mut values_to_enter = Vec::new();
    let dropped: Vec<String> = entry
        .keys()
        .filter(|key| !JSON_ENTRY_KEYS.contains(&key.as_str()))
        .cloned()
        .collect();
    let disabled = entry.get("disabled") == Some(&Value::Bool(true))
        || entry.get("enabled") == Some(&Value::Bool(false));
    let common = |values_to_enter: Vec<String>| Found {
        name: name.to_string(),
        transport: None,
        unsupported_sse: false,
        values_to_enter,
        dropped: dropped.clone(),
        disabled,
        project: project.clone(),
    };
    if let Some(command) = entry.get("command").and_then(Value::as_str) {
        let args: Vec<Value> = entry
            .get("args")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|arg| arg.as_str().map(|arg| json!(arg)))
                    .collect()
            })
            .unwrap_or_default();
        let env = record_variables(
            entry.get("env").and_then(Value::as_object),
            &mut values_to_enter,
            |name| name.to_string(),
        );
        let mut found = common(values_to_enter);
        found.transport = Some(json!({
            "type": "stdio", "command": command, "args": args, "env": env,
        }));
        return Some(found);
    }
    let url = ["url", "serverUrl", "httpUrl"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str));
    let url = url?;
    if entry.get("type").and_then(Value::as_str) == Some("sse") {
        let mut found = common(values_to_enter);
        found.unsupported_sse = true;
        return Some(found);
    }
    let headers = record_variables(
        entry.get("headers").and_then(Value::as_object),
        &mut values_to_enter,
        |name| format!("{name} header"),
    );
    let mut found = common(values_to_enter);
    found.transport = Some(json!({ "type": "http", "url": url, "headers": headers }));
    Some(found)
}

fn json_servers(servers: Option<&Value>, project: Option<String>) -> Vec<Found> {
    let Some(servers) = servers.and_then(Value::as_object) else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(name, entry)| json_entry(name, entry, project.clone()))
        .collect()
}

/// Strip `//` and `/* */` comments and trailing commas (JSONC-lite,
/// enough for hand-edited agent configs; strings are preserved).
fn jsonc_to_plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        if c == '"' {
            in_string = true;
            out.push(c);
            continue;
        }
        if c == '/' && chars.peek() == Some(&'/') {
            for skipped in chars.by_ref() {
                if skipped == '\n' {
                    out.push('\n');
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = '*';
            for skipped in chars.by_ref() {
                if prev == '*' && skipped == '/' {
                    break;
                }
                prev = skipped;
            }
            continue;
        }
        out.push(c);
    }
    // Drop trailing commas before closers.
    let mut cleaned = String::with_capacity(out.len());
    let bytes: Vec<char> = out.chars().collect();
    let mut in_string = false;
    let mut escaped = false;
    for (index, c) in bytes.iter().enumerate() {
        if in_string {
            cleaned.push(*c);
            if escaped {
                escaped = false;
            } else if *c == '\\' {
                escaped = true;
            } else if *c == '"' {
                in_string = false;
            }
            continue;
        }
        if *c == '"' {
            in_string = true;
            cleaned.push(*c);
            continue;
        }
        if *c == ',' {
            let mut lookahead = index + 1;
            while lookahead < bytes.len() && bytes[lookahead].is_whitespace() {
                lookahead += 1;
            }
            if lookahead < bytes.len() && (bytes[lookahead] == '}' || bytes[lookahead] == ']') {
                continue;
            }
        }
        cleaned.push(*c);
    }
    cleaned
}

fn parse_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok().or_else(|| {
        let plain = jsonc_to_plain(text);
        serde_json::from_str(&plain).ok()
    })
}

pub(crate) fn parse_mcp_servers_json(text: &str) -> Vec<Found> {
    let Some(file) = parse_json(text) else {
        return Vec::new();
    };
    json_servers(file.get("mcpServers"), None)
}

pub(crate) fn parse_claude_json(text: &str) -> Vec<Found> {
    let Some(file) = parse_json(text) else {
        return Vec::new();
    };
    let mut out = json_servers(file.get("mcpServers"), None);
    if let Some(projects) = file.get("projects").and_then(Value::as_object) {
        for (folder, project) in projects {
            out.extend(json_servers(
                project.get("mcpServers"),
                Some(folder.clone()),
            ));
        }
    }
    out
}

const CODEX_ENTRY_KEYS: [&str; 9] = [
    "command",
    "args",
    "env",
    "env_vars",
    "url",
    "bearer_token_env_var",
    "http_headers",
    "env_http_headers",
    "enabled",
];

/// Parse one TOML value (string / bool / string array / inline table)
/// from the small subset Codex configs use for MCP servers.
fn toml_value(text: &str) -> Option<Value> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => return Some(json!(value)),
                '\\' => match chars.next()? {
                    'n' => value.push('\n'),
                    't' => value.push('\t'),
                    '"' => value.push('"'),
                    '\\' => value.push('\\'),
                    other => {
                        value.push('\\');
                        value.push(other);
                    }
                },
                other => value.push(other),
            }
        }
        return None;
    }
    if let Some(rest) = text.strip_prefix('\'') {
        return rest.strip_suffix('\'').map(|v| json!(v));
    }
    if text == "true" {
        return Some(json!(true));
    }
    if text == "false" {
        return Some(json!(false));
    }
    if text.starts_with('[') && text.ends_with(']') {
        let inner = &text[1..text.len() - 1];
        let mut items = Vec::new();
        let mut current = String::new();
        let mut in_string = false;
        let mut quote = '"';
        let mut escaped = false;
        for c in inner.chars() {
            if in_string {
                current.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' && quote == '"' {
                    escaped = true;
                } else if c == quote {
                    in_string = false;
                }
                continue;
            }
            match c {
                '"' | '\'' => {
                    in_string = true;
                    quote = c;
                    current.push(c);
                }
                ',' => {
                    if let Some(item) = toml_value(current.trim()) {
                        items.push(item);
                    }
                    current = String::new();
                }
                _ => current.push(c),
            }
        }
        if !current.trim().is_empty()
            && let Some(item) = toml_value(current.trim())
        {
            items.push(item);
        }
        return Some(Value::Array(items));
    }
    if text.starts_with('{') && text.ends_with('}') {
        let inner = &text[1..text.len() - 1];
        let mut map = Map::new();
        for pair in split_top_level(inner, ',') {
            if let Some((key, value)) = pair.split_once('=') {
                let key = key.trim().trim_matches('"').trim_matches('\'');
                if let Some(value) = toml_value(value) {
                    map.insert(key.to_string(), value);
                }
            }
        }
        return Some(Value::Object(map));
    }
    text.parse::<i64>().ok().map(|n| json!(n))
}

fn split_top_level(text: &str, separator: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut quote = '"';
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            current.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' && quote == '"' {
                escaped = true;
            } else if c == quote {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                in_string = true;
                quote = c;
                current.push(c);
            }
            '{' | '[' => {
                depth += 1;
                current.push(c);
            }
            '}' | ']' => {
                depth -= 1;
                current.push(c);
            }
            c if c == separator && depth == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

pub(crate) fn parse_codex_toml(text: &str) -> Vec<Found> {
    // Sections: [mcp_servers.<name>] plus .env / .http_headers /
    // .env_http_headers subtables. Values keep upstream semantics.
    let mut order: Vec<String> = Vec::new();
    let mut tables: std::collections::HashMap<String, Map<String, Value>> =
        std::collections::HashMap::new();
    let mut section_order: Vec<String> = Vec::new();
    let mut current: Option<String> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let header = header.trim();
            if !section_order.iter().any(|seen| seen == header) {
                section_order.push(header.to_string());
            }
            current = Some(header.to_string());
            continue;
        }
        let Some(section) = &current else {
            continue;
        };
        let Some((key, value_text)) = line.split_once('=') else {
            continue;
        };
        let Some(value) = toml_value(value_text) else {
            continue;
        };
        tables
            .entry(section.clone())
            .or_default()
            .insert(key.trim().to_string(), value);
    }
    for section in &section_order {
        if let Some(rest) = section.strip_prefix("mcp_servers.") {
            let name = rest
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string();
            if !name.is_empty() && !order.contains(&name) {
                order.push(name);
            }
        }
    }
    let sub = |name: &str, kind: &str| -> Map<String, Value> {
        tables
            .get(&format!("mcp_servers.{name}.{kind}"))
            .cloned()
            .unwrap_or_default()
    };
    let mut out = Vec::new();
    for name in order {
        let Some(entry) = tables.get(&format!("mcp_servers.{name}")) else {
            continue;
        };
        let mut values_to_enter = Vec::new();
        let dropped: Vec<String> = entry
            .keys()
            .filter(|key| !CODEX_ENTRY_KEYS.contains(&key.as_str()))
            .cloned()
            .collect();
        let disabled = entry.get("enabled") == Some(&Value::Bool(false));
        let common = |values_to_enter: Vec<String>| Found {
            name: name.clone(),
            transport: None,
            unsupported_sse: false,
            values_to_enter,
            dropped: dropped.clone(),
            disabled,
            project: None,
        };
        let env_map = entry.get("env").and_then(Value::as_object).cloned().unwrap_or_else(|| sub(&name, "env"));
        let command = entry.get("command").and_then(Value::as_str);
        if let Some(command) = command {
            let args: Vec<Value> = entry
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|arg| arg.as_str().map(|arg| json!(arg)))
                        .collect()
                })
                .unwrap_or_default();
            let mut env = record_variables(Some(&env_map), &mut values_to_enter, |n| n.to_string());
            if let Some(vars) = entry.get("env_vars").and_then(Value::as_array) {
                for var in vars.iter().filter_map(Value::as_str) {
                    let entry_value = json!({ "name": var, "value": format!("${{{var}:-}}") });
                    if !env.iter().any(|existing| existing["name"] == var) {
                        env.push(entry_value);
                    }
                }
            }
            let mut found = common(values_to_enter);
            found.transport = Some(json!({
                "type": "stdio", "command": command, "args": args, "env": env,
            }));
            out.push(found);
            continue;
        }
        let Some(url) = entry.get("url").and_then(Value::as_str) else {
            continue;
        };
        let headers_map = entry
            .get("http_headers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| sub(&name, "http_headers"));
        let mut headers = record_variables(Some(&headers_map), &mut values_to_enter, |n| {
            format!("{n} header")
        });
        if let Some(bearer) = entry.get("bearer_token_env_var").and_then(Value::as_str) {
            headers.push(json!({
                "name": "Authorization",
                "value": format!("Bearer ${{{bearer}}}"),
            }));
        }
        let env_headers = entry
            .get("env_http_headers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| sub(&name, "env_http_headers"));
        for (header, variable) in &env_headers {
            if let Some(variable) = variable.as_str()
                && !headers
                    .iter()
                    .any(|existing| existing["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(header)))
            {
                headers.push(json!({
                    "name": header,
                    "value": format!("${{{variable}:-}}"),
                }));
            }
        }
        let mut found = common(values_to_enter);
        found.transport = Some(json!({ "type": "http", "url": url, "headers": headers }));
        out.push(found);
    }
    out
}

struct ConfigFile {
    agent: &'static str,
    driver: &'static str,
    path: PathBuf,
    parse: fn(&str) -> Vec<Found>,
}

fn config_files() -> Vec<ConfigFile> {
    let Some(home) = crate::ws::dirs_home() else {
        return Vec::new();
    };
    let dir = |var: &str, fallback: &str| -> PathBuf {
        match std::env::var(var) {
            Ok(value) if !value.trim().is_empty() => PathBuf::from(value.trim()),
            _ => home.join(fallback),
        }
    };
    vec![
        ConfigFile {
            agent: "Claude",
            driver: "claudeAgent",
            path: dir("CLAUDE_CONFIG_DIR", "").join(".claude.json"),
            parse: parse_claude_json,
        },
        ConfigFile {
            agent: "Codex",
            driver: "codex",
            path: dir("CODEX_HOME", ".codex").join("config.toml"),
            parse: parse_codex_toml,
        },
        ConfigFile {
            agent: "Grok Build",
            driver: "cursor",
            path: dir("CURSOR_CONFIG_DIR", ".cursor").join("mcp.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "Kiro",
            driver: "kiro",
            path: home.join(".kiro/settings/mcp.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "Antigravity",
            driver: "antigravity",
            path: home.join(".gemini/antigravity/mcp_config.json"),
            parse: parse_mcp_servers_json,
        },
        ConfigFile {
            agent: "fx",
            driver: "fx",
            path: dir("FX_HOME", ".fx").join("mcp.json"),
            parse: parse_mcp_servers_json,
        },
    ]
}

fn same_server_key(found: &Found) -> String {
    let exact = |text: &str| format!("{}:{text}", text.len());
    match &found.transport {
        None => [found.name.clone(), "sse".to_string()].iter().map(|t| exact(t)).collect(),
        Some(transport) => {
            let mut parts = vec![found.name.clone(), transport["type"].as_str().unwrap_or_default().to_string()];
            if transport["type"] == "stdio" {
                parts.push(transport["command"].as_str().unwrap_or_default().to_string());
                if let Some(args) = transport["args"].as_array() {
                    parts.extend(args.iter().filter_map(Value::as_str).map(str::to_string));
                }
            } else {
                parts.push(transport["url"].as_str().unwrap_or_default().to_string());
            }
            let values = if transport["type"] == "stdio" {
                transport["env"].as_array()
            } else {
                transport["headers"].as_array()
            };
            if let Some(values) = values {
                for variable in values {
                    parts.push(variable["name"].as_str().unwrap_or_default().to_string());
                    parts.push(variable["value"].as_str().unwrap_or_default().to_string());
                }
            }
            parts.iter().map(|t| exact(t)).collect()
        }
    }
}

fn tilde(path: &str, home: &str) -> String {
    if !home.is_empty() && (path == home || path.starts_with(&format!("{home}/"))) {
        format!("~{}", &path[home.len()..])
    } else {
        path.to_string()
    }
}

/// Every server the agents' config files name, merged by identity
/// with each source file attached (upstream `listFrom`).
pub(crate) fn list_servers() -> Vec<Value> {
    let home = crate::ws::dirs_home().map_or_else(String::new, |p| p.to_string_lossy().into_owned());
    let mut merged: Vec<(String, Value, Vec<String>)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for config in config_files() {
        let Ok(text) = std::fs::read_to_string(&config.path) else {
            continue;
        };
        for found in (config.parse)(&text) {
            let mut source = json!({
                "agent": config.agent,
                "driver": config.driver,
                "file": tilde(&config.path.to_string_lossy(), &home),
            });
            if let Some(project) = &found.project {
                source["project"] = json!(tilde(project, &home));
            }
            if found.disabled {
                source["disabled"] = json!(true);
            }
            let key = same_server_key(&found);
            if let Some((_, server, dropped)) =
                merged.iter_mut().find(|(existing_key, _, _)| existing_key == &key)
            {
                if let Some(sources) = server["sources"].as_array_mut() {
                    sources.push(source);
                }
                for setting in &found.dropped {
                    if !dropped.contains(setting) {
                        dropped.push(setting.clone());
                        if let Some(list) = server["dropped"].as_array_mut() {
                            list.push(json!(setting));
                        }
                    }
                }
                continue;
            }
            seen_keys.insert(key.clone());
            let mut server = json!({
                "name": found.name,
                "valuesToEnter": found.values_to_enter,
                "dropped": found.dropped.clone(),
                "sources": [source],
            });
            if found.unsupported_sse {
                server["unsupported"] = json!("sse");
            } else if let Some(transport) = &found.transport {
                server["transport"] = transport.clone();
            }
            merged.push((key, server, found.dropped));
        }
    }
    merged.into_iter().map(|(_, server, _)| server).collect()
}

/// Skill discovery for `tools.list`: SKILL.md folders under each
/// provider's skills directory (one nesting level also covers
/// Codex's `.system` bundle). Frontmatter `name`/`description` win;
/// the folder name is the fallback name. Merged by skill name with
/// every providing instance attached; `disabled` names (the
/// environment's `disabledSkills` setting) flip both enabled flags.
pub(crate) fn discover_skills(home: &std::path::Path, disabled: &[String]) -> Vec<Value> {
    let roots: [(&str, std::path::PathBuf); 3] = [
        ("claude", home.join(".claude/skills")),
        ("codex", home.join(".codex/skills")),
        ("opencode", home.join(".config/opencode/skills")),
    ];
    let mut by_name: std::collections::BTreeMap<String, (Option<String>, Vec<&'static str>)> =
        std::collections::BTreeMap::new();
    let scan_root = |root: &std::path::Path,
                     provider: &'static str,
                     by_name: &mut std::collections::BTreeMap<
                         String,
                         (Option<String>, Vec<&'static str>),
                     >| {
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.join("SKILL.md").is_file() {
                candidates.push(path.clone());
            }
            // One extra level (e.g. Codex `.system/<skill>` bundles).
            if let Ok(inner) = std::fs::read_dir(&path) {
                for inner_entry in inner.flatten() {
                    let inner_path = inner_entry.path();
                    if inner_path.is_dir() && inner_path.join("SKILL.md").is_file() {
                        candidates.push(inner_path);
                    }
                }
            }
        }
        for dir in candidates {
            let Ok(text) = std::fs::read_to_string(dir.join("SKILL.md")) else {
                continue;
            };
            let (mut name, mut description) = (None::<String>, None::<String>);
            let mut in_frontmatter = false;
            let mut seen_fence = false;
            for line in text.lines() {
                if line.trim() == "---" {
                    if !seen_fence {
                        seen_fence = true;
                        in_frontmatter = true;
                        continue;
                    }
                    break;
                }
                if !in_frontmatter {
                    continue;
                }
                if let Some((key, value)) = line.split_once(':') {
                    let value = value.trim().trim_matches('"').trim_matches('\'');
                    match key.trim() {
                        "name" if !value.is_empty() => name = Some(value.to_string()),
                        "description" if !value.is_empty() => {
                            description = Some(value.to_string())
                        }
                        _ => {}
                    }
                }
            }
            let name = name.or_else(|| {
                dir.file_name()
                    .map(|value| value.to_string_lossy().into_owned())
            });
            let Some(name) = name.filter(|name| !name.is_empty()) else {
                continue;
            };
            let entry = by_name.entry(name).or_insert_with(|| (None, Vec::new()));
            if entry.0.is_none() {
                entry.0 = description;
            }
            if !entry.1.contains(&provider) {
                entry.1.push(provider);
            }
        }
    };
    for (provider, root) in &roots {
        scan_root(root, provider, &mut by_name);
    }
    by_name
        .into_iter()
        .map(|(name, (description, providers))| {
            let enabled = !disabled.iter().any(|entry| entry == &name);
            let mut skill = json!({
                "name": name,
                "providers": providers,
                "settingsEnabled": enabled,
                "enabled": enabled,
            });
            if let Some(description) = description {
                skill["description"] = json!(description);
            }
            skill
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_skills_from_provider_dirs_merging_providers() {
        let home = tempfile::tempdir().unwrap();
        let write_skill = |root: &std::path::Path, dir: &str, body: &str| {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("SKILL.md"), body).unwrap();
        };
        write_skill(
            &home.path().join(".claude/skills"),
            "reviewer",
            "---\nname: reviewer\ndescription: Reviews code carefully\n---\nBody\n",
        );
        write_skill(
            &home.path().join(".codex/skills/.system"),
            "reviewer",
            "---\nname: reviewer\ndescription: Other copy\n---\nBody\n",
        );
        write_skill(
            &home.path().join(".codex/skills"),
            "deploy",
            "No frontmatter here\n",
        );
        let skills = discover_skills(home.path(), &["deploy".to_string()]);
        assert_eq!(skills.len(), 2, "{skills:?}");
        let reviewer = skills
            .iter()
            .find(|skill| skill["name"] == "reviewer")
            .expect("reviewer skill");
        assert_eq!(reviewer["description"], "Reviews code carefully");
        assert_eq!(reviewer["providers"], json!(["claude", "codex"]));
        assert_eq!(reviewer["enabled"], true);
        let deploy = skills
            .iter()
            .find(|skill| skill["name"] == "deploy")
            .expect("deploy skill");
        assert_eq!(deploy["providers"], json!(["codex"]));
        assert_eq!(deploy["settingsEnabled"], false);
        assert_eq!(deploy["enabled"], false);
        assert!(deploy.get("description").is_none());
    }

    #[test]
    fn parses_claude_json_user_and_project_servers() {
        let text = r#"{
          "mcpServers": {
            "local-tool": { "command": "run-tool", "args": ["--fast"], "env": { "TOKEN": "secret", "REF": "${MY_TOKEN}" } },
            "remote-one": { "type": "http", "url": "https://api.example.com/mcp", "headers": { "Authorization": "Bearer ${API_KEY}" } },
            "old-stream": { "type": "sse", "url": "https://api.example.com/sse" }
          },
          "projects": { "/work/proj": { "mcpServers": { "proj-tool": { "command": "ptool", "enabled": false } } } }
        }"#;
        let found = parse_claude_json(text);
        assert_eq!(found.len(), 4, "{found:?}");
        let local = &found[0];
        let env = local.transport.as_ref().unwrap()["env"].as_array().unwrap();
        let by_name = |name: &str| {
            env.iter()
                .find(|entry| entry["name"] == name)
                .expect("env entry")
                .clone()
        };
        assert_eq!(by_name("TOKEN")["value"], "");
        assert_eq!(by_name("TOKEN")["sensitive"], true);
        assert_eq!(local.values_to_enter, vec!["TOKEN".to_string()]);
        assert_eq!(by_name("REF")["value"], "${MY_TOKEN}");
        let by_server = |name: &str| found.iter().find(|entry| entry.name == name).expect("server");
        assert_eq!(
            by_server("remote-one").transport.as_ref().unwrap()["headers"][0]["value"],
            "Bearer ${API_KEY}"
        );
        assert!(by_server("old-stream").unsupported_sse);
        assert_eq!(by_server("proj-tool").project.as_deref(), Some("/work/proj"));
        assert!(by_server("proj-tool").disabled);
    }

    #[test]
    fn parses_codex_toml_tables_and_env_passthrough() {
        let text = r#"
[mcp_servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
env_vars = ["GITHUB_TOKEN"]

[mcp_servers.remote]
url = "https://api.example.com/mcp"
bearer_token_env_var = "API_KEY"
enabled = false
"#;
        let found = parse_codex_toml(text);
        assert_eq!(found.len(), 2, "{found:?}");
        let fs = &found[0];
        assert_eq!(fs.transport.as_ref().unwrap()["command"], "npx");
        assert_eq!(fs.transport.as_ref().unwrap()["env"][0]["value"], "${GITHUB_TOKEN:-}");
        assert!(found[1].disabled);
        assert_eq!(found[1].transport.as_ref().unwrap()["headers"][0]["value"], "Bearer ${API_KEY}");
    }
}
