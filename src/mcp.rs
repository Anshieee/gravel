use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

use crate::{
    provider,
    server::{ApiError, App, Delegate},
};

const PROTOCOL: &str = "2025-11-25";
const VERSIONS: &[&str] = &[PROTOCOL, "2025-06-18", "2025-03-26"];

pub(crate) async fn endpoint(
    State(app): State<App>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    if headers.get("mcp-protocol-version").is_some_and(|header| {
        !header
            .to_str()
            .is_ok_and(|version| VERSIONS.contains(&version))
    }) {
        return (
            StatusCode::BAD_REQUEST,
            Json(error(Value::Null, -32600, "Unsupported protocol version")),
        )
            .into_response();
    }
    let method = request.get("method").and_then(Value::as_str);
    if request["jsonrpc"] != "2.0" || method.is_none() {
        return Json(error(Value::Null, -32600, "Invalid JSON-RPC request")).into_response();
    }
    let method = method.unwrap();
    let Some(id) = request
        .get("id")
        .filter(|id| id.is_string() || id.is_i64() || id.is_u64())
    else {
        return if request.get("id").is_none() && method.starts_with("notifications/") {
            StatusCode::ACCEPTED.into_response()
        } else {
            Json(error(Value::Null, -32600, "A request ID is required")).into_response()
        };
    };
    let params = &request["params"];
    let outcome = match method {
        "initialize" => {
            if let Some(requested) = params["protocolVersion"].as_str() {
                let version = if VERSIONS.contains(&requested) {
                    requested
                } else {
                    PROTOCOL
                };
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "workbench", "version": env!("CARGO_PKG_VERSION")}
                }))
            } else {
                Err((-32602, "A protocol version is required"))
            }
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools(app.mcp_delegation)})),
        "tools/call" => call_tool(&app, params).await,
        _ => Err((-32601, "Method not found")),
    };
    let response = match outcome {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err((code, message)) => error(id.clone(), code, message),
    };
    Json(response).into_response()
}

fn tools(delegation: bool) -> Vec<Value> {
    let mut tools = vec![
        tool(
            "list_providers",
            "List the coding-agent providers on the host.",
            json!({}),
            &[],
            true,
        ),
        tool(
            "list_projects",
            "List the registered project folders.",
            json!({}),
            &[],
            true,
        ),
        tool(
            "list_threads",
            "List active or archived threads.",
            json!({"archived": {"type": "boolean"}}),
            &[],
            true,
        ),
        tool(
            "read_thread",
            "Read the latest messages, runs and delegation links for a thread.",
            json!({"thread_id": {"type": "integer"}, "limit": {"type": "integer", "minimum": 1, "maximum": 100}}),
            &["thread_id"],
            true,
        ),
    ];
    if delegation {
        tools.push(tool(
            "delegate_task",
            "Start a coding task in a child thread. Use a branch for an isolated worktree.",
            json!({
                "thread_id": {"type": "integer"},
                "title": {"type": "string"},
                "prompt": {"type": "string"},
                "provider": {"type": "string"},
                "model": {"type": "string"},
                "branch": {"type": "string"},
                "writable": {"type": "boolean"}
            }),
            &["thread_id", "title", "prompt"],
            false,
        ));
    }
    tools
}

fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
) -> Value {
    json!({
        "name": name,
        "description": description,
        "annotations": {"readOnlyHint": read_only},
        "inputSchema": {"type": "object", "properties": properties, "required": required, "additionalProperties": false}
    })
}

async fn call_tool(app: &App, params: &Value) -> Result<Value, (i32, &'static str)> {
    let name = params["name"]
        .as_str()
        .ok_or((-32602, "Tool name is required"))?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    if !args.is_object() {
        return Err((-32602, "Tool arguments must be an object"));
    }

    let result: Result<Value, ApiError> = match name {
        "list_providers" => Ok(json!(provider::providers())),
        "list_projects" => app
            .store
            .projects()
            .map(|value| json!(value))
            .map_err(Into::into),
        "list_threads" => {
            let archived = args
                .get("archived")
                .map(|value| value.as_bool().ok_or((-32602, "archived must be boolean")))
                .transpose()?
                .unwrap_or(false);
            app.store
                .threads(archived)
                .map(|value| json!(value))
                .map_err(Into::into)
        }
        "read_thread" => {
            let id = thread_id(args)?;
            let limit = args
                .get("limit")
                .map(|value| {
                    value
                        .as_u64()
                        .filter(|limit| (1..=100).contains(limit))
                        .ok_or((-32602, "limit must be between 1 and 100"))
                })
                .transpose()?
                .unwrap_or(30) as usize;
            app.snapshot(id).map(|mut value| {
                let offset = value.messages.len().saturating_sub(limit);
                value.messages.drain(..offset);
                let offset = value.runs.len().saturating_sub(limit);
                value.runs.drain(..offset);
                json!(value)
            })
        }
        "delegate_task" if app.mcp_delegation => {
            let id = thread_id(args)?;
            let form: Delegate = serde_json::from_value(args.clone())
                .map_err(|_| (-32602, "Invalid delegation arguments"))?;
            app.delegate(id, form).await.map(|value| json!(value))
        }
        _ => return Err((-32602, "Unknown tool")),
    };
    Ok(match result {
        Ok(value) => {
            json!({"content": [{"type": "text", "text": value.to_string()}], "isError": false})
        }
        Err(error) => {
            json!({"content": [{"type": "text", "text": error.message()}], "isError": true})
        }
    })
}

fn thread_id(value: &Value) -> Result<i64, (i32, &'static str)> {
    value["thread_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or((-32602, "A positive thread ID is required"))
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
