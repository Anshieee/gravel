//! Upstream `/ws` RPC transport.
//!
//! Wire protocol (Effect v4 `RpcServer` + `RpcSerialization.layerJson`,
//! what upstream `apps/server/src/ws.ts` serves): one JSON object per
//! websocket text frame (a JSON array is a batch). Client requests are
//! `{"_tag":"Request","id":<string|number>,"tag":"<method>","payload":...,
//! "headers":[[k,v]],"isNotification":true?,"discard":true?}`; server
//! replies are `{"_tag":"Exit","requestId":id,"exit":{"_tag":"Success",
//! "value":...}}` or a `Failure` whose cause is `[{_tag:"Die",defect}]`
//! (upstream typed errors are not reproduced — defects carry the message),
//! and stream chunks are `{"_tag":"Chunk","requestId":id,"values":[...]}`.
//! `Ping` is answered with `Pong`; `Interrupt` aborts a stream; `Ack`
//! frames are accepted and ignored (we do not gate chunks on acks).
//!
//! Implemented methods: `server.probe`,
//! `orchestration.getThreadProjection`, `orchestration.subscribeThread`
//! (snapshot chunk, then a fresh snapshot per store update instead of
//! upstream domain events), `orchestration.subscribeShell` (same
//! full-snapshot resend simplification), and
//! `orchestration.launchThread`. Everything else is an
//! `Unknown request tag` defect, matching upstream behaviour for
//! unregistered tags.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use axum::{
    Extension, Json,
    extract::{
        FromRequestParts, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::{
    auth::Principal,
    server::{
        App, NewThread, Settings, iso_utc, project_path, projection, shell_snapshot_value,
        snapshot_sequence, thread_title, turn_item, view_snapshot,
    },
};

const READ_METHODS: &[&str] = &[
    "server.probe",
    "server.refreshProviders",
    "server.searchAcpRegistry",
    "tools.list",
    "projects.listEntries",
    "projects.readFile",
    "projects.searchContents",
    "vcs.refreshStatus",
    "vcs.listRefs",
    "terminal.observe",
    "subscribeVcsStatus",
    "subscribeTerminalMetadata",
    "scheduledTasks.subscribe",
    "scheduledTasks.listWebhookDeliveries",
    "scheduledTasks.getWebhookDelivery",
    "review.getDiffPreview",
    "review.getDiffFileContents",
    "filesystem.browse",
    "filesystem.getMetadata",
    "workspace.listFolders",
    "workspace.scanFolders",
    "workspace.taskFolder",
    "server.getProviderRuntimeModeLimits",
    "server.getHostResources",
    "server.getProcessDiagnostics",
    "server.getResourceTelemetryHistory",
    "server.listTextGeneratorModels",
    "server.getNpmRelease",
    "server.prepareTriage",
    "preview.list",
    "subscribeDiscoveredLocalServers",
    "mcpGateway.servers",
    "server.getSettings",
    "server.getConfig",
    "server.getDatabaseStorage",
    "server.getStorageCleanupReport",
    "subscribeServerLifecycle",
    "subscribeServerConfig",
    "server.checkSecretSource",
    "server.reportClientActivity",
    "server.discoverSourceControl",
    "server.getUsageSummary",
    "server.refreshUsageRates",
    "tools.agentMcpServers",
    "sourceControl.lookupRepository",
    "agentSessions.scan",
    "review.getBranchCommits",
    "projects.searchEntries",
    "projects.listIgnoredFiles",
    "pullRequests.list",
    "subscribeVcsBranch",
    "mcpGateway.serverIcons",
    "pullRequests.filterOptions",
    "pullRequests.detail",
    "pullRequests.checks",
    "pullRequests.summary",
    "pullRequests.diffFileContents",
    "pullRequests.listStats",
    "pullRequests.preview",
    "pullRequests.routing",
    "pullRequests.routingIdentity",
    "pullRequests.stack",
    "pullRequests.changeBreakdown",
    "pullRequests.filesViewed",
    "pullRequests.reviewerCandidates",
    "pullRequests.labelCandidates",
    "pullRequests.linkedThreads",
    "pullRequests.reportState",
    "pullRequests.invalidate",
    "pullRequests.activity",
    "pullRequests.threadComments",
    "pullRequests.reviewGuide",
    "pullRequests.subscribeRefreshes",
    "pullRequests.subscribeLinkedThreadRefreshes",
    "git.resolvePullRequest",
    "orchestration.getWorkflowScript",
    "workspace.layoutCommands",
    "assets.createUrl",
    "subscribePreviewEvents",
    "subscribeHtmlPreviewTheme",
    "subscribeDeviceState",
    "subscribeResourceTelemetry",
    "provider.install.subscribe",
    "provider.auth.subscribe",
    "provider.chatgpt.reconnect-profile",
    "peerLinks.names",
    "device.list",
    "issues.list",
    "issues.detail",
    "issues.comments",
    "issues.candidates",
    "issues.templates",
    "issues.linkedThreads",
    "issueTrackers.list",
    "orchestration.getTurnDiff",
    "orchestration.getFullThreadDiff",
    "orchestration.getNativeChildWork",
    "orchestration.subscribeCommandOutput",
    "workflows.counts",
    "workflows.subscribe",
    "workflows.get",
    "workflows.about",
    "workflows.getDefinition",
    "orchestration.getThreadProjection",
    "orchestration.getThreadTitles",
    "orchestration.getThreadLinkMetadata",
    "orchestration.getThreadFamily",
    "orchestration.getWorktreeThreadIds",
    "orchestration.getArchivedShellSnapshot",
    "orchestration.getOlderSettledThreads",
    "orchestration.searchThreads",
    "orchestration.searchThread",
    "orchestration.getTurnItem",
    "orchestration.subscribeThread",
    "orchestration.subscribeShell",
];

const STREAM_METHODS: &[&str] = &[
    "orchestration.subscribeThread",
    "orchestration.subscribeShell",
    "terminal.attach",
    "terminal.observe",
    "subscribeVcsStatus",
    "subscribeTerminalMetadata",
    "scheduledTasks.subscribe",
    "subscribeVcsBranch",
    "orchestration.subscribeCommandOutput",
    "workflows.subscribe",
    "workflows.counts",
    "subscribeServerConfig",
    "server.getDatabaseStorage",
    "server.getStorageCleanupReport",
    "subscribeServerLifecycle",
    "subscribeAuthAccess",
    "subscribeDiscoveredLocalServers",
    "pullRequests.subscribeRefreshes",
    "pullRequests.subscribeLinkedThreadRefreshes",
    "subscribeWorktreeSetup",
    "git.runStackedAction",
    "orchestration.searchThreadStream",
    "orchestration.subscribePromptSuggestion",
    "subscribePreviewEvents",
    "subscribeHtmlPreviewTheme",
    "subscribeDeviceState",
    "subscribeResourceTelemetry",
    "provider.install.subscribe",
    "provider.auth.subscribe",
    "provider.chatgpt.handoff.subscribe",
    "subscribeProjectClones",
    "peerLinks.subscribeThread",
    "cloud.installRelayClient",
    "server.updateServerWithProgress",
];

pub(crate) async fn upgrade(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Response {
    // Protocol check runs before upgrade extraction so an incompatible
    // client gets upstream's 426 JSON even on a plain GET (the
    // `WebSocketUpgrade` extractor would otherwise reject with 400 first).
    let protocol_ok = req
        .uri()
        .query()
        .map(|query| query.split('&').any(|pair| pair == "orchestrationProtocol=2"))
        .unwrap_or(false);
    if !protocol_ok {
        return (
            StatusCode::UPGRADE_REQUIRED,
            Json(json!({
                "code": "orchestration_protocol_incompatible",
                "message": "Update this client to one that supports orchestration protocol 2.",
                "orchestrationProtocolVersion": 2,
            })),
        )
            .into_response();
    }
    let (mut parts, _body) = req.into_parts();
    match WebSocketUpgrade::from_request_parts(&mut parts, &app).await {
        Ok(ws) => ws
            .on_upgrade(move |socket| handle_socket(socket, app, principal))
            .into_response(),
        Err(rejection) => rejection.into_response(),
    }
}

fn exit_success(id: &Value, value: Value) -> String {
    json!({"_tag": "Exit", "requestId": id, "exit": {"_tag": "Success", "value": value}})
        .to_string()
}

fn exit_die(id: &Value, defect: &str) -> String {
    json!({"_tag": "Exit", "requestId": id, "exit": {"_tag": "Failure", "cause": [{"_tag": "Die", "defect": defect}]}})
        .to_string()
}

fn chunk_frame(id: &Value, values: Vec<Value>) -> String {
    json!({"_tag": "Chunk", "requestId": id, "values": values}).to_string()
}

fn parse_id(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::String(text)) => text.trim().parse().ok(),
        Some(Value::Number(number)) => number.as_i64(),
        _ => None,
    }
}

async fn handle_socket(socket: WebSocket, app: App, principal: Principal) {
    // One viewer identity per connection (upstream terminal viewer id).
    let conn_id = format!(
        "conn-{}",
        crate::server::random_hex::<8>().unwrap_or_else(|_| "unknown".to_string())
    );
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        while let Some(text) = rx.recv().await {
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let mut streams: HashMap<String, tokio::task::AbortHandle> = HashMap::new();
    'outer: while let Some(message) = stream.next().await {
        let Ok(Message::Text(text)) = message else {
            match message {
                Ok(Message::Close(_)) | Err(_) => break,
                _ => continue,
            }
        };
        let decoded: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => {
                let _ = tx
                    .send(json!({"_tag": "Defect", "defect": "Could not decode RPC frame"}).to_string())
                    .await;
                continue;
            }
        };
        let frames: Vec<Value> = match decoded {
            Value::Array(items) => items,
            other => vec![other],
        };
        for frame in frames {
            match frame.get("_tag").and_then(Value::as_str) {
                Some("Ping") => {
                    let _ = tx.send(json!({"_tag": "Pong"}).to_string()).await;
                }
                Some("Eof") => break 'outer,
                Some("Ack") => {}
                Some("Interrupt") => {
                    if let Some(id) = frame.get("requestId") {
                        streams.remove(&id.to_string()).map(|h| h.abort());
                    }
                }
                Some("Request") => {
                    dispatch(&app, principal, &tx, &mut streams, &conn_id, frame).await;
                }
                Some(other) => {
                    let _ = tx
                        .send(
                            json!({"_tag": "Defect", "defect": format!("Unknown request tag: {other}")})
                                .to_string(),
                        )
                        .await;
                }
                None => {
                    let _ = tx
                        .send(json!({"_tag": "Defect", "defect": "Unknown request tag: "}).to_string())
                        .await;
                }
            }
        }
    }
    for handle in streams.values() {
        handle.abort();
    }
    drop(tx);
    writer.abort();
}

async fn dispatch(
    app: &App,
    principal: Principal,
    tx: &mpsc::Sender<String>,
    streams: &mut HashMap<String, tokio::task::AbortHandle>,
    conn_id: &str,
    frame: Value,
) {
    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    let tag = frame.get("tag").and_then(Value::as_str).unwrap_or("").to_string();
    let payload = frame.get("payload").cloned().unwrap_or(Value::Null);
    let is_notification = frame.get("isNotification") == Some(&Value::Bool(true));
    let discard = frame.get("discard") == Some(&Value::Bool(true));

    let administrator_only = matches!(
        tag.as_str(),
        "server.getTraceDiagnostics"
            | "server.getProcessResourceHistory"
    );
    if (administrator_only && !principal.administers())
        || (!principal.operates() && !READ_METHODS.contains(&tag.as_str()))
    {
        if !is_notification {
            let _ = tx.send(exit_die(&id, "insufficient scopes")).await;
        }
        return;
    }

    let silent = is_notification;
    match tag.as_str() {
        _ if STREAM_METHODS.contains(&tag.as_str()) => {
            if discard {
                if !silent {
                    let _ = tx.send(exit_success(&id, Value::Null)).await;
                }
                return;
            }
            let app = app.clone();
            let tx = tx.clone();
            let stream_id = id.clone();
            let stream_tag = tag.clone();
            let stream_conn_id = conn_id.to_string();
            let handle = tokio::spawn(async move {
                if silent {
                    return;
                }
                let trace_start_ns = trace_unix_nano();
                let trace_started = std::time::Instant::now();
                let stream_result =
                    stream_loop(&app, principal, &stream_tag, &payload, &stream_id, &tx, &stream_conn_id).await;
                emit_trace_span(
                    &app,
                    &stream_tag,
                    trace_start_ns,
                    trace_started.elapsed().as_secs_f64() * 1000.0,
                    match &stream_result {
                        Ok(()) => TraceOutcome::Interrupted,
                        Err(defect) => TraceOutcome::Failure(defect.clone()),
                    },
                );
                if let Err(defect) = stream_result {
                    let _ = tx.send(exit_die(&stream_id, &defect)).await;
                }
            });
            streams.insert(id.to_string(), handle.abort_handle());
        }
        "server.probe"
        | "server.refreshProviders"
        | "server.searchAcpRegistry"
        | "tools.list"
        | "projects.listEntries"
        | "projects.readFile"
        | "projects.writeFile"
        | "projects.searchContents"
        | "vcs.refreshStatus"
        | "vcs.listRefs"
        | "vcs.pull"
        | "vcs.createWorktree"
        | "vcs.removeWorktree"
        | "vcs.createRef"
        | "vcs.switchRef"
        | "vcs.init"
        | "review.getBranchCommits"
        | "server.discoverSourceControl"
        | "workspace.listFolders"
        | "workspace.scanFolders"
        | "workspace.taskFolder"
        | "workspace.addTaskFolderRepository"
        | "server.getProviderRuntimeModeLimits"
        | "server.getTraceDiagnostics"
        | "server.getProcessDiagnostics"
        | "server.signalProcess"
        | "server.getHostResources"
        | "server.getProcessResourceHistory"
        | "server.getResourceTelemetryHistory"
        | "server.listTextGeneratorModels"
        | "server.getNpmRelease"
        | "server.prepareTriage"
        | "preview.list"
        | "preview.open"
        | "preview.clearProfile"
        | "preview.reportProfiles"
        | "subscribeAuthAccess"
        | "mcpGateway.servers"
        | "server.checkOtlpEndpoint"
        | "server.upsertKeybinding"
        | "server.removeKeybinding"
        | "server.getSettings"
        | "server.getConfig"
        | "server.getDatabaseStorage"
        | "server.runStorageCleanup"
        | "server.getStorageCleanupReport"
        | "server.reclaimDatabaseSpace"
        | "subscribeServerLifecycle"
        | "threads.moveWorkspace"
        | "git.preparePullRequestThread"
        | "subscribeServerConfig"
        | "server.updateSettings"
        | "server.checkSecretSource"
        | "server.reportClientActivity"
        | "sourceControl.cloneRepository"
        | "sourceControl.publishRepository"
        | "shell.openInEditor"
        | "agentSessions.scan"
        | "agentSessions.import"
        | "server.getUsageSummary"
        | "server.refreshUsageRates"
        | "tools.agentMcpServers"
        | "sourceControl.lookupRepository"
        | "projects.searchEntries"
        | "projects.listIgnoredFiles"
        | "projects.ensureScratch"
        | "projects.createFromThread"
        | "orchestration.getNativeChildWork"
        | "orchestration.subscribeCommandOutput"
        | "workflows.counts"
        | "workflows.subscribe"
        | "workflows.get"
        | "workflows.about"
        | "workflows.answer"
        | "workflows.resume"
        | "workflows.cancel"
        | "workflows.getDefinition"
        | "workflows.saveDefinition"
        | "workflows.deleteDefinition"
        | "projects.mutate"
        | "projects.createNew"
        | "terminal.open"
        | "terminal.write"
        | "terminal.resize"
        | "terminal.clear"
        | "terminal.close"
        | "subscribeVcsStatus"
        | "subscribeTerminalMetadata"
        | "scheduledTasks.subscribe"
        | "scheduledTasks.upsert"
        | "scheduledTasks.setEnabled"
        | "scheduledTasks.delete"
        | "scheduledTasks.runNow"
        | "scheduledTasks.rotateWebhookToken"
        | "scheduledTasks.listWebhookDeliveries"
        | "scheduledTasks.getWebhookDelivery"
        | "review.getDiffPreview"
        | "review.getDiffFileContents"
        | "filesystem.browse"
        | "filesystem.getMetadata"
        | "pullRequests.list"
        | "pullRequests.runAction"
        | "pullRequests.comment"
        | "pullRequests.update"
        | "pullRequests.setLabels"
        | "pullRequests.requestReviewers"
        | "subscribeVcsBranch"
        | "mcpGateway.serverIcons"
        | "pullRequests.filterOptions"
        | "pullRequests.detail"
        | "pullRequests.checks"
        | "pullRequests.summary"
        | "pullRequests.diffFileContents"
        | "pullRequests.listStats"
        | "pullRequests.preview"
        | "pullRequests.routing"
        | "pullRequests.routingIdentity"
        | "pullRequests.stack"
        | "pullRequests.changeBreakdown"
        | "pullRequests.filesViewed"
        | "pullRequests.setFilesViewed"
        | "pullRequests.reviewerCandidates"
        | "pullRequests.labelCandidates"
        | "pullRequests.invalidate"
        | "pullRequests.reportState"
        | "pullRequests.linkedThreads"
        | "pullRequests.activity"
        | "pullRequests.threadComments"
        | "pullRequests.updateComment"
        | "pullRequests.submitReview"
        | "pullRequests.replyToThread"
        | "pullRequests.setThreadResolution"
        | "pullRequests.setReaction"
        | "pullRequests.reviewGuide"
        | "pullRequests.generateReviewGuide"
        | "git.resolvePullRequest"
        | "orchestration.getWorkflowScript"
        | "orchestration.stopWorkflow"
        | "workspace.layoutCommands"
        | "workspace.approveLayoutCommands"
        | "preview.resize"
        | "preview.adjust"
        | "preview.close"
        | "preview.reportStatus"
        | "preview.stopLocalServer"
        | "worktreeSetup.cancel"
        | "server.retryResourceTelemetry"
        | "assets.createUrl"
        | "assets.persistChatAttachments"
        | "attachments.createUploadUrl"
        | "attachments.delete"
        | "guestShare.create"
        | "provider.install.start"
        | "provider.install.cancel"
        | "provider.install.remove"
        | "provider.auth.start"
        | "provider.auth.respond"
        | "provider.auth.complete"
        | "provider.auth.cancel"
        | "provider.auth.removeMethod"
        | "provider.auth.logout"
        | "provider.consumeResetCredit"
        | "provider.uploadFeedback"
        | "provider.mcpSignIn.start"
        | "provider.mcpSignIn.complete"
        | "mcpGateway.signIn.start"
        | "mcpGateway.signIn.complete"
        | "mcpGateway.signOut"
        | "device.list"
        | "device.configure"
        | "device.open"
        | "device.close"
        | "device.shutdown"
        | "device.detail"
        | "device.action"
        | "device.testHost"
        | "device.easAccount"
        | "device.simlockIdentity"
        | "server.updateProvider"
        | "server.updateServer"
        | "server.updateServerWithProgress"
        | "server.commitDesktopUpdate"
        | "server.acceptAcpRegistryUrlAuth"
        | "server.listAcpRegistrySessions"
        | "server.importAcpRegistrySession"
        | "server.deleteAcpRegistrySession"
        | "server.listAcpRegistryProviders"
        | "server.setAcpRegistryProvider"
        | "server.disableAcpRegistryProvider"
        | "server.logoutAcpRegistry"
        | "provider.chatgpt.reconnect-profile"
        | "provider.chatgpt.import-profile"
        | "server.prepareAcpRegistryAgent"
        | "server.uninstallAcpRegistryManagedBinary"
        | "secrets.answerRequest"
        | "agentFeedback.answerRequest"
        | "peerLinks.list"
        | "peerLinks.names"
        | "peerLinks.link"
        | "peerLinks.unlink"
        | "peerLinks.answerRequest"
        | "peerLinks.threadHistoryPage"
        | "peerLinks.threadItem"
        | "peerLinks.pairClient"
        | "peerLinks.pairLink"
        | "threadHandoff.options"
        | "threadHandoff.start"
        | "threadHandoff.cancel"
        | "threadHandoff.adopt"
        | "cloud.getRelayClientStatus"
        | "mcpApps.callTool"
        | "mcpApps.toolInfo"
        | "mcpApps.readResource"
        | "mcpApps.updateModelContext"
        | "sourceControl.appAccess"
        | "sourceControl.starred"
        | "sourceControl.star"
        | "projectClone.start"
        | "projectClone.cancel"
        | "projectClone.retry"
        | "issues.list"
        | "issues.detail"
        | "issues.comments"
        | "issues.create"
        | "issues.comment"
        | "issues.update"
        | "issues.setState"
        | "issues.react"
        | "issues.candidates"
        | "issues.templates"
        | "issues.linkedThreads"
        | "issueTrackers.list"
        | "issueTrackers.connect"
        | "issueTrackers.bindProject"
        | "orchestration.getTurnDiff"
        | "orchestration.getFullThreadDiff"
        | "orchestration.getThreadTitles"
        | "orchestration.getThreadLinkMetadata"
        | "orchestration.getThreadFamily"
        | "orchestration.getWorktreeThreadIds"
        | "orchestration.getArchivedShellSnapshot"
        | "orchestration.getOlderSettledThreads"
        | "orchestration.searchThreads"
        | "orchestration.searchThread"
        | "orchestration.getTurnItem"
        | "orchestration.forceStopThread"
        | "orchestration.getThreadProjection"
        | "orchestration.launchThread"
        | "orchestration.dispatchCommand" => {
            let app = app.clone();
            let tx = tx.clone();
            let req_id = id.clone();
            let known = tag.clone();
            let unary_conn_id = conn_id.to_string();
            let join = tokio::spawn(async move {
                let trace_start_ns = trace_unix_nano();
                let trace_started = std::time::Instant::now();
                let result = handle_unary(&app, principal, &known, &payload, &unary_conn_id).await;
                emit_trace_span(
                    &app,
                    &known,
                    trace_start_ns,
                    trace_started.elapsed().as_secs_f64() * 1000.0,
                    match &result {
                        Ok(_) => TraceOutcome::Success,
                        Err(defect) => TraceOutcome::Failure(defect.clone()),
                    },
                );
                if silent {
                    return;
                }
                let text = match result {
                    Ok(value) => exit_success(&req_id, value),
                    Err(defect) => exit_die(&req_id, &defect),
                };
                if discard {
                    let _ = tx.send(exit_success(&req_id, Value::Null)).await;
                } else {
                    let _ = tx.send(text).await;
                }
            });
            streams.insert(id.to_string(), join.abort_handle());
        }
        _ => {
            if !is_notification {
                let _ = tx
                    .send(exit_die(&id, &format!("Unknown request tag: {tag}")))
                    .await;
            }
        }
    }
}

async fn handle_unary(
    app: &App,
    principal: Principal,
    tag: &str,
    payload: &Value,
    conn_id: &str,
) -> Result<Value, String> {
    match tag {
        "server.probe" => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            Ok(json!({ "serverTime": iso_utc(now) }))
        }
        "orchestration.getThreadProjection" => {
            let thread_id = parse_id(payload.get("threadId"))
                .ok_or_else(|| "threadId required".to_string())?;
            let snapshot = view_snapshot(app, thread_id, principal)
                .map_err(|error| error.message().to_string())?;
            let path = project_path(app, &snapshot);
            let range = 0..snapshot.messages.len();
            Ok(projection(&snapshot, path.as_deref(), range))
        }
        "orchestration.launchThread" => launch_thread(app, principal, payload).await,
        "orchestration.dispatchCommand" => dispatch_command(app, principal, payload).await,
        "server.refreshProviders" => Ok(refresh_providers_value()),
        "server.searchAcpRegistry" => {
            let search = serde_json::from_value(payload.clone()).map_err(|error| error.to_string())?;
            to_json_value(&app.acp_catalog.search(&search).await?)
        }
        "tools.list" => tools_list(app),
        "projects.listEntries" => projects_list_entries(payload).await,
        "projects.readFile" => projects_read_file(payload).await,
        "projects.writeFile" => projects_write_file(payload).await,
        "projects.searchContents" => projects_search_contents(payload).await,
        "vcs.refreshStatus" => vcs_refresh_status(payload).await,
        "vcs.listRefs" => vcs_list_refs(payload).await,
        "vcs.pull" => vcs_pull(payload).await,
        "vcs.createRef" => vcs_create_ref(payload).await,
        "vcs.switchRef" => vcs_switch_ref(payload).await,
        "vcs.init" => vcs_init(payload).await,
        "vcs.createWorktree" => vcs_create_worktree(app, payload).await,
        "vcs.removeWorktree" => vcs_remove_worktree(payload).await,
        "review.getBranchCommits" => review_branch_commits(payload).await,
        "workspace.listFolders" => workspace_list_folders(app, payload).await,
        "workspace.scanFolders" => workspace_scan_folders(payload).await,
        "workspace.taskFolder" => workspace_task_folder(app, payload),
        "workspace.addTaskFolderRepository" => {
            workspace_add_task_folder_repository(app, payload).await
        }
        "server.getProviderRuntimeModeLimits" => provider_runtime_mode_limits(payload),
        "server.getTraceDiagnostics" => Ok(trace_diagnostics_value(app)),
        "server.getProcessDiagnostics" => serde_json::to_value(crate::diagnostics::sample().await.processes)
            .map_err(|error| error.to_string()),
        "server.signalProcess" => {
            let input: crate::diagnostics::SignalInput = serde_json::from_value(payload.clone())
                .map_err(|error| format!("Invalid process signal: {error}"))?;
            if input.pid == 0 {
                return Err("pid must be positive".into());
            }
            let (pid, signal) = (input.pid, input.signal);
            let result = crate::diagnostics::signal(input).await;
            let signaled = result.is_ok();
            let message = match result {
                Ok(()) => json!({"_tag": "None"}),
                Err(message) => json!({"_tag": "Some", "value": message}),
            };
            Ok(json!({"pid": pid, "signal": signal, "signaled": signaled, "message": message}))
        }
        "server.getHostResources" => serde_json::to_value(crate::diagnostics::sample().await.host)
            .map_err(|error| error.to_string()),
        "server.getProcessResourceHistory" => Ok(process_resource_history_value(app, payload).await),
        "server.getResourceTelemetryHistory" => Ok(resource_telemetry_history_value(app, payload).await),
        "server.listTextGeneratorModels" => list_text_generator_models(payload),
        "server.getNpmRelease" => get_npm_release(payload).await,
        "server.prepareTriage" => prepare_triage(app, payload),
        "preview.clearProfile" => {
            app.previews
                .clear_profile(payload)
                .await
                .map_err(|error| format!("{error:#}"))?;
            Ok(Value::Null)
        }
        "preview.reportProfiles" => {
            app.previews
                .report_profiles(payload)
                .map_err(|error| format!("{error:#}"))?;
            Ok(Value::Null)
        }
        "preview.list" | "preview.open" | "preview.resize" | "preview.adjust"
        | "preview.close" | "preview.reportStatus" => preview_rpc(app, tag, payload).await,
        "preview.stopLocalServer" => preview_stop_local_server(app, payload).await,
        "worktreeSetup.cancel" => worktree_setup_cancel(payload),
        "server.retryResourceTelemetry" => Err(
            "Resource telemetry is sampled on demand on this server; \
             there is no collector to retry"
                .to_string(),
        ),
        "git.resolvePullRequest" => git_resolve_pull_request(payload).await,
        "orchestration.getWorkflowScript" => get_workflow_script(payload),
        "orchestration.stopWorkflow" => stop_workflow(payload),
        "workspace.layoutCommands" => workspace_layout_commands(app, payload),
        "workspace.approveLayoutCommands" => workspace_approve_layout_commands(app, payload),
        "assets.createUrl" => assets_create_url(app, payload).await,
        "assets.persistChatAttachments" => assets_persist_chat_attachments(app, payload),
        "attachments.createUploadUrl" => attachments_create_upload_url(app, payload),
        "attachments.delete" => attachments_delete(app, payload),
        "guestShare.create" => guest_share_create(app, payload),
        "provider.install.start" => provider_install_start(app, payload),
        "provider.install.cancel" => provider_install_state(app, payload),
        "provider.install.remove" => provider_install_remove(app, payload),
        "provider.auth.start" => crate::provider_auth::start(app, payload).await,
        "provider.auth.respond" => crate::provider_auth::respond(app, payload).await,
        "provider.auth.cancel" => crate::provider_auth::cancel(app, payload).await,
        // The provider CLI listens for its own callback on this host, so there
        // is no callback for a client to hand back.
        "provider.auth.complete" => Err(
            "This server cannot take a sign-in callback: the provider CLI listens for its own \
             callback on this host"
                .to_string(),
        ),
        "provider.auth.removeMethod" => provider_auth_remove_method(app, payload),
        "provider.auth.logout" => provider_auth_logout(app, payload),
        "provider.consumeResetCredit" => provider_consume_reset_credit(payload),
        "provider.uploadFeedback" => provider_upload_feedback(app, payload),
        "provider.mcpSignIn.start" => provider_mcp_sign_in_start(payload),
        "provider.mcpSignIn.complete" => provider_mcp_sign_in_complete(payload),
        "mcpGateway.signIn.start" => mcp_gateway_sign_in_start(payload),
        "mcpGateway.signIn.complete" => mcp_gateway_sign_in_complete(payload),
        "mcpGateway.signOut" => mcp_gateway_sign_out(payload),
        "provider.chatgpt.reconnect-profile" => chatgpt_reconnect_profile(app, payload),
        "provider.chatgpt.import-profile" => chatgpt_import_profile(app, payload),
        "secrets.answerRequest" => secrets_answer_request(payload),
        "agentFeedback.answerRequest" => agent_feedback_answer_request(payload),
        "peerLinks.list" => peer_links_list(app),
        "peerLinks.names" => peer_links_names(app),
        "peerLinks.link" => peer_links_link(app, payload).await,
        "peerLinks.unlink" => peer_links_unlink(app, payload),
        "peerLinks.answerRequest" => peer_links_answer_request(payload),
        "peerLinks.threads" => peer_links_threads(app, payload).await,
        "peerLinks.threadHistoryPage" => peer_links_thread_read(app, payload).await,
        "peerLinks.threadItem" => peer_links_thread_read(app, payload).await,
        "peerLinks.pairClient" => peer_links_pair_client(&app.store, payload).await,
        "peerLinks.pairLink" => peer_links_pair_link(&app.store, payload).await,
        "threadHandoff.options" => thread_handoff_options(app, payload).await,
        "threadHandoff.start" => thread_handoff_start(app, payload).await,
        "threadHandoff.cancel" => thread_handoff_cancel(app, payload),
        "threadHandoff.adopt" => thread_handoff_adopt(app, payload),
        "cloud.getRelayClientStatus" => cloud_get_relay_client_status(app).await,
        "mcpApps.callTool" => mcp_app_unsupported(payload, "name"),
        "mcpApps.toolInfo" => mcp_app_unsupported(payload, "name"),
        "mcpApps.readResource" => mcp_app_unsupported(payload, "uri"),
        "mcpApps.updateModelContext" => mcp_app_unsupported(payload, "conversationThreadId"),
        "sourceControl.appAccess" => Ok(json!({ "status": "signed-out" })),
        "sourceControl.starred" => source_control_starred(app, payload, false).await,
        "sourceControl.star" => source_control_starred(app, payload, true).await,
        "projectClone.start" => project_clone_start(app, payload).await,
        "projectClone.cancel" => project_clone_cancel(app, payload).await,
        "projectClone.retry" => project_clone_retry(app, payload).await,
        "device.list" => device_list(app, payload).await,
        "device.configure" => device_configure(app, payload).await,
        "device.open" => device_open(app, principal, payload).await,
        "device.close" => device_close(app, principal, payload).await,
        "device.shutdown" => device_shutdown(app, principal, payload).await,
        "device.detail" => device_detail(app, payload).await,
        "device.action" => device_action(app, principal, payload).await,
        "device.testHost" => device_test_host(payload),
        "device.easAccount" => Err(
            "Expo device hosts require a paid Expo account and are not available on this server"
                .to_string(),
        ),
        "device.simlockIdentity" => Err(
            "Simlock gateway device hosts are not available on this server".to_string(),
        ),
        "server.updateProvider" => server_update_provider(payload),
        "server.updateServer" | "server.commitDesktopUpdate" => Err(
            "Server self-update is not available on this host (the binary is not installed via npm)"
                .to_string(),
        ),
        "server.acceptAcpRegistryUrlAuth" => Ok(json!({ "accepted": false })),
        "server.listAcpRegistrySessions" => Err(
            "ACP registry sessions require a configured provider instance".to_string(),
        ),
        "server.importAcpRegistrySession" => Err(
            "ACP registry session import requires a configured provider instance".to_string(),
        ),
        "server.deleteAcpRegistrySession" => Err(
            "ACP registry session deletion requires a configured provider instance".to_string(),
        ),
        "server.listAcpRegistryProviders" => Ok(json!({ "providers": [] })),
        "server.setAcpRegistryProvider" => Err(
            "Configuring ACP registry providers requires a provider instance".to_string(),
        ),
        "server.disableAcpRegistryProvider" => Err(
            "Configuring ACP registry providers requires a provider instance".to_string(),
        ),
        "server.logoutAcpRegistry" => Err(
            "ACP registry logout requires a configured provider instance".to_string(),
        ),
        "server.prepareAcpRegistryAgent" => prepare_acp_registry_agent(app, payload).await,
        "server.uninstallAcpRegistryManagedBinary" => {
            uninstall_acp_registry_agent(app, payload)
        }
        "mcpGateway.servers" => mcp_gateway_servers(app),
        "server.checkOtlpEndpoint" => check_otlp_endpoint(payload).await,
        "server.upsertKeybinding" => upsert_keybinding(app, payload).await,
        "server.removeKeybinding" => remove_keybinding(app, payload).await,
        "server.getSettings" => server_settings_value(app),
        "server.getConfig" => server_config_value(app),
        "server.runStorageCleanup" => run_storage_cleanup(app).await,
        "server.reclaimDatabaseSpace" => reclaim_database_space(app),
        "threads.moveWorkspace" => threads_move_workspace(app, payload).await,
        "git.preparePullRequestThread" => prepare_pull_request_thread(app, payload).await,
        "server.updateSettings" => server_update_settings(app, payload).await,
        "server.checkSecretSource" => Ok(check_secret_source(payload)),
        "server.reportClientActivity" => Ok(Value::Null),
        "sourceControl.cloneRepository" => clone_repository(payload).await,
        "sourceControl.publishRepository" => publish_repository(payload).await,
        "shell.openInEditor" => open_in_editor(payload).await,
        "agentSessions.scan" => Ok(agent_sessions_scan(app).await),
        "agentSessions.import" => agent_sessions_import(app, payload),
        "server.discoverSourceControl" => Ok(discover_source_control_async().await),
        "server.getUsageSummary" => usage_summary(app, payload),
        "server.refreshUsageRates" => Ok(usage_pricing_value()),
        "tools.agentMcpServers" => Ok(json!({ "servers": crate::agent_mcp::list_servers() })),
        "sourceControl.lookupRepository" => lookup_repository(payload).await,
        "projects.searchEntries" => projects_search_entries(payload).await,
        "projects.listIgnoredFiles" => projects_list_ignored_files(payload).await,
        "projects.mutate" => projects_mutate(app, payload).await,
        "projects.createNew" => projects_create_new(app, payload).await,
        "projects.ensureScratch" => projects_ensure_scratch(app).await,
        "projects.createFromThread" => projects_create_from_thread(app, payload).await,
        "orchestration.getNativeChildWork" => native_child_work(app, principal, payload).await,
        "terminal.open" => terminal_open(app, payload, conn_id).await,
        "terminal.write" => terminal_write(app, payload).await,
        "terminal.resize" => terminal_resize(app, payload, conn_id).await,
        "terminal.clear" => terminal_clear(app, payload).await,
        "terminal.close" => terminal_close(app, payload).await,
        "orchestration.getThreadTitles" => Ok(thread_titles(app, payload, false)),
        "orchestration.getThreadLinkMetadata" => Ok(thread_titles(app, payload, true)),
        "orchestration.getThreadFamily" => thread_family(app, principal, payload).await,
        "orchestration.getWorktreeThreadIds" => Ok(worktree_thread_ids(app, payload)?),
        "orchestration.getArchivedShellSnapshot" => {
            archived_shell_snapshot(app, principal).await
        }
        "orchestration.getOlderSettledThreads" => {
            older_settled_threads(app, principal, payload).await
        }
        "orchestration.searchThreads" => search_threads(app, payload),
        "orchestration.searchThread" => search_thread(app, principal, payload).await,
        "orchestration.getTurnItem" => get_turn_item(app, principal, payload).await,
        "orchestration.forceStopThread" => force_stop_thread(app, payload).await,
        "orchestration.getTurnDiff" => turn_diff(app, principal, payload, false).await,
        "orchestration.getFullThreadDiff" => turn_diff(app, principal, payload, true).await,
        "pullRequests.list" => pull_requests_list(app, payload).await,
        "pullRequests.runAction" => pull_requests_run_action(app, payload).await,
        "pullRequests.comment" => pull_requests_comment(app, payload).await,
        "pullRequests.update" => pull_requests_update(app, payload).await,
        "pullRequests.setLabels" => pull_requests_set_labels(app, payload).await,
        "pullRequests.requestReviewers" => pull_requests_request_reviewers(app, payload).await,
        "mcpGateway.serverIcons" => Ok(json!({ "icons": {} })),
        "pullRequests.filterOptions" => pull_requests_filter_options(app, payload).await,
        "pullRequests.detail" => pull_requests_detail(app, payload).await,
        "pullRequests.checks" => pull_requests_checks(app, payload).await,
        "pullRequests.summary" => pull_requests_summary(app, payload).await,
        "pullRequests.diffFileContents" => {
            pull_requests_diff_file_contents(app, payload).await
        }
        "pullRequests.listStats" => pull_requests_list_stats(app, payload).await,
        "pullRequests.preview" => pull_requests_preview(app, payload).await,
        "pullRequests.routing" => pull_requests_routing(app, payload).await,
        "pullRequests.routingIdentity" => pull_requests_routing_identity(app, payload).await,
        "pullRequests.stack" => pull_requests_stack(app, payload).await,
        "pullRequests.changeBreakdown" => pull_requests_change_breakdown(app, payload).await,
        "pullRequests.filesViewed" => pull_requests_files_viewed(app, payload).await,
        "pullRequests.setFilesViewed" => pull_requests_set_files_viewed(app, payload).await,
        "pullRequests.reviewerCandidates" => pull_requests_reviewer_candidates(app, payload).await,
        "pullRequests.labelCandidates" => pull_requests_label_candidates(app, payload).await,
        "pullRequests.invalidate" => pull_requests_invalidate(app, payload).await,
        "pullRequests.reportState" => pull_requests_report_state(app, payload).await,
        "pullRequests.linkedThreads" => pull_requests_linked_threads(app, payload).await,
        "pullRequests.activity" => pull_requests_activity(app, payload).await,
        "pullRequests.threadComments" => pull_requests_thread_comments(app, payload).await,
        "pullRequests.updateComment" => pull_requests_update_comment(app, payload).await,
        "pullRequests.submitReview" => pull_requests_submit_review(app, payload).await,
        "pullRequests.replyToThread" => pull_requests_reply_to_thread(app, payload).await,
        "pullRequests.setThreadResolution" => {
            pull_requests_set_thread_resolution(app, payload).await
        }
        "pullRequests.setReaction" => pull_requests_set_reaction(app, payload).await,
        "pullRequests.reviewGuide" => pull_requests_review_guide(app, payload).await,
        "pullRequests.generateReviewGuide" => {
            pull_requests_generate_review_guide(app, payload).await
        }
        "issues.list" => issues_list(app, payload).await,
        "issues.detail" => issues_detail(app, payload).await,
        "issues.comments" => issues_comments(app, payload).await,
        "issues.create" => issues_create(app, payload).await,
        "issues.comment" => issues_comment(app, payload).await,
        "issues.update" => issues_update(app, payload).await,
        "issues.setState" => issues_set_state(app, payload).await,
        "issues.react" => issues_react(app, payload).await,
        "issues.candidates" => issues_candidates(app, payload).await,
        "issues.templates" => issues_templates(app, payload).await,
        "issueTrackers.list" => issue_trackers_list(app).await,
        "issueTrackers.connect" => issue_trackers_connect(app, payload).await,
        "issueTrackers.bindProject" => issue_trackers_bind_project(app, payload),
        "issues.linkedThreads" => issues_linked_threads(app, payload),
        "scheduledTasks.upsert" => scheduled_tasks_upsert(app, payload).await,
        "scheduledTasks.setEnabled" => scheduled_tasks_set_enabled(app, payload).await,
        "scheduledTasks.delete" => scheduled_tasks_delete(app, payload).await,
        "scheduledTasks.runNow" => scheduled_tasks_run_now(app, payload).await,
        "scheduledTasks.rotateWebhookToken" => scheduled_tasks_rotate_webhook_token(app, payload).await,
        "scheduledTasks.listWebhookDeliveries" => scheduled_tasks_list_deliveries(app, payload).await,
        "scheduledTasks.getWebhookDelivery" => scheduled_tasks_get_delivery(app, payload).await,
        "workflows.get" => workflows_get(app, payload),
        "workflows.about" => workflows_about(app, payload),
        "workflows.answer" => workflows_answer(app, &principal, payload, conn_id).await,
        "workflows.resume" => workflows_resume(app, payload).await,
        "workflows.cancel" => workflows_cancel(app, payload).await,
        "workflows.getDefinition" => Ok(crate::workflows::definition_value(app)),
        "workflows.saveDefinition" => workflows_save_definition(app, payload),
        "workflows.deleteDefinition" => workflows_delete_definition(app, payload),
        "review.getDiffPreview" => review_diff_preview(payload).await,
        "review.getDiffFileContents" => review_diff_file_contents(payload).await,
        "filesystem.browse" => filesystem_browse(app, payload).await,
        "filesystem.getMetadata" => filesystem_get_metadata(payload).await,
        _ => Err(format!("Unknown request tag: {tag}")),
    }
}

/// Sends the initial snapshot chunk, then a fresh full snapshot on every
/// store update for the subscribed scope. Upstream sends domain events /
/// patches instead; full resends are the honest subset we can produce
/// from the store today.
#[allow(clippy::too_many_arguments)]
async fn stream_loop(
    app: &App,
    principal: Principal,
    tag: &str,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
    conn_id: &str,
) -> Result<(), String> {
    if tag.starts_with("terminal.") {
        return terminal_stream(app, tag, payload, id, tx, conn_id).await;
    }
    if tag == "subscribeVcsStatus" {
        return vcs_status_stream(app, payload, id, tx).await;
    }
    if tag == "subscribeVcsBranch" {
        return vcs_branch_stream(app, payload, id, tx).await;
    }
    if tag == "subscribeTerminalMetadata" {
        return terminal_metadata_stream(app, id, tx).await;
    }
    if tag == "subscribeDiscoveredLocalServers" {
        return local_servers_stream(app, id, tx).await;
    }
    if tag == "scheduledTasks.subscribe" {
        return scheduled_tasks_stream(app, id, tx).await;
    }
    if tag == "orchestration.subscribeCommandOutput" {
        return command_output_stream(app, principal, payload, id, tx).await;
    }
    if tag == "workflows.subscribe" || tag == "workflows.counts" {
        return workflows_stream(app, tag, id, tx).await;
    }
    if tag == "subscribeServerConfig" {
        return subscribe_server_config_stream(app, id, tx).await;
    }
    if tag == "subscribeServerLifecycle" {
        return server_lifecycle_stream(app, id, tx).await;
    }
    if tag == "server.getDatabaseStorage" {
        return database_storage_stream(app, id, tx).await;
    }
    if tag == "server.getStorageCleanupReport" {
        return storage_cleanup_report_stream(app, id, tx).await;
    }
    if tag == "subscribeAuthAccess" {
        return auth_access_stream(app, principal, id, tx).await;
    }
    if tag == "pullRequests.subscribeRefreshes" {
        return pull_requests_refresh_stream(app, payload, id, tx).await;
    }
    if tag == "pullRequests.subscribeLinkedThreadRefreshes" {
        return pull_requests_linked_refresh_stream(app, id, tx).await;
    }
    if tag == "subscribeWorktreeSetup" {
        return worktree_setup_stream(app, payload, id, tx).await;
    }
    if tag == "git.runStackedAction" {
        return git_stacked_action_stream(app, payload, id, tx).await;
    }
    if tag == "orchestration.searchThreadStream" {
        let result = search_thread(app, principal, payload).await?;
        tx.send(chunk_frame(id, vec![result]))
            .await
            .map_err(|_| "connection closed".to_string())?;
        return Ok(());
    }
    if tag == "orchestration.subscribePromptSuggestion" {
        return prompt_suggestion_stream(app, payload, id, tx).await;
    }
    if tag == "subscribePreviewEvents" {
        let mut events = app.previews.subscribe();
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => return Ok(()),
                event = events.recv() => match event {
                    Ok(event) => tx.send(chunk_frame(id, vec![event])).await
                        .map_err(|_| "connection closed".to_string())?,
                    Err(broadcast::error::RecvError::Lagged(_)) =>
                        return Err("Preview event stream fell behind; list tabs to resynchronize".to_string()),
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
    if tag == "subscribeHtmlPreviewTheme" {
        return html_preview_theme_stream(app, payload, id, tx).await;
    }
    if tag == "subscribeDeviceState" {
        return device_state_stream(app, id, tx).await;
    }
    if tag == "subscribeResourceTelemetry" {
        return resource_telemetry_stream(app, id, tx).await;
    }
    if tag == "provider.install.subscribe" {
        return provider_install_subscribe_stream(app, payload, id, tx).await;
    }
    if tag == "provider.auth.subscribe" {
        return provider_auth_subscribe_stream(app, payload, id, tx).await;
    }
    if tag == "provider.chatgpt.handoff.subscribe" {
        return chatgpt_handoff_stream(app, payload, id, tx).await;
    }
    if tag == "subscribeProjectClones" {
        return project_clones_stream(app, id, tx).await;
    }
    if tag == "peerLinks.subscribeThread" {
        return peer_links_subscribe_thread_stream(app, payload, id, tx).await;
    }
    if tag == "cloud.installRelayClient" {
        return cloud_install_relay_client_stream(app, id, tx).await;
    }
    if tag == "server.updateServerWithProgress" {
        return Err(
            "Server self-update is not available on this host (the binary is not installed via npm)"
                .to_string(),
        );
    }
    let thread_id = if tag == "orchestration.subscribeThread" {
        Some(
            parse_id(payload.get("threadId"))
                .ok_or_else(|| "threadId required".to_string())?,
        )
    } else {
        None
    };
    let snapshot_item = |app: &App| -> Result<Value, String> {
        match thread_id {
            Some(thread_id) => {
                let snapshot = view_snapshot(app, thread_id, principal)
                    .map_err(|error| error.message().to_string())?;
                let path = project_path(app, &snapshot);
                let range = 0..snapshot.messages.len();
                Ok(json!({
                    "kind": "snapshot",
                    "snapshotSequence": snapshot_sequence(&snapshot),
                    "projection": projection(&snapshot, path.as_deref(), range),
                    "historyCursor": null,
                    "hasMoreHistory": false,
                    "latestLocalTurnOrdinal": null,
                }))
            }
            None => Ok(json!({
                "kind": "snapshot",
                "snapshot": shell_snapshot_value(app, principal)
                    .map_err(|error| error.message().to_string())?,
            })),
        }
    };
    tx.send(chunk_frame(id, vec![snapshot_item(app)?]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(updated) if thread_id.is_some_and(|tid| updated != tid) => continue,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                tx.send(chunk_frame(id, vec![snapshot_item(app)?]))
                    .await
                    .map_err(|_| "connection closed".to_string())?;
            }
        }
    }
}

async fn local_servers_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let mut last = None;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let servers = crate::local_servers::scan(app, None).await;
        if last.as_ref() != Some(&servers) {
            tx.send(chunk_frame(id, vec![json!({
                "servers": servers,
                "scannedAt": now_iso(),
            })]))
            .await
            .map_err(|_| "connection closed".to_string())?;
            last = Some(servers);
        }
    }
}

fn payload_str<'a>(payload: &'a Value, field: &str) -> Result<&'a str, String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("{field} required"))
}

/// `tools.list`: the environment's own MCP servers, in the shape upstream
/// answers (`AgentToolsMcpServer` in `packages/contracts/src/agentTools.ts`:
/// `name`, `summary`, `definedBy`, `settingsEnabled`, `enabled`), plus skills
/// discovered from the providers' own skills directories. This build has no
/// project-level server overrides, so `definedBy` is always the environment and
/// the two switches carry the same value.
pub(crate) fn tools_list(app: &App) -> Result<Value, String> {
    let settings = merged_server_settings(app)?;
    let disabled: Vec<String> = settings
        .get("disabledSkills")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let skills = dirs_home().map_or_else(Vec::new, |home| {
        crate::agent_mcp::discover_skills(&home, &disabled)
    });
    let mcp_servers: Vec<Value> = crate::mcp_config::configured(&settings)
        .into_iter()
        .map(|row| {
            let enabled = row
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            json!({
                "name": row.get("name").cloned().unwrap_or(Value::Null),
                "summary": row.get("summary").cloned().unwrap_or(Value::Null),
                "definedBy": "settings",
                "settingsEnabled": enabled,
                "enabled": enabled,
            })
        })
        .collect();
    Ok(json!({ "mcpServers": mcp_servers, "skills": skills }))
}

/// `server.refreshProviders` success (`{providers: ServerProviders}`).
/// Model catalogs are not probed (empty `models`); availability is the
/// catalog `available` flag from `provider::providers()`.
fn refresh_providers_value() -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let providers: Vec<Value> = crate::provider::providers()
        .iter()
        .map(|provider| {
            json!({
                "instanceId": provider.id,
                "driver": provider.id,
                "displayName": provider.label,
                "enabled": true,
                "installed": provider.available,
                "version": null,
                "status": if provider.available { "ready" } else { "error" },
                "auth": { "status": "unknown" },
                "checkedAt": iso_utc(now),
                "availability": if provider.available { "available" } else { "unavailable" },
                "models": [],
            })
        })
        .collect();
    json!({ "providers": providers })
}

async fn projects_list_entries(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let directory = payload
        .get("directoryPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let listing = crate::workspace::list_entries(std::path::Path::new(cwd), directory)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let paths: Vec<String> = listing
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    let ignored = crate::workspace::ignored_entry_paths(
        std::path::Path::new(cwd),
        &paths,
    )
    .await;
    let entries: Vec<Value> = listing
        .entries
        .iter()
        .map(|entry| {
            let mut value = json!({
                "path": entry.path,
                "kind": if entry.directory { "directory" } else { "file" },
            });
            if ignored.contains(&entry.path) {
                value["ignored"] = json!(true);
            }
            value
        })
        .collect();
    Ok(json!({ "entries": entries, "truncated": listing.truncated }))
}

async fn projects_read_file(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let relative = payload_str(payload, "relativePath")?;
    let allow_missing = payload.get("allowMissing") == Some(&Value::Bool(true));
    match crate::workspace::read_project_file(std::path::Path::new(cwd), relative).await {
        Ok(file) => Ok(json!({
            "relativePath": relative,
            "contents": file.contents,
            "byteLength": file.byte_length,
            "truncated": file.truncated,
            "exists": true,
            "readOnly": file.read_only,
        })),
        Err(error) if allow_missing => {
            let _ = error;
            Ok(json!({
                "relativePath": relative,
                "contents": "",
                "byteLength": 0,
                "truncated": false,
                "exists": false,
                "readOnly": false,
            }))
        }
        Err(error) => Err(format!("{error:#}")),
    }
}

async fn projects_write_file(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let relative = payload_str(payload, "relativePath")?;
    let contents = payload
        .get("contents")
        .and_then(Value::as_str)
        .ok_or_else(|| "contents required".to_string())?;
    crate::workspace::write_new(std::path::Path::new(cwd), relative, contents)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(json!({ "relativePath": relative }))
}

async fn projects_search_contents(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| "query required".to_string())?
        .to_string();
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let case_sensitive = payload.get("caseSensitive") == Some(&Value::Bool(true));
    let whole_word = payload.get("wholeWord") == Some(&Value::Bool(true));
    let use_regex = payload.get("useRegex") == Some(&Value::Bool(true));
    let root = std::path::Path::new(cwd);

    let literal_pattern = escape_regex(&query);
    let mut regex_fallback_error: Option<String> = None;
    let pattern = if use_regex {
        query.clone()
    } else {
        literal_pattern
    };
    let regex = match build_search_regex(&pattern, case_sensitive, whole_word) {
        Ok(regex) => regex,
        Err(error) if use_regex => {
            regex_fallback_error = Some(format!("{error}; literal search used"));
            build_search_regex(&escape_regex(&query), case_sensitive, whole_word)
                .map_err(|error| error.to_string())?
        }
        Err(error) => return Err(error.to_string()),
    };

    // Git's index honours .gitignore and excludes `.git`; without a repository
    // fall back to the directory walk.
    let files: Vec<String> = match crate::workspace::indexed_paths(root).await {
        Ok(paths) => paths
            .into_iter()
            .filter(|path| root.join(path).is_file())
            .collect(),
        Err(_) => {
            let mut files = Vec::new();
            let mut stack: Vec<String> = vec![String::new()];
            while let Some(dir) = stack.pop() {
                let Ok(listed) = crate::workspace::list(root, &dir).await else {
                    continue;
                };
                for entry in listed {
                    if entry.directory {
                        stack.push(entry.path);
                    } else {
                        files.push(entry.path);
                    }
                }
            }
            files
        }
    };

    let mut matches: Vec<Value> = Vec::new();
    let mut truncated = false;
    'outer: for path in files {
        let Ok(contents) = crate::workspace::read(root, &path).await else {
            continue;
        };
        for (line_index, line) in contents.lines().enumerate() {
            let mut ranges: Vec<Value> = Vec::new();
            for found in regex.find_iter(line.as_bytes()) {
                let start = line[..found.start()].encode_utf16().count();
                let end = line[..found.end()].encode_utf16().count();
                if end > start {
                    ranges.push(json!({ "start": start, "end": end }));
                }
            }
            if !ranges.is_empty() {
                matches.push(json!({
                    "path": path,
                    "lineNumber": line_index + 1,
                    "lineContent": line,
                    "matchRanges": ranges,
                }));
                if matches.len() >= limit {
                    truncated = true;
                    break 'outer;
                }
            }
        }
    }
    let mut result = json!({
        "matches": matches,
        "truncated": truncated,
    });
    if let Some(error) = regex_fallback_error {
        result["regexFallbackError"] = json!(error);
    }
    Ok(result)
}

fn escape_regex(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(
            character,
            '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '|' | '[' | ']' | '{' | '}' | '^' | '$' | '#'
                | '&' | '-'
        ) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn build_search_regex(
    pattern: &str,
    case_sensitive: bool,
    whole_word: bool,
) -> Result<regex_automata::meta::Regex, regex_automata::meta::BuildError> {
    let pattern = if whole_word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern.to_string()
    };
    let syntax = regex_automata::util::syntax::Config::new()
        .case_insensitive(!case_sensitive)
        .multi_line(false)
        .dot_matches_new_line(false);
    regex_automata::meta::Regex::builder()
        .syntax(syntax)
        .build(&pattern)
}

fn now_iso() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    iso_utc(now)
}

fn terminal_thread_id(payload: &Value) -> Result<(i64, String), String> {
    let thread_id =
        parse_id(payload.get("threadId")).ok_or_else(|| "threadId required".to_string())?;
    let terminal_id = payload
        .get("terminalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or("default")
        .to_string();
    Ok((thread_id, terminal_id))
}

fn terminal_cwd(app: &App, thread_id: i64, payload: &Value) -> String {
    if let Some(cwd) = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        return cwd.to_string();
    }
    app.store
        .thread(thread_id)
        .ok()
        .flatten()
        .map(|thread| thread.cwd)
        .unwrap_or_else(|| ".".to_string())
}

fn terminal_snapshot_value(
    thread_id: i64,
    terminal_id: &str,
    cwd: &str,
    snapshot: &crate::pty::TerminalSnapshot,
) -> Value {
    json!({
        "threadId": thread_id.to_string(),
        "terminalId": if snapshot.terminal_id.is_empty() { terminal_id } else { snapshot.terminal_id.as_str() },
        "cwd": if snapshot.cwd.is_empty() {
            if cwd.is_empty() { "." } else { cwd }
        } else {
            snapshot.cwd.as_str()
        },
        "worktreePath": null,
        "status": snapshot.status,
        "pid": snapshot.pid,
        "history": snapshot.text,
        "exitCode": snapshot.exit_code,
        "exitSignal": snapshot.exit_signal,
        "label": snapshot.label,
        "updatedAt": iso_utc(snapshot.updated_at),
        "sequence": snapshot.sequence,
        "sessionGeneration": snapshot.session_generation.to_string(),
        "incremental": false,
        "cols": snapshot.cols,
        "rows": snapshot.rows,
    })
}

/// Validate an upstream `env` overlay object (≤128 keys matching
/// `^[A-Za-z_][A-Za-z0-9_]*$`, values ≤8192 chars).
fn terminal_env_overlay(payload: &Value) -> Result<Vec<(String, String)>, String> {
    let Some(value) = payload.get("env") else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let obj = value
        .as_object()
        .ok_or_else(|| "env must be an object".to_string())?;
    if obj.len() > 128 {
        return Err("env exceeds 128 entries".to_string());
    }
    let mut out = Vec::new();
    for (name, raw) in obj {
        let mut chars = name.chars();
        let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(format!("invalid env var name: {name}"));
        }
        let text = raw
            .as_str()
            .ok_or_else(|| format!("env var {name} must be a string"))?;
        if text.chars().count() > 8192 {
            return Err(format!("env var {name} exceeds 8192 characters"));
        }
        out.push((name.clone(), text.to_string()));
    }
    Ok(out)
}

/// Launch params shared by open/attach: cwd (worktreePath wins when given),
/// the validated env overlay, and an explicit refusal for provider-instance
/// resolution this server does not perform.
fn terminal_launch_params(
    app: &App,
    thread_id: i64,
    payload: &Value,
) -> Result<(String, Vec<(String, String)>), String> {
    if let Some(instance) = payload
        .get("providerInstanceId")
        .filter(|v| !v.is_null())
    {
        let id = instance.as_str().unwrap_or_default();
        return Err(format!("provider instance not found: {id}"));
    }
    let cwd = payload
        .get("worktreePath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| terminal_cwd(app, thread_id, payload));
    Ok((cwd, terminal_env_overlay(payload)?))
}

fn terminal_size(payload: &Value) -> Option<(u16, u16)> {
    let cols = payload.get("cols").and_then(Value::as_u64)?;
    let rows = payload.get("rows").and_then(Value::as_u64)?;
    Some((cols.clamp(1, 1000) as u16, rows.clamp(1, 500) as u16))
}

async fn terminal_open(app: &App, payload: &Value, conn_id: &str) -> Result<Value, String> {
    let (thread_id, terminal_id) = terminal_thread_id(payload)?;
    let has_cwd = ["cwd", "worktreePath"]
        .iter()
        .any(|f| payload.get(*f).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()));
    if !has_cwd {
        return Err("cwd required".to_string());
    }
    let (cwd, env) = terminal_launch_params(app, thread_id, payload)?;
    app.terminals
        .open_terminal(thread_id, &terminal_id, std::path::PathBuf::from(&cwd), &env)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if let Some((cols, rows)) = terminal_size(payload) {
        let _ = app
            .terminals
            .resize_terminal_viewer(thread_id, &terminal_id, rows, cols, Some(conn_id))
            .await;
    }
    let snapshot = app
        .terminals
        .snapshot_terminal(thread_id, &terminal_id)
        .await
        .ok_or_else(|| "terminal not open".to_string())?;
    Ok(terminal_snapshot_value(thread_id, &terminal_id, &cwd, &snapshot))
}

async fn terminal_write(app: &App, payload: &Value) -> Result<Value, String> {
    let (thread_id, terminal_id) = terminal_thread_id(payload)?;
    let mut deliver = true;
    for phase_field in ["bracketedPaste", "plainWrite"] {
        if let Some(phase) = payload.get(phase_field).filter(|v| !v.is_null()) {
            let phase_text = phase
                .as_str()
                .map(str::to_string)
                .or_else(|| {
                    phase
                        .get("phase")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            deliver = app
                .terminals
                .write_phase_note(thread_id, &terminal_id, phase_field, &phase_text)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
    }
    if !deliver {
        return Ok(Value::Null);
    }
    if let Some(expected) = payload.get("expectedPid").filter(|v| !v.is_null()) {
        let expected_pid = expected.as_u64();
        let current = app
            .terminals
            .snapshot_terminal(thread_id, &terminal_id)
            .await
            .and_then(|s| s.pid.map(u64::from));
        if expected_pid != current {
            return Err("terminal process changed".to_string());
        }
    }
    let data = payload
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "data required".to_string())?;
    let bytes = if payload.get("binary") == Some(&Value::Bool(true)) {
        // One byte per code unit (low byte), as upstream binary writes.
        data.chars().map(|c| (c as u32 & 0xff) as u8).collect::<Vec<u8>>()
    } else {
        data.as_bytes().to_vec()
    };
    app.terminals
        .write_terminal(thread_id, &terminal_id, bytes)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn terminal_resize(app: &App, payload: &Value, conn_id: &str) -> Result<Value, String> {
    let (thread_id, terminal_id) = terminal_thread_id(payload)?;
    let (cols, rows) = terminal_size(payload).ok_or_else(|| "cols and rows required".to_string())?;
    app.terminals
        .resize_terminal_viewer(thread_id, &terminal_id, rows, cols, Some(conn_id))
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn terminal_clear(app: &App, payload: &Value) -> Result<Value, String> {
    let (thread_id, terminal_id) = terminal_thread_id(payload)?;
    app.terminals
        .clear_terminal(thread_id, &terminal_id)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn terminal_close(app: &App, payload: &Value) -> Result<Value, String> {
    let (thread_id, _terminal_id) = terminal_thread_id(payload)?;
    // An omitted terminalId closes every terminal of the thread (upstream).
    let terminal_id = payload
        .get("terminalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let keep_history = payload.get("deleteHistory") == Some(&Value::Bool(false));
    app.terminals
        .close_terminal(thread_id, terminal_id, keep_history)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn terminal_stream(
    app: &App,
    tag: &str,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
    conn_id: &str,
) -> Result<(), String> {
    let parsed = terminal_thread_id(payload);
    let result = terminal_stream_inner(app, tag, payload, id, tx, conn_id).await;
    if let Ok((thread_id, terminal_id)) = parsed {
        let _ = app
            .terminals
            .unregister_viewer(thread_id, &terminal_id, conn_id)
            .await;
    }
    result
}

async fn terminal_stream_inner(
    app: &App,
    tag: &str,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
    conn_id: &str,
) -> Result<(), String> {
    let (thread_id, terminal_id) = terminal_thread_id(payload)?;
    if tag == "terminal.attach" {
        let existing = app
            .terminals
            .snapshot_terminal(thread_id, &terminal_id)
            .await;
        let resume = payload.get("resume") == Some(&Value::Bool(true));
        let restart_if_not_running =
            payload.get("restartIfNotRunning") == Some(&Value::Bool(true));
        if existing.is_none() && !resume {
            // Attach opens when absent (upstream); observe never does, and
            // resume attaches only preserve an existing (possibly stopped)
            // terminal.
            let (cwd, env) = terminal_launch_params(app, thread_id, payload)?;
            app.terminals
                .open_terminal(thread_id, &terminal_id, std::path::PathBuf::from(&cwd), &env)
                .await
                .map_err(|error| format!("{error:#}"))?;
        } else if restart_if_not_running
            && existing.is_some_and(|s| !s.running)
        {
            let (cwd, env) = terminal_launch_params(app, thread_id, payload)?;
            app.terminals
                .open_terminal(thread_id, &terminal_id, std::path::PathBuf::from(&cwd), &env)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
    }
    let cwd = terminal_cwd(app, thread_id, payload);
    let cursor = if tag == "terminal.attach" {
        match (
            payload.get("afterSequence").and_then(Value::as_u64),
            payload.get("sessionGeneration").and_then(Value::as_str),
        ) {
            (Some(after), Some(generation)) => Some((
                after,
                generation.to_string(),
                payload
                    .get("maxHistoryBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
            )),
            _ => None,
        }
    } else {
        None
    };
    let (snapshot, mut receiver, mut cleared, mut activity) = app
        .terminals
        .subscribe_terminal_cursor(thread_id, &terminal_id, cursor)
        .await
        .map_err(|error| format!("{error:#}"))?;
    // Register this connection as a viewer: its first grid sticks, and
    // the shared (minimum) grid applies to the PTY.
    let _ = app
        .terminals
        .register_viewer(thread_id, &terminal_id, conn_id, snapshot.rows, snapshot.cols)
        .await;
    let snapshot = app
        .terminals
        .snapshot_terminal(thread_id, &terminal_id)
        .await
        .unwrap_or(snapshot);
    let snapshot_event = json!({
        "type": "snapshot",
        "snapshot": terminal_snapshot_value(thread_id, &terminal_id, &cwd, &snapshot),
    });
    tx.send(chunk_frame(id, vec![snapshot_event]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    let mut last_sequence = snapshot.sequence;
    let mut exited_emitted = snapshot.status == "exited";
    if exited_emitted {
        let event = json!({
            "type": "exited",
            "threadId": thread_id.to_string(),
            "terminalId": terminal_id,
            "sequence": snapshot.sequence,
            "exitCode": snapshot.exit_code,
            "exitSignal": snapshot.exit_signal,
        });
        tx.send(chunk_frame(id, vec![event]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {
                if !exited_emitted
                    && let Some(fresh) = app
                        .terminals
                        .snapshot_terminal(thread_id, &terminal_id)
                        .await
                    && fresh.status == "exited"
                {
                    exited_emitted = true;
                    let event = json!({
                        "type": "exited",
                        "threadId": thread_id.to_string(),
                        "terminalId": terminal_id,
                        "sequence": fresh.sequence,
                        "exitCode": fresh.exit_code,
                        "exitSignal": fresh.exit_signal,
                    });
                    tx.send(chunk_frame(id, vec![event]))
                        .await
                        .map_err(|_| "connection closed".to_string())?;
                }
            }
            cleared_signal = cleared.recv() => {
                match cleared_signal {
                    Ok(()) => {
                        let fresh = app
                            .terminals
                            .snapshot_terminal(thread_id, &terminal_id)
                            .await;
                        let event = json!({
                            "type": "cleared",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": fresh.as_ref().map(|s| s.sequence).unwrap_or_default(),
                        });
                        tx.send(chunk_frame(id, vec![event]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        let event = json!({
                            "type": "closed",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": last_sequence,
                        });
                        let _ = tx.send(chunk_frame(id, vec![event])).await;
                        return Ok(());
                    }
                }
            }
            activity_signal = activity.recv() => {
                match activity_signal {
                    Ok(()) => {
                        let Some(fresh) = app
                            .terminals
                            .snapshot_terminal(thread_id, &terminal_id)
                            .await
                        else {
                            continue;
                        };
                        let event = json!({
                            "type": "activity",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": fresh.sequence,
                            "hasRunningSubprocess": fresh.running,
                            "label": fresh.label,
                            "cols": fresh.cols,
                            "rows": fresh.rows,
                        });
                        tx.send(chunk_frame(id, vec![event]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        let event = json!({
                            "type": "closed",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": last_sequence,
                        });
                        let _ = tx.send(chunk_frame(id, vec![event])).await;
                        return Ok(());
                    }
                }
            }
            chunk = receiver.recv() => {
                match chunk {
                    Ok((sequence, bytes)) => {
                        last_sequence = sequence;
                        let event = json!({
                            "type": "output",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": sequence,
                            "data": String::from_utf8_lossy(&bytes).into_owned(),
                        });
                        tx.send(chunk_frame(id, vec![event]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                        if !exited_emitted
                            && let Some(fresh) = app
                                .terminals
                                .snapshot_terminal(thread_id, &terminal_id)
                                .await
                            && fresh.status == "exited"
                        {
                            exited_emitted = true;
                            let event = json!({
                                "type": "exited",
                                "threadId": thread_id.to_string(),
                                "terminalId": terminal_id,
                                "sequence": fresh.sequence,
                                "exitCode": fresh.exit_code,
                                "exitSignal": fresh.exit_signal,
                            });
                            tx.send(chunk_frame(id, vec![event]))
                                .await
                                .map_err(|_| "connection closed".to_string())?;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let Some(fresh) = app
                            .terminals
                            .snapshot_terminal(thread_id, &terminal_id)
                            .await
                        else {
                            return Ok(());
                        };
                        exited_emitted = fresh.status == "exited";
                        last_sequence = fresh.sequence;
                        let event = json!({
                            "type": "snapshot",
                            "snapshot": terminal_snapshot_value(thread_id, &terminal_id, &cwd, &fresh),
                        });
                        tx.send(chunk_frame(id, vec![event]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let event = json!({
                            "type": "closed",
                            "threadId": thread_id.to_string(),
                            "terminalId": terminal_id,
                            "sequence": last_sequence,
                        });
                        let _ = tx.send(chunk_frame(id, vec![event])).await;
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Upstream `SourceControlProviderInfo` for a checkout's forge identity.
fn source_control_provider_value(identity: &ForgeIdentity) -> Value {
    let name = match identity.kind.as_str() {
        "github" => "GitHub",
        "gitlab" => "GitLab",
        "forgejo" => {
            if identity.host == "codeberg.org" {
                "Codeberg"
            } else {
                "Forgejo"
            }
        }
        "bitbucket" => "Bitbucket",
        "azure-devops" => "Azure DevOps",
        "gitcafe" => "GitCafe",
        "cursor-origin" => "Cursor Origin",
        "tanstack-source" => "TanStack Source",
        _ => identity.host.as_str(),
    };
    json!({
        "kind": identity.kind,
        "name": name,
        "baseUrl": format!("https://{}", identity.host),
    })
}

async fn vcs_refresh_status(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let root = std::path::Path::new(cwd);
    let detail = crate::workspace::status_detail(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    // Digest of the repository's refs after the refresh (sha256 hex,
    // first 32 chars, like upstream's `withRefsDigest`); absent when the
    // refs cannot be read (not a repository).
    let refs_digest = crate::workspace::refs_snapshot(root)
        .await
        .map(|snapshot| sha256_hex(&snapshot)[..32].to_string());
    if payload.get("omitResult") == Some(&Value::Bool(true)) {
        let mut value = json!({ "omitted": true });
        if let Some(digest) = refs_digest {
            value["refsDigest"] = json!(digest);
        }
        return Ok(value);
    }
    let files: Vec<Value> = detail
        .files
        .iter()
        .map(|(path, insertions, deletions)| {
            json!({ "path": path, "insertions": insertions, "deletions": deletions })
        })
        .collect();
    // The open change request for the current branch, resolved through
    // the same forge listing the PR surfaces use. Any read failure
    // (no remote, driver unavailable) answers `pr: null`, as upstream's
    // local-only reads do.
    let pr = match &detail.ref_name {
        Some(branch) => branch_pr_value(root, branch).await,
        None => None,
    };
    let mut value = json!({
        "isRepo": detail.is_repo,
        "hasPrimaryRemote": detail.has_primary_remote,
        "isDefaultRef": detail.is_default_ref,
        "refName": detail.ref_name,
        "hasWorkingTreeChanges": !detail.files.is_empty(),
        "workingTree": {
            "files": files,
            "insertions": detail.insertions,
            "deletions": detail.deletions,
        },
        "hasUpstream": detail.has_upstream,
        "aheadCount": detail.ahead,
        "behindCount": detail.behind,
        "pr": pr,
    });
    if detail.has_primary_remote
        && let Ok(identity) = forge_identity(root).await
        && !identity.host.is_empty()
    {
        value["sourceControlProvider"] = source_control_provider_value(&identity);
    }
    if let Some(digest) = refs_digest {
        value["refsDigest"] = json!(digest);
    }
    Ok(value)
}

async fn vcs_list_refs(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let root = std::path::Path::new(cwd);
    let detail = crate::workspace::status_detail(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if !detail.is_repo {
        return Ok(json!({
            "refs": [],
            "isRepo": false,
            "hasPrimaryRemote": false,
            "nextCursor": null,
            "totalCount": 0,
        }));
    }
    if payload.get("refresh") == Some(&Value::Bool(true)) {
        crate::workspace::fetch_all(root)
            .await
            .map_err(|error| format!("{error:#}"))?;
    }
    let kind = payload.get("refKind").and_then(Value::as_str).unwrap_or("all");
    let include_remote = kind != "local"
        || payload.get("includeMatchingRemoteRefs") == Some(&Value::Bool(true));
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let mut refs = crate::workspace::list_refs(root, include_remote)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if !query.is_empty() {
        refs.retain(|r| r.name.to_lowercase().contains(&query));
    }
    let total = refs.len() as u64;
    let cursor = payload
        .get("cursor")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let page: Vec<Value> = refs
        .into_iter()
        .skip(cursor)
        .take(limit)
        .map(|r| {
            json!({
                "name": r.name,
                "isRemote": r.is_remote,
                "remoteName": r.remote_name,
                "current": r.current,
                "isDefault": r.is_default,
                "worktreePath": r.worktree_path,
            })
        })
        .collect();
    let consumed = cursor + page.len();
    let next_cursor = if (consumed as u64) < total {
        json!(consumed as u64)
    } else {
        Value::Null
    };
    let is_at_repository_root = crate::workspace::is_at_repository_root(root).await;
    Ok(json!({
        "refs": page,
        "isRepo": true,
        "isAtRepositoryRoot": is_at_repository_root,
        "hasPrimaryRemote": detail.has_primary_remote,
        "nextCursor": next_cursor,
        "totalCount": total,
    }))
}

async fn vcs_pull(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let outcome = crate::workspace::pull(std::path::Path::new(cwd))
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "status": outcome.status,
        "refName": outcome.ref_name,
        "upstreamRef": outcome.upstream_ref,
    }))
}

fn thread_titles(app: &App, payload: &Value, link_metadata: bool) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(ids) = payload.get("threadIds").and_then(Value::as_array) {
        for raw in ids {
            let Some(id) = parse_id(Some(raw)) else { continue };
            let Ok(Some(thread)) = app.store.thread(id) else {
                continue;
            };
            if link_metadata {
                out.insert(
                    id.to_string(),
                    json!({
                        "title": thread_title(&thread),
                        "projectId": thread.project_id.to_string(),
                    }),
                );
            } else {
                out.insert(
                    id.to_string(),
                    Value::String(thread_title(&thread).to_string()),
                );
            }
        }
    }
    Value::Object(out)
}

fn root_of(app: &App, mut id: i64) -> i64 {
    let mut seen = std::collections::HashSet::new();
    loop {
        if !seen.insert(id) {
            return id;
        }
        match app.snapshot(id).ok().and_then(|s| s.parent_id) {
            Some(parent) => id = parent,
            None => return id,
        }
    }
}

async fn thread_family(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let shell = shell_snapshot_value(app, principal)
        .map_err(|error| error.message().to_string())?;
    let target = parse_id(payload.get("threadId"));
    let threads: Vec<Value> = match target {
        Some(target)
            if app.store.thread(target).ok().flatten().is_some() =>
        {
            let root = root_of(app, target);
            let mut all: Vec<Value> = Vec::new();
            for key in ["threads", "archivedThreads"] {
                if let Some(rows) = shell.get(key).and_then(Value::as_array) {
                    for row in rows {
                        if let Some(id) = parse_id(row.get("id"))
                            && root_of(app, id) == root
                        {
                            all.push(row.clone());
                        }
                    }
                }
            }
            all
        }
        _ => Vec::new(),
    };
    Ok(json!({
        "snapshotSequence": shell.get("snapshotSequence").cloned().unwrap_or(json!(0)),
        "threads": threads,
    }))
}

fn worktree_thread_ids(app: &App, payload: &Value) -> Result<Value, String> {
    let path = payload_str(payload, "worktreePath")?;
    let requested = std::fs::canonicalize(path)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string());
    let mut ids = Vec::new();
    for archived in [false, true] {
        for thread in app
            .store
            .threads(archived)
            .map_err(|error| error.to_string())?
        {
            let cwd = std::fs::canonicalize(&thread.cwd)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|_| thread.cwd.clone());
            if cwd == requested {
                ids.push(thread.id.to_string());
            }
        }
    }
    Ok(json!({ "threadIds": ids }))
}

async fn archived_shell_snapshot(
    app: &App,
    principal: Principal,
) -> Result<Value, String> {
    let shell = shell_snapshot_value(app, principal)
        .map_err(|error| error.message().to_string())?;
    Ok(json!({
        "schemaVersion": 1,
        "snapshotSequence": shell.get("snapshotSequence").cloned().unwrap_or(json!(0)),
        "projects": shell.get("projects").cloned().unwrap_or(json!([])),
        "threads": shell.get("archivedThreads").cloned().unwrap_or(json!([])),
    }))
}

async fn older_settled_threads(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let before = payload.get("before").cloned().unwrap_or(Value::Null);
    let before_at = before
        .get("settledAt")
        .and_then(Value::as_str)
        .unwrap_or("9999-12-31T23:59:59Z")
        .to_string();
    let before_thread = parse_id(before.get("threadId"));
    let project_filter: Option<Vec<i64>> = payload
        .get("projectIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(|v| parse_id(Some(v))).collect());
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(50)
        .clamp(0, 50) as usize;

    // Settled proxy: non-running, non-archived threads; settledAt is the
    // latest message timestamp (epoch when none).
    let mut settled: Vec<(String, i64, i64)> = Vec::new(); // (settledAt, threadId, projectId)
    for thread in app
        .store
        .threads(false)
        .map_err(|error| error.to_string())?
    {
        if thread.status == "running" {
            continue;
        }
        if let Some(projects) = &project_filter
            && !projects.contains(&thread.project_id)
        {
            continue;
        }
        let snapshot = view_snapshot(app, thread.id, principal)
            .map_err(|error| error.message().to_string())?;
        let settled_at = iso_utc(snapshot.messages.last().map_or(0, |m| m.created_at));
        settled.push((settled_at, thread.id, thread.project_id));
    }
    let below: Vec<&(String, i64, i64)> = settled
        .iter()
        .filter(|(at, id, _)| {
            at.as_str() < before_at.as_str()
                || (at.as_str() == before_at.as_str()
                    && before_thread.is_some_and(|cursor_id| *id < cursor_id))
        })
        .collect();
    let mut counts_map: std::collections::BTreeMap<i64, u64> = Default::default();
    for (_, _, project_id) in &below {
        *counts_map.entry(*project_id).or_default() += 1;
    }
    let counts: Vec<Value> = counts_map
        .iter()
        .map(|(project_id, count)| json!({ "projectId": project_id.to_string(), "count": count }))
        .collect();

    let shell = shell_snapshot_value(app, principal)
        .map_err(|error| error.message().to_string())?;
    let mut rows: Vec<&(String, i64, i64)> = below.clone();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let threads: Vec<Value> = if limit == 0 {
        Vec::new()
    } else {
        let wanted: std::collections::HashSet<i64> =
            rows.iter().take(limit).map(|(_, id, _)| *id).collect();
        let mut out = Vec::new();
        if let Some(active) = shell.get("threads").and_then(Value::as_array) {
            // Preserve upstream order: settledAt desc, id asc.
            let by_id: std::collections::HashMap<String, Value> = active
                .iter()
                .filter_map(|row| {
                    parse_id(row.get("id")).map(|id| (id.to_string(), row.clone()))
                })
                .collect();
            for (_, id, _) in rows.iter().take(limit) {
                if let Some(row) = by_id.get(&id.to_string()) {
                    out.push(row.clone());
                }
            }
            let _ = wanted;
        }
        out
    };
    Ok(json!({
        "snapshotSequence": shell.get("snapshotSequence").cloned().unwrap_or(json!(0)),
        "threads": threads,
        "counts": counts,
    }))
}

fn search_threads(app: &App, payload: &Value) -> Result<Value, String> {
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| "query required".to_string())?;
    if query.chars().count() < 2 {
        return Err("query must be at least 2 characters".to_string());
    }
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(25)
        .clamp(1, 50) as usize;
    let project_filter: Option<Vec<i64>> = payload
        .get("projectIds")
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(|v| parse_id(Some(v))).collect());
    let hits = app
        .store
        .search(query)
        .map_err(|error| error.to_string())?;
    let mut per_thread: std::collections::HashMap<i64, usize> = Default::default();
    for hit in &hits {
        *per_thread.entry(hit.thread_id).or_default() += 1;
    }
    let mut matches = Vec::new();
    for hit in hits.iter().take(limit) {
        let Ok(Some(thread)) = app.store.thread(hit.thread_id) else {
            continue;
        };
        if let Some(projects) = &project_filter
            && !projects.contains(&thread.project_id)
        {
            continue;
        }
        let (source, snippet, created_at) = match hit.message_id {
            Some(message_id) => {
                let message = app
                    .snapshot(hit.thread_id)
                    .ok()
                    .and_then(|s| s.messages.into_iter().find(|m| m.id == message_id));
                match &message {
                    Some(message) => (
                        if message.role == "user" { "user" } else { "assistant" },
                        hit.excerpt.clone(),
                        json!(iso_utc(message.created_at)),
                    ),
                    None => ("user", hit.excerpt.clone(), Value::Null),
                }
            }
            None => ("user", hit.title.clone(), Value::Null),
        };
        let mut item = json!({
            "threadId": hit.thread_id.to_string(),
            "projectId": thread.project_id.to_string(),
            "source": source,
            "snippet": snippet.chars().take(240).collect::<String>(),
            "messageCreatedAt": created_at,
            "hits": per_thread.get(&hit.thread_id).copied().unwrap_or(1),
        });
        if let Some(message_id) = hit.message_id {
            item["messageId"] = json!(message_id.to_string());
        }
        matches.push(item);
    }
    Ok(json!({ "matches": matches }))
}

async fn search_thread(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| "query required".to_string())?
        .to_string();
    let index = payload
        .get("index")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let snapshot = view_snapshot(app, thread_id, principal)
        .map_err(|error| error.message().to_string())?;
    // Case-sensitive substring occurrences over user/assistant messages.
    let mut occurrences: Vec<(i64, usize)> = Vec::new(); // (messageId, occurrenceInMessage)
    for message in &snapshot.messages {
        if message.role != "user" && message.role != "assistant" {
            continue;
        }
        let mut from = 0usize;
        let mut occurrence = 0usize;
        while let Some(found) = message.text[from..].find(&query) {
            occurrences.push((message.id, occurrence));
            occurrence += 1;
            from += found + query.len().max(1);
            if from > message.text.len() {
                break;
            }
        }
    }
    let total = occurrences.len();
    let active_index = if total == 0 { 0 } else { index.min(total - 1) };
    let matched = occurrences.get(active_index).map(|(message_id, occurrence)| {
        json!({
            "entryId": message_id.to_string(),
            "runId": null,
            "occurrence": occurrence,
        })
    });
    Ok(json!({
        "snapshotSequence": snapshot_sequence(&snapshot),
        "totalMatches": total,
        "activeIndex": active_index,
        "match": matched,
    }))
}

pub(crate) async fn get_turn_item(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let item_id =
        parse_id(payload.get("itemId")).ok_or_else(|| "itemId required".to_string())?;
    let snapshot = view_snapshot(app, thread_id, principal)
        .map_err(|error| error.message().to_string())?;
    let running = snapshot.thread.status == "running";
    let last_index = snapshot.messages.len().saturating_sub(1);
    let item = snapshot
        .messages
        .iter()
        .position(|message| message.id == item_id)
        .map(|index| {
            turn_item(
                &snapshot.messages[index],
                thread_id,
                index,
                running && index == last_index,
            )
        });
    Ok(json!({ "item": item }))
}

async fn force_stop_thread(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    if let Some(run_id) = parse_id(payload.get("runId")) {
        let snapshot = app
            .snapshot(thread_id)
            .map_err(|error| error.message().to_string())?;
        if let Some(latest) = snapshot.runs.last()
            && latest.id != run_id
        {
            return Err("superseded: a newer run has started".to_string());
        }
    }
    app.cancel(thread_id)
        .await
        .map_err(|error| error.message().to_string())?;
    Ok(json!({ "outcome": "killed", "sharedWithThreadIds": [] }))
}

/// The open change request for `branch` resolved through the forge
/// listing (shared by `vcs.refreshStatus` and the status stream).
async fn branch_pr_value(root: &std::path::Path, branch: &str) -> Option<Value> {
    let list = list_forge_prs(root).await.ok()?;
    list.prs
        .iter()
        .find(|entry| entry.head_ref_name.as_deref() == Some(branch))
        .map(|entry| {
            json!({
                "number": entry.number,
                "title": entry.title,
                "url": entry.url,
                "baseRef": entry.base_ref_name.clone().unwrap_or_default(),
                "headRef": entry.head_ref_name.clone().unwrap_or_default(),
                "state": pr_state(&entry.state),
                "isDraft": entry.is_draft,
                "updatedAt": entry.updated_at,
            })
        })
}

fn vcs_local_value(
    detail: &crate::workspace::StatusDetail,
    omit_files: bool,
    provider: &Option<Value>,
) -> Value {
    let files: Vec<Value> = if omit_files {
        Vec::new()
    } else {
        detail
            .files
            .iter()
            .map(|(path, insertions, deletions)| {
                json!({ "path": path, "insertions": insertions, "deletions": deletions })
            })
            .collect()
    };
    let mut working_tree = json!({
        "files": files,
        "insertions": detail.insertions,
        "deletions": detail.deletions,
    });
    if omit_files {
        working_tree["filesOmitted"] = json!(true);
        working_tree["fileCount"] = json!(detail.files.len());
    }
    let mut value = json!({
        "isRepo": detail.is_repo,
        "hasPrimaryRemote": detail.has_primary_remote,
        "isDefaultRef": detail.is_default_ref,
        "refName": detail.ref_name,
        "hasWorkingTreeChanges": !detail.files.is_empty(),
        "workingTree": working_tree,
    });
    if let Some(provider) = provider {
        value["sourceControlProvider"] = provider.clone();
    }
    value
}

fn vcs_remote_value(
    detail: &crate::workspace::StatusDetail,
    pr: &Option<Value>,
    refs_revision: i64,
) -> Value {
    json!({
        "hasUpstream": detail.has_upstream,
        "aheadCount": detail.ahead,
        "behindCount": detail.behind,
        "pr": pr,
        "refsRevision": refs_revision,
    })
}

async fn vcs_refs_digest(root: &std::path::Path) -> Option<String> {
    crate::workspace::refs_snapshot(root)
        .await
        .map(|snapshot| sha256_hex(&snapshot)[..32].to_string())
}

fn vcs_digest(detail: &crate::workspace::StatusDetail) -> String {
    // Cheap change detector over the fields the stream events carry.
    let mut digest = format!(
        "{}|{:?}|{}|{}|{}|{}|{}",
        detail.ref_name.clone().unwrap_or_default(),
        detail.is_default_ref,
        detail.has_upstream,
        detail.ahead,
        detail.behind,
        detail.insertions,
        detail.deletions
    );
    for (path, ins, del) in &detail.files {
        digest.push_str(&format!("|{path}:{ins}:{del}"));
    }
    digest
}

async fn vcs_status_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let include_remote = payload.get("includeRemote") == Some(&Value::Bool(true));
    let omit_files = payload.get("omitWorkingTreeFiles") == Some(&Value::Bool(true));
    let root = std::path::Path::new(&cwd);
    let mut last = crate::workspace::status_detail(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let provider = if last.has_primary_remote {
        forge_identity(root)
            .await
            .ok()
            .filter(|identity| !identity.host.is_empty())
            .map(|identity| source_control_provider_value(&identity))
    } else {
        None
    };
    let mut last_digest = vcs_digest(&last);
    let mut refs_revision: i64 = 0;
    let mut last_refs_digest = vcs_refs_digest(root).await;
    let mut current_pr: Option<Value> = if include_remote {
        match &last.ref_name {
            Some(branch) => branch_pr_value(root, branch).await,
            None => None,
        }
    } else {
        None
    };
    let snapshot_event = json!({
        "_tag": "snapshot",
        "local": vcs_local_value(&last, omit_files, &provider),
        "remote": if include_remote {
            vcs_remote_value(&last, &current_pr, refs_revision)
        } else {
            Value::Null
        },
    });
    tx.send(chunk_frame(id, vec![snapshot_event]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let Ok(detail) = crate::workspace::status_detail(root).await else {
            continue;
        };
        let refs_digest = vcs_refs_digest(root).await;
        let refs_changed = refs_digest != last_refs_digest && last_refs_digest.is_some();
        if refs_changed {
            refs_revision += 1;
            last_refs_digest = refs_digest;
        }
        let branch_changed = detail.ref_name != last.ref_name;
        let digest = vcs_digest(&detail);
        let local_changed = detail.ref_name != last.ref_name
            || detail.files != last.files
            || detail.insertions != last.insertions
            || detail.deletions != last.deletions;
        let remote_changed = detail.ahead != last.ahead
            || detail.behind != last.behind
            || detail.has_upstream != last.has_upstream
            || refs_changed
            || branch_changed;
        if digest == last_digest && !refs_changed && !branch_changed {
            continue;
        }
        // Re-resolve the branch PR only when refs or the branch moved;
        // the listing is a forge round-trip.
        if include_remote && (refs_changed || branch_changed) {
            current_pr = match &detail.ref_name {
                Some(branch) => branch_pr_value(root, branch).await,
                None => None,
            };
        }
        last_digest = digest;
        last = detail;
        if local_changed {
            let event = json!({
                "_tag": "localUpdated",
                "local": vcs_local_value(&last, omit_files, &provider),
            });
            tx.send(chunk_frame(id, vec![event]))
                .await
                .map_err(|_| "connection closed".to_string())?;
        }
        if include_remote && remote_changed {
            let event = json!({
                "_tag": "remoteUpdated",
                "remote": vcs_remote_value(&last, &current_pr, refs_revision),
            });
            tx.send(chunk_frame(id, vec![event]))
                .await
                .map_err(|_| "connection closed".to_string())?;
        }
    }
}

/// Turn/full-thread diffs approximated from per-run working-tree diffs:
/// the patch text is the `after` diff of the last run in range (or the
/// `before` diff of the next run for an empty range), capped like
/// upstream checkpoint diffs. Turn counts index runs (one run per user
/// prompt in our store, queued prompts included).
async fn turn_diff(
    app: &App,
    principal: Principal,
    payload: &Value,
    full: bool,
) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let snapshot = view_snapshot(app, thread_id, principal)
        .map_err(|error| error.message().to_string())?;
    let to_raw = payload
        .get("toTurnCount")
        .and_then(Value::as_i64)
        .ok_or_else(|| "toTurnCount required".to_string())?;
    let from_raw = if full {
        0
    } else {
        payload
            .get("fromTurnCount")
            .and_then(Value::as_i64)
            .ok_or_else(|| "fromTurnCount required".to_string())?
    };
    if from_raw < 0 || to_raw < from_raw {
        return Err("invalid turn count range".to_string());
    }
    let runs = &snapshot.runs;
    let from = (from_raw as usize).min(runs.len());
    let to = (to_raw as usize).min(runs.len());
    let mut diff = String::new();
    if to > from {
        if let Ok(Some(run_diff)) = app.store.run_diff(thread_id, runs[to - 1].id) {
            diff = run_diff.after.or(run_diff.before).unwrap_or_default();
        }
    } else if let Some(run) = runs.get(from)
        && let Ok(Some(run_diff)) = app.store.run_diff(thread_id, run.id)
    {
        diff = run_diff.before.unwrap_or_default();
    }
    const MAX_DIFF_BYTES: usize = 256 * 1024;
    if diff.len() > MAX_DIFF_BYTES {
        let mut cut = MAX_DIFF_BYTES;
        while !diff.is_char_boundary(cut) {
            cut -= 1;
        }
        diff.truncate(cut);
        diff.push_str("\n\n[truncated]");
    }
    Ok(json!({
        "threadId": thread_id.to_string(),
        "fromTurnCount": from_raw,
        "toTurnCount": to_raw,
        "diff": diff,
    }))
}

pub(crate) enum WsTracker {
    Linear(crate::issue_tracker::LinearConfig),
    Jira(crate::issue_tracker::JiraConfig),
}

/// Internal settings keys for tracker credentials/bindings (stripped
/// from merged ServerSettings like `__keybindings`).
const ISSUE_ACCOUNTS_KEY: &str = "__issue_tracker_accounts";
const ISSUE_BINDINGS_KEY: &str = "__issue_tracker_bindings";

fn issue_tracker_kind(payload: &Value) -> Result<crate::issue_tracker::TrackerKind, String> {
    use crate::issue_tracker::TrackerKind;
    let kind_raw = payload
        .get("tracker")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match kind_raw.as_str() {
        "linear" => Ok(TrackerKind::Linear),
        "jira" => Ok(TrackerKind::Jira),
        other => Err(format!("unsupported tracker kind: {other}")),
    }
}

fn tracker_kind_str(kind: crate::issue_tracker::TrackerKind) -> &'static str {
    match kind {
        crate::issue_tracker::TrackerKind::Linear => "linear",
        crate::issue_tracker::TrackerKind::Jira => "jira",
    }
}

fn load_issue_tracker_store(
    app: &App,
) -> Result<(serde_json::Map<String, Value>, serde_json::Map<String, Value>), String> {
    let stored = stored_server_settings(app)?;
    let accounts = stored
        .get(ISSUE_ACCOUNTS_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let bindings = stored
        .get(ISSUE_BINDINGS_KEY)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok((accounts, bindings))
}

fn save_issue_tracker_store(
    app: &App,
    key: &str,
    value: Value,
) -> Result<(), String> {
    let mut patch = serde_json::Map::new();
    patch.insert(key.to_string(), value);
    app.store
        .patch_server_settings(&patch)
        .map_err(|error| error.to_string())
}

/// One stored credential: `{token, fields}` for one account entry.
fn stored_credential<'a>(
    accounts: &'a serde_json::Map<String, Value>,
    kind: crate::issue_tracker::TrackerKind,
    account_id: Option<&str>,
) -> Option<(String, serde_json::Map<String, Value>)> {
    let entries = accounts
        .get(tracker_kind_str(kind))
        .and_then(Value::as_array)?;
    let entry = entries.iter().find(|entry| {
        let entry_account = entry.get("accountId").and_then(Value::as_str);
        entry_account == account_id
    })?;
    let token = entry.get("token").and_then(Value::as_str)?.to_string();
    let fields = entry
        .get("fields")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Some((token, fields))
}

fn linear_config_for_token(token: &str) -> Result<crate::issue_tracker::LinearConfig, String> {
    let api_url = std::env::var("WORKBENCH_LINEAR_API_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "https://api.linear.app/graphql".to_string());
    crate::issue_tracker::LinearConfig::new(token.to_string(), api_url)
        .map_err(|error| error.to_string())
}

fn jira_config_for_fields(
    fields: &serde_json::Map<String, Value>,
    token: &str,
) -> Result<crate::issue_tracker::JiraConfig, String> {
    let site = fields.get("site").and_then(Value::as_str).unwrap_or_default();
    let email = fields.get("email").and_then(Value::as_str).unwrap_or_default();
    crate::issue_tracker::JiraConfig::new(site.to_string(), email.to_string(), token.to_string())
        .map_err(|error| error.to_string())
}

fn ws_tracker_for_credential(
    kind: crate::issue_tracker::TrackerKind,
    token: &str,
    fields: &serde_json::Map<String, Value>,
) -> Result<WsTracker, String> {
    Ok(match kind {
        crate::issue_tracker::TrackerKind::Linear => {
            WsTracker::Linear(linear_config_for_token(token)?)
        }
        crate::issue_tracker::TrackerKind::Jira => {
            WsTracker::Jira(jira_config_for_fields(fields, token)?)
        }
    })
}

fn env_ws_tracker(
    kind: crate::issue_tracker::TrackerKind,
) -> Result<(crate::issue_tracker::TrackerKind, WsTracker), String> {
    use crate::issue_tracker::{JiraConfig, LinearConfig};
    match kind {
        crate::issue_tracker::TrackerKind::Linear => {
            let config = LinearConfig::from_env()
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Configure the Linear connection on the Workbench host".to_string())?;
            Ok((kind, WsTracker::Linear(config)))
        }
        crate::issue_tracker::TrackerKind::Jira => {
            let config = JiraConfig::from_env()
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Configure the Jira connection on the Workbench host".to_string())?;
            Ok((kind, WsTracker::Jira(config)))
        }
    }
}

/// Resolve the credential for one tracker call: the binding's account
/// for the payload's project when bound, else the first stored account,
/// else the host-env credential (the pre-bindings model).
fn resolve_ws_tracker(
    app: &App,
    payload: &Value,
) -> Result<(crate::issue_tracker::TrackerKind, WsTracker), String> {
    let kind = issue_tracker_kind(payload)?;
    let (accounts, bindings) = load_issue_tracker_store(app)?;
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let binding = project_id.and_then(|pid| bindings.get(pid)).filter(|binding| {
        binding.get("tracker").and_then(Value::as_str) == Some(tracker_kind_str(kind))
    });
    let account_id = binding
        .and_then(|binding| binding.get("accountId").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| {
            payload
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        });
    if let Some(account_id) = account_id {
        return match stored_credential(&accounts, kind, Some(&account_id)) {
            Some((token, fields)) => Ok((kind, ws_tracker_for_credential(kind, &token, &fields)?)),
            None => Err("This account is not saved on the server.".to_string()),
        };
    }
    if let Some((token, fields)) = stored_credential(&accounts, kind, None) {
        return Ok((kind, ws_tracker_for_credential(kind, &token, &fields)?));
    }
    env_ws_tracker(kind)
}

/// Credential resolution for the server-rendered issues panel: the
/// same stored-account → host-env chain the WS methods use (no
/// per-project binding on this surface, so the first stored account
/// wins), mirroring `resolve_ws_tracker` without project binding.
pub(crate) fn resolve_tracker_connection(
    app: &App,
    kind: crate::issue_tracker::TrackerKind,
) -> Result<WsTracker, String> {
    let (accounts, _bindings) = load_issue_tracker_store(app)?;
    if let Some((token, fields)) = stored_credential(&accounts, kind, None) {
        return ws_tracker_for_credential(kind, &token, &fields);
    }
    env_ws_tracker(kind).map(|(_, tracker)| tracker)
}

/// Upstream's `trackerDetail` for the reasons our drivers produce.
fn tracker_detail(error: &crate::issue_tracker::TrackerError) -> String {
    match error.reason {
        crate::issue_tracker::ErrorReason::Unauthenticated => {
            "This tracker has no working credentials.".to_string()
        }
        _ => error.detail.clone(),
    }
}

fn tracker_descriptor(kind: crate::issue_tracker::TrackerKind) -> Value {
    match kind {
        crate::issue_tracker::TrackerKind::Linear => json!({
            "tracker": "linear",
            "displayName": "Linear",
            "host": "linear.app",
            "scopeNoun": "team",
            "credential": {
                "label": "Personal API key",
                "helpUrl": "https://linear.app/settings/account/security",
            },
        }),
        crate::issue_tracker::TrackerKind::Jira => json!({
            "tracker": "jira",
            "displayName": "Jira",
            "host": "atlassian.net",
            "scopeNoun": "project",
            "credential": {
                "label": "API token",
                "helpUrl": "https://id.atlassian.com/manage-profile/security/api-tokens",
                "fields": [
                    { "key": "site", "label": "Site", "placeholder": "yourteam.atlassian.net" },
                    { "key": "email", "label": "Account email", "placeholder": "you@example.com" },
                ],
            },
        }),
    }
}

fn tracker_connection(
    kind: crate::issue_tracker::TrackerKind,
    account_id: Option<&str>,
    connected: bool,
    account: Option<String>,
    detail: Option<String>,
    workspace: Option<String>,
    scopes: Vec<Value>,
    fields: Option<serde_json::Map<String, Value>>,
) -> Value {
    let mut value = tracker_descriptor(kind);
    let object = value.as_object_mut().expect("descriptor object");
    if let Some(account_id) = account_id {
        object.insert("accountId".to_string(), json!(account_id));
    }
    object.insert("connected".to_string(), Value::Bool(connected));
    object.insert("account".to_string(), account.map_or(Value::Null, Value::String));
    object.insert("detail".to_string(), detail.map_or(Value::Null, Value::String));
    if let Some(workspace) = workspace {
        object.insert("workspace".to_string(), Value::String(workspace));
    }
    object.insert("scopes".to_string(), Value::Array(scopes));
    if let Some(fields) = fields {
        object.insert("fields".to_string(), Value::Object(fields));
    }
    value
}

/// Probe one credential and shape upstream's connection status: a
/// refusal is status (`connected: true`, account null, detail set),
/// exactly like upstream's `status()`.
async fn tracker_connection_status(
    kind: crate::issue_tracker::TrackerKind,
    account_id: Option<&str>,
    token: &str,
    fields: &serde_json::Map<String, Value>,
) -> Value {
    use crate::issue_tracker::{jira_probe, linear_probe};
    let probe = match kind {
        crate::issue_tracker::TrackerKind::Linear => match linear_config_for_token(token) {
            Ok(config) => linear_probe(&config).await,
            Err(message) => {
                return tracker_connection(
                    kind,
                    account_id,
                    true,
                    None,
                    Some(message),
                    None,
                    Vec::new(),
                    Some(fields.clone()),
                )
            }
        },
        crate::issue_tracker::TrackerKind::Jira => match jira_config_for_fields(fields, token) {
            Ok(config) => jira_probe(&config).await,
            Err(message) => {
                return tracker_connection(
                    kind,
                    account_id,
                    true,
                    None,
                    Some(message),
                    None,
                    Vec::new(),
                    Some(fields.clone()),
                )
            }
        },
    };
    match probe {
        Ok(probe) => tracker_connection(
            kind,
            account_id,
            true,
            Some(probe.account),
            None,
            probe.workspace,
            probe
                .scopes
                .iter()
                .map(|scope| json!({ "key": scope.key, "name": scope.name }))
                .collect(),
            Some(fields.clone()),
        ),
        Err(error) => tracker_connection(
            kind,
            account_id,
            true,
            None,
            Some(tracker_detail(&error)),
            None,
            Vec::new(),
            Some(fields.clone()),
        ),
    }
}

fn payload_strings(payload: &Value, field: &str) -> Vec<String> {
    payload
        .get(field)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn to_json_value<T: serde::Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| error.to_string())
}

/// Sort-key timestamp for an RFC 3339-ish driver timestamp
/// (`YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM|±HHMM)`); unparseable reads as
/// the oldest instant, like upstream's `Date.parse` NaN handling.
fn issue_list_parse_time(text: &str) -> i64 {
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = (m + 9) % 12;
        let doy = (153 * mp + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return i64::MIN;
    }
    let num = |start: usize, len: usize| -> Option<i64> {
        std::str::from_utf8(bytes.get(start..start + len)?).ok()?.parse().ok()
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        num(0, 4),
        num(5, 2),
        num(8, 2),
        num(11, 2),
        num(14, 2),
        num(17, 2),
    ) else {
        return i64::MIN;
    };
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60
    {
        return i64::MIN;
    }
    let mut rest = &text[19..];
    let mut millis: i64 = 0;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let padded = format!("{digits:0<3}");
            millis = padded[..3].parse().unwrap_or(0);
            rest = &frac[digits.len()..];
        }
    }
    let offset_ms: i64 = match rest {
        "" | "Z" | "z" => 0,
        _ => {
            let (sign, digits_part) = match rest.strip_prefix('+') {
                Some(part) => (1i64, part),
                None => match rest.strip_prefix('-') {
                    Some(part) => (-1i64, part),
                    None => return i64::MIN,
                },
            };
            let cleaned: String = digits_part.chars().filter(|c| *c != ':').collect();
            if cleaned.len() < 2 {
                return i64::MIN;
            }
            let hours: i64 = cleaned[..2].parse().unwrap_or(0);
            let minutes: i64 = if cleaned.len() >= 4 {
                cleaned[2..4].parse().unwrap_or(0)
            } else {
                0
            };
            sign * (hours * 60 + minutes) * 60_000
        }
    };
    let days = days_from_civil(year, month, day);
    (((days * 24 + hour) * 60 + minute) * 60 + second) * 1000 + millis - offset_ms
}

/// Workspace issues listing over project→tracker bindings (upstream
/// `IssueService.list`, standalone-tracker scopes): bound scopes are
/// read once per cursor key, viewers resolve only for narrowed
/// involvement, failures land per-project, and entries merge sorted
/// newest-first across trackers.
async fn issues_list(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{
        Involvement, IssueListInput, IssueListSort, IssueListState, jira_list_issues,
        jira_viewer, linear_list_issues, linear_viewer,
    };
    let state_raw = payload.get("state").and_then(Value::as_str).unwrap_or_default().trim();
    let state = match state_raw {
        "open" => IssueListState::Open,
        "closed" => IssueListState::Closed,
        "all" => IssueListState::All,
        "" => return Err("state required".to_string()),
        other => return Err(format!("invalid issue list state: {other}")),
    };
    let involvement_raw = payload
        .get("involvement")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim();
    let involvement = match involvement_raw {
        "all" => Involvement::All,
        "assigned" => Involvement::Assigned,
        "authored" => Involvement::Authored,
        "mentioned" => Involvement::Mentioned,
        other => return Err(format!("invalid issue involvement: {other}")),
    };
    let sort_raw = payload.get("sort").and_then(Value::as_str).unwrap_or("updated").trim();
    let sort = match sort_raw {
        "updated" => IssueListSort::Updated,
        "created" => IssueListSort::Created,
        other => return Err(format!("invalid issue list sort: {other}")),
    };
    let limit = payload
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let host_filter = payload
        .get("host")
        .and_then(Value::as_str)
        .map(|host| host.trim().to_ascii_lowercase())
        .filter(|host| !host.is_empty());
    let only_project = parse_id(payload.get("projectId"));
    let excluded: Vec<i64> = payload
        .get("excludeProjectIds")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(|item| parse_id(Some(item))).collect())
        .unwrap_or_default();
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let labels = payload_strings(payload, "labels");
    let assignee = payload
        .get("assignee")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let continuing: Option<serde_json::Map<String, Value>> = payload
        .get("cursors")
        .and_then(Value::as_object)
        .cloned();

    let (_accounts, bindings) = load_issue_tracker_store(app)?;
    let projects = app.store.projects().map_err(|error| error.to_string())?;
    // Bound candidates: (project, tracker, accountId, scope) per bound scope.
    #[derive(Clone)]
    struct Candidate {
        project_id: i64,
        project_title: String,
        kind: crate::issue_tracker::TrackerKind,
        account_id: Option<String>,
        scope: String,
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for project in &projects {
        if let Some(only) = only_project {
            if project.id != only {
                continue;
            }
        }
        if excluded.contains(&project.id) {
            continue;
        }
        let Some(binding) = bindings.get(&project.id.to_string()) else {
            continue;
        };
        let kind = match binding.get("tracker").and_then(Value::as_str) {
            Some("linear") => crate::issue_tracker::TrackerKind::Linear,
            Some("jira") => crate::issue_tracker::TrackerKind::Jira,
            _ => continue,
        };
        let account_id = binding
            .get("accountId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let title = if project.name.trim().is_empty() {
            project.path.clone()
        } else {
            project.name.clone()
        };
        let mut scopes = vec![binding
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()];
        if let Some(extra) = binding.get("additionalScopes").and_then(Value::as_array) {
            scopes.extend(extra.iter().filter_map(|item| item.as_str().map(str::to_string)));
        }
        for scope in scopes {
            if scope.trim().is_empty() {
                continue;
            }
            candidates.push(Candidate {
                project_id: project.id,
                project_title: title.clone(),
                kind,
                account_id: account_id.clone(),
                scope,
            });
        }
    }

    // Tracker summaries count every bound project (pre-host-filter),
    // like upstream: trackers name every host so a narrowed client can
    // switch to another.
    let mut tracker_summaries: Vec<Value> = Vec::new();
    for kind in [
        crate::issue_tracker::TrackerKind::Linear,
        crate::issue_tracker::TrackerKind::Jira,
    ] {
        let host = kind.host().to_string();
        let mut project_ids: Vec<i64> = Vec::new();
        for candidate in candidates.iter().filter(|c| c.kind == kind) {
            if !project_ids.contains(&candidate.project_id) {
                project_ids.push(candidate.project_id);
            }
        }
        if project_ids.is_empty() {
            continue;
        }
        let capabilities = match kind {
            crate::issue_tracker::TrackerKind::Linear => {
                crate::issue_tracker::linear_capabilities()
            }
            crate::issue_tracker::TrackerKind::Jira => crate::issue_tracker::jira_capabilities(),
        };
        tracker_summaries.push(json!({
            "tracker": tracker_kind_str(kind),
            "host": host,
            "projectCount": project_ids.len(),
            "capabilities": to_json_value(&capabilities)?,
            "configured": true,
            "detail": Value::Null,
        }));
    }

    // Deduped scopes to read (host-narrowed), one read per cursor key.
    let cursor_key = |candidate: &Candidate| -> String {
        let scope = candidate.scope.trim().to_ascii_lowercase();
        match &candidate.account_id {
            Some(account) => format!("{} {}/{}", candidate.kind.host(), account, scope),
            None => format!("{} {}", candidate.kind.host(), scope),
        }
    };
    let viewer_key = |candidate: &Candidate| -> String {
        match &candidate.account_id {
            Some(account) => format!("{} {}", candidate.kind.host(), account),
            None => candidate.kind.host().to_string(),
        }
    };
    let mut scopes: Vec<Candidate> = Vec::new();
    let mut scope_keys: Vec<String> = Vec::new();
    for candidate in &candidates {
        if let Some(host) = &host_filter {
            if candidate.kind.host() != host {
                continue;
            }
        }
        let key = cursor_key(candidate);
        if !scope_keys.contains(&key) {
            scope_keys.push(key);
            scopes.push(candidate.clone());
        }
    }

    let mut viewers: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut viewer_errors: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if involvement != Involvement::All {
        let mut seen: Vec<String> = Vec::new();
        for candidate in &scopes {
            let key = viewer_key(candidate);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            let payload_for = json!({
                "tracker": tracker_kind_str(candidate.kind),
                "projectId": candidate.project_id.to_string(),
            });
            let resolved = resolve_ws_tracker(app, &payload_for);
            let viewer = match resolved {
                Ok((_, WsTracker::Linear(config))) => linear_viewer(&config).await,
                Ok((_, WsTracker::Jira(config))) => jira_viewer(&config).await,
                Err(message) => {
                    viewer_errors.insert(key, message);
                    continue;
                }
            };
            match viewer {
                Ok(login) => {
                    viewers.insert(key, Value::String(login));
                }
                Err(error) => {
                    viewer_errors.insert(key, tracker_detail(&error));
                }
            }
        }
    }

    let mut entries: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut next_cursors: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut usable_hosts: Vec<&'static str> = Vec::new();
    let mut unusable: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for candidate in &scopes {
        let key = cursor_key(candidate);
        if let Some(continuing) = &continuing {
            if !continuing.contains_key(&key) {
                continue;
            }
        }
        let cursor = continuing
            .as_ref()
            .and_then(|map| map.get(&key))
            .and_then(Value::as_str)
            .map(str::to_string);
        let viewer = viewers.get(&viewer_key(candidate)).and_then(Value::as_str).map(str::to_string);
        if involvement != Involvement::All && viewer.is_none() {
            if let Some(cursor) = &cursor {
                next_cursors.insert(key.clone(), Value::String(cursor.clone()));
            }
            if let Some(detail) = viewer_errors.get(&viewer_key(candidate)) {
                errors.push(json!({
                    "projectId": candidate.project_id.to_string(),
                    "projectTitle": candidate.project_title,
                    "message": detail,
                }));
            }
            continue;
        }
        let payload_for = json!({
            "tracker": tracker_kind_str(candidate.kind),
            "projectId": candidate.project_id.to_string(),
        });
        let resolved = resolve_ws_tracker(app, &payload_for);
        let page = match resolved {
            Ok((_, WsTracker::Linear(config))) => {
                let input = IssueListInput {
                    state,
                    involvement,
                    viewer: viewer.clone(),
                    query: query.clone(),
                    labels: labels.clone(),
                    assignee: assignee.clone(),
                    sort,
                    cursor: cursor.clone(),
                    limit,
                };
                linear_list_issues(&config, &candidate.scope, &input).await
            }
            Ok((_, WsTracker::Jira(config))) => {
                let input = IssueListInput {
                    state,
                    involvement,
                    viewer: viewer.clone(),
                    query: query.clone(),
                    labels: labels.clone(),
                    assignee: assignee.clone(),
                    sort,
                    cursor: cursor.clone(),
                    limit,
                };
                jira_list_issues(&config, &candidate.scope, &input).await
            }
            Err(message) => {
                if let Some(cursor) = &cursor {
                    next_cursors.insert(key.clone(), Value::String(cursor.clone()));
                }
                errors.push(json!({
                    "projectId": candidate.project_id.to_string(),
                    "projectTitle": candidate.project_title,
                    "message": message,
                }));
                continue;
            }
        };
        match page {
            Ok(page) => {
                if !usable_hosts.contains(&candidate.kind.host()) {
                    usable_hosts.push(candidate.kind.host());
                }
                for item in page.items {
                    let mut entry = to_json_value(&item)?;
                    entry["tracker"] = json!(tracker_kind_str(candidate.kind));
                    entry["host"] = json!(candidate.kind.host());
                    entry["scope"] = json!(candidate.scope);
                    entry["projectId"] = json!(candidate.project_id.to_string());
                    entry["projectTitle"] = json!(candidate.project_title);
                    entries.push(entry);
                }
                if let Some(next) = page.next_cursor {
                    next_cursors.insert(key, Value::String(next));
                }
            }
            Err(error) => {
                if let Some(cursor) = &cursor {
                    next_cursors.insert(key.clone(), Value::String(cursor.clone()));
                }
                if error.reason == crate::issue_tracker::ErrorReason::Unauthenticated {
                    unusable.insert(viewer_key(candidate), tracker_detail(&error));
                }
                let forked = candidates
                    .iter()
                    .any(|other| other.project_id == candidate.project_id && other.scope != candidate.scope);
                let title = if forked {
                    format!("{} ({})", candidate.project_title, candidate.scope)
                } else {
                    candidate.project_title.clone()
                };
                errors.push(json!({
                    "projectId": candidate.project_id.to_string(),
                    "projectTitle": title,
                    "message": tracker_detail(&error),
                }));
            }
        }
    }

    // A host is unusable (configured: false) only when every account
    // read for it failed for want of credentials (upstream's rule).
    for summary in tracker_summaries.iter_mut() {
        let host = summary.get("host").and_then(Value::as_str).unwrap_or_default().to_string();
        if usable_hosts.contains(&host.as_str()) {
            continue;
        }
        let mut details: Vec<String> = Vec::new();
        for candidate in scopes.iter().filter(|c| c.kind.host() == host) {
            if let Some(detail) = unusable.get(&viewer_key(candidate)) {
                details.push(detail.clone());
            }
        }
        let account_count = {
            let mut keys: Vec<String> = Vec::new();
            for candidate in scopes.iter().filter(|c| c.kind.host() == host) {
                let key = viewer_key(candidate);
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            keys.len()
        };
        if account_count > 0 && details.len() == account_count {
            summary["configured"] = Value::Bool(false);
            summary["detail"] = json!(details[0]);
        }
    }

    let sort_field = if sort == IssueListSort::Created { "createdAt" } else { "updatedAt" };
    entries.sort_by(|a, b| {
        let a_time = a.get(sort_field).and_then(Value::as_str).map(issue_list_parse_time).unwrap_or(i64::MIN);
        let b_time = b.get(sort_field).and_then(Value::as_str).map(issue_list_parse_time).unwrap_or(i64::MIN);
        b_time
            .cmp(&a_time)
            .then_with(|| {
                b.get(sort_field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .cmp(a.get(sort_field).and_then(Value::as_str).unwrap_or_default())
            })
    });
    Ok(json!({
        "viewers": Value::Object(viewers),
        "trackers": tracker_summaries,
        "entries": entries,
        "errors": errors,
        "nextCursors": Value::Object(next_cursors),
        "scopes": scopes
            .iter()
            .map(|candidate| json!({
                "projectId": candidate.project_id.to_string(),
                "tracker": tracker_kind_str(candidate.kind),
                "host": candidate.kind.host(),
                "scope": candidate.scope,
            }))
            .collect::<Vec<Value>>(),
    }))
}

/// Probe the first (or named) account per tracker for `issueTrackers.list`.
async fn tracker_first_connection(
    app: &App,
    kind: crate::issue_tracker::TrackerKind,
    account_id: Option<&str>,
) -> Value {
    let (accounts, _bindings) = load_issue_tracker_store(app).unwrap_or_default();
    if let Some((token, fields)) = stored_credential(&accounts, kind, account_id) {
        return tracker_connection_status(kind, account_id, &token, &fields).await;
    }
    if account_id.is_none() {
        // Env credential as the de-facto first account (this host's
        // pre-bindings model), probed like a stored one.
        match kind {
            crate::issue_tracker::TrackerKind::Linear => {
                if let Ok(Some(_)) = crate::issue_tracker::LinearConfig::from_env() {
                    let token = std::env::var("WORKBENCH_LINEAR_TOKEN").unwrap_or_default();
                    let fields = serde_json::Map::new();
                    return tracker_connection_status(kind, None, &token, &fields).await;
                }
            }
            crate::issue_tracker::TrackerKind::Jira => {
                if let Ok(Some(_)) = crate::issue_tracker::JiraConfig::from_env() {
                    let mut fields = serde_json::Map::new();
                    fields.insert(
                        "site".to_string(),
                        Value::String(std::env::var("WORKBENCH_JIRA_BASE_URL").unwrap_or_default()),
                    );
                    fields.insert(
                        "email".to_string(),
                        Value::String(std::env::var("WORKBENCH_JIRA_EMAIL").unwrap_or_default()),
                    );
                    let token = std::env::var("WORKBENCH_JIRA_TOKEN").unwrap_or_default();
                    return tracker_connection_status(kind, None, &token, &fields).await;
                }
            }
        }
    }
    tracker_connection(kind, account_id, false, None, None, None, Vec::new(), None)
}

async fn issue_trackers_list(app: &App) -> Result<Value, String> {
    let (accounts, bindings) = load_issue_tracker_store(app)?;
    let mut trackers = Vec::new();
    for kind in [
        crate::issue_tracker::TrackerKind::Linear,
        crate::issue_tracker::TrackerKind::Jira,
    ] {
        trackers.push(tracker_first_connection(app, kind, None).await);
    }
    let mut accounts_out: Vec<Value> = Vec::new();
    for (kind_str, kind) in [
        ("linear", crate::issue_tracker::TrackerKind::Linear),
        ("jira", crate::issue_tracker::TrackerKind::Jira),
    ] {
        if let Some(entries) = accounts.get(kind_str).and_then(Value::as_array) {
            for entry in entries {
                let Some(account_id) = entry.get("accountId").and_then(Value::as_str) else {
                    continue;
                };
                accounts_out.push(tracker_first_connection(app, kind, Some(account_id)).await);
            }
        }
    }
    let mut first_bindings = serde_json::Map::new();
    let mut account_bindings = serde_json::Map::new();
    for (project_id, binding) in &bindings {
        if binding.get("accountId").is_some_and(|v| !v.is_null()) {
            account_bindings.insert(project_id.clone(), binding.clone());
        } else {
            first_bindings.insert(project_id.clone(), binding.clone());
        }
    }
    Ok(json!({
        "trackers": trackers,
        "accounts": accounts_out,
        "bindings": Value::Object(first_bindings),
        "accountBindings": Value::Object(account_bindings),
    }))
}

async fn issue_trackers_connect(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::TrackerKind;
    let kind = issue_tracker_kind(payload).map_err(|_| {
        "This server has no such issue tracker.".to_string()
    })?;
    let add_account = payload.get("addAccount") == Some(&Value::Bool(true));
    let account_id_raw = payload
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let token_value = payload.get("token");
    let token = match token_value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Null) | None => None,
        Some(_) => return Err("token must be a string or null".to_string()),
    };
    let (mut accounts, mut bindings) = load_issue_tracker_store(app)?;
    let kind_str = tracker_kind_str(kind).to_string();
    if token.is_none() {
        if add_account {
            return Err("A new account needs a credential.".to_string());
        }
        // Disconnect: drop the named (or first) account and its bindings.
        if let Some(entries) = accounts.get_mut(&kind_str).and_then(Value::as_array_mut) {
            entries.retain(|entry| {
                entry.get("accountId").and_then(Value::as_str) != account_id_raw.as_deref()
            });
        }
        let kept: serde_json::Map<String, Value> = bindings
            .iter()
            .filter(|(_, binding)| {
                !(binding.get("tracker").and_then(Value::as_str) == Some(kind_str.as_str())
                    && binding.get("accountId").and_then(Value::as_str) == account_id_raw.as_deref())
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        bindings = kept;
        save_issue_tracker_store(app, ISSUE_BINDINGS_KEY, Value::Object(bindings))?;
        save_issue_tracker_store(app, ISSUE_ACCOUNTS_KEY, Value::Object(accounts))?;
        return Ok(tracker_connection(
            kind,
            account_id_raw.as_deref(),
            false,
            None,
            None,
            None,
            Vec::new(),
            None,
        ));
    }
    let token = token.expect("token present");
    // Required credential fields per tracker (upstream descriptors).
    let required_fields: &[(&str, &str)] = match kind {
        TrackerKind::Linear => &[],
        TrackerKind::Jira => &[("site", "Site"), ("email", "Account email")],
    };
    let input_fields = payload.get("fields").and_then(Value::as_object);
    let mut fields = serde_json::Map::new();
    for (key, label) in required_fields {
        let value = input_fields
            .and_then(|map| map.get(*key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty());
        match value {
            Some(value) => {
                fields.insert(key.to_string(), Value::String(value.to_string()));
            }
            None => {
                let display = match kind {
                    TrackerKind::Linear => "Linear",
                    TrackerKind::Jira => "Jira",
                };
                return Err(format!("{display} needs its {} too.", label.to_lowercase()));
            }
        }
    }
    // Probe before storing (upstream asks the tracker first).
    let status = tracker_connection_status(kind, account_id_raw.as_deref(), &token, &fields).await;
    if status.get("account").is_none_or(Value::is_null) {
        let detail = status
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("This tracker has no working credentials.")
            .to_string();
        return Err(detail);
    }
    let target_account: Option<String> = if add_account {
        Some(crate::server::random_hex::<16>().map_err(|error| error.to_string())?)
    } else if let Some(account_id) = &account_id_raw {
        let exists = accounts
            .get(&kind_str)
            .and_then(Value::as_array)
            .is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.get("accountId").and_then(Value::as_str) == Some(account_id.as_str()))
            });
        if !exists {
            return Err("This account is not saved on the server.".to_string());
        }
        Some(account_id.clone())
    } else {
        None
    };
    // The same credential must not be held by two accounts.
    if let Some(entries) = accounts.get(&kind_str).and_then(Value::as_array) {
        for entry in entries {
            if entry.get("accountId").and_then(Value::as_str) == target_account.as_deref() {
                continue;
            }
            let same_token = entry.get("token").and_then(Value::as_str) == Some(token.as_str());
            let same_fields = entry.get("fields").and_then(Value::as_object) == Some(&fields);
            if same_token && same_fields {
                return Err("This credential is already connected as another account.".to_string());
            }
        }
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let now = iso_utc(now_ms);
    let entries = accounts
        .entry(kind_str.clone())
        .or_insert_with(|| Value::Array(Vec::new()));
    let entries = entries.as_array_mut().expect("account entries array");
    if let Some(existing) = entries
        .iter_mut()
        .find(|entry| entry.get("accountId").and_then(Value::as_str) == target_account.as_deref())
    {
        existing["token"] = Value::String(token.clone());
        existing["fields"] = Value::Object(fields.clone());
    } else {
        entries.push(json!({
            "accountId": target_account,
            "createdAt": now,
            "token": token,
            "fields": fields,
        }));
    }
    save_issue_tracker_store(app, ISSUE_ACCOUNTS_KEY, Value::Object(accounts))?;
    let mut status = status;
    if let Some(account_id) = &target_account {
        status["accountId"] = Value::String(account_id.clone());
    }
    Ok(status)
}

fn issue_trackers_bind_project(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = payload
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "projectId required".to_string())?
        .to_string();
    let named_account = payload
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let (_accounts, mut bindings) = load_issue_tracker_store(app)?;
    match payload.get("binding") {
        Some(Value::Null) | None => {
            let current_account = bindings
                .get(&project_id)
                .and_then(|binding| binding.get("accountId").and_then(Value::as_str))
                .map(str::to_string);
            if current_account != named_account {
                // An unbind not naming the bound account leaves it alone
                // (upstream's older-client guard).
                if bindings.contains_key(&project_id) && named_account.is_some() {
                    return Ok(Value::Null);
                }
            }
            if bindings.remove(&project_id).is_some() {
                save_issue_tracker_store(app, ISSUE_BINDINGS_KEY, Value::Object(bindings))?;
            }
            Ok(Value::Null)
        }
        Some(binding) => {
            let kind = issue_tracker_kind(binding).map_err(|_| {
                "This server has no such issue tracker.".to_string()
            })?;
            let scope = binding
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if scope.is_empty() {
                return Err("binding scope required".to_string());
            }
            let account_id = binding
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string);
            if let Some(account_id) = &account_id {
                let (accounts, _) = load_issue_tracker_store(app)?;
                let exists = accounts
                    .get(tracker_kind_str(kind))
                    .and_then(Value::as_array)
                    .is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry.get("accountId").and_then(Value::as_str)
                                == Some(account_id.as_str())
                        })
                    });
                if !exists {
                    return Err("This account is not saved on the server.".to_string());
                }
            }
            let mut normalized = serde_json::Map::new();
            normalized.insert("tracker".to_string(), json!(tracker_kind_str(kind)));
            if let Some(account_id) = account_id {
                normalized.insert("accountId".to_string(), Value::String(account_id));
            }
            normalized.insert("scope".to_string(), Value::String(scope));
            let additional: Vec<Value> = binding
                .get("additionalScopes")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|text| text.trim())
                        .filter(|text| !text.is_empty())
                        .map(|text| Value::String(text.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if additional.len() > 250 {
                return Err("too many additional scopes".to_string());
            }
            if !additional.is_empty() {
                normalized.insert("additionalScopes".to_string(), Value::Array(additional));
            }
            bindings.insert(project_id, Value::Object(normalized));
            save_issue_tracker_store(app, ISSUE_BINDINGS_KEY, Value::Object(bindings))?;
            Ok(Value::Null)
        }
    }
}

async fn issues_detail(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{jira_get_issue, linear_get_issue};
    let project_raw = payload
        .get("projectId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if project_raw.is_empty() {
        return Err("projectId required".to_string());
    }
    let key = payload_str(payload, "key")?.to_string();
    let detail = match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_get_issue(&config, &key)
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => jira_get_issue(&config, &key)
            .await
            .map_err(|error| error.to_string())?,
    };
    let mut value = to_json_value(&detail)?;
    let title = parse_id(Some(&json!(project_raw.clone())))
        .and_then(|id| app.store.project(id).ok().flatten())
        .map(|project| {
            if project.name.trim().is_empty() {
                project.path.clone()
            } else {
                project.name.clone()
            }
        })
        .unwrap_or_else(|| "Project".to_string());
    value["projectId"] = json!(project_raw);
    value["projectTitle"] = json!(title);
    value["writable"] = json!(true);
    Ok(value)
}

async fn issues_comments(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{jira_list_comments, linear_list_comments};
    let key = payload_str(payload, "key")?.to_string();
    let cursor = payload_str(payload, "cursor")?.to_string();
    let page = match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_list_comments(&config, &key, Some(&cursor))
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => jira_list_comments(&config, &key, Some(&cursor))
            .await
            .map_err(|error| error.to_string())?,
    };
    to_json_value(&page)
}

async fn issues_create(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{jira_create_issue, linear_create_issue};
    let scope = payload_str(payload, "scope")?.to_string();
    let title = payload_str(payload, "title")?.to_string();
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let labels = payload_strings(payload, "labels");
    let assignees = payload_strings(payload, "assignees");
    let created = match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => {
            linear_create_issue(&config, &scope, &title, &body, &labels, &assignees)
                .await
                .map_err(|error| error.to_string())?
        }
        (_, WsTracker::Jira(config)) => {
            jira_create_issue(&config, &scope, &title, &body, &labels, &assignees, None)
                .await
                .map_err(|error| error.to_string())?
        }
    };
    to_json_value(&created)
}

async fn issues_comment(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{CommentAudience, jira_add_comment, linear_create_comment};
    let scope = payload_str(payload, "scope")?.to_string();
    let key = payload_str(payload, "key")?.to_string();
    let body = payload_str(payload, "body")?.to_string();
    let audience: Option<CommentAudience> = match payload.get("audience") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            serde_json::from_value(raw.clone()).map_err(|error| error.to_string())?,
        ),
    };
    match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_create_comment(&config, &scope, &key, &body)
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => {
            jira_add_comment(&config, &scope, &key, &body, audience)
                .await
                .map_err(|error| error.to_string())?
        }
    };
    Ok(Value::Null)
}

async fn issues_update(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{IssueUpdatePatch, jira_update_issue, linear_update_issue};
    let scope = payload_str(payload, "scope")?.to_string();
    let key = payload_str(payload, "key")?.to_string();
    let optional = |field: &str| {
        payload
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let patch = IssueUpdatePatch {
        title: optional("title"),
        body: optional("body"),
        labels: payload.get("labels").is_some().then(|| payload_strings(payload, "labels")),
        assignees: payload
            .get("assignees")
            .is_some()
            .then(|| payload_strings(payload, "assignees")),
    };
    if patch.title.is_none()
        && patch.body.is_none()
        && patch.labels.is_none()
        && patch.assignees.is_none()
    {
        return Err("nothing to update".to_string());
    }
    match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_update_issue(&config, &scope, &key, &patch)
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => jira_update_issue(&config, &scope, &key, &patch)
            .await
            .map_err(|error| error.to_string())?,
    };
    Ok(Value::Null)
}

async fn issues_set_state(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{jira_set_state, linear_set_state};
    let scope = payload_str(payload, "scope")?.to_string();
    let key = payload_str(payload, "key")?.to_string();
    let state = payload_str(payload, "state")?.to_string();
    match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_set_state(&config, &scope, &key, &state)
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => jira_set_state(&config, &scope, &key, &state)
            .await
            .map_err(|error| error.to_string())?,
    };
    Ok(Value::Null)
}

async fn issues_react(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{ReactionContent, linear_set_reaction};
    let scope = payload_str(payload, "scope")?.to_string();
    let key = payload_str(payload, "key")?.to_string();
    let subject_id = payload
        .get("subjectId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let content: ReactionContent = serde_json::from_value(
        payload
            .get("content")
            .cloned()
            .ok_or_else(|| "content required".to_string())?,
    )
    .map_err(|error| error.to_string())?;
    let reacted = payload.get("reacted") == Some(&Value::Bool(true));
    match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => {
            linear_set_reaction(&config, &scope, &key, subject_id.as_deref(), content, reacted)
                .await
                .map_err(|error| error.to_string())?
        }
        (_, WsTracker::Jira(_)) => {
            return Err("unsupported tracker kind: jira".to_string());
        }
    };
    Ok(Value::Null)
}

async fn issues_templates(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::linear_templates;
    let scope = payload_str(payload, "scope")?.to_string();
    match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => {
            let list = linear_templates(&config, &scope)
                .await
                .map_err(|error| error.to_string())?;
            to_json_value(&list)
        }
        // Upstream's Jira driver declares no templates capability, so the
        // service refuses with this operation detail.
        (_, WsTracker::Jira(_)) => {
            Err("This tracker does not support issue templates.".to_string())
        }
    }
}

async fn issues_candidates(app: &App, payload: &Value) -> Result<Value, String> {
    use crate::issue_tracker::{jira_candidates, linear_candidates};
    let scope = payload_str(payload, "scope")?.to_string();
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(str::to_string);
    let candidates = match resolve_ws_tracker(app, payload)? {
        (_, WsTracker::Linear(config)) => linear_candidates(&config, &scope)
            .await
            .map_err(|error| error.to_string())?,
        (_, WsTracker::Jira(config)) => {
            jira_candidates(&config, &scope, query.as_deref())
                .await
                .map_err(|error| error.to_string())?
        }
    };
    to_json_value(&candidates)
}

fn issues_linked_threads(app: &App, payload: &Value) -> Result<Value, String> {
    let tracker = payload
        .get("tracker")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let scope = payload_str(payload, "scope")?.to_string();
    let key = payload_str(payload, "key")?.to_string();
    let host_filter = payload
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(|h| h.to_ascii_lowercase());
    let mut threads = Vec::new();
    for archived in [false, true] {
        for thread in app
            .store
            .threads(archived)
            .map_err(|error| error.to_string())?
        {
            let Ok(Some(snapshot)) = app.store.snapshot(thread.id) else {
                continue;
            };
            if snapshot.issues.iter().any(|issue| {
                if !(issue.tracker == tracker && issue.scope == scope && issue.key == key) {
                    return false;
                }
                match &host_filter {
                    None => true,
                    Some(want) => {
                        let effective = if issue.host.trim().is_empty() {
                            if issue.tracker == "linear" { "linear.app" } else { "" }
                        } else {
                            issue.host.trim()
                        };
                        effective.eq_ignore_ascii_case(want)
                    }
                }
            }) {
                let updated = snapshot.messages.last().map_or(0, |m| m.created_at);
                threads.push(json!({
                    "id": thread.id.to_string(),
                    "projectId": thread.project_id.to_string(),
                    "title": thread_title(&thread),
                    "archivedAt": if thread.archived { json!(iso_utc(updated)) } else { Value::Null },
                    "settled": thread.status != "running",
                }));
            }
        }
    }
    Ok(json!({ "threads": threads }))
}

fn path_executable(name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let candidate = dir.join(name);
        let Ok(meta) = std::fs::metadata(&candidate) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    })
}

/// `<tool> --version` first line, best-effort (local CLIs answer
/// immediately; a missing or failing binary yields `None`).
fn probe_version(binary: &str) -> Option<String> {
    let output = std::process::Command::new(binary)
        .arg("--version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    text.lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
}

fn env_first(names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn auth_unknown() -> Value {
    json!({ "status": "unknown", "account": null, "host": null, "detail": null })
}

async fn probe_http_auth(
    url: &str,
    host: &str,
    build: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Value {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let Ok(client) = client else {
        return auth_unknown();
    };
    let response = build(client.get(url)).send().await;
    match response {
        Ok(response) if response.status().is_success() => {
            let body = response.json::<Value>().await.unwrap_or(Value::Null);
            let account = body
                .get("username")
                .or_else(|| body.get("login"))
                .or_else(|| body.get("nickname"))
                .or_else(|| body.get("displayName"))
                .and_then(Value::as_str)
                .map(str::to_string);
            json!({
                "status": "authenticated",
                "account": account,
                "host": host,
                "detail": null,
            })
        }
        Ok(response) if response.status().as_u16() == 401 || response.status().as_u16() == 403 => {
            json!({
                "status": "unauthenticated",
                "account": null,
                "host": host,
                "detail": format!("host refused the configured credential (HTTP {})", response.status().as_u16()),
            })
        }
        _ => auth_unknown(),
    }
}

pub(crate) async fn discover_source_control_async() -> Value {
    let git_available = path_executable("git");
    let gh_available = path_executable("gh");
    let jj_available = path_executable("jj");
    let provider_item = |kind: &str,
                         label: &str,
                         executable: Option<&str>,
                         available: bool,
                         version: Option<String>,
                         install_hint: &str,
                         auth: Value|
     -> Value {
        let mut item = json!({
            "kind": kind,
            "label": label,
            "status": if available { "available" } else { "missing" },
            "version": version,
            "installHint": install_hint,
            "detail": null,
            "auth": auth,
        });
        if let Some(executable) = executable {
            item["executable"] = json!(executable);
        }
        item
    };
    // GitHub: `gh auth status` probe (binary via WORKBENCH_GH_BIN).
    let gh_override = std::env::var_os("WORKBENCH_GH_BIN").filter(|v| !v.is_empty());
    let gh_usable = gh_available
        || gh_override
            .as_deref()
            .is_some_and(|value| std::path::Path::new(value).exists());
    let github_auth = if gh_usable {
        let mut command = std::process::Command::new(
            gh_override.as_deref().unwrap_or_else(|| std::ffi::OsStr::new("gh")),
        );
        command.args(["auth", "status", "--hostname", "github.com"]);
        match command.output() {
            Ok(output) => {
                let text = String::from_utf8_lossy(&output.stdout).into_owned()
                    + &String::from_utf8_lossy(&output.stderr);
                let account = text.lines().find_map(|line| {
                    line.split("account ")
                        .nth(1)
                        .map(|rest| rest.split_whitespace().next().unwrap_or_default().to_string())
                        .filter(|account| !account.is_empty())
                });
                if output.status.success() {
                    json!({
                        "status": "authenticated",
                        "account": account.clone(),
                        "host": "github.com",
                        "detail": null,
                        "accounts": [{
                            "host": "github.com",
                            "account": account,
                            "active": true,
                            "authenticated": true,
                        }],
                    })
                } else {
                    json!({
                        "status": "unauthenticated",
                        "account": null,
                        "host": "github.com",
                        "detail": "gh is not signed in to github.com",
                    })
                }
            }
            Err(_) => auth_unknown(),
        }
    } else {
        auth_unknown()
    };
    // REST token probes for the token-based forges.
    let gitlab_auth = match env_first(&[
        "WORKBENCH_GITLAB_TOKEN__GITLAB_COM",
        "WORKBENCH_GITLAB_TOKEN",
        "GITLAB_TOKEN",
    ]) {
        Some(token) => {
            let base = env_first(&["WORKBENCH_GITLAB_API_BASE_URL"])
                .unwrap_or_else(|| "https://gitlab.com/api/v4".to_string());
            probe_http_auth(
                &format!("{}/user", base.trim_end_matches('/')),
                "gitlab.com",
                |request| request.header("PRIVATE-TOKEN", token),
            )
            .await
        }
        None => auth_unknown(),
    };
    let forgejo_auth = match env_first(&[
        "WORKBENCH_FORGEJO_TOKEN__CODEBERG_ORG",
        "WORKBENCH_FORGEJO_TOKEN",
        "FORGEJO_TOKEN",
    ]) {
        Some(token) => {
            let base = env_first(&["WORKBENCH_FORGEJO_API_BASE_URL"])
                .unwrap_or_else(|| "https://codeberg.org/api/v1".to_string());
            probe_http_auth(
                &format!("{}/user", base.trim_end_matches('/')),
                "codeberg.org",
                |request| request.header("Authorization", format!("token {token}")),
            )
            .await
        }
        None => auth_unknown(),
    };
    let bitbucket_auth = {
        let email = env_first(&["WORKBENCH_BITBUCKET_EMAIL"]);
        let token = env_first(&[
            "WORKBENCH_BITBUCKET_API_TOKEN",
            "WORKBENCH_BITBUCKET_TOKEN",
            "BITBUCKET_TOKEN",
        ]);
        match (email, token) {
            (Some(email), Some(token)) => {
                let base = env_first(&["WORKBENCH_BITBUCKET_API_BASE_URL"])
                    .unwrap_or_else(|| "https://api.bitbucket.org/2.0".to_string());
                probe_http_auth(
                    &format!("{}/user", base.trim_end_matches('/')),
                    "bitbucket.org",
                    |request| request.basic_auth(email, Some(token)),
                )
                .await
            }
            _ => auth_unknown(),
        }
    };
    let azure_auth = match env_first(&[
        "WORKBENCH_AZURE_DEVOPS_TOKEN",
        "AZURE_DEVOPS_PAT",
        "AZURE_DEVOPS_EXT_PAT",
    ]) {
        Some(token) => {
            let base = env_first(&["WORKBENCH_AZURE_DEVOPS_BASE_URL"])
                .unwrap_or_else(|| "https://app.vssps.visualstudio.com".to_string());
            probe_http_auth(
                &format!(
                    "{}/_apis/profile/profiles/me?api-version=7.2",
                    base.trim_end_matches('/')
                ),
                "dev.azure.com",
                |request| request.basic_auth("", Some(token)),
            )
            .await
        }
        None => auth_unknown(),
    };
    let gitcafe_available = env_first(&[
        "WORKBENCH_GITCAFE_TOKEN",
        "CAFE_TOKEN",
    ])
    .is_some()
        || std::env::vars().any(|(key, _)| key.starts_with("WORKBENCH_GITCAFE_TOKEN__"));
    let mut discovery = json!({
        "versionControlSystems": [
            {
                "kind": "git",
                "implemented": true,
                "label": "Git",
                "executable": "git",
                "status": if git_available { "available" } else { "missing" },
                "version": probe_version("git"),
                "installHint": "Install Git and make sure `git` is on PATH.",
                "detail": null,
            },
            {
                "kind": "jj",
                "implemented": false,
                "label": "Jujutsu",
                "executable": "jj",
                "status": if jj_available { "available" } else { "missing" },
                "version": jj_available.then(|| probe_version("jj")).flatten(),
                "installHint": "Install Jujutsu (jj) and make sure `jj` is on PATH.",
                "detail": null,
            },
        ],
        "sourceControlProviders": [
            provider_item("github", "GitHub", Some("gh"), gh_usable,
                gh_usable.then(|| probe_version(gh_override.as_deref().map(|v| v.to_string_lossy().into_owned()).as_deref().unwrap_or("gh"))).flatten(),
                "Install the GitHub CLI (gh) and run `gh auth login`.", github_auth),
            provider_item("cursor-origin", "Cursor Origin", Some("origin"),
                path_executable("origin")
                    || std::env::var_os("WORKBENCH_ORIGIN_BIN").is_some_and(|v| !v.is_empty()),
                None,
                crate::cursor_origin::INSTALL_HINT, auth_unknown()),
            provider_item("gitlab", "GitLab", None, true, None,
                "Set WORKBENCH_GITLAB_TOKEN (or a host-scoped variant) on the host.",
                gitlab_auth),
            provider_item("forgejo", "Forgejo", None, true, None,
                "Set WORKBENCH_FORGEJO_TOKEN (or a host-scoped variant) on the host.",
                forgejo_auth),
            provider_item("bitbucket", "Bitbucket", None, true, None,
                "Set WORKBENCH_BITBUCKET_TOKEN (or a host-scoped variant) on the host.",
                bitbucket_auth),
            provider_item("azure-devops", "Azure DevOps", None, true, None,
                "Set AZURE_DEVOPS_PAT (or a host-scoped variant) on the host.",
                azure_auth),
            provider_item("gitcafe", "GitCafe", None, gitcafe_available, None,
                "Set WORKBENCH_GITCAFE_TOKEN (or a host-scoped variant) on the host.",
                auth_unknown()),
        ],
    });
    if crate::tanstack_source::enabled()
        && let Some(providers) = discovery["sourceControlProviders"].as_array_mut()
    {
        providers.push(provider_item(
            crate::tanstack_source::KIND,
            "TanStack Source",
            Some("src"),
            path_executable("src") || crate::tanstack_source::has_token(),
            None,
            crate::tanstack_source::INSTALL_HINT,
            auth_unknown(),
        ));
    }
    discovery
}

fn usage_pricing_value() -> Value {
    json!({
        "status": "unavailable",
        "source": "none",
        "fetchedAt": null,
        "knownModels": 0,
    })
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn parse_usage_day(text: &str) -> Option<i64> {
    let mut parts = text.split('-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

/// Fixed-offset zone parsing (`UTC`, `UTC+05:30`, `UTC-8`); named IANA
/// zones fall back to UTC (no tz database in this build).
fn tz_offset_ms(tz: &str) -> i64 {
    let rest = tz.strip_prefix("UTC").unwrap_or(tz);
    if rest.is_empty() {
        return 0;
    }
    let (sign, rest) = match rest.strip_prefix('-') {
        Some(r) => (-1i64, r),
        None => (1i64, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let (hours, minutes) = match rest.split_once(':') {
        Some((h, m)) => (h.parse::<i64>().unwrap_or(0), m.parse::<i64>().unwrap_or(0)),
        None => (rest.parse::<i64>().unwrap_or(0), 0),
    };
    sign * (hours * 3600 + minutes * 60) * 1000
}

fn usage_provider_kind(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Some("claude"),
        "codex" | "codex-app" => Some("codex"),
        "grok" => Some("grok"),
        "cursor" | "cursor-origin" => Some("cursor"),
        "opencode" => Some("opencode"),
        "antigravity" | "agy" => Some("antigravity"),
        "pi" => Some("pi"),
        "muse" => Some("muse"),
        _ => None,
    }
}

fn fnv1a_hex(parts: &[String]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn usage_summary(app: &App, payload: &Value) -> Result<Value, String> {
    let started = std::time::Instant::now();
    let day_ok = |field: &str| -> Result<String, String> {
        let raw = payload_str(payload, field)?;
        let valid = raw.len() == 10
            && raw.bytes().enumerate().all(|(i, b)| {
                if i == 4 || i == 7 {
                    b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            });
        if valid {
            Ok(raw.to_string())
        } else {
            Err(format!("{field} must be a YYYY-MM-DD day"))
        }
    };
    let since_day_text = day_ok("sinceDay")?;
    let until_day_text = day_ok("untilDay")?;
    let since_days = parse_usage_day(&since_day_text)
        .ok_or_else(|| "sinceDay must be a YYYY-MM-DD day".to_string())?;
    let until_days = parse_usage_day(&until_day_text)
        .ok_or_else(|| "untilDay must be a YYYY-MM-DD day".to_string())?;
    let time_zone = payload
        .get("timeZone")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|tz| !tz.is_empty())
        .unwrap_or("UTC")
        .to_string();
    let offset_ms = tz_offset_ms(&time_zone);
    let window_since = since_days * 86_400_000 - offset_ms;
    let window_until_excl = (until_days + 1) * 86_400_000 - offset_ms;
    let since_time_ms = payload
        .get("sinceTime")
        .and_then(Value::as_str)
        .and_then(crate::wf_js::parse_iso_ms);
    let until_time_ms = payload
        .get("untilTime")
        .and_then(Value::as_str)
        .and_then(crate::wf_js::parse_iso_ms);
    // Retention: upstream prunes scan history beyond
    // `usageHistoryRetentionDays` (default 92; "unlimited" disables).
    let retention_days: Option<i64> = {
        let settings = merged_server_settings(app).unwrap_or(Value::Null);
        match settings.get("usageHistoryRetentionDays") {
            Some(Value::String(text)) if text == "unlimited" => None,
            Some(Value::Number(n)) => n.as_i64().map(|d| (d * 86_400_000).max(0)),
            _ => Some(92 * 86_400_000),
        }
    };
    let retention_cutoff = retention_days.map(|span| now_millis() - span);
    let query_since = match (retention_cutoff, since_time_ms) {
        (Some(cutoff), Some(since)) => cutoff.max(since).max(window_since),
        (Some(cutoff), None) => cutoff.max(window_since),
        (None, Some(since)) => since.max(window_since),
        (None, None) => window_since,
    };
    let query_until = match until_time_ms {
        Some(until) => until.min(window_until_excl - 1),
        None => window_until_excl - 1,
    };
    let mut records = if query_until >= query_since {
        app.store
            .usage_records_between(query_since, query_until)
            .map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    if let Some(cutoff) = retention_cutoff {
        records.retain(|r| r.recorded_at_ms >= cutoff);
    }
    records.retain(|r| {
        r.recorded_at_ms >= window_since && r.recorded_at_ms < window_until_excl
    });
    let hour_resolution = payload.get("resolution").and_then(Value::as_str) == Some("hour");
    let model_filter = payload.get("modelFilter").cloned();
    let selector_matches = |record: &crate::store::UsageRecord, kind: &str, model: &str, list: &Value| -> bool {
        let _ = record;
        list.as_array().is_some_and(|selectors| {
            selectors.iter().any(|sel| {
                let provider_ok = sel
                    .get("provider")
                    .and_then(Value::as_str)
                    .is_none_or(|p| p == kind);
                let model_ok = sel
                    .get("model")
                    .and_then(Value::as_str)
                    .is_none_or(|m| m == model);
                provider_ok && model_ok
            })
        })
    };
    #[derive(Default)]
    struct Agg {
        uncached: i64,
        cached: i64,
        creation: i64,
        output: i64,
        reasoning: i64,
        records: i64,
        sessions: std::collections::HashSet<i64>,
    }
    let mut buckets_map: std::collections::BTreeMap<(String, i64, String, String), Agg> =
        Default::default();
    let mut source_sessions: std::collections::HashMap<String, (i64, std::collections::HashSet<i64>)> =
        Default::default();
    for record in &records {
        let Some(kind) = usage_provider_kind(&record.provider) else {
            continue;
        };
        let source = source_sessions.entry(kind.to_string()).or_default();
        source.0 += 1;
        source.1.insert(record.thread_id);
        if let Some(filter) = &model_filter {
            let model_name = record.model.as_deref().unwrap_or("unknown");
            let included = filter
                .get("include")
                .is_none_or(|list| selector_matches(record, kind, model_name, list));
            let excluded = filter
                .get("exclude")
                .is_some_and(|list| selector_matches(record, kind, model_name, list));
            if !included || excluded {
                continue;
            }
        }
        let shifted = record.recorded_at_ms + offset_ms;
        let day_index = shifted.div_euclid(86_400_000);
        let (y, m, d) = civil_from_days(day_index);
        let day = format!("{y:04}-{m:02}-{d:02}");
        let hour_start_ms = if hour_resolution {
            shifted.div_euclid(3_600_000) * 3_600_000 - offset_ms
        } else {
            0
        };
        let model = record
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let agg = buckets_map
            .entry((day, hour_start_ms, kind.to_string(), model))
            .or_default();
        agg.uncached += record.uncached_input_tokens.max(0);
        agg.cached += record.cached_input_tokens.max(0);
        agg.creation += record.cache_creation_tokens.max(0);
        agg.output += record.output_tokens.max(0);
        agg.reasoning += record.reasoning_tokens.max(0);
        agg.records += 1;
        agg.sessions.insert(record.thread_id);
    }
    let mut buckets: Vec<Value> = buckets_map
        .into_iter()
        .map(|((day, hour_start_ms, provider, model), agg)| {
            let all_tokens = agg.uncached + agg.cached + agg.creation + agg.output + agg.reasoning;
            let mut bucket = json!({
                "day": day,
                "provider": provider,
                "model": model,
                "totals": {
                    "uncachedInputTokens": agg.uncached,
                    "cachedInputTokens": agg.cached,
                    "cacheCreationTokens": agg.creation,
                    "outputTokens": agg.output,
                    "reasoningTokens": agg.reasoning,
                },
                "costUsd": 0.0,
                "cacheSavingsUsd": 0.0,
                "costSource": "unpriced",
                "records": agg.records,
                "unpricedRecords": agg.records,
                "unpricedTokens": all_tokens.max(0),
                "sessions": agg.sessions.len(),
            });
            if hour_resolution {
                bucket["hourStart"] = json!(iso_utc(hour_start_ms / 1000));
            }
            bucket
        })
        .collect();
    buckets.sort_by(|a, b| {
        a["day"]
            .as_str()
            .cmp(&b["day"].as_str())
            .then_with(|| a["provider"].as_str().cmp(&b["provider"].as_str()))
            .then_with(|| a["model"].as_str().cmp(&b["model"].as_str()))
    });
    let revision = fnv1a_hex(
        &buckets
            .iter()
            .map(|b| b.to_string())
            .collect::<Vec<_>>(),
    );
    let not_modified = payload
        .get("ifRevision")
        .and_then(Value::as_str)
        .is_some_and(|rev| rev == revision);
    let home_path = data_base(app).to_string_lossy().into_owned();
    let sources: Vec<Value> = source_sessions
        .into_iter()
        .map(|(provider, (count, sessions))| {
            json!({
                "fingerprint": {
                    "hostId": "local",
                    "provider": provider,
                    "resolvedHomePath": home_path,
                    "volumeId": "",
                },
                "status": "ok",
                "scannedFiles": count,
                "skippedFiles": 0,
                "malformedRecords": 0,
                "distinctSessions": sessions.len(),
                "message": Value::Null,
            })
        })
        .collect();
    let mut result = json!({
        "contractVersion": 6,
        "readAt": now_iso(),
        "timeZone": time_zone,
        "sinceDay": since_day_text,
        "untilDay": until_day_text,
        "buckets": if not_modified { Vec::new() } else { buckets },
        "sources": sources,
        "pricing": usage_pricing_value(),
        "scanDurationMs": started.elapsed().as_millis() as u64,
        "revision": revision,
    });
    if let Some(filter) = model_filter {
        result["modelFilter"] = filter;
    }
    if not_modified {
        result["notModified"] = json!(true);
    }
    Ok(result)
}

async fn lookup_tanstack_source(repository: &str) -> Result<Value, String> {
    let repo = crate::tanstack_source::repository(repository)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let url = repo.clone_url().map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "provider": crate::tanstack_source::KIND,
        "nameWithOwner": repo.name(),
        "url": url,
        "sshUrl": url,
    }))
}

async fn lookup_repository(payload: &Value) -> Result<Value, String> {
    let provider = payload_str(payload, "provider")?.to_string();
    let repository = payload_str(payload, "repository")?.to_string();
    if !repository.contains('/') {
        return Err("repository must be owner/name".to_string());
    }
    if provider == crate::tanstack_source::KIND {
        return lookup_tanstack_source(&repository).await;
    }
    if let Some(cwd) = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        let root = std::path::Path::new(cwd);
        if let Some(repo) = crate::extra_forges::detect(root)
            .await
            .map_err(|error| format!("{error:#}"))?
        {
            let kind = match repo.kind {
                crate::extra_forges::ForgeKind::Gitlab => "gitlab",
                crate::extra_forges::ForgeKind::Forgejo => "forgejo",
            };
            return Ok(json!({
                "provider": kind,
                "nameWithOwner": repo.repository,
                "url": repo.base_url,
                "sshUrl": format!("git@{}:{}.git", repo.host, repo.repository),
            }));
        }
        if let Some(repo) = crate::more_forges::detect(root)
            .await
            .map_err(|error| format!("{error:#}"))?
        {
            let kind = match repo.kind {
                crate::more_forges::ForgeKind::BitbucketCloud => "bitbucket",
                crate::more_forges::ForgeKind::AzureDevOpsServices => "azure-devops",
            };
            return Ok(json!({
                "provider": kind,
                "nameWithOwner": repo.repository,
                "url": repo.base_url,
                "sshUrl": format!("git@{}:{}.git", repo.host, repo.repository),
            }));
        }
        if let Some(repo) = crate::cursor_origin::detect(root)
            .await
            .map_err(|error| format!("{error:#}"))?
        {
            // Cursor Origin clone URLs are read from the API (the repository
            // must exist and be readable), never synthesized.
            let urls = crate::cursor_origin::get_clone_urls(root, &repo.repository)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(json!({
                "provider": "cursor-origin",
                "nameWithOwner": urls.name_with_owner,
                "url": urls.url,
                "sshUrl": urls.ssh_url,
            }));
        }
        if let Some(repository) = crate::tanstack_source::detect(root).await {
            return lookup_tanstack_source(&repository).await;
        }
        if let Ok(origin) = crate::workspace::remote_origin(root).await
            && !origin.is_empty()
        {
            let trimmed = origin.trim().trim_end_matches(".git");
            let name_with_owner = trimmed
                .rsplit_once(':')
                .map_or(trimmed, |(_, rest)| rest)
                .trim_start_matches('/')
                .to_string();
            let host = trimmed
                .strip_prefix("https://")
                .or_else(|| trimmed.strip_prefix("http://"))
                .and_then(|rest| rest.split('/').next())
                .unwrap_or("github.com");
            return Ok(json!({
                "provider": provider,
                "nameWithOwner": name_with_owner,
                "url": format!("https://{host}/{repository}"),
                "sshUrl": format!("git@{host}:{repository}.git"),
            }));
        }
    }
    if provider == "cursor-origin" {
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });
        let urls = crate::cursor_origin::get_clone_urls(&cwd, &repository)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(json!({
            "provider": provider,
            "nameWithOwner": urls.name_with_owner,
            "url": urls.url,
            "sshUrl": urls.ssh_url,
        }));
    }
    let host = match provider.as_str() {
        "gitlab" => "gitlab.com",
        "bitbucket" => "bitbucket.org",
        "azure-devops" => "dev.azure.com",
        "forgejo" => "codeberg.org",
        _ => "github.com",
    };
    Ok(json!({
        "provider": provider,
        "nameWithOwner": repository,
        "url": format!("https://{host}/{repository}"),
        "sshUrl": format!("git@{host}:{repository}.git"),
    }))
}

async fn vcs_create_ref(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let ref_name = payload_str(payload, "refName")?.to_string();
    let switch = payload.get("switchRef") == Some(&Value::Bool(true));
    crate::workspace::create_ref(std::path::Path::new(cwd), &ref_name, switch)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(json!({ "refName": ref_name }))
}

async fn vcs_switch_ref(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let ref_name = payload_str(payload, "refName")?;
    let current = crate::workspace::switch_ref(std::path::Path::new(cwd), ref_name)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(json!({ "refName": current }))
}

async fn vcs_init(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    if let Some(kind) = payload.get("kind").and_then(Value::as_str) {
        if kind != "git" && kind != "unknown" {
            return Err(format!("unsupported vcs kind: {kind}"));
        }
    }
    crate::workspace::init_repo(std::path::Path::new(cwd))
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn vcs_create_worktree(app: &App, payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let branch = payload
        .get("newRefName")
        .and_then(Value::as_str)
        .or_else(|| payload.get("refName").and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "refName required".to_string())?
        .to_string();
    let base = payload
        .get("baseRefName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|base| !base.is_empty());
    let matched_project = app
        .store
        .projects()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|project| project.path == cwd);
    let project_dir = matched_project
        .as_ref()
        .map(|project| project.id.to_string())
        .unwrap_or_else(|| "misc".to_string());
    let destination = app
        .worktrees
        .join(&project_dir)
        .join(crate::server::random_hex::<16>().map_err(|e| e.to_string())?);
    tokio::fs::create_dir_all(destination.parent().expect("worktrees parent"))
        .await
        .map_err(|error| error.to_string())?;
    crate::workspace::worktree(
        std::path::Path::new(&cwd),
        &destination,
        &branch,
        base,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    if let Some(project) = &matched_project
        && let Err(error) =
            create_task_folder_for_worktree(app, project, &destination, &branch).await
    {
        let _ = tokio::fs::remove_dir_all(&destination).await;
        return Err(error);
    }
    Ok(json!({
        "worktree": {
            "path": destination.to_string_lossy(),
            "refName": branch,
        }
    }))
}

async fn vcs_remove_worktree(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let path = payload_str(payload, "path")?;
    let force = payload.get("force") == Some(&Value::Bool(true));
    crate::workspace::remove_worktree(std::path::Path::new(cwd), path, force)
        .await
        .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn review_branch_commits(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?;
    let base = payload
        .get("baseRef")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|base| !base.is_empty());
    let default;
    let base = match base {
        Some(base) => Some(base),
        None => {
            default = crate::workspace::default_branch(std::path::Path::new(cwd)).await;
            default.as_deref()
        }
    };
    let commits = crate::workspace::branch_commits(std::path::Path::new(cwd), base)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let truncated = commits.len() >= 100;
    let commits: Vec<Value> = commits
        .iter()
        .map(|c| {
            json!({
                "sha": c.sha,
                "subject": c.subject,
                "committedAt": c.committed_at,
            })
        })
        .collect();
    Ok(json!({ "commits": commits, "truncated": truncated }))
}

async fn projects_search_entries(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let kind_filter = payload.get("kind").and_then(Value::as_str).map(str::to_string);
    let image_only = payload.get("imageOnly") == Some(&Value::Bool(true));
    let root = std::path::Path::new(&cwd);

    // Git's index already honours .gitignore and drops `.git`, so the
    // prompt/file pickers do not spend their cap inside node_modules.
    let indexed = crate::workspace::indexed_paths(root).await.ok();
    let mut candidates: Vec<(String, bool)> = match indexed {
        Some(paths) => paths
            .into_iter()
            .map(|path| {
                let is_dir = std::fs::symlink_metadata(root.join(&path))
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false);
                (path, is_dir)
            })
            .collect(),
        None => {
            let mut found = Vec::new();
            let mut stack: Vec<String> = vec![String::new()];
            while let Some(dir) = stack.pop() {
                let Ok(listed) = crate::workspace::list(root, &dir).await else {
                    continue;
                };
                for entry in listed {
                    if entry.directory {
                        stack.push(entry.path.clone());
                    }
                    found.push((entry.path, entry.directory));
                }
            }
            found
        }
    };

    let mut matches: Vec<(i32, String, bool)> = Vec::new();
    for (path, is_dir) in candidates.drain(..) {
        let kind = if is_dir { "directory" } else { "file" };
        if kind_filter.as_deref().is_some_and(|filter| filter != kind) {
            continue;
        }
        if image_only && (is_dir || !is_image_path(&path)) {
            continue;
        }
        if let Some(score) = entry_match_score(&path, &query) {
            matches.push((score, path, is_dir));
        }
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let truncated = matches.len() > limit;
    let entries: Vec<Value> = matches
        .into_iter()
        .take(limit)
        .map(|(_, path, is_dir)| {
            json!({
                "path": path,
                "kind": if is_dir { "directory" } else { "file" },
            })
        })
        .collect();
    Ok(json!({ "entries": entries, "truncated": truncated }))
}

/// Substring matches rank above in-order subsequence (fuzzy) matches.
fn entry_match_score(path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let lower = path.to_lowercase();
    if let Some(index) = lower.find(query) {
        return Some(1_000 - index as i32);
    }
    let mut score = 0i32;
    let mut last = 0usize;
    let mut query_chars = query.chars();
    let mut next = query_chars.next()?;
    for (index, character) in lower.char_indices() {
        if character == next {
            score += if index == last { 8 } else { 1 };
            last = index + character.len_utf8();
            match query_chars.next() {
                Some(character) => next = character,
                None => return Some(score - path.len() as i32 / 4),
            }
        }
    }
    None
}

fn is_image_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".bmp", ".ico"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

async fn projects_list_ignored_files(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let root = std::path::Path::new(&cwd);
    let mut files = crate::workspace::ignored_files(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if !query.is_empty() {
        files.retain(|path| path.to_lowercase().contains(&query));
    }
    let truncated = files.len() > 500;
    files.truncate(500);
    let mut out = Vec::new();
    for path in files {
        let byte_length = tokio::fs::metadata(root.join(&path))
            .await
            .map(|meta| meta.len())
            .unwrap_or(0);
        out.push(json!({ "path": path, "byteLength": byte_length }));
    }
    Ok(json!({ "files": out, "truncated": truncated }))
}

pub(crate) fn projects_snapshot_value(app: &App) -> Result<Value, String> {
    let projects = app
        .store
        .projects()
        .map_err(|error| error.to_string())?
        .iter()
        .map(|project| project_value(app, project))
        .collect::<Vec<_>>();
    Ok(json!({
        "projects": projects,
        "updatedAt": now_iso(),
    }))
}

fn parse_stored_json(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

/// Caller-added tracked folders as stored (`[{path, name}]`, never `discovered`).
fn added_tracked_folders(project: &crate::store::Project) -> Vec<Value> {
    match parse_stored_json(&project.tracked_folders_json) {
        Value::Array(rows) => rows
            .into_iter()
            .filter(|row| {
                row.get("path").and_then(Value::as_str).is_some_and(|p| !p.trim().is_empty())
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Repositories the server finds inside the root (child or one level nested,
/// own `.git` directory, minus `t3.json` `ignoreRepositories`), marked
/// `discovered: true` like upstream.
fn discovered_tracked_folders(root: &std::path::Path) -> Vec<Value> {
    let mut ignored: Vec<String> = Vec::new();
    if let Ok(raw) = std::fs::read_to_string(root.join("t3.json"))
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(list) = parsed.get("ignoreRepositories").and_then(Value::as_array)
    {
        ignored = list
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
    }
    let is_ignored = |path: &std::path::Path| {
        let text = path.to_string_lossy();
        ignored.iter().any(|entry| {
            entry == text.as_ref()
                || path
                    .strip_prefix(root)
                    .is_ok_and(|rel| rel.to_string_lossy() == entry.trim_matches('/'))
        })
    };
    let is_repo_dir = |dir: &std::path::Path| dir.join(".git").is_dir();
    let mut found: Vec<std::path::PathBuf> = Vec::new();
    let Ok(children) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    for child in children.flatten() {
        let path = child.path();
        if !path.is_dir() || is_ignored(&path) {
            continue;
        }
        if is_repo_dir(&path) {
            found.push(path);
            continue;
        }
        if let Ok(grandchildren) = std::fs::read_dir(&path) {
            for grandchild in grandchildren.flatten() {
                let nested = grandchild.path();
                if nested.is_dir() && is_repo_dir(&nested) && !is_ignored(&nested) {
                    found.push(nested);
                }
            }
        }
    }
    found.sort();
    found
        .into_iter()
        .map(|path| {
            json!({
                "path": path.to_string_lossy(),
                "name": path.file_name().map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.to_string_lossy().into_owned()),
                "discovered": true,
            })
        })
        .collect()
}

/// Discovered-first merge of disk repositories and caller-added folders,
/// capped at upstream's 128, deduplicated by canonical path.
fn merged_tracked_folders(project: &crate::store::Project) -> Vec<Value> {
    let root = std::path::Path::new(&project.path);
    let mut out: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let key = |path: &std::path::Path| -> String {
        std::fs::canonicalize(path)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path.to_string_lossy().into_owned())
    };
    for folder in discovered_tracked_folders(root) {
        let path = folder["path"].as_str().unwrap_or_default().to_string();
        let k = key(std::path::Path::new(&path));
        if !seen.contains(&k) {
            seen.push(k);
            out.push(folder);
        }
        if out.len() >= 128 {
            return out;
        }
    }
    for folder in added_tracked_folders(project) {
        let path = folder["path"].as_str().unwrap_or_default().to_string();
        let k = key(std::path::Path::new(&path));
        if !seen.contains(&k) {
            seen.push(k);
            out.push(json!({
                "path": path,
                "name": folder["name"].as_str().unwrap_or_default(),
            }));
        }
        if out.len() >= 128 {
            break;
        }
    }
    out
}

fn discovered_favicon(root: &std::path::Path) -> Option<String> {
    for candidate in [
        "favicon.svg",
        "favicon.ico",
        "favicon.png",
        "public/favicon.svg",
        "public/favicon.ico",
        "public/favicon.png",
        "web/favicon.png",
        "web/favicon.svg",
        "web/favicon.ico",
        "static/favicon.ico",
    ] {
        let path = root.join(candidate);
        if path.is_file() {
            return Some(path.to_string_lossy().into_owned());
        }
    }
    None
}

/// `repositoryIdentity` enriched from the `origin` remote (upstream shape:
/// canonical key + git-remote locator + parsed owner/name + web URL).
fn repository_identity_value(root: &std::path::Path) -> Value {
    let Ok(output) = std::process::Command::new("git")
        .args(["-C", &root.to_string_lossy(), "remote", "get-url", "origin"])
        .output()
    else {
        return Value::Null;
    };
    let remote_url = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if remote_url.is_empty() {
        return Value::Null;
    }
    let (host, path) = if let Some((_, rest)) = remote_url.split_once("://") {
        let host_part = rest.split('/').next().unwrap_or_default();
        let host = host_part
            .rsplit('@')
            .next()
            .unwrap_or(host_part)
            .split(':')
            .next()
            .unwrap_or(host_part)
            .to_string();
        let path = rest.splitn(2, '/').nth(1).unwrap_or_default().to_string();
        (host, path)
    } else if let Some((_, rest)) = remote_url.split_once(':') {
        let host = remote_url
            .split('@')
            .next_back()
            .unwrap_or(remote_url.split(':').next().unwrap_or_default())
            .split(':')
            .next()
            .unwrap_or_default()
            .to_string();
        let _ = rest;
        (host, remote_url.splitn(2, ':').nth(1).unwrap_or_default().to_string())
    } else {
        return Value::Null;
    };
    let segments: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if host.is_empty() || segments.len() < 2 {
        return Value::Null;
    }
    let owner = segments[segments.len() - 2].to_string();
    let name = segments[segments.len() - 1]
        .trim_end_matches(".git")
        .to_string();
    if owner.is_empty() || name.is_empty() {
        return Value::Null;
    }
    let canonical_key = format!("{host}/{owner}/{name}").to_lowercase();
    let provider = if host.eq_ignore_ascii_case("github.com") {
        Some("github")
    } else if host.to_lowercase().contains("gitlab") {
        Some("gitlab")
    } else if host.eq_ignore_ascii_case("bitbucket.org") {
        Some("bitbucket")
    } else if host.to_lowercase().contains("visualstudio.com") || host.eq_ignore_ascii_case("dev.azure.com") {
        Some("azure-devops")
    } else {
        None
    };
    let mut identity = json!({
        "canonicalKey": canonical_key,
        "locator": {
            "source": "git-remote",
            "remoteName": "origin",
            "remoteUrl": remote_url,
        },
        "webUrl": format!("https://{host}/{owner}/{name}"),
        "rootPath": root.to_string_lossy(),
        "displayName": format!("{owner}/{name}"),
        "owner": owner,
        "name": name,
    });
    if let Some(provider) = provider {
        identity["provider"] = json!(provider);
    }
    identity
}

fn project_json(app: &App, project: &crate::store::Project, shell: bool) -> Value {
    let root = std::path::Path::new(&project.path);
    // Scripts: the upstream JSON list, plus any legacy draft-inspector rows
    // not yet folded into it (deduped by id).
    let mut scripts = match parse_stored_json(&project.scripts_json) {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let known: Vec<String> = scripts
        .iter()
        .filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
        .collect();
    if let Ok(legacy) = app.store.project_scripts(project.id) {
        for script in legacy {
            let id = crate::store::slugify_script_id(&script.name);
            if !known.contains(&id) {
                scripts.push(json!({
                    "id": id,
                    "name": script.name,
                    "command": script.command,
                    "icon": "play",
                    "runOnWorktreeCreate": false,
                }));
            }
        }
    }
    let favicon_path = project
        .favicon_path
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| discovered_favicon(root));
    let mut value = json!({
        "id": project.id.to_string(),
        "title": if project.name.trim().is_empty() { project.path.clone() } else { project.name.clone() },
        "workspaceRoot": project.path,
        "repositoryIdentity": repository_identity_value(root),
        "faviconPath": favicon_path,
        "projectIcon": project.project_icon_json.as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok()).unwrap_or(Value::Null),
        "defaultModelSelection": project.default_model_selection_json.as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok()).unwrap_or(Value::Null),
        "defaultThreadEnvMode": project.default_thread_env_mode,
        "autoPull": project.auto_pull,
        "scripts": scripts,
        "trackedFolders": merged_tracked_folders(project),
        "pinnedAt": project.pinned_at.map(|ts| Value::String(iso_utc(ts))),
        "archivedAt": project.archived_at.map(|ts| Value::String(iso_utc(ts))),
        "createdAt": iso_utc(project.created_at),
        "updatedAt": iso_utc(project.updated_at),
    });
    if shell {
        value["hasCustomTitle"] = json!(project.has_custom_title);
    } else {
        value["deletedAt"] = project
            .deleted_at
            .map(|ts| Value::String(iso_utc(ts)))
            .unwrap_or(Value::Null);
    }
    value
}

pub(crate) fn project_value(app: &App, project: &crate::store::Project) -> Value {
    project_json(app, project, false)
}

/// Orchestration shell projection: same fields minus `deletedAt`, plus
/// `hasCustomTitle` (upstream `OrchestrationProjectShell`).
pub(crate) fn project_shell_value(app: &App, project: &crate::store::Project) -> Value {
    project_json(app, project, true)
}

pub(crate) const SCRIPT_ICONS: [&str; 6] = ["play", "test", "lint", "configure", "build", "debug"];
pub(crate) const ICON_COLORS: [&str; 18] = [
    "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan",
    "sky", "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
];

fn valid_script_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 24
        && id.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Validate a `scripts` payload; returns the normalized JSON array string.
/// Ids already persisted on the project are grandfathered (upstream).
pub(crate) fn validate_scripts_json(
    value: &Value,
    grandfathered: &std::collections::HashSet<String>,
) -> Result<String, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "scripts must be an array".to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| "each script must be an object".to_string())?;
        let field = |name: &str| -> Result<String, String> {
            obj.get(name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("script field `{name}` must be a non-empty string"))
        };
        let id = field("id")?;
        if !valid_script_id(&id) && !grandfathered.contains(&id) {
            return Err(format!("invalid script id: {id}"));
        }
        let icon = field("icon")?;
        if !SCRIPT_ICONS.contains(&icon.as_str()) {
            return Err(format!("invalid script icon: {icon}"));
        }
        let run_on_create = obj
            .get("runOnWorktreeCreate")
            .and_then(Value::as_bool)
            .ok_or_else(|| "script field `runOnWorktreeCreate` must be a boolean".to_string())?;
        let mut entry = json!({
            "id": id,
            "name": field("name")?,
            "command": field("command")?,
            "icon": icon,
            "runOnWorktreeCreate": run_on_create,
        });
        for flag in ["runOnSettle", "stopOnSettle", "async", "autoOpenPreview"] {
            if let Some(v) = obj.get(flag) {
                let b = v
                    .as_bool()
                    .ok_or_else(|| format!("script field `{flag}` must be a boolean"))?;
                entry[flag] = json!(b);
            }
        }
        if let Some(v) = obj.get("previewUrl") {
            let url = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "script field `previewUrl` must be a non-empty string".to_string())?;
            entry["previewUrl"] = json!(url);
        }
        out.push(entry);
    }
    Ok(serde_json::to_string(&Value::Array(out)).map_err(|e| e.to_string())?)
}

fn grapheme_count_approx(text: &str) -> usize {
    // Combining diacriticals and joiners do not start a new cluster; this is
    // an approximation of grapheme counting (std has no segmenter).
    text.chars()
        .filter(|c| {
            !('\u{0300}'..='\u{036f}').contains(c) && *c != '\u{200c}' && *c != '\u{200d}'
        })
        .count()
}

/// Validate a `projectIcon` payload; returns normalized JSON (legacy lucide
/// monogram fields decode to the monogram kind, as upstream).
pub(crate) fn validate_project_icon_json(value: &Value) -> Result<String, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "projectIcon must be an object".to_string())?;
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "projectIcon.kind required".to_string())?;
    let color = |obj: &serde_json::Map<String, Value>| -> Result<String, String> {
        let color = obj
            .get("color")
            .and_then(Value::as_str)
            .ok_or_else(|| "projectIcon.color required".to_string())?
            .to_string();
        if !ICON_COLORS.contains(&color.as_str()) {
            return Err(format!("invalid projectIcon color: {color}"));
        }
        Ok(color)
    };
    let icon = match kind {
        "emoji" => {
            let emoji = obj
                .get("emoji")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "projectIcon.emoji must be a non-empty string".to_string())?;
            if emoji.chars().count() > 32 {
                return Err("projectIcon.emoji exceeds 32 characters".to_string());
            }
            json!({ "kind": "emoji", "emoji": emoji })
        }
        "lucide" | "monogram" => {
            let color = color(obj)?;
            let text_field = if kind == "monogram" {
                obj.get("text").and_then(Value::as_str)
            } else {
                obj.get("monogramText")
                    .or_else(|| obj.get("monogram"))
                    .and_then(Value::as_str)
            };
            if kind == "monogram" || text_field.is_some() {
                let text = text_field
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let mut chars = text.chars();
                let first_ok = chars.next().is_some_and(|c| c.is_alphabetic() || c.is_numeric());
                if !first_ok
                    || !chars.all(|c| c.is_alphabetic() || c.is_numeric() || c == '\u{200c}' || c == '\u{200d}')
                {
                    return Err("invalid projectIcon monogram text".to_string());
                }
                if text.chars().count() > 32 || grapheme_count_approx(&text) > 2 {
                    return Err("projectIcon monogram text exceeds 2 characters".to_string());
                }
                json!({ "kind": "monogram", "text": text, "color": color })
            } else {
                let name = obj
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "projectIcon.name must be a non-empty string".to_string())?;
                let valid = name.len() <= 64
                    && name
                        .split('-')
                        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
                if !valid {
                    return Err(format!("invalid projectIcon name: {name}"));
                }
                json!({ "kind": "lucide", "name": name, "color": color })
            }
        }
        other => return Err(format!("invalid projectIcon kind: {other}")),
    };
    Ok(serde_json::to_string(&icon).map_err(|e| e.to_string())?)
}

/// Validate a `defaultModelSelection` payload; legacy `provider` decodes to
/// `instanceId` (upstream `ModelSelection` transform). Returns JSON string.
fn validate_model_selection_json(value: &Value) -> Result<String, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "defaultModelSelection must be an object".to_string())?;
    let instance = obj
        .get("instanceId")
        .or_else(|| obj.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "defaultModelSelection.instanceId required".to_string())?;
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "defaultModelSelection.model required".to_string())?;
    let mut selection = json!({ "instanceId": instance, "model": model });
    if let Some(options) = obj.get("options").filter(|v| !v.is_null()) {
        if !options.is_object() {
            return Err("defaultModelSelection.options must be an object".to_string());
        }
        selection["options"] = options.clone();
    }
    Ok(serde_json::to_string(&selection).map_err(|e| e.to_string())?)
}

fn canonical_key(path: &std::path::Path) -> String {
    std::fs::canonicalize(path)
        .map(|c| c.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_string_lossy().into_owned())
}

/// Upstream tracked-folder normalization: absolute paths, never the project
/// folder itself or a folder containing it, no duplicates, at most 128;
/// newly added folders must exist as directories (already-tracked may be
/// missing). Caller-supplied `discovered` flags are dropped.
fn normalize_tracked_folders_json(
    value: &Value,
    root: &std::path::Path,
    existing_added: &[Value],
) -> Result<String, String> {
    let rows = value
        .as_array()
        .ok_or_else(|| "trackedFolders must be an array".to_string())?;
    if rows.len() > 128 {
        return Err("trackedFolders exceeds 128 entries".to_string());
    }
    let root_key = canonical_key(root);
    let existing_keys: Vec<String> = existing_added
        .iter()
        .filter_map(|row| row.get("path").and_then(Value::as_str))
        .map(|p| canonical_key(std::path::Path::new(p.trim())))
        .collect();
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| "each tracked folder must be an object".to_string())?;
        let raw_path = obj
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tracked folder path must be a non-empty string".to_string())?;
        let path = std::path::Path::new(raw_path);
        if !path.is_absolute() {
            return Err(format!("tracked folder path must be absolute: {raw_path}"));
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "tracked folder name must be a non-empty string".to_string())?
            .to_string();
        if name.chars().count() > 128 {
            return Err("tracked folder name exceeds 128 characters".to_string());
        }
        let key = canonical_key(path);
        if key == root_key || root_key.starts_with(&format!("{key}/")) {
            return Err(format!(
                "tracked folder must not be the project folder or contain it: {raw_path}"
            ));
        }
        if seen.contains(&key) {
            return Err(format!("duplicate tracked folder: {raw_path}"));
        }
        seen.push(key.clone());
        if !existing_keys.contains(&key) && !path.is_dir() {
            return Err(format!("tracked folder does not exist: {raw_path}"));
        }
        out.push(json!({ "path": key, "name": name }));
    }
    Ok(serde_json::to_string(&Value::Array(out)).map_err(|e| e.to_string())?)
}

/// Dual-write the settings-backed project defaults into
/// `projectSettingsOverrides[projectId]` (upstream `saveProjectSettings`).
fn mirror_project_settings(
    app: &App,
    project_id: i64,
    scripts: Option<Value>,
    model: Option<Option<Value>>,
    env_mode: Option<Option<String>>,
    auto_pull: Option<bool>,
) -> Result<(), String> {
    if scripts.is_none() && model.is_none() && env_mode.is_none() && auto_pull.is_none() {
        return Ok(());
    }
    let mut stored = stored_server_settings(app)?;
    let mut overrides = match stored.get("projectSettingsOverrides") {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    let mut entry = match overrides.get(&project_id.to_string()) {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    if entry.is_empty()
        && scripts.is_none()
        && matches!(model, None | Some(None))
        && matches!(env_mode, None | Some(None))
        && auto_pull.is_none()
    {
        // Nothing to record and nothing existing to clear.
        return Ok(());
    }
    if let Some(scripts) = scripts {
        entry.insert("defaultProjectScripts".to_string(), scripts);
    }
    match &model {
        Some(Some(selection)) => {
            entry.insert("defaultModelSelection".to_string(), selection.clone());
        }
        Some(None) => {
            entry.remove("defaultModelSelection");
        }
        None => {}
    }
    match &env_mode {
        Some(Some(mode)) => {
            entry.insert("defaultThreadEnvMode".to_string(), json!(mode));
        }
        Some(None) => {
            entry.remove("defaultThreadEnvMode");
        }
        None => {}
    }
    if let Some(auto_pull) = auto_pull {
        entry.insert("defaultAutoPull".to_string(), json!(auto_pull));
    }
    overrides.insert(project_id.to_string(), Value::Object(entry));
    stored.insert(
        "projectSettingsOverrides".to_string(),
        Value::Object(overrides),
    );
    save_server_settings(app, &mut stored)
}

pub(crate) async fn projects_mutate(app: &App, payload: &Value) -> Result<Value, String> {
    // Upstream treats `commandId` as an idempotency key: a retry replays the
    // first receipt; reusing it for a different mutation kind is an error.
    let command_id = payload
        .get("commandId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mutation_type = payload.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some(command_id) = &command_id
        && let Some((seen_type, result_json)) = app
            .store
            .project_command(command_id)
            .map_err(|error| error.to_string())?
    {
        if seen_type != mutation_type {
            return Err(format!(
                "commandId was already used for a different mutation: {command_id}"
            ));
        }
        return serde_json::from_str(&result_json).map_err(|error| error.to_string());
    }
    let result = projects_mutate_inner(app, payload).await?;
    if let Some(command_id) = &command_id {
        let result_json = serde_json::to_string(&result).map_err(|e| e.to_string())?;
        app.store
            .save_project_command(command_id, &mutation_type, &result_json)
            .map_err(|error| error.to_string())?;
    }
    Ok(result)
}

async fn projects_mutate_inner(app: &App, payload: &Value) -> Result<Value, String> {
    match payload.get("type").and_then(Value::as_str).unwrap_or("") {
        "project.create" => {
            let title = payload_str(payload, "title")?
                .trim()
                .to_string();
            if title.is_empty() {
                return Err("project title must not be empty".to_string());
            }
            let workspace_root = payload_str(payload, "workspaceRoot")?.trim().to_string();
            let path = std::path::Path::new(&workspace_root);
            if !path.exists() {
                if payload.get("createWorkspaceRootIfMissing") == Some(&Value::Bool(true)) {
                    tokio::fs::create_dir_all(path)
                        .await
                        .map_err(|error| error.to_string())?;
                } else {
                    return Err(format!("workspace root does not exist: {workspace_root}"));
                }
            }
            let canonical = tokio::fs::canonicalize(path)
                .await
                .map_err(|error| error.to_string())?;
            if !canonical.is_dir() {
                return Err("workspaceRoot must be a directory".to_string());
            }
            let model_json = match payload.get("defaultModelSelection") {
                None | Some(Value::Null) => None,
                Some(value) => Some(validate_model_selection_json(value)?),
            };
            let scripts_json = match payload.get("scripts") {
                None => "[]".to_string(),
                Some(value) if value.is_null() => {
                    return Err("scripts must be an array".to_string());
                }
                Some(value) => validate_scripts_json(
                    value,
                    &std::collections::HashSet::new(),
                )?,
            };
            let tracked_json = match payload.get("trackedFolders") {
                None => "[]".to_string(),
                Some(value) => normalize_tracked_folders_json(value, &canonical, &[])?,
            };
            let canonical_str = canonical
                .to_str()
                .ok_or("workspaceRoot must be UTF-8")?
                .to_string();
            let project = app
                .store
                .create_project_full(
                    &canonical_str,
                    &title,
                    model_json.clone(),
                    None,
                    false,
                    None,
                    None,
                    &scripts_json,
                    &tracked_json,
                )
                .map_err(|error| error.to_string())?;
            if payload.get("scripts").is_some() || model_json.is_some() {
                let parsed_model = model_json
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok());
                let mirror_model_create: Option<Option<Value>> = match (
                    &model_json,
                    payload.get("defaultModelSelection"),
                ) {
                    (Some(_), _) => Some(parsed_model),
                    (None, Some(_)) => Some(None),
                    _ => None,
                };
                mirror_project_settings(
                    app,
                    project.id,
                    payload.get("scripts").cloned(),
                    mirror_model_create,
                    None,
                    None,
                )?;
            }
            Ok(project_value(app, &project))
        }
        "project.update" => {
            const ALLOWED: [&str; 18] = [
                "type", "commandId", "projectId", "title", "workspaceRoot",
                "defaultModelSelection", "defaultThreadEnvMode", "autoPull", "faviconPath",
                "projectIcon", "scripts", "trackedFolders", "trackFolders", "untrackFolders",
                "pinned", "archived", "createWorkspaceRootIfMissing", "force",
            ];
            for field in payload
                .as_object()
                .map(|o| o.keys().collect::<Vec<_>>())
                .unwrap_or_default()
            {
                if !ALLOWED.contains(&field.as_str())
                    && payload.get(field.as_str()).is_some_and(|v| !v.is_null())
                {
                    return Err(format!("unsupported project.update field: {field}"));
                }
            }
            let id = parse_id(payload.get("projectId"))
                .ok_or_else(|| "projectId required".to_string())?;
            let existing = app
                .store
                .project(id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Project not found".to_string())?;
            let existing_root = std::path::Path::new(&existing.path).to_path_buf();
            let mut patch = crate::store::ProjectPatch::default();
            let mut mirror_scripts: Option<Value> = None;
            let mut mirror_model: Option<Option<Value>> = None;
            let mut mirror_env: Option<Option<String>> = None;
            let mut mirror_autopull: Option<bool> = None;

            if let Some(value) = payload.get("title") {
                let title = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "project title must be a non-empty string".to_string())?;
                patch.title = Some(title.to_string());
            }
            let mut new_root: Option<std::path::PathBuf> = None;
            if let Some(value) = payload.get("workspaceRoot") {
                let root_text = value
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "workspaceRoot must be a non-empty string".to_string())?;
                let canonical = std::fs::canonicalize(root_text)
                    .map_err(|error| format!("workspace root does not exist: {root_text} ({error})"))?;
                if !canonical.is_dir() {
                    return Err("workspaceRoot must be a directory".to_string());
                }
                let key = canonical.to_string_lossy().into_owned();
                if key != existing.path
                    && app
                        .store
                        .projects()
                        .map_err(|error| error.to_string())?
                        .iter()
                        .any(|other| other.id != id && other.path == key)
                {
                    return Err("another project already uses this workspace root".to_string());
                }
                patch.workspace_root = Some(key);
                new_root = Some(canonical);
            }
            let effective_root = new_root.clone().unwrap_or_else(|| existing_root.clone());
            if let Some(value) = payload.get("defaultModelSelection") {
                if value.is_null() {
                    patch.default_model_selection_json = Some(None);
                    mirror_model = Some(None);
                } else {
                    let json = validate_model_selection_json(value)?;
                    mirror_model = Some(
                        serde_json::from_str::<Value>(&json).ok(),
                    );
                    patch.default_model_selection_json = Some(Some(json));
                }
            }
            if let Some(value) = payload.get("defaultThreadEnvMode") {
                if value.is_null() {
                    patch.default_thread_env_mode = Some(None);
                    mirror_env = Some(None);
                } else {
                    let mode = value
                        .as_str()
                        .filter(|m| matches!(*m, "local" | "worktree"))
                        .ok_or_else(|| {
                            "defaultThreadEnvMode must be \"local\" or \"worktree\"".to_string()
                        })?
                        .to_string();
                    mirror_env = Some(Some(mode.clone()));
                    patch.default_thread_env_mode = Some(Some(mode));
                }
            }
            if let Some(value) = payload.get("autoPull") {
                let auto_pull = value
                    .as_bool()
                    .ok_or_else(|| "autoPull must be a boolean".to_string())?;
                mirror_autopull = Some(auto_pull);
                patch.auto_pull = Some(auto_pull);
            }
            if let Some(value) = payload.get("faviconPath") {
                if value.is_null() {
                    patch.favicon_path = Some(None);
                } else {
                    let favicon = value
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            "faviconPath must be a non-empty string or null".to_string()
                        })?;
                    if favicon.chars().count() > 1024 {
                        return Err("faviconPath exceeds 1024 characters".to_string());
                    }
                    patch.favicon_path = Some(Some(favicon.to_string()));
                }
            }
            if let Some(value) = payload.get("projectIcon") {
                if value.is_null() {
                    patch.project_icon_json = Some(None);
                } else {
                    patch.project_icon_json = Some(Some(validate_project_icon_json(value)?));
                }
            }
            if let Some(value) = payload.get("scripts") {
                if value.is_null() {
                    return Err("scripts must be an array".to_string());
                }
                let grandfathered: std::collections::HashSet<String> =
                    match parse_stored_json(&existing.scripts_json) {
                        Value::Array(rows) => rows
                            .iter()
                            .filter_map(|row| {
                                row.get("id").and_then(Value::as_str).map(str::to_string)
                            })
                            .collect(),
                        _ => std::collections::HashSet::new(),
                    };
                patch.scripts_json = Some(validate_scripts_json(value, &grandfathered)?);
                mirror_scripts = Some(value.clone());
            }
            let added = added_tracked_folders(&existing);
            if let Some(value) = payload.get("trackedFolders") {
                if value.is_null() {
                    return Err("trackedFolders must be an array".to_string());
                }
                patch.tracked_folders_json =
                    Some(normalize_tracked_folders_json(value, &effective_root, &added)?);
            } else if payload.get("trackFolders").is_some() || payload.get("untrackFolders").is_some() {
                // Applied to the list as the server has it now.
                let mut current: Vec<Value> = added;
                if let Some(value) = payload.get("trackFolders") {
                    if value.is_null() {
                        return Err("trackFolders must be an array".to_string());
                    }
                    let combined = {
                        let mut rows: Vec<Value> = current.clone();
                        if let Some(extra) = value.as_array() {
                            rows.extend(extra.iter().cloned());
                        } else {
                            return Err("trackFolders must be an array".to_string());
                        }
                        Value::Array(rows)
                    };
                    let normalized =
                        normalize_tracked_folders_json(&combined, &effective_root, &current)?;
                    current = match parse_stored_json(&normalized) {
                        Value::Array(rows) => rows,
                        _ => Vec::new(),
                    };
                }
                if let Some(value) = payload.get("untrackFolders") {
                    let removals = value
                        .as_array()
                        .ok_or_else(|| "untrackFolders must be an array".to_string())?;
                    let removal_keys: Vec<String> = removals
                        .iter()
                        .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
                        .map(|p| canonical_key(std::path::Path::new(p)))
                        .collect();
                    if removals.iter().any(|v| {
                        !v.as_str().is_some_and(|s| !s.trim().is_empty())
                    }) {
                        return Err(
                            "untrackFolders entries must be non-empty path strings".to_string()
                        );
                    }
                    current.retain(|row| {
                        row.get("path")
                            .and_then(Value::as_str)
                            .is_some_and(|p| {
                                !removal_keys.contains(&canonical_key(std::path::Path::new(p)))
                            })
                    });
                }
                patch.tracked_folders_json = Some(
                    serde_json::to_string(&Value::Array(current)).map_err(|e| e.to_string())?,
                );
            } else if new_root.is_some() && !added.is_empty() {
                // Moving the root re-validates kept folders against it.
                patch.tracked_folders_json = Some(normalize_tracked_folders_json(
                    &Value::Array(added),
                    &effective_root,
                    &added_tracked_folders(&existing),
                )?);
            }
            if let Some(value) = payload.get("pinned") {
                patch.pinned = Some(
                    value
                        .as_bool()
                        .ok_or_else(|| "pinned must be a boolean".to_string())?,
                );
            }
            if let Some(value) = payload.get("archived") {
                patch.archived = Some(
                    value
                        .as_bool()
                        .ok_or_else(|| "archived must be a boolean".to_string())?,
                );
            }
            let updated = app
                .store
                .update_project_full(id, &patch)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Project not found".to_string())?;
            mirror_project_settings(
                app,
                id,
                mirror_scripts,
                mirror_model,
                mirror_env,
                mirror_autopull,
            )?;
            Ok(project_value(app, &updated))
        }
        "project.delete" => {
            let id = parse_id(payload.get("projectId"))
                .ok_or_else(|| "projectId required".to_string())?;
            let force = payload.get("force") == Some(&Value::Bool(true));
            let result = if force {
                app.store.delete_project_forced(id)
            } else {
                app.store.delete_project(id)
            };
            match result {
                Ok(Some(project)) => Ok(project_value(app, &project)),
                Ok(None) => Err("Project not found".to_string()),
                Err(error) => Err(format!("{error:#}")),
            }
        }
        other => Err(format!("unsupported mutation: {other}")),
    }
}

async fn projects_create_new(app: &App, payload: &Value) -> Result<Value, String> {
    let name = payload_str(payload, "name")?.to_string();
    let slug: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    let slug = if slug.is_empty() { "project".to_string() } else { slug };
    let base = data_base(app);
    let suffix = crate::server::random_hex::<4>().map_err(|e| e.to_string())?;
    let dir = base.join("new-projects").join(format!("{slug}-{suffix}"));
    crate::workspace::init_repo(&dir)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let mut commit_error: Option<String> = None;
    let seed = async {
        tokio::fs::write(dir.join("README.md"), format!("# {name}\n"))
            .await
            .map_err(|error| error.to_string())?;
        crate::workspace::stage(&dir, "README.md")
            .await
            .map_err(|error| format!("{error:#}"))?;
        crate::workspace::commit(&dir, "Initial commit")
            .await
            .map_err(|error| format!("{error:#}"))?;
        Ok::<(), String>(())
    };
    if let Err(error) = seed.await {
        commit_error = Some(error);
    }
    let dir_str = dir.to_string_lossy().into_owned();
    let project = app
        .store
        .add_project(&dir_str, &name)
        .map_err(|error| error.to_string())?;
    let mut result = json!({
        "projectId": project.id.to_string(),
        "workspaceRoot": dir_str,
    });
    if let Some(message) = commit_error {
        result["commitError"] = json!(message);
    }
    Ok(result)
}

fn scheduled_task_value(
    app: &App,
    schedule: &crate::store::Schedule,
) -> Option<Value> {
    let thread = app.store.thread(schedule.thread_id).ok().flatten()?;
    let title = if schedule.title.trim().is_empty() {
        schedule
            .prompt
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .unwrap_or("Scheduled prompt")
            .chars()
            .take(200)
            .collect::<String>()
    } else {
        schedule.title.clone()
    };
    let schedule_value = if let Some(_token) = &schedule.webhook_token {
        json!({ "type": "webhook", "signature": null })
    } else if schedule.schedule_type == "fixed_time" {
        let mut fixed = json!({
            "type": "fixed_time",
            "timeOfDay": schedule.time_of_day,
        });
        if !schedule.weekdays.is_empty() {
            fixed["weekdays"] = json!(schedule.weekdays);
        }
        fixed
    } else {
        match schedule.interval_seconds {
            Some(seconds) if seconds > 0 => {
                json!({ "type": "interval", "everyMs": seconds * 1000 })
            }
            _ => json!({ "type": "once", "runAt": iso_utc(schedule.next_at) }),
        }
    };
    let mut value = json!({
        "id": schedule.id.to_string(),
        "title": title,
        "prompt": schedule.prompt,
        "enabled": schedule.enabled,
        "schedule": schedule_value,
        "projectId": thread.project_id.to_string(),
        "threadId": schedule.thread_id.to_string(),
        "workspaceStrategy": { "type": "root" },
        "modelSelection": crate::server::model_selection(&thread),
        "runtimeMode": crate::server::thread_runtime_mode(&thread),
        "interactionMode": "default",
        "createdBy": "user",
        "creationSource": "web",
        "createdAt": iso_utc(schedule.created_at),
        "updatedAt": iso_utc(schedule.updated_at),
        "nextRunAt": if schedule.enabled { json!(iso_utc(schedule.next_at)) } else { Value::Null },
        "lastRunAt": schedule.last_run_at.map(iso_utc),
        "lastRunStatus": if schedule.last_run_at.is_some() { "succeeded" } else { "never" },
        "lastRunError": null,
        "runCount": schedule.run_count,
    });
    if let Some(token) = &schedule.webhook_token {
        value["webhook"] = json!({
            "path": format!("/api/hooks/{}/{}", schedule.id, token),
            "url": null,
            "hasSecret": false,
        });
    }
    Some(value)
}

fn all_scheduled_task_values(app: &App) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for schedule in app
        .store
        .all_schedules()
        .map_err(|error| error.to_string())?
    {
        if let Some(value) = scheduled_task_value(app, &schedule) {
            out.push(value);
        }
    }
    Ok(out)
}

fn scheduled_tasks_list_value(app: &App) -> Result<Value, String> {
    Ok(json!({
        "tasks": all_scheduled_task_values(app)?,
        "timeZone": "UTC",
    }))
}

async fn scheduled_tasks_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    tx.send(chunk_frame(id, vec![scheduled_tasks_list_value(app)?]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await; // interval's first tick is immediate; don't resend yet
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tick.tick() => {}
        }
        tx.send(chunk_frame(id, vec![scheduled_tasks_list_value(app)?]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
}

/// Parse an ISO-8601 datetime with `Z` or `±HH:MM` offset to epoch seconds.
fn parse_iso_offset(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date_time, offset_seconds) = if let Some(stripped) = text.strip_suffix('Z') {
        (stripped, 0i64)
    } else if text.len() > 6 && (text.as_bytes()[text.len() - 6] == b'+' || text.as_bytes()[text.len() - 6] == b'-') {
        let sign = if text.as_bytes()[text.len() - 6] == b'-' { -1 } else { 1 };
        let hours: i64 = text[text.len() - 5..text.len() - 3].parse().ok()?;
        let minutes: i64 = text[text.len() - 2..].parse().ok()?;
        (text[..text.len() - 6].trim_end_matches(['+', '-'].as_ref()), sign * (hours * 3600 + minutes * 60))
    } else {
        (text, 0)
    };
    let (date, time) = date_time.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next().unwrap_or("0").parse().ok()?;
    let second: i64 = time_parts.next().unwrap_or("0").split('.').next()?.parse().ok()?;
    // days-from-civil (Howard Hinnant's algorithm)
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds)
}

fn find_schedule(app: &App, payload: &Value) -> Result<crate::store::Schedule, String> {
    let id = parse_id(payload.get("id")).ok_or_else(|| "id required".to_string())?;
    app.store
        .all_schedules()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|schedule| schedule.id == id)
        .ok_or_else(|| "Scheduled task not found".to_string())
}

async fn scheduled_tasks_upsert(app: &App, payload: &Value) -> Result<Value, String> {
    let prompt = payload_str(payload, "prompt")?.to_string();
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("Scheduled prompt")
        .to_string();
    let enabled = payload.get("enabled") == Some(&Value::Bool(true));
    let schedule = payload.get("schedule").cloned().unwrap_or(Value::Null);
    let schedule_type = schedule.get("type").and_then(Value::as_str).unwrap_or("");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    enum ScheduleKind {
        Timed(i64, Option<i64>),
        Fixed { time_of_day: String, weekdays: Vec<i64> },
    }
    let kind: ScheduleKind = match schedule_type {
        "interval" => {
            let every_ms = schedule
                .get("everyMs")
                .and_then(Value::as_i64)
                .ok_or_else(|| "everyMs required".to_string())?;
            if every_ms < 60_000 {
                return Err("interval minimum is 60000ms".to_string());
            }
            ScheduleKind::Timed(every_ms / 1000, Some(every_ms / 1000))
        }
        "once" => {
            let run_at_raw = schedule
                .get("runAt")
                .and_then(Value::as_str)
                .ok_or_else(|| "runAt required".to_string())?;
            let run_at = parse_iso_offset(run_at_raw)
                .ok_or_else(|| "runAt must be an ISO date and time with an offset".to_string())?;
            ScheduleKind::Timed((run_at - now).max(0), None)
        }
        "fixed_time" => {
            let time_of_day = schedule
                .get("timeOfDay")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "timeOfDay required".to_string())?
                .to_string();
            let (hour_text, minute_text) = time_of_day
                .split_once(':')
                .ok_or_else(|| "timeOfDay must be HH:MM".to_string())?;
            let hour: i64 = hour_text.parse().map_err(|_| "timeOfDay must be HH:MM".to_string())?;
            let minute: i64 = minute_text
                .parse()
                .map_err(|_| "timeOfDay must be HH:MM".to_string())?;
            if !(0..=23).contains(&hour)
                || hour_text.len() > 2
                || !(0..=59).contains(&minute)
                || minute_text.len() != 2
            {
                return Err("timeOfDay must be HH:MM".to_string());
            }
            let mut weekdays: Vec<i64> = Vec::new();
            if let Some(days) = schedule.get("weekdays") {
                let Some(days) = days.as_array() else {
                    return Err("weekdays must be an array of integers 0-6".to_string());
                };
                for day in days {
                    let Some(day) = day.as_i64().filter(|day| (0..=6).contains(day)) else {
                        return Err("weekdays must be integers between 0 and 6".to_string());
                    };
                    if !weekdays.contains(&day) {
                        weekdays.push(day);
                    }
                }
                weekdays.sort_unstable();
            }
            ScheduleKind::Fixed {
                time_of_day,
                weekdays,
            }
        }
        "webhook" => {
            if schedule.get("signature").is_some_and(|v| !v.is_null()) {
                return Err("webhook signatures are not supported".to_string());
            }
            ScheduleKind::Timed(0, None)
        }
        other => return Err(format!("unsupported schedule type: {other}")),
    };
    let is_webhook = schedule_type == "webhook";

    let existing_id = parse_id(payload.get("id"));
    if let Some(existing_id) = existing_id {
        let existing = app
            .store
            .all_schedules()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|s| s.id == existing_id)
            .ok_or_else(|| "Scheduled task not found".to_string())?;
        let target_thread = parse_id(payload.get("threadId")).unwrap_or(existing.thread_id);
        if target_thread == existing.thread_id {
            let mut updated = match &kind {
                ScheduleKind::Fixed {
                    time_of_day,
                    weekdays,
                } => app
                    .store
                    .update_schedule_fixed_titled(
                        existing_id,
                        &title,
                        &prompt,
                        time_of_day,
                        weekdays,
                        enabled,
                    )
                    .map_err(|error| error.to_string())?,
                ScheduleKind::Timed(delay, interval) => app
                    .store
                    .update_schedule_titled(
                        existing_id,
                        &title,
                        &prompt,
                        now + delay,
                        *interval,
                        enabled,
                    )
                    .map_err(|error| error.to_string())?,
            }
            .ok_or_else(|| "Scheduled task not found".to_string())?;
            if is_webhook && updated.webhook_token.is_none() {
                let token =
                    crate::server::random_hex::<24>().map_err(|e| e.to_string())?;
                app.store
                    .set_schedule_webhook_token(updated.thread_id, updated.id, Some(&token))
                    .map_err(|error| error.to_string())?;
                updated.webhook_token = Some(token);
            }
            let value = scheduled_task_value(app, &updated)
                .ok_or_else(|| "Scheduled task not found".to_string())?;
            return Ok(json!({ "task": value }));
        }
        app.store
            .delete_schedule(existing.thread_id, existing_id)
            .map_err(|error| error.to_string())?;
    } else if payload.get("requireExisting") == Some(&Value::Bool(true)) {
        return Err("Scheduled task not found".to_string());
    }

    // Create path: bind to the named thread or mint a new one.
    let thread_id = match parse_id(payload.get("threadId")) {
        Some(thread_id) => thread_id,
        None => {
            let project_id = parse_id(payload.get("projectId"))
                .ok_or_else(|| "projectId required".to_string())?;
            let selection = payload.get("modelSelection").cloned().unwrap_or(Value::Null);
            let (provider, model) = selection_parts(&selection);
            if provider.is_empty() {
                return Err("modelSelection.instanceId required".to_string());
            }
            let writable =
                payload.get("runtimeMode").and_then(Value::as_str) != Some("approval-required");
            let strategy = payload.get("workspaceStrategy").cloned().unwrap_or(Value::Null);
            let settings = Settings {
                title: title.clone(),
                provider,
                model,
                effort: None,
                writable,
            };
            let thread = match strategy.get("type").and_then(Value::as_str).unwrap_or("") {
                "existing_worktree" => {
                    let cwd = strategy
                        .get("worktreePath")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .ok_or_else(|| "worktreePath required".to_string())?
                        .to_string();
                    let validated = settings.validate().map_err(|e| e.message().to_string())?;
                    app.store
                        .add_thread(project_id, &cwd, &validated)
                        .map_err(|error| error.to_string())?
                }
                _ => {
                    let branch = match strategy.get("type").and_then(Value::as_str) {
                        Some("worktree") => strategy
                            .get("branch")
                            .and_then(Value::as_str)
                            .or_else(|| strategy.get("baseRef").and_then(Value::as_str))
                            .map(str::to_string),
                        Some("root") => strategy
                            .get("branch")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        _ => None,
                    };
                    app.add_thread(NewThread {
                        project_id,
                        branch,
                        settings,
                    })
                    .await
                    .map_err(|e| e.message().to_string())?
                }
            };
            thread.id
        }
    };
    let schedule = match &kind {
        ScheduleKind::Fixed {
            time_of_day,
            weekdays,
        } => app
            .store
            .add_schedule_fixed_titled(thread_id, &title, &prompt, time_of_day, weekdays)
            .map_err(|error| error.to_string())?,
        ScheduleKind::Timed(delay, interval) => app
            .store
            .add_schedule_titled(thread_id, &title, &prompt, *delay, *interval)
            .map_err(|error| error.to_string())?,
    };
    if !enabled {
        app.store
            .set_schedule_enabled(thread_id, schedule.id, false)
            .map_err(|error| error.to_string())?;
    }
    if is_webhook {
        let token = crate::server::random_hex::<24>().map_err(|e| e.to_string())?;
        app.store
            .set_schedule_webhook_token(thread_id, schedule.id, Some(&token))
            .map_err(|error| error.to_string())?;
    }
    let refreshed = app
        .store
        .all_schedules()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|s| s.id == schedule.id)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    let value = scheduled_task_value(app, &refreshed)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    Ok(json!({ "task": value }))
}

async fn scheduled_tasks_set_enabled(app: &App, payload: &Value) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    let enabled = payload.get("enabled") == Some(&Value::Bool(true));
    app.store
        .set_schedule_enabled(schedule.thread_id, schedule.id, enabled)
        .map_err(|error| error.to_string())?;
    let refreshed = app
        .store
        .all_schedules()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|s| s.id == schedule.id)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    let value = scheduled_task_value(app, &refreshed)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    Ok(json!({ "task": value }))
}

async fn scheduled_tasks_delete(app: &App, payload: &Value) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    app.store
        .delete_schedule(schedule.thread_id, schedule.id)
        .map_err(|error| error.to_string())?;
    Ok(json!({ "id": schedule.id.to_string() }))
}

async fn scheduled_tasks_run_now(app: &App, payload: &Value) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    app.send(schedule.thread_id, schedule.prompt.clone())
        .await
        .map_err(|error| error.message().to_string())?;
    app.store
        .record_schedule_run(schedule.id)
        .map_err(|error| error.to_string())?;
    let schedule = app
        .store
        .all_schedules()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|entry| entry.id == schedule.id)
        .unwrap_or(schedule);
    let value = scheduled_task_value(app, &schedule)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    Ok(json!({ "task": value }))
}

fn terminal_summary_value(app: &App, snapshot: &crate::pty::TerminalSnapshot) -> Value {
    let cwd = if snapshot.cwd.is_empty() {
        app.store
            .thread(snapshot.thread_id)
            .ok()
            .flatten()
            .map(|thread| thread.cwd)
            .unwrap_or_else(|| ".".to_string())
    } else {
        snapshot.cwd.clone()
    };
    json!({
        "threadId": snapshot.thread_id.to_string(),
        "terminalId": snapshot.terminal_id,
        "cwd": cwd,
        "worktreePath": null,
        "status": snapshot.status,
        "pid": snapshot.pid,
        "exitCode": snapshot.exit_code,
        "exitSignal": snapshot.exit_signal,
        "hasRunningSubprocess": snapshot.running,
        "label": snapshot.label,
        "updatedAt": iso_utc(snapshot.updated_at),
    })
}

fn terminal_summary_fingerprint(snapshot: &crate::pty::TerminalSnapshot) -> String {
    format!(
        "{}|{:?}|{:?}|{:?}|{}|{}|{}|{}",
        snapshot.status,
        snapshot.pid,
        snapshot.exit_code,
        snapshot.exit_signal,
        snapshot.running,
        snapshot.label,
        snapshot.cols,
        snapshot.rows,
    )
}

async fn terminal_metadata_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    type Key = (i64, String);
    let mut known: std::collections::HashMap<Key, String> = Default::default();
    let initial = app.terminals.session_snapshots().await;
    for snapshot in &initial {
        known.insert(
            (snapshot.thread_id, snapshot.terminal_id.clone()),
            terminal_summary_fingerprint(snapshot),
        );
    }
    let event = json!({
        "type": "snapshot",
        "terminals": initial.iter().map(|s| terminal_summary_value(app, s)).collect::<Vec<_>>(),
    });
    tx.send(chunk_frame(id, vec![event]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let current = app.terminals.session_snapshots().await;
        let mut current_map: std::collections::HashMap<Key, String> = Default::default();
        let mut events = Vec::new();
        for snapshot in &current {
            let key = (snapshot.thread_id, snapshot.terminal_id.clone());
            let fingerprint = terminal_summary_fingerprint(snapshot);
            if known.get(&key) != Some(&fingerprint) {
                events.push(json!({
                    "type": "upsert",
                    "terminal": terminal_summary_value(app, snapshot),
                }));
            }
            current_map.insert(key, fingerprint);
        }
        for (tid, terminal_id) in known.keys() {
            if !current_map.contains_key(&(*tid, terminal_id.clone())) {
                events.push(json!({
                    "type": "remove",
                    "threadId": tid.to_string(),
                    "terminalId": terminal_id,
                }));
            }
        }
        known = current_map;
        if !events.is_empty() {
            tx.send(chunk_frame(id, events))
                .await
                .map_err(|_| "connection closed".to_string())?;
        }
    }
}

async fn review_diff_preview(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let root = std::path::Path::new(&cwd);
    let ignore_whitespace = payload.get("ignoreWhitespace") == Some(&Value::Bool(true));
    let metadata_only = payload.get("metadataOnly") == Some(&Value::Bool(true));
    let include_fingerprints =
        payload.get("includeFileFingerprints") == Some(&Value::Bool(true));
    let requested_kind = payload
        .get("sourceKind")
        .and_then(Value::as_str)
        .map(str::to_string);
    let file_path = payload
        .get("file")
        .and_then(|file| file.get("path"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let files_value = |stats: &[crate::workspace::DiffStat]| -> Value {
        Value::Array(
            stats
                .iter()
                .filter(|stat| file_path.as_deref().is_none_or(|path| stat.path == path))
                .map(|stat| {
                    let mut entry = json!({
                        "path": stat.path,
                        "previousPath": Value::Null,
                        "additions": stat.additions,
                        "deletions": stat.deletions,
                    });
                    if include_fingerprints
                        && let Some(fingerprint) = &stat.fingerprint
                    {
                        entry["fingerprint"] = json!(fingerprint);
                    }
                    entry
                })
                .collect(),
        )
    };

    if let Some(rev) = payload
        .get("commitSha")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|rev| !rev.is_empty())
    {
        let (sha, subject, parent) = crate::workspace::resolve_review_commit(root, rev)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let Some(parent) = parent else {
            return Err("commit has no parent to diff against".to_string());
        };
        let range = format!("{parent}..{sha}");
        let stats = crate::workspace::diff_stats(root, &range, ignore_whitespace, &sha)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let diff = if metadata_only && file_path.is_none() {
            String::new()
        } else {
            crate::workspace::diff_range_opts(
                root,
                &range,
                ignore_whitespace,
                file_path.as_deref(),
            )
            .await
            .map_err(|error| format!("{error:#}"))?
        };
        let truncated = diff.contains("[output truncated]");
        let hash = crate::workspace::revision(&diff);
        let mut source = json!({
            "id": sha,
            "kind": "commit",
            "title": format!("Commit {}", &sha[..sha.len().min(7)]),
            "baseRef": parent,
            "headRef": sha,
            "diff": diff,
            "diffHash": hash,
            "truncated": truncated,
            "files": files_value(&stats),
        });
        if !subject.is_empty() {
            source["commitSubject"] = json!(subject);
        }
        if metadata_only && file_path.is_none() {
            source["patchesDeferred"] = json!(true);
        }
        return Ok(json!({
            "cwd": cwd,
            "generatedAt": now_iso(),
            "sources": [source],
        }));
    }

    let head_ref = crate::workspace::current_branch(root)
        .await
        .ok()
        .map(|branch| json!(branch))
        .unwrap_or(Value::Null);

    // Uncommitted changes.
    let working_diff = crate::workspace::diff_range_opts(
        root,
        "HEAD",
        ignore_whitespace,
        file_path.as_deref(),
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let working_stats = crate::workspace::diff_stats(root, "HEAD", ignore_whitespace, "HEAD")
        .await
        .map_err(|error| format!("{error:#}"))?;

    // Changes against the base branch (explicit, or the checkout's default).
    let base = match payload.get("baseRef").and_then(Value::as_str) {
        Some(base) if !base.trim().is_empty() => base.trim().to_string(),
        _ => crate::workspace::default_branch(root)
            .await
            .ok_or_else(|| "baseRef required (no default branch found)".to_string())?,
    };
    let branch_range = format!("{base}...HEAD");
    let branch_diff = crate::workspace::diff_range_opts(
        root,
        &branch_range,
        ignore_whitespace,
        file_path.as_deref(),
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let branch_stats =
        crate::workspace::diff_stats(root, &branch_range, ignore_whitespace, "HEAD")
            .await
            .map_err(|error| format!("{error:#}"))?;

    let source = |id: &str,
                  kind: &str,
                  title: String,
                  base_ref: Value,
                  head_ref: Value,
                  diff: String,
                  stats: &[crate::workspace::DiffStat]|
     -> Value {
        let truncated = diff.contains("[output truncated]");
        let hash = crate::workspace::revision(&diff);
        let (diff, deferred) = if metadata_only && file_path.is_none() {
            (String::new(), true)
        } else {
            (diff, false)
        };
        let mut value = json!({
            "id": id,
            "kind": kind,
            "title": title,
            "baseRef": base_ref,
            "headRef": head_ref,
            "diff": diff,
            "diffHash": hash,
            "truncated": truncated,
            "files": files_value(stats),
        });
        if deferred {
            value["patchesDeferred"] = json!(true);
        }
        value
    };

    let mut sources = vec![
        source(
            "working-tree",
            "working-tree",
            "Uncommitted".to_string(),
            json!("HEAD"),
            Value::Null,
            working_diff,
            &working_stats,
        ),
        source(
            "branch-range",
            "branch-range",
            format!("Changes vs {base}"),
            json!(base),
            head_ref,
            branch_diff,
            &branch_stats,
        ),
    ];
    if let Some(kind) = requested_kind {
        sources.retain(|source| source["kind"] == json!(kind));
        if sources.is_empty() {
            return Err(format!("unsupported sourceKind: {kind}"));
        }
    }
    Ok(json!({
        "cwd": cwd,
        "generatedAt": now_iso(),
        "sources": sources,
    }))
}

async fn review_diff_file_contents(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let old_path = payload_str(payload, "oldPath")?;
    let new_path = payload_str(payload, "newPath")?;
    let source_kind = payload
        .get("sourceKind")
        .and_then(Value::as_str)
        .unwrap_or("working-tree");
    let change_type = payload
        .get("changeType")
        .and_then(Value::as_str)
        .unwrap_or("change");
    let root = std::path::Path::new(&cwd);
    let text_at = |contents: String, path: &str| -> Result<String, String> {
        if contents.contains('\0') {
            return Err(format!("Cannot expand binary file '{path}'."));
        }
        Ok(contents)
    };
    let (old_revision, new_revision, working_new) = match source_kind {
        "working-tree" => (
            payload
                .get("baseRef")
                .and_then(Value::as_str)
                .unwrap_or("HEAD")
                .to_string(),
            None,
            true,
        ),
        "branch-range" => {
            let base = match payload.get("baseRef").and_then(Value::as_str) {
                Some(base) if !base.trim().is_empty() => base.trim().to_string(),
                _ => crate::workspace::default_branch(root)
                    .await
                    .ok_or_else(|| {
                        "baseRef required (no default branch found)".to_string()
                    })?,
            };
            let merge_base = crate::workspace::merge_base(root, &base)
                .await
                .map_err(|error| format!("{error:#}"))?;
            (merge_base, None, true)
        }
        "commit" => {
            let head = payload
                .get("headRef")
                .and_then(Value::as_str)
                .ok_or_else(|| "headRef required for commit".to_string())?;
            let (sha, _, parent) = crate::workspace::resolve_review_commit(root, head)
                .await
                .map_err(|error| format!("{error:#}"))?;
            let Some(parent) = parent else {
                return Err("Selected commit is no longer available.".to_string());
            };
            if payload.get("baseRef").and_then(Value::as_str) != Some(parent.as_str()) {
                return Err("Selected commit changed. Refresh the comparison.".to_string());
            }
            (parent, Some(sha), false)
        }
        other => return Err(format!("unsupported sourceKind: {other}")),
    };
    let old_contents = if change_type == "new" {
        String::new()
    } else {
        text_at(
            crate::workspace::show_file(root, &old_revision, old_path)
                .await
                .map_err(|error| format!("{error:#}"))?,
            old_path,
        )?
    };
    let new_contents = if change_type == "deleted" {
        String::new()
    } else if working_new {
        text_at(
            crate::workspace::read(root, new_path)
                .await
                .map_err(|error| format!("{error:#}"))?,
            new_path,
        )?
    } else {
        text_at(
            crate::workspace::show_file(
                root,
                new_revision.as_deref().expect("commit new revision"),
                new_path,
            )
            .await
            .map_err(|error| format!("{error:#}"))?,
            new_path,
        )?
    };
    Ok(json!({
        "oldContents": old_contents,
        "newContents": new_contents,
    }))
}

fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(path)
}

async fn filesystem_browse(app: &App, payload: &Value) -> Result<Value, String> {
    // Empty/missing partialPath opens the configured base (or cwd).
    let mut partial = payload
        .get("partialPath")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // Empty path opens the Add Project base directory when configured
    // (upstream `addProjectBaseDirectory`; empty means "~/" there too).
    if partial.trim().is_empty()
        && let Ok(settings) = merged_server_settings(app)
        && let Some(base) = settings
            .get("addProjectBaseDirectory")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|base| !base.is_empty())
    {
        partial = base.to_string();
    }
    let ends_with_separator = partial.ends_with('/') || partial.ends_with('\\');
    let mut target = expand_home(if ends_with_separator {
        partial.trim_end_matches(['/', '\\'])
    } else {
        partial.as_str()
    });
    if !target.is_absolute() {
        let base = payload
            .get("cwd")
            .and_then(Value::as_str)
            .map(|cwd| std::path::PathBuf::from(cwd.trim()))
            .filter(|cwd| !cwd.as_os_str().is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });
        target = base.join(target);
    }
    let (parent, prefix) = if ends_with_separator {
        (target, String::new())
    } else {
        match tokio::fs::metadata(&target).await {
            Ok(meta) if meta.is_dir() => (target.clone(), String::new()),
            _ => {
                let parent = target
                    .parent()
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| std::path::PathBuf::from("/"));
                let prefix = target
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                (parent, prefix)
            }
        }
    };
    let lower_prefix = prefix.to_lowercase();
    let show_hidden = ends_with_separator || prefix.starts_with('.');
    let mut read_dir = tokio::fs::read_dir(&parent)
        .await
        .map_err(|error| format!("read_directory_failed: {error}"))?;
    let mut entries = Vec::new();
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .map_err(|error| error.to_string())?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Folder picker: only directories (symlinks are followed), matching upstream.
        if !name.to_lowercase().starts_with(&lower_prefix)
            || (!show_hidden && name.starts_with('.'))
            || name.trim_end() != name
        {
            continue;
        }
        // `DirEntry::metadata` does not follow symlinks; the picker offers
        // symlinks that resolve to a folder, so stat the path itself.
        let is_dir = tokio::fs::metadata(entry.path())
            .await
            .map(|meta| meta.is_dir())
            .unwrap_or(false);
        if !is_dir {
            continue;
        }
        entries.push(json!({
            "name": name,
            "fullPath": entry.path().to_string_lossy(),
        }));
    }
    entries.sort_by(|a, b| {
        natural_cmp(
            a["name"].as_str().unwrap_or_default(),
            b["name"].as_str().unwrap_or_default(),
        )
    });
    Ok(json!({
        "parentPath": parent.to_string_lossy(),
        "entries": entries,
    }))
}

/// Case-insensitive numeric-aware ordering (`dir2` before `dir10`).
fn natural_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    let mut left_chars = left.chars().peekable();
    let mut right_chars = right.chars().peekable();
    loop {
        match (left_chars.peek().copied(), right_chars.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(a), Some(b)) if a.is_ascii_digit() && b.is_ascii_digit() => {
                let mut left_number = String::new();
                while let Some(digit) = left_chars.peek().copied().filter(char::is_ascii_digit) {
                    left_number.push(digit);
                    left_chars.next();
                }
                let mut right_number = String::new();
                while let Some(digit) = right_chars.peek().copied().filter(char::is_ascii_digit) {
                    right_number.push(digit);
                    right_chars.next();
                }
                let left_trimmed = left_number.trim_start_matches('0');
                let right_trimmed = right_number.trim_start_matches('0');
                let ordering = left_trimmed
                    .len()
                    .cmp(&right_trimmed.len())
                    .then_with(|| left_trimmed.cmp(right_trimmed))
                    .then_with(|| left_number.len().cmp(&right_number.len()));
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            (Some(a), Some(b)) => {
                let ordering = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
                left_chars.next();
                right_chars.next();
            }
        }
    }
}

async fn filesystem_get_metadata(payload: &Value) -> Result<Value, String> {
    let paths = payload
        .get("paths")
        .and_then(Value::as_array)
        .ok_or_else(|| "paths required".to_string())?;
    if paths.is_empty() || paths.len() > 64 {
        return Err("paths must contain 1 to 64 entries".to_string());
    }
    let mut entries = Vec::new();
    for raw in paths {
        let Some(path) = raw.as_str().map(str::trim).filter(|p| !p.is_empty()) else {
            entries.push(Value::Null);
            continue;
        };
        let resolved = expand_home(path);
        match tokio::fs::metadata(&resolved).await {
            Ok(meta) if meta.is_dir() => {
                entries.push(json!({ "kind": "directory" }));
            }
            Ok(meta) if meta.is_file() => {
                entries.push(json!({
                    "kind": "file",
                    "byteLength": meta.len(),
                    "mimeType": file_mime(&resolved),
                }));
            }
            Ok(_) => entries.push(json!({ "kind": "other" })),
            Err(_) => entries.push(Value::Null),
        }
    }
    Ok(json!({ "entries": entries }))
}

fn file_mime(path: &std::path::Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" => "text/javascript",
        "md" | "txt" | "rs" | "toml" | "yml" | "yaml" | "ts" | "tsx" | "jsx" => "text/plain",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => "application/octet-stream",
    }
}

fn folder_state(path: &std::path::Path) -> &'static str {
    if path.join(".git").exists() {
        "git"
    } else if path.exists() {
        "plain"
    } else {
        "missing"
    }
}

async fn workspace_list_folders(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id =
        parse_id(payload.get("projectId")).ok_or_else(|| "projectId required".to_string())?;
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    // Upstream: discovered-then-added tracked folders (the project root itself
    // is not an entry), classified git/plain/missing with commit presence.
    let mut folders = Vec::new();
    for tracked in merged_tracked_folders(&project) {
        let path_text = tracked["path"].as_str().unwrap_or_default().to_string();
        let path = std::path::Path::new(&path_text);
        let state = folder_state(path);
        let mut folder = json!({
            "name": tracked["name"].as_str().unwrap_or_default(),
            "path": path_text,
            "state": state,
        });
        if tracked.get("discovered") == Some(&Value::Bool(true)) {
            folder["discovered"] = json!(true);
        }
        if state == "git"
            && let Some(has_commits) = crate::workspace::has_commits(path).await
        {
            folder["hasCommits"] = json!(has_commits);
        }
        folders.push(folder);
    }
    Ok(json!({ "folders": folders }))
}

fn task_folder_value(folder: &crate::store::TaskFolder) -> Value {
    json!({
        "root": folder.root,
        "projectId": folder.project_id.to_string(),
        "projectRoot": folder.project_root,
        "anchor": folder.anchor,
        "projectPath": folder.project_path,
        "projectIsWorktree": folder.project_is_worktree,
        "repositories": parse_stored_json(&folder.repositories_json),
    })
}

fn find_task_folder(app: &App, path: &str) -> Result<Option<crate::store::TaskFolder>, String> {
    let named = std::path::Path::new(path);
    if !named.is_absolute() {
        return Ok(None);
    }
    if let Some(folder) = app
        .store
        .task_folder_containing(path)
        .map_err(|error| error.to_string())?
    {
        return Ok(Some(folder));
    }
    match std::fs::canonicalize(named) {
        Ok(canonical) => app
            .store
            .task_folder_containing(&canonical.to_string_lossy())
            .map_err(|error| error.to_string()),
        Err(_) => Ok(None),
    }
}

fn workspace_task_folder(app: &App, payload: &Value) -> Result<Value, String> {
    let worktree_path = payload_str(payload, "worktreePath")?;
    let folder = find_task_folder(app, worktree_path)?;
    Ok(json!({
        "taskFolder": folder.as_ref().map(task_folder_value),
    }))
}

fn deepest_common_ancestor<'a>(
    paths: &[&'a std::path::Path],
) -> Option<std::path::PathBuf> {
    let first = paths.first()?;
    let mut common: Vec<std::ffi::OsString> = first
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(part) => Some(part.to_os_string()),
            std::path::Component::RootDir => None,
            _ => None,
        })
        .collect();
    for path in &paths[1..] {
        let parts: Vec<std::ffi::OsString> = path
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(part) => Some(part.to_os_string()),
                _ => None,
            })
            .collect();
        let mut keep = 0;
        while keep < common.len() && keep < parts.len() && common[keep] == parts[keep] {
            keep += 1;
        }
        common.truncate(keep);
        if common.is_empty() {
            break;
        }
    }
    let mut ancestor = std::path::PathBuf::from("/");
    for part in common {
        ancestor.push(part);
    }
    Some(ancestor)
}

/// Plan + create the multi-repo task folder for a freshly created project
/// worktree (upstream `TaskFolders` create, default selection). Returns the
/// folder when one was laid out; `None` for a single-checkout worktree
/// (no tracked git folders with commits, more than 8 of them, or a
/// `t3.json` worktree layout this port does not execute).
pub(crate) async fn create_task_folder_for_worktree(
    app: &App,
    project: &crate::store::Project,
    project_worktree_path: &std::path::Path,
    branch: &str,
) -> Result<Option<crate::store::TaskFolder>, String> {
    let root = std::path::Path::new(&project.path);
    if let Ok(raw) = std::fs::read_to_string(root.join("t3.json"))
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && parsed
            .get("worktreeLayout")
            .and_then(Value::as_object)
            .is_some_and(|layout| layout.contains_key("create"))
    {
        return Ok(None);
    }
    let mut candidates: Vec<Value> = Vec::new();
    for tracked in merged_tracked_folders(project) {
        let repo_path = tracked["path"].as_str().unwrap_or_default().to_string();
        let repo = std::path::Path::new(&repo_path);
        if canonical_key(repo) == canonical_key(root) {
            continue;
        }
        // Tracked = git repository, not a submodule (`.git` file = submodule
        // or linked worktree), default-selected only with commits.
        if !repo.join(".git").is_dir() {
            continue;
        }
        if crate::workspace::has_commits(repo).await != Some(true) {
            continue;
        }
        candidates.push(tracked);
    }
    if candidates.is_empty() || candidates.len() > 8 {
        return Ok(None);
    }
    let mut anchor_paths: Vec<&std::path::Path> = vec![root];
    for candidate in &candidates {
        anchor_paths.push(std::path::Path::new(candidate["path"].as_str().unwrap_or_default()));
    }
    let Some(anchor) = deepest_common_ancestor(&anchor_paths) else {
        return Ok(None);
    };
    let Ok(relative_project) = root.strip_prefix(&anchor) else {
        return Ok(None);
    };
    if relative_project.as_os_str().is_empty() {
        return Ok(None);
    }
    let mut task_root = project_worktree_path.to_path_buf();
    for _ in relative_project.components() {
        task_root.pop();
    }
    let project_is_worktree = root.join(".git").exists();
    let mut folder = crate::store::TaskFolder {
        root: task_root.to_string_lossy().into_owned(),
        real_root: std::fs::canonicalize(&task_root)
            .ok()
            .map(|c| c.to_string_lossy().into_owned()),
        project_id: project.id,
        project_root: project.path.clone(),
        anchor: anchor.to_string_lossy().into_owned(),
        project_path: project_worktree_path.to_string_lossy().into_owned(),
        project_is_worktree,
        repositories_json: "[]".to_string(),
        created_at: crate::store::now_secs(),
    };
    // Record the folder before creating any checkout (upstream ordering).
    app.store
        .upsert_task_folder(&folder)
        .map_err(|error| error.to_string())?;
    let mut repositories: Vec<Value> = Vec::new();
    let mut created_paths: Vec<std::path::PathBuf> = Vec::new();
    for candidate in &candidates {
        let repo_text = candidate["path"].as_str().unwrap_or_default().to_string();
        let repo = std::path::Path::new(&repo_text);
        let Ok(relative) = repo.strip_prefix(&anchor) else {
            continue;
        };
        let mapped = task_root.join(relative);
        if let Some(parent) = mapped.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        match crate::workspace::worktree(repo, &mapped, branch, None).await {
            Ok(()) => {
                created_paths.push(mapped.clone());
                repositories.push(json!({
                    "repositoryPath": repo_text,
                    "worktreePath": mapped.to_string_lossy(),
                    "name": candidate["name"].as_str().unwrap_or_default(),
                }));
            }
            Err(error) => {
                for created in &created_paths {
                    let _ = tokio::fs::remove_dir_all(created).await;
                }
                let _ = app.store.delete_task_folder(&folder.root);
                return Err(format!("{error:#}"));
            }
        }
    }
    folder.repositories_json =
        serde_json::to_string(&repositories).map_err(|e| e.to_string())?;
    if let Err(error) = app.store.upsert_task_folder(&folder) {
        for created in &created_paths {
            let _ = tokio::fs::remove_dir_all(created).await;
        }
        let _ = app.store.delete_task_folder(&folder.root);
        return Err(error.to_string());
    }
    Ok(Some(folder))
}

async fn workspace_add_task_folder_repository(
    app: &App,
    payload: &Value,
) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let repository_path = payload_str(payload, "repositoryPath")?.trim().to_string();
    let thread = app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "thread not found".to_string())?;
    let mut folder = find_task_folder(app, &thread.cwd)?.ok_or_else(|| {
        "This thread does not have a multi-repository task folder; start a new \
         worktree thread from a project with tracked repositories."
            .to_string()
    })?;
    let branch = crate::workspace::current_branch(std::path::Path::new(&thread.cwd))
        .await
        .map_err(|_| "This thread is not in a worktree with a checked-out branch.".to_string())?;
    let project = app
        .store
        .project(folder.project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    let tracked = merged_tracked_folders(&project);
    let wanted_key = canonical_key(std::path::Path::new(&repository_path));
    let entry = tracked
        .iter()
        .find(|row| {
            row["path"]
                .as_str()
                .is_some_and(|p| canonical_key(std::path::Path::new(p)) == wanted_key)
        })
        .ok_or_else(|| {
            format!("{repository_path} is not a tracked folder of this project")
        })?;
    let repo_text = entry["path"].as_str().unwrap_or_default().to_string();
    let repo = std::path::Path::new(&repo_text);
    let git_marker = repo.join(".git");
    if git_marker.is_file() {
        return Err(format!("{repository_path} is a submodule, not a repository of this project"));
    }
    if !git_marker.is_dir() {
        return Err(format!("{repository_path} is not a git repository"));
    }
    let mut repositories = match parse_stored_json(&folder.repositories_json) {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    if repositories.iter().any(|row| {
        row["repositoryPath"]
            .as_str()
            .is_some_and(|p| canonical_key(std::path::Path::new(p)) == wanted_key)
    }) {
        return Err(format!(
            "{repository_path} already has a worktree in this task folder"
        ));
    }
    let anchor = std::path::Path::new(&folder.anchor);
    let relative = repo
        .strip_prefix(anchor)
        .map_err(|_| {
            format!(
                "{repository_path} is outside the task folder; start a new worktree thread for it"
            )
        })?;
    let mapped = std::path::Path::new(&folder.root).join(relative);
    if mapped.exists() {
        return Err(format!(
            "target path is already occupied: {}",
            mapped.to_string_lossy()
        ));
    }
    if let Some(parent) = mapped.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| error.to_string())?;
    }
    crate::workspace::worktree(repo, &mapped, branch.as_str(), None)
        .await
        .map_err(|error| format!("{error:#}"))?;
    repositories.push(json!({
        "repositoryPath": repo_text,
        "worktreePath": mapped.to_string_lossy(),
        "name": entry["name"].as_str().unwrap_or_default(),
    }));
    folder.repositories_json =
        serde_json::to_string(&repositories).map_err(|e| e.to_string())?;
    if let Err(error) = app.store.upsert_task_folder(&folder) {
        let _ = tokio::fs::remove_dir_all(&mapped).await;
        return Err(error.to_string());
    }
    Ok(task_folder_value(&folder))
}

async fn workspace_scan_folders(payload: &Value) -> Result<Value, String> {
    let workspace_root = payload_str(payload, "workspaceRoot")?.to_string();
    let root = std::path::Path::new(&workspace_root);
    let canonical = tokio::fs::canonicalize(root)
        .await
        .map_err(|error| error.to_string())?;
    let is_git = canonical.join(".git").exists();
    let mut code_workspace_file: Value = Value::Null;
    let mut folders: Vec<Value> = Vec::new();
    // A VS Code workspace file at the root lists its folders explicitly.
    let mut from_code_workspace = false;
    if let Ok(entries) = crate::workspace::list(&canonical, "").await {
        for entry in &entries {
            if entry.path.ends_with(".code-workspace") && !entry.directory {
                if let Ok(text) = crate::workspace::read(&canonical, &entry.path).await
                    && let Ok(parsed) = serde_json::from_str::<Value>(&text)
                    && let Some(items) = parsed.get("folders").and_then(Value::as_array)
                {
                    code_workspace_file = json!(canonical.join(&entry.path).to_string_lossy());
                    from_code_workspace = true;
                    for item in items {
                        let Some(rel) = item.get("path").and_then(Value::as_str) else {
                            continue;
                        };
                        let joined = if std::path::Path::new(rel).is_absolute() {
                            std::path::PathBuf::from(rel)
                        } else {
                            canonical.join(rel)
                        };
                        let name = joined
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .filter(|n| !n.is_empty())
                            .unwrap_or_else(|| rel.to_string());
                        folders.push(json!({
                            "path": joined.to_string_lossy(),
                            "name": name,
                            "isGitRepository": joined.join(".git").exists(),
                            "source": "code-workspace",
                        }));
                    }
                }
                break;
            }
        }
        if !from_code_workspace {
            for entry in entries {
                if entry.directory {
                    let child = canonical.join(&entry.path);
                    folders.push(json!({
                        "path": child.to_string_lossy(),
                        "name": entry.name,
                        "isGitRepository": child.join(".git").exists(),
                        "source": "child",
                    }));
                }
            }
        }
    }
    Ok(json!({
        "workspaceRoot": canonical.to_string_lossy(),
        "isGitRepository": is_git,
        "codeWorkspaceFile": code_workspace_file,
        "folders": folders,
    }))
}

fn check_secret_source(payload: &Value) -> Value {
    let source = payload.get("source").cloned().unwrap_or(Value::Null);
    let provider = source
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let reference = source
        .get("reference")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if provider.contains("env") {
        match std::env::var(&reference) {
            Ok(value) if !value.is_empty() => json!({ "_tag": "Resolved" }),
            _ => json!({
                "_tag": "Failed",
                "detail": format!("environment variable {reference} is not set"),
            }),
        }
    } else {
        json!({
            "_tag": "Failed",
            "detail": format!("unsupported secret provider: {provider}"),
        })
    }
}

async fn clone_repository(payload: &Value) -> Result<Value, String> {
    let destination = payload_str(payload, "destinationPath")?.to_string();
    let dest = std::path::Path::new(&destination);
    let provider = payload.get("provider").and_then(Value::as_str);
    let repository = payload.get("repository").and_then(Value::as_str);
    let repository_info = clone_repository_info(provider, repository);
    let remote_url = match payload.get("remoteUrl").and_then(Value::as_str).map(str::trim).filter(|u| !u.is_empty()) {
        Some(url) => url.to_string(),
        None => {
            let provider_name = provider.unwrap_or("github");
            let repository = payload_str(payload, "repository")?;
            let host = clone_provider_host(provider_name);
            let protocol = payload
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .trim()
                .to_ascii_lowercase();
            if provider_name.trim().eq_ignore_ascii_case(crate::tanstack_source::KIND) {
                crate::tanstack_source::repository(repository)
                    .await
                    .and_then(|repo| repo.clone_url().map(ToOwned::to_owned))
                    .map_err(|error| format!("{error:#}"))?
            } else if protocol == "ssh" {
                let repo = repository.trim_end_matches(".git");
                format!("git@{host}:{repo}.git")
            } else if provider_name.trim().eq_ignore_ascii_case("cursor-origin") {
                let normalized = crate::cursor_origin::parse_origin_repository(repository)
                    .unwrap_or_else(|| repository.trim_end_matches(".git").to_string());
                format!("https://{host}/{normalized}.git")
            } else {
                format!("https://{host}/{repository}")
            }
        }
    };
    // Synchronous clones carry upstream's 120s budget; tracked clones
    // instead run until cancelled.
    match tokio::time::timeout(
        std::time::Duration::from_secs(120),
        crate::workspace::clone_repo_progress(&remote_url, dest, |_| {}),
    )
    .await
    {
        Ok(result) => result.map_err(|error| format!("{error:#}"))?,
        Err(_) => return Err("clone timed out after 120 seconds".to_string()),
    }
    Ok(json!({
        "cwd": destination,
        "remoteUrl": redact_clone_url(&remote_url),
        "repository": repository_info.unwrap_or(Value::Null),
    }))
}

async fn projects_ensure_scratch(app: &App) -> Result<Value, String> {
    let project = crate::draft_workspace::ensure_scratch(app)
        .await
        .map_err(|error| error.message().to_string())?;
    Ok(json!({ "projectId": project.id.to_string() }))
}

async fn projects_create_from_thread(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let thread = app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    let projects = app
        .store
        .projects()
        .map_err(|error| error.to_string())?;
    if let Some(existing) = projects.iter().find(|p| p.path == thread.cwd) {
        return Ok(json!({ "projectId": existing.id.to_string() }));
    }
    let canonical = tokio::fs::canonicalize(&thread.cwd)
        .await
        .map_err(|error| error.to_string())?;
    let canonical = canonical
        .to_str()
        .ok_or_else(|| "thread cwd must be UTF-8".to_string())?
        .to_string();
    if let Some(existing) = projects.iter().find(|p| p.path == canonical) {
        return Ok(json!({ "projectId": existing.id.to_string() }));
    }
    let name = thread_title(&thread).to_string();
    let project = app
        .store
        .add_project(&canonical, &name)
        .map_err(|error| error.to_string())?;
    Ok(json!({ "projectId": project.id.to_string() }))
}

async fn native_child_work(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let snapshot = view_snapshot(app, thread_id, principal)
        .map_err(|error| error.message().to_string())?;
    let mut children = Vec::new();
    for child_id in &snapshot.children {
        let Ok(child_snapshot) = view_snapshot(app, *child_id, principal) else {
            continue;
        };
        let child = &child_snapshot.thread;
        let prompt = child_snapshot
            .messages
            .iter()
            .find(|m| m.role == "user")
            .map(|m| m.text.clone())
            .unwrap_or_default();
        let total = child_snapshot.messages.len();
        let skip = total.saturating_sub(50);
        let steps: Vec<Value> = child_snapshot
            .messages
            .iter()
            .skip(skip)
            .enumerate()
            .map(|(offset, message)| {
                json!({
                    "index": skip + offset,
                    "type": message.role,
                    "status": null,
                    "text": message.text,
                    "toolCalls": [],
                })
            })
            .collect();
        children.push(json!({
            "conversationId": child.session_id.clone().unwrap_or_else(|| child.id.to_string()),
            "role": child.provider,
            "prompt": prompt,
            "steps": steps,
            "truncated": skip > 0,
        }));
    }
    Ok(json!({ "children": children }))
}

async fn command_output_stream(
    app: &App,
    principal: Principal,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let item_id =
        parse_id(payload.get("itemId")).ok_or_else(|| "itemId required".to_string())?;
    let snapshot = view_snapshot(app, thread_id, principal)
        .map_err(|error| error.message().to_string())?;
    let Some(start) = snapshot.messages.iter().position(|m| m.id == item_id) else {
        return Err("turn item not found".to_string());
    };
    let running = |app: &App| {
        app.store
            .thread(thread_id)
            .ok()
            .flatten()
            .is_some_and(|t| t.status == "running")
    };
    let initial_text = snapshot.messages[start].text.clone();
    let frame = json!({
        "kind": "replace",
        "text": initial_text,
        "truncated": false,
        "running": running(app),
    });
    tx.send(chunk_frame(id, vec![frame]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut seen = start + 1;
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(updated) if updated != thread_id => continue,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                let Ok(snapshot) = view_snapshot(app, thread_id, principal) else {
                    return Ok(());
                };
                if snapshot.messages.len() > seen {
                    let text: Vec<&str> = snapshot.messages[seen..]
                        .iter()
                        .map(|m| m.text.as_str())
                        .collect();
                    seen = snapshot.messages.len();
                    if !text.is_empty() {
                        let frame = json!({
                            "kind": "append",
                            "text": text.join("\n"),
                            "truncated": false,
                            "running": running(app),
                        });
                        tx.send(chunk_frame(id, vec![frame]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                }
            }
        }
    }
}

async fn workflows_stream(
    app: &App,
    tag: &str,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    // Definition files can change under the server (saved here or edited in
    // the folder), and the enabled gate can flip, so snapshots are recomputed
    // on store updates and once a second and resent only when they change.
    // Full snapshots are sent each time; upstream sends `changed` deltas to
    // clients that ask for them.
    let mut last: Option<String> = None;
    let mut updates = app.updates.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let value = if tag == "workflows.counts" {
            crate::workflows::counts_value(app)
        } else {
            let app = app.clone();
            tokio::task::spawn_blocking(move || crate::workflows::snapshot_value(&app))
                .await
                .map_err(|error| error.to_string())?
        };
        let text = value.to_string();
        if last.as_deref() != Some(text.as_str()) {
            tx.send(chunk_frame(id, vec![value]))
                .await
                .map_err(|_| "connection closed".to_string())?;
            last = Some(text);
        }
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tick.tick() => {}
        }
    }
}

fn workflows_get(app: &App, payload: &Value) -> Result<Value, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    let run_id = payload
        .get("runId")
        .and_then(Value::as_str)
        .ok_or_else(|| "runId required".to_string())?;
    crate::wf_engine::get_run_value(app, run_id)
}

fn workflows_about(app: &App, payload: &Value) -> Result<Value, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    crate::wf_engine::about_value(app, payload)
}

fn workflows_answered_by(principal: &Principal) -> String {
    match principal.device_id() {
        Some(id) => format!("device {id}"),
        None if principal.administers() => "administrator".to_string(),
        None => "operator".to_string(),
    }
}

async fn workflows_answer(
    app: &App,
    principal: &Principal,
    payload: &Value,
    conn_id: &str,
) -> Result<Value, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    let run_id = payload
        .get("runId")
        .and_then(Value::as_str)
        .ok_or_else(|| "runId required".to_string())?;
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    let choice = payload
        .get("choice")
        .and_then(Value::as_str)
        .ok_or_else(|| "choice required".to_string())?;
    let reason = payload.get("reason").and_then(Value::as_str);
    crate::wf_engine::answer_run(
        app,
        run_id,
        name,
        choice,
        reason,
        Some(&workflows_answered_by(principal)),
        Some(conn_id),
    )
    .await?;
    Ok(Value::Null)
}

async fn workflows_resume(app: &App, payload: &Value) -> Result<Value, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    let run_id = payload
        .get("runId")
        .and_then(Value::as_str)
        .ok_or_else(|| "runId required".to_string())?;
    crate::wf_engine::resume_run(app, run_id).await?;
    Ok(Value::Null)
}

async fn workflows_cancel(app: &App, payload: &Value) -> Result<Value, String> {
    if !crate::workflows::enabled(app) {
        return Err(crate::workflows::OFF.to_string());
    }
    let run_id = payload
        .get("runId")
        .and_then(Value::as_str)
        .ok_or_else(|| "runId required".to_string())?;
    let reason = payload.get("reason").and_then(Value::as_str);
    crate::wf_engine::cancel_run(app, run_id, reason).await?;
    Ok(Value::Null)
}

fn workflows_save_definition(app: &App, payload: &Value) -> Result<Value, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    let source = payload
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| "source required".to_string())?;
    Ok(crate::workflows::save_definition(app, name, source).to_value())
}

fn workflows_delete_definition(app: &App, payload: &Value) -> Result<Value, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "name required".to_string())?;
    Ok(crate::workflows::delete_definition(app, name).to_value())
}

/// Upstream `DEFAULT_SERVER_SETTINGS` (decoding defaults from
/// `packages/contracts/src/settings.ts`), minus keys upstream omits on
/// the wire when null (`defaultThreadEnvMode`, `usageModelFilter`).
fn default_server_settings() -> serde_json::Map<String, Value> {
    fn merged(parts: Vec<Value>) -> serde_json::Map<String, Value> {
        let mut out = serde_json::Map::new();
        for part in parts {
            if let Value::Object(map) = part {
                out.extend(map);
            }
        }
        out
    }
    merged(vec![
        json!({
            "favorites": null,
            "providerModelPreferences": null,
            "worktreeCleanup": null,
            "storageCleanup": {
                "worktreeKeepWhen": "uncommitted-changes",
                "worktreeAfterDays": null,
                "worktreeSettledAfterDays": null,
                "worktreeOnMerge": false,
                "worktreeOnDelete": false,
                "worktreeUnchanged": false,
                "browserArtifactsAfterDays": null,
                "logsAfterDays": null,
            },
            "worktreesDirectory": "",
            "fastWorktreeCheckout": false,
            "previousWorktreesDirectories": [],
            "responseStreamingMode": "paragraph",
            "agentFeedback": { "mode": "off" },
            "enableProviderUpdateChecks": true,
            "continueThreadsAfterServerUpdate": true,
            "keepAwakeWhileAgentsWork": true,
            "requireConnectDeviceApproval": false,
            "enableAgentBrowserAccess": true,
            "enablePreviewTunnel": true,
            "cloudSpeechCredentials": { "openai": "", "xai": "", "openrouter": "", "elevenlabs": "" },
            "speechModelId": "handy-computer/parakeet-unified-en-0.6b-gguf",
            "speechAcceleration": "auto",
            "speechModelUnloadTimeout": "min_15",
            "speechProjectCustomWords": [],
            "speechPostProcessingModelSelection": null,
            "projectAgentBrowserAccessOverrides": {},
            "defaultAutoPull": false,
            "defaultProjectScripts": [],
            "projectScriptOverrides": {},
            "projectAutoPullOverrides": {},
            "defaultModelSelection": null,
            "fallbackModelSelection": null,
            "defaultRuntimeMode": "full-access",
            "projectSettingsOverrides": {},
            "projectSettingsFolded": false,
            "providerDisplayNamesMigrated": false,
        }),
        json!({
            "enableAgentDeviceAccess": false,
            "enableDeviceSupport": false,
            "deviceOnboardingCompleted": false,
            "githubStarPromptDismissed": false,
            "deviceHosts": [],
            "easDeviceHosts": [],
            "simlockDeviceHosts": [],
            "simlockDeviceHostsEnabled": false,
            "sidebarAutoSettleAfterDays": 7,
            "compactIdleThreads": false,
            "snoozeLimitedThreads": false,
            "autoResumeLimitedThreads": false,
            "snoozePresets": [
                { "kind": "after", "minutes": 60 },
                { "kind": "after", "minutes": 180 },
                { "kind": "at", "day": "today", "time": "18:00" },
                { "kind": "at", "day": "tomorrow", "time": "09:00" },
                { "kind": "at", "day": "monday", "time": "09:00" },
            ],
            "hiddenThreadTags": [],
            "hideTaggedThreads": false,
            "guestSharingEnabled": false,
            "linkedEnvironmentsEnabled": false,
            "threadGroupsEnabled": false,
            "workflowsEnabled": false,
            "workflowSkippedRunsKept": 500,
            "promptSuggestionsEnabled": false,
            "mcpGatewayEnabled": false,
            "dismissedMcpSignIns": [],
            "sidebarAutoSettleKeepPullRequests": false,
            "sidebarAutoSettleOnMerge": true,
            "backgroundActivity": { "schemaVersion": 1, "profile": "balanced", "overrides": {} },
            "automaticGitFetchInterval": 30000,
            "providerHealthRefreshInterval": 300000,
            "backgroundActivityProfile": "balanced",
        }),
        json!({
            // Upstream client-settings default (`language` is a client
            // setting upstream; the Rust server store is the shared
            // settings contract native clients use, and the browser
            // cookie wins over it - see crate::i18n).
            "language": "en",
            "defaultTheme": "",
            "defaultThemeSetAt": "",
            "defaultAppearance": "",
            "defaultAppearanceSetAt": "",
            "environmentIcon": null,
            "environmentName": "",
            "newWorktreesStartFromOrigin": true,
            "worktreeSubmodules": null,
            "diffIgnoreWhitespace": false,
            "addProjectBaseDirectory": "",
            "ghqCloneLayout": false,
            "textGenerationModelSelection": {
                "instanceId": "codex",
                "model": "gpt-6-luna",
                "options": [{ "id": "reasoningEffort", "value": "low" }],
            },
            "threadTitleInstructions": "",
            "branchNamingMode": "static",
            "branchNamePrefix": "t3",
            "branchNameInstructions": "",
            "removeAgentCreditsOnMerge": false,
            "sourceControlWritingStyle": {},
            "sourceControlWriterModelSelection": null,
            "reviewGuidesEnabled": false,
            "reviewGuideModelSelection": null,
            "reviewGuideInstructions": "",
            "pullRequestMergeMethod": null,
        }),
        json!({
            "providerInstances": {},
            "observability": {},
            "sourceControlHosts": {},
            "offeredSourceControlProviders": {},
            "usageLimitSources": {},
            "textGenerators": {},
            "secretProviders": {},
            "usageHistoryRetentionDays": 92,
            "usagePriceOverrides": {},
            "usageModelAliases": {},
            "mcpServers": {},
            "disabledSkills": [],
        }),
    ])
}

pub(crate) fn stored_server_settings(
    app: &App,
) -> Result<serde_json::Map<String, Value>, String> {
    match app
        .store
        .server_settings_json()
        .map_err(|error| error.to_string())?
    {
        Some(text) => {
            let parsed: Value =
                serde_json::from_str(&text).map_err(|error| error.to_string())?;
            match parsed {
                Value::Object(map) => Ok(map),
                _ => Err("stored server settings are not an object".to_string()),
            }
        }
        None => Ok(serde_json::Map::new()),
    }
}

/// The one write path for the server-settings record. Every route persists
/// through here - the `server.updateSettings` RPC, the HTTP settings and MCP
/// routes, the settings page, provider instances, workflows, keybindings and
/// the device service - so a sensitive MCP value cannot reach the settings blob
/// whichever route carried it: `ingest_settings` moves the value into the secret
/// store and leaves the redacted row behind, the shape upstream's
/// `updateSettings` writes. A row that still holds a raw value (written before
/// this gate existed) is healed by the next write.
pub(crate) fn save_server_settings(
    app: &App,
    stored: &mut serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(next) = stored.get_mut("mcpServers").filter(|next| next.is_object()) {
        let previous = stored_server_settings(app)?.get("mcpServers").cloned();
        crate::mcp_config::ingest_settings(previous.as_ref(), next, &app.secrets())?;
    }
    let text = serde_json::to_string(&Value::Object(stored.clone())).map_err(|e| e.to_string())?;
    app.store
        .set_server_settings_json(&text)
        .map_err(|error| error.to_string())
}

pub(crate) fn merged_server_settings(app: &App) -> Result<Value, String> {
    let mut merged = default_server_settings();
    for (key, value) in stored_server_settings(app)? {
        // Internal rule stores, not ServerSettings fields.
        if key == "__keybindings"
            || key == "__connect_preferences"
            || key == "__device_service"
            || key == "__storage_cleanup_report"
            || key == "__issue_tracker_accounts"
            || key == "__issue_tracker_bindings"
        {
            continue;
        }
        merged.insert(key, value);
    }
    // A sensitive MCP value never leaves the server (upstream
    // `redactMcpServerSecrets`): the row keeps its mark and an empty value, and
    // `mcp_config::session_servers` materialises the real one for a session.
    let mut merged = Value::Object(merged);
    crate::mcp_config::redact_secrets(&mut merged);
    Ok(merged)
}

fn server_settings_value(app: &App) -> Result<Value, String> {
    merged_server_settings(app)
}

fn apply_favorite_commands(stored: &mut serde_json::Map<String, Value>, flag: &str, entries: &Value) {
    let Some(items) = entries.as_array() else {
        return;
    };
    let mut favorites: Vec<Value> = stored
        .get("favorites")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for entry in items {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        let enabled = entry_obj.get(flag) == Some(&Value::Bool(true));
        let key_of = |obj: &serde_json::Map<String, Value>| {
            (
                obj.get("provider").and_then(Value::as_str).unwrap_or_default().to_string(),
                obj.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
            )
        };
        let wanted = (
            entry_obj.get("provider").and_then(Value::as_str).unwrap_or_default().to_string(),
            entry_obj.get("model").and_then(Value::as_str).unwrap_or_default().to_string(),
        );
        favorites.retain(|fav| fav.as_object().is_none_or(|o| key_of(o) != wanted));
        if enabled {
            let mut clean = entry_obj.clone();
            clean.remove(flag);
            favorites.push(Value::Object(clean));
        }
    }
    stored.insert("favorites".to_string(), Value::Array(favorites));
}

fn apply_hidden_commands(stored: &mut serde_json::Map<String, Value>, entries: &Value) {
    let Some(items) = entries.as_array() else {
        return;
    };
    let mut prefs: serde_json::Map<String, Value> = match stored.get("providerModelPreferences") {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    for entry in items {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        let Some(provider) = entry_obj.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let Some(model) = entry_obj.get("model").and_then(Value::as_str) else {
            continue;
        };
        let hidden = entry_obj.get("hidden") == Some(&Value::Bool(true));
        let mut record: serde_json::Map<String, Value> = match prefs.get(provider) {
            Some(Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        let mut models: Vec<Value> = record
            .get("hiddenModels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        models.retain(|m| m.as_str() != Some(model));
        if hidden {
            models.push(json!(model));
        }
        record.insert("hiddenModels".to_string(), Value::Array(models));
        record.entry("modelOrder".to_string()).or_insert(json!([]));
        prefs.insert(provider.to_string(), Value::Object(record));
    }
    stored.insert(
        "providerModelPreferences".to_string(),
        Value::Object(prefs),
    );
}

fn apply_settings_patch(
    stored: &mut serde_json::Map<String, Value>,
    patch: &serde_json::Map<String, Value>,
) {
    const NESTED_MERGE: [&str; 6] = [
        "storageCleanup",
        "agentFeedback",
        "cloudSpeechCredentials",
        "observability",
        "sourceControlWritingStyle",
        "backgroundActivity",
    ];
    const ENTRY_MERGE: [&str; 10] = [
        "usageLimitSources",
        "textGenerators",
        "secretProviders",
        "usagePriceOverrides",
        "usageModelAliases",
        "mcpServers",
        "projectSettingsOverrides",
        "projectAgentBrowserAccessOverrides",
        "projectScriptOverrides",
        "projectAutoPullOverrides",
    ];
    for (key, value) in patch {
        match key.as_str() {
            "setModelFavorites" => apply_favorite_commands(stored, "favorite", value),
            "setModelsHidden" => apply_hidden_commands(stored, value),
            "setProviderModelOrder" => {
                let Some(entry) = value.as_object() else { continue };
                let Some(provider) = entry.get("provider").and_then(Value::as_str) else {
                    continue;
                };
                let mut prefs: serde_json::Map<String, Value> =
                    match stored.get("providerModelPreferences") {
                        Some(Value::Object(map)) => map.clone(),
                        _ => serde_json::Map::new(),
                    };
                let mut record: serde_json::Map<String, Value> =
                    match prefs.get(provider) {
                        Some(Value::Object(map)) => map.clone(),
                        _ => serde_json::Map::new(),
                    };
                if let Some(order) = entry.get("modelOrder") {
                    record.insert("modelOrder".to_string(), order.clone());
                }
                record.entry("hiddenModels".to_string()).or_insert(json!([]));
                prefs.insert(provider.to_string(), Value::Object(record));
                stored.insert(
                    "providerModelPreferences".to_string(),
                    Value::Object(prefs),
                );
            }
            "migrateModelPreferences" => {
                // Applied only while still unset, per upstream comment.
                if stored.get("favorites").is_none_or(|v| v.is_null())
                    && let Some(obj) = value.as_object()
                {
                    for field in ["favorites", "providerModelPreferences"] {
                        if let Some(field_value) = obj.get(field) {
                            stored.insert(field.to_string(), field_value.clone());
                        }
                    }
                }
            }
            key if NESTED_MERGE.contains(&key) => {
                if let (Some(existing), Some(incoming)) = (
                    stored.get_mut(key).and_then(Value::as_object_mut),
                    value.as_object(),
                ) {
                    for (inner_key, inner_value) in incoming {
                        existing.insert(inner_key.clone(), inner_value.clone());
                    }
                } else {
                    stored.insert(key.to_string(), value.clone());
                }
            }
            key if ENTRY_MERGE.contains(&key) => {
                if let Some(incoming) = value.as_object() {
                    let mut record: serde_json::Map<String, Value> =
                        match stored.get(key) {
                            Some(Value::Object(map)) => map.clone(),
                            _ => serde_json::Map::new(),
                        };
                    for (entry_key, entry_value) in incoming {
                        if entry_value.is_null() {
                            record.remove(entry_key);
                        } else {
                            record.insert(entry_key.clone(), entry_value.clone());
                        }
                    }
                    stored.insert(key.to_string(), Value::Object(record));
                }
            }
            _ => {
                stored.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Canonical JSON (sorted keys) per upstream `canonicalJsonDigest`:
/// FNV-1a 64 over UTF-16 code units, two little-endian bytes each.
fn canonical_json_digest(value: &Value) -> String {
    fn canonicalize(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(number) => {
                // JS JSON.stringify renders integral floats without ".0".
                if let Some(i) = number.as_i64() {
                    out.push_str(&i.to_string());
                } else if let Some(u) = number.as_u64() {
                    out.push_str(&u.to_string());
                } else if let Some(f) = number.as_f64()
                    && f.fract() == 0.0
                    && f.abs() < 9_007_199_254_740_992.0
                {
                    out.push_str(&format!("{}", f as i64));
                } else {
                    out.push_str(&number.to_string());
                }
            }
            Value::String(text) => {
                out.push_str(&serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into()));
            }
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    canonicalize(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (index, key) in keys.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into()));
                    out.push(':');
                    canonicalize(&map[*key], out);
                }
                out.push('}');
            }
        }
    }
    let mut canonical = String::new();
    canonicalize(value, &mut canonical);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for unit in canonical.encode_utf16() {
        hash ^= u64::from(unit as u8);
        hash = hash.wrapping_mul(0x100_0000_01b3);
        hash ^= u64::from((unit >> 8) as u8);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    format!("{hash:016x}")
}

const SPARSE_NESTED_SETTINGS_KEYS: [&str; 5] = [
    "storageCleanup",
    "agentFeedback",
    "cloudSpeechCredentials",
    "observability",
    "sourceControlWritingStyle",
];
const LEGACY_PROJECT_OVERRIDE_KEYS: [&str; 3] = [
    "projectAgentBrowserAccessOverrides",
    "projectAutoPullOverrides",
    "projectScriptOverrides",
];

/// Digest gating sparse wire replies (upstream
/// `SERVER_SETTINGS_DEFAULTS_DIGEST`): canonical digest of the encoded
/// defaults plus the nested/legacy key lists.
fn server_settings_defaults_digest() -> String {
    let mut nested: Vec<Value> = SPARSE_NESTED_SETTINGS_KEYS
        .iter()
        .map(|key| json!(*key))
        .collect();
    nested.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    canonical_json_digest(&json!({
        "defaults": Value::Object(default_server_settings()),
        "nested": nested,
        "legacy": LEGACY_PROJECT_OVERRIDE_KEYS.iter().map(|key| json!(*key)).collect::<Vec<_>>(),
    }))
}

fn derive_legacy_project_overrides(encoded: &Value) -> serde_json::Map<String, Value> {
    let mut browser: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut auto_pull: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut scripts: serde_json::Map<String, Value> = serde_json::Map::new();
    if let Some(overrides) = encoded
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
    {
        for (project_id, entry) in overrides {
            let Some(entry) = entry.as_object() else {
                continue;
            };
            if let Some(value) = entry.get("enableAgentBrowserAccess") {
                browser.insert(project_id.clone(), value.clone());
            }
            if let Some(value) = entry.get("defaultAutoPull") {
                auto_pull.insert(project_id.clone(), value.clone());
            }
            if let Some(value) = entry.get("defaultProjectScripts") {
                scripts.insert(project_id.clone(), value.clone());
            }
        }
    }
    let mut derived = serde_json::Map::new();
    derived.insert(
        "projectAgentBrowserAccessOverrides".to_string(),
        Value::Object(browser),
    );
    derived.insert(
        "projectAutoPullOverrides".to_string(),
        Value::Object(auto_pull),
    );
    derived.insert(
        "projectScriptOverrides".to_string(),
        Value::Object(scripts),
    );
    derived
}

/// Upstream `stripDefaultEncodedServerSettings`: drop top-level fields
/// equal to defaults (nested keys strip per-subkey), legacy override
/// maps strip when they equal the derived-from-overrides value.
fn strip_default_settings(encoded: &Value) -> Value {
    let defaults = Value::Object(default_server_settings());
    let derived = derive_legacy_project_overrides(encoded);
    let mut sparse = serde_json::Map::new();
    let Some(map) = encoded.as_object() else {
        return encoded.clone();
    };
    for (key, value) in map {
        if LEGACY_PROJECT_OVERRIDE_KEYS.contains(&key.as_str()) {
            if derived.get(key) != Some(value) {
                sparse.insert(key.clone(), value.clone());
            }
            continue;
        }
        let default_value = defaults.get(key);
        if SPARSE_NESTED_SETTINGS_KEYS.contains(&key.as_str())
            && let (Some(value_map), Some(default_map)) =
                (value.as_object(), default_value.and_then(Value::as_object))
        {
            let nested: serde_json::Map<String, Value> = value_map
                .iter()
                .filter(|(sub_key, sub_value)| {
                    default_map.get(*sub_key) != Some(*sub_value)
                })
                .map(|(sub_key, sub_value)| (sub_key.clone(), sub_value.clone()))
                .collect();
            if !nested.is_empty() {
                sparse.insert(key.clone(), Value::Object(nested));
            }
            continue;
        }
        if default_value != Some(value) {
            sparse.insert(key.clone(), value.clone());
        }
    }
    Value::Object(sparse)
}

pub(crate) async fn server_update_settings(app: &App, payload: &Value) -> Result<Value, String> {
    if payload
        .get("providerInstanceMutation")
        .is_some_and(|v| !v.is_null())
    {
        return Err("providerInstanceMutation is not supported".to_string());
    }
    let patch = payload
        .get("patch")
        .and_then(Value::as_object)
        .ok_or_else(|| "patch required".to_string())?;
    let mut stored = stored_server_settings(app)?;
    apply_settings_patch(&mut stored, patch);
    save_server_settings(app, &mut stored)?;
    let merged = merged_server_settings(app)?;
    // Sparse wire reply (upstream): only when the client proves its
    // defaults match ours via the compiled digest.
    if payload.get("sparseResult") == Some(&Value::Bool(true))
        && payload
            .get("settingsDefaultsDigest")
            .and_then(Value::as_str)
            == Some(server_settings_defaults_digest().as_str())
    {
        return Ok(json!({
            "_tag": "SparseServerSettings",
            "settings": strip_default_settings(&merged),
        }));
    }
    Ok(merged)
}

pub(crate) fn data_base(app: &App) -> std::path::PathBuf {
    app.worktrees
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        })
}

fn server_config_value(app: &App) -> Result<Value, String> {
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    let base = data_base(app);
    let keybindings_config_path = base.join("keybindings.json");
    let logs_directory_path = base.join("logs");
    Ok(json!({
        "environment": crate::auth::environment_descriptor_value(&app.store),
        "auth": crate::auth::auth_descriptor_value(&app.auth),
        "cwd": cwd,
        "keybindingsConfigPath": keybindings_config_path.to_string_lossy(),
        "keybindings": keybindings_value(app),
        "issues": [],
        "providers": refresh_providers_value()["providers"],
        "availableEditors": available_editor_ids(),
        "observability": {
            "logsDirectoryPath": logs_directory_path.to_string_lossy(),
            "localTracingEnabled": false,
            "otlpTracesEnabled": false,
            "otlpMetricsEnabled": false,
        },
        "featureFlags": { "tanstackSource": crate::tanstack_source::enabled() },
        "settings": merged_server_settings(app)?,
        "serverTime": now_iso(),
        "scratchWorkspaceRoot": base.join("scratch").to_string_lossy(),
        "newProjectsRoot": base.join("new-projects").to_string_lossy(),
        "shellThreadFamilies": true,
        "threadLinkMetadata": true,
        "threadFind": true,
        "threadSnapshotPagination": true,
    }))
}

async fn subscribe_server_config_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let snapshot_event = |app: &App| -> Result<Value, String> {
        Ok(json!({
            "version": 1,
            "type": "snapshot",
            "config": server_config_value(app)?,
        }))
    };
    tx.send(chunk_frame(id, vec![snapshot_event(app)?]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                tx.send(chunk_frame(id, vec![snapshot_event(app)?]))
                    .await
                    .map_err(|_| "connection closed".to_string())?;
            }
        }
    }
}

struct ForgeList {
    kind: String,
    host: String,
    repository: String,
    prs: Vec<crate::forge::PullRequest>,
}

fn parse_origin(origin: &str) -> (String, String) {
    let trimmed = origin.trim().trim_end_matches(".git");
    let host = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .and_then(|rest| rest.split('/').next())
        .unwrap_or("github.com")
        .to_string();
    let path = trimmed
        .rsplit_once(':')
        .map_or(trimmed, |(_, rest)| rest)
        .trim_start_matches('/')
        .to_string();
    let repository = if trimmed.starts_with("http") {
        trimmed
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split_once('/'))
            .map_or_else(|| path.clone(), |(_, rest)| rest.to_string())
    } else {
        path
    };
    (host, repository)
}

async fn list_forge_prs(cwd: &std::path::Path) -> Result<ForgeList, String> {
    list_forge_prs_for_state(cwd, "open").await
}

/// State-aware listing: the GitHub driver reads the requested state;
/// the REST drivers list open rows only and callers narrow by state.
async fn list_forge_prs_for_state(
    cwd: &std::path::Path,
    state: &str,
) -> Result<ForgeList, String> {
    // A project that is not a checkout (or has no remote) has no forge to
    // list pull requests from. Check before running any driver so a fake
    // `gh` in a test environment cannot invent rows for an unrelated
    // directory, and so the caller gets a real per-project error.
    let remotes = crate::workspace::remote_names(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if remotes.is_empty() {
        return Err("the checkout has no git remote".to_string());
    }
    if let Some(repo) = crate::extra_forges::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let kind = match repo.kind {
            crate::extra_forges::ForgeKind::Gitlab => "gitlab",
            crate::extra_forges::ForgeKind::Forgejo => "forgejo",
        }
        .to_string();
        let prs = crate::extra_forges::reviews(&repo)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(ForgeList {
            kind,
            host: repo.host.clone(),
            repository: repo.repository.clone(),
            prs,
        });
    }
    if let Some(repo) = crate::more_forges::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let kind = match repo.kind {
            crate::more_forges::ForgeKind::BitbucketCloud => "bitbucket",
            crate::more_forges::ForgeKind::AzureDevOpsServices => "azure-devops",
        }
        .to_string();
        let prs = crate::more_forges::reviews(&repo)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(ForgeList {
            kind,
            host: repo.host.clone(),
            repository: repo.repository.clone(),
            prs,
        });
    }
    if let Some(repo) = crate::gitcafe::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let prs = crate::gitcafe::reviews(&repo)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(ForgeList {
            kind: "gitcafe".to_string(),
            host: repo.host.clone(),
            repository: repo.repository.clone(),
            prs,
        });
    }
    if let Some(repo) = crate::cursor_origin::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let prs = crate::cursor_origin::reviews(cwd, &repo)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(ForgeList {
            kind: "cursor-origin".to_string(),
            host: repo.host.clone(),
            repository: repo.repository.clone(),
            prs,
        });
    }
    if let Some(repository) = crate::tanstack_source::detect(cwd).await {
        let prs = Box::pin(crate::tanstack_source::reviews(&repository))
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(ForgeList {
            kind: crate::tanstack_source::KIND.to_string(),
            host: crate::tanstack_source::HOST.to_string(),
            repository,
            prs,
        });
    }
    let prs = crate::forge::pull_requests_for_state(cwd, state)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let (host, repository) = match crate::workspace::remote_origin(cwd).await {
        Ok(origin) if !origin.is_empty() => parse_origin(&origin),
        _ => ("github.com".to_string(), String::new()),
    };
    Ok(ForgeList {
        kind: "github".to_string(),
        host,
        repository,
        prs,
    })
}

#[derive(Clone)]
pub(crate) struct ForgeIdentity {
    pub(crate) kind: String,
    pub(crate) host: String,
    pub(crate) repository: String,
}

/// Which forge a checkout belongs to, without listing its pull requests.
/// Mirrors the detection order in `list_forge_prs`: GitLab/Forgejo and
/// Bitbucket/Azure detection first, GitHub (the `gh` driver) otherwise,
/// with host/repository parsed from the origin remote.
pub(crate) async fn forge_identity(
    cwd: &std::path::Path,
) -> Result<ForgeIdentity, String> {
    if let Some(repo) = crate::extra_forges::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let kind = match repo.kind {
            crate::extra_forges::ForgeKind::Gitlab => "gitlab",
            crate::extra_forges::ForgeKind::Forgejo => "forgejo",
        }
        .to_string();
        return Ok(ForgeIdentity {
            kind,
            host: repo.host,
            repository: repo.repository,
        });
    }
    if let Some(repo) = crate::more_forges::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    {
        let kind = match repo.kind {
            crate::more_forges::ForgeKind::BitbucketCloud => "bitbucket",
            crate::more_forges::ForgeKind::AzureDevOpsServices => "azure-devops",
        }
        .to_string();
        return Ok(ForgeIdentity {
            kind,
            host: repo.host,
            repository: repo.repository,
        });
    }
    if let Ok(Some(repo)) = crate::gitcafe::detect(cwd).await {
        return Ok(ForgeIdentity {
            kind: "gitcafe".to_string(),
            host: repo.host,
            repository: repo.repository,
        });
    }
    if let Ok(Some(repo)) = crate::cursor_origin::detect(cwd).await {
        return Ok(ForgeIdentity {
            kind: "cursor-origin".to_string(),
            host: repo.host,
            repository: repo.repository,
        });
    }
    if let Some(repository) = crate::tanstack_source::detect(cwd).await {
        return Ok(ForgeIdentity {
            kind: crate::tanstack_source::KIND.to_string(),
            host: crate::tanstack_source::HOST.to_string(),
            repository,
        });
    }
    let (host, repository) = match crate::workspace::remote_origin(cwd).await {
        Ok(origin) if !origin.is_empty() => parse_origin(&origin),
        _ => ("github.com".to_string(), String::new()),
    };
    Ok(ForgeIdentity {
        kind: "github".to_string(),
        host,
        repository,
    })
}

fn pr_state(raw: &str) -> &'static str {
    match raw.trim().to_ascii_uppercase().as_str() {
        "CLOSED" => "closed",
        "MERGED" => "merged",
        _ => "open",
    }
}

fn pr_actor(author: &Option<crate::forge::Author>) -> Value {
    match author {
        Some(author) => {
            let mut actor = json!({ "login": author.login });
            if let Some(name) = &author.name {
                actor["name"] = json!(name);
            }
            actor
        }
        None => Value::Null,
    }
}

fn pr_mergeability(raw: &Option<String>) -> &'static str {
    match raw.as_deref().unwrap_or_default().trim().to_ascii_uppercase().as_str() {
        "MERGEABLE" => "mergeable",
        "CONFLICTING" => "conflicting",
        _ => "unknown",
    }
}

fn pr_list_entry(
    pr: &crate::forge::PullRequest,
    kind: &str,
    host: &str,
    project_id: i64,
    project_title: &str,
    repository: &str,
    viewer: Option<&str>,
) -> Value {
    let created = pr.created_at.clone().unwrap_or_else(|| iso_utc(0));
    // Upstream `toEntry`: requested from the viewer and not authored by them.
    let viewer_review_requested = viewer.is_some_and(|viewer| {
        let author_login = pr.author.as_ref().map(|a| a.login.to_ascii_lowercase());
        author_login.as_deref() != Some(&viewer.to_ascii_lowercase())
            && pr.review_request_logins
                .iter()
                .any(|login| login.eq_ignore_ascii_case(viewer))
    });
    let mut value = json!({
        "provider": kind,
        "host": host,
        "projectId": project_id.to_string(),
        "projectTitle": project_title,
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": 0,
        "deletions": 0,
        "createdAt": created,
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "viewerReviewRequested": viewer_review_requested,
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
    });
    if let Some(decision) = pr
        .review_decision
        .as_deref()
        .and_then(upstream_review_decision)
    {
        value["reviewDecision"] = json!(decision);
    }
    if let Some(checks_state) = pr.check_summary.as_ref().and_then(checks_state_from_counts) {
        value["checksState"] = json!(checks_state);
    }
    value
}

fn filtered_projects(app: &App, payload: &Value) -> Result<Vec<crate::store::Project>, String> {
    let mut projects = app
        .store
        .projects()
        .map_err(|error| error.to_string())?;
    let wanted: Vec<i64> = {
        let mut ids = Vec::new();
        if let Some(id) = parse_id(payload.get("projectId")) {
            ids.push(id);
        }
        if let Some(list) = payload.get("projectIds").and_then(Value::as_array) {
            ids.extend(list.iter().filter_map(|v| parse_id(Some(v))));
        }
        ids
    };
    if !wanted.is_empty() {
        projects.retain(|project| wanted.contains(&project.id));
    }
    Ok(projects)
}

/// Upstream `toEntry`'s viewer-requested test for one listed row.
fn pr_viewer_review_requested(pr: &crate::forge::PullRequest, viewer: Option<&str>) -> bool {
    viewer.is_some_and(|viewer| {
        let author_login = pr.author.as_ref().map(|a| a.login.to_ascii_lowercase());
        author_login.as_deref() != Some(&viewer.to_ascii_lowercase())
            && pr.review_request_logins
                .iter()
                .any(|login| login.eq_ignore_ascii_case(viewer))
    })
}

/// Port of upstream `matchesRowFilters` + `resolvePullRequestAuthorFilter`.
fn pr_matches_row_filters(
    pr: &crate::forge::PullRequest,
    filters: &Value,
    viewer: Option<&str>,
) -> bool {
    let text = |container: &Value, key: &str| {
        container
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    if let Some(draft) = text(filters, "draft")
        && pr.is_draft != (draft == "only")
    {
        return false;
    }
    // Unreported review/checks state passes, like upstream's
    // `undefined` branches; reported state must match.
    let decision = pr
        .review_decision
        .as_deref()
        .and_then(upstream_review_decision);
    if let Some(review) = text(filters, "review")
        && decision.is_some()
        && decision != Some(review.as_str())
    {
        return false;
    }
    if let Some(checks) = text(filters, "checks")
        && let Some(checks_state) = pr.check_summary.as_ref().and_then(checks_state_from_counts)
        && checks_state != checks
    {
        return false;
    }
    let holds = |name: &str| {
        pr.labels
            .iter()
            .any(|label| label.eq_ignore_ascii_case(name.trim()))
    };
    if let Some(groups) = filters.get("labels").and_then(Value::as_array) {
        for group in groups {
            let Some(names) = group.as_array() else {
                continue;
            };
            if !names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| holds(name))
            {
                return false;
            }
        }
    }
    if let Some(excluded) = filters.get("excludedLabels").and_then(Value::as_array)
        && excluded
            .iter()
            .filter_map(Value::as_str)
            .any(|name| holds(name))
    {
        return false;
    }
    if let Some(author) = text(filters, "author") {
        let resolved = if author.eq_ignore_ascii_case("@me")
            || author.eq_ignore_ascii_case("me")
        {
            viewer.map(str::to_string).unwrap_or(author.clone())
        } else {
            author
        };
        let login = pr.author.as_ref().map(|a| a.login.as_str());
        if !login.is_some_and(|login| login.eq_ignore_ascii_case(&resolved)) {
            return false;
        }
    }
    true
}

pub(crate) async fn pull_requests_list(app: &App, payload: &Value) -> Result<Value, String> {
    let state_filter = payload
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open")
        .trim()
        .to_ascii_lowercase();
    if !matches!(state_filter.as_str(), "all" | "open" | "closed" | "merged") {
        return Err(format!("invalid state: {state_filter}"));
    }
    let involvement = payload
        .get("involvement")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    if !matches!(involvement.as_str(), "all" | "authored" | "reviewing") {
        return Err(format!("invalid involvement: {involvement}"));
    }
    let filters = payload.get("filters").cloned().unwrap_or(Value::Null);
    let host_filter = payload
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string);
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    // Continuation offset into the merged, sorted result. Upstream
    // keys cursors per repository slice; ours stores one global offset
    // under every contributing project's key (clients treat cursors as
    // opaque and pass the record back whole).
    let start = payload
        .get("cursors")
        .and_then(Value::as_object)
        .and_then(|cursors| {
            cursors
                .values()
                .filter_map(|value| value.as_str())
                .filter_map(|text| text.trim().parse::<usize>().ok())
                .next()
        })
        .unwrap_or(0);
    let mut entries: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();
    let mut providers_map: std::collections::BTreeMap<(String, String), (usize, Vec<String>)> =
        Default::default();
    let mut viewers_map: std::collections::BTreeMap<String, String> = Default::default();
    let mut contributing_projects: Vec<String> = Vec::new();
    for project in filtered_projects(app, payload)? {
        let title = if project.name.trim().is_empty() {
            project.path.clone()
        } else {
            project.name.clone()
        };
        match list_forge_prs_for_state(std::path::Path::new(&project.path), &state_filter).await {
            Ok(list) => {
                if let Some(host) = &host_filter
                    && host != &list.host
                {
                    continue;
                }
                let key = (list.kind.clone(), list.host.clone());
                let slot = providers_map.entry(key).or_insert_with(|| (0, Vec::new()));
                slot.0 += 1;
                slot.1.push(project.id.to_string());
                // Viewer login per GitHub host (other drivers expose no
                // viewer read here, so involvement/filter `@me` simply
                // has no viewer on those hosts).
                let viewer: Option<String> = if list.kind == "github" {
                    if let Some(viewer) = viewers_map.get(&list.host) {
                        Some(viewer.clone())
                    } else {
                        match crate::forge::pr_routing_identity(
                            std::path::Path::new(&project.path),
                            &list.host,
                        )
                        .await
                        {
                            Ok((_, login)) => {
                                viewers_map.insert(list.host.clone(), login.clone());
                                Some(login)
                            }
                            Err(_) => None,
                        }
                    }
                } else {
                    None
                };
                for pr in &list.prs {
                    let state = pr_state(&pr.state);
                    if state_filter != "all" && state != state_filter {
                        continue;
                    }
                    if !query.is_empty() && !pr.title.to_lowercase().contains(&query) {
                        continue;
                    }
                    let author_login =
                        pr.author.as_ref().map(|a| a.login.to_ascii_lowercase());
                    let authored = viewer.as_deref().is_some_and(|viewer| {
                        author_login.as_deref() == Some(&viewer.to_ascii_lowercase())
                    });
                    let reviewing = pr_viewer_review_requested(pr, viewer.as_deref())
                        || viewer.as_deref().is_some_and(|viewer| {
                            pr.latest_review_logins
                                .iter()
                                .any(|login| login.eq_ignore_ascii_case(viewer))
                        });
                    if involvement == "authored" && !authored {
                        continue;
                    }
                    if involvement == "reviewing" && !reviewing {
                        continue;
                    }
                    if !filters.is_null()
                        && !pr_matches_row_filters(pr, &filters, viewer.as_deref())
                    {
                        continue;
                    }
                    if !contributing_projects.contains(&project.id.to_string()) {
                        contributing_projects.push(project.id.to_string());
                    }
                    entries.push(pr_list_entry(
                        pr,
                        &list.kind,
                        &list.host,
                        project.id,
                        &title,
                        &list.repository,
                        viewer.as_deref(),
                    ));
                }
            }
            Err(message) => {
                errors.push(json!({
                    "projectId": project.id.to_string(),
                    "projectTitle": title,
                    "message": message,
                }));
            }
        }
    }
    entries.sort_by(|a, b| {
        b["updatedAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(a["updatedAt"].as_str().unwrap_or_default())
    });
    let total = entries.len();
    let start = start.min(total);
    let end = (start + limit).min(total);
    let truncated = end < total;
    let page: Vec<Value> = entries.into_iter().skip(start).take(limit).collect();
    let next_cursors: serde_json::Map<String, Value> = if truncated {
        contributing_projects
            .iter()
            .map(|id| (id.clone(), json!(end.to_string())))
            .collect()
    } else {
        serde_json::Map::new()
    };
    let providers: Vec<Value> = providers_map
        .into_iter()
        .map(|((kind, host), (count, ids))| {
            json!({
                "host": host,
                "kind": kind,
                "searchesOnHost": false,
                "projectCount": count.max(1),
                "projectIds": ids,
                "configured": viewers_map.contains_key(&host),
                "detail": Value::Null,
            })
        })
        .collect();
    let viewers: serde_json::Map<String, Value> = viewers_map
        .into_iter()
        .map(|(host, login)| (host, json!(login)))
        .collect();
    Ok(json!({
        "viewers": viewers,
        "providers": providers,
        "entries": page,
        "errors": errors,
        "truncated": truncated,
        "nextCursors": next_cursors,
    }))
}

async fn pull_requests_filter_options(app: &App, payload: &Value) -> Result<Value, String> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("labels")
        .trim();
    if !matches!(kind, "labels" | "authors" | "references") {
        return Err(format!("invalid filterOptions kind: {kind}"));
    }
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let sigil = payload
        .get("sigil")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let mut labels: Vec<String> = Vec::new();
    let mut authors: Vec<Value> = Vec::new();
    let mut references: Vec<Value> = Vec::new();
    for project in filtered_projects(app, payload)? {
        let cwd = std::path::Path::new(&project.path);
        let Ok(list) = list_forge_prs(cwd).await else {
            continue;
        };
        for pr in &list.prs {
            for label in &pr.labels {
                if !labels.contains(label) {
                    labels.push(label.clone());
                }
            }
            if let Some(author) = &pr.author
                && !authors
                    .iter()
                    .any(|a| a["login"] == json!(author.login))
            {
                authors.push(pr_actor(&pr.author));
            }
            // Change-request reference candidates. GitLab MRs use the
            // `!` sigil; every other kind here uses `#`.
            let want_pr = sigil != Some("#") || list.kind != "gitlab";
            if want_pr {
                let reference = if list.kind == "gitlab" {
                    format!("!{}", pr.number)
                } else {
                    format!("#{}", pr.number)
                };
                references.push(json!({
                    "reference": reference,
                    "kind": "change-request",
                    "number": pr.number,
                    "title": pr.title,
                    "state": pr_state(&pr.state),
                    "_updatedAt": pr.updated_at.clone().unwrap_or_default(),
                }));
            }
        }
        // Issue reference candidates: the GitHub driver lists issues;
        // other drivers' issue listings stay with their panels.
        if list.kind == "github" && sigil != Some("!") {
            if let Ok(issues) = crate::forge::issues(cwd).await {
                for issue in issues {
                    references.push(json!({
                        "reference": format!("#{}", issue.number),
                        "kind": "issue",
                        "number": issue.number,
                        "title": issue.title,
                        "state": pr_state(&issue.state),
                        "_updatedAt": issue.updated_at.clone().unwrap_or_default(),
                    }));
                }
            }
        }
    }
    labels.sort();
    if !query.is_empty() {
        labels.retain(|label| label.to_lowercase().contains(&query));
        authors.retain(|a| {
            a["login"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&query)
        });
        references.retain(|candidate| {
            candidate["title"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&query)
                || candidate["number"].to_string() == query
        });
    }
    // References rank by recency (upstream `rankFilterOptions` with
    // host order); the sort key is stripped from the wire shape.
    references.sort_by(|a, b| {
        b["_updatedAt"]
            .as_str()
            .unwrap_or_default()
            .cmp(a["_updatedAt"].as_str().unwrap_or_default())
    });
    let truncated = references.len() > 100;
    references.truncate(100);
    for candidate in &mut references {
        if let Value::Object(map) = candidate {
            map.remove("_updatedAt");
        }
    }
    let labels: Vec<Value> = labels.iter().map(|name| json!({ "name": name })).collect();
    Ok(json!({
        "labels": if kind == "labels" { labels } else { Vec::new() },
        "authors": if kind == "authors" { authors } else { Vec::new() },
        "references": if kind == "references" { references } else { Vec::new() },
        "truncated": truncated,
    }))
}

async fn find_pr(
    app: &App,
    payload: &Value,
) -> Result<(crate::store::Project, ForgeList, crate::forge::PullRequest), String> {
    let project_id = parse_id(payload.get("projectId"))
        .ok_or_else(|| "projectId required".to_string())?;
    let number = payload
        .get("number")
        .and_then(Value::as_i64)
        .ok_or_else(|| "number required".to_string())?;
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    if let Some(repository) =
        crate::tanstack_source::detect(std::path::Path::new(&project.path)).await
    {
        let pr = Box::pin(crate::tanstack_source::summary(&repository, number))
            .await
            .map_err(|error| format!("{error:#}"))?;
        let list = ForgeList {
            kind: crate::tanstack_source::KIND.to_string(),
            host: crate::tanstack_source::HOST.to_string(),
            repository,
            prs: Vec::new(),
        };
        return Ok((project, list, pr));
    }
    let list = list_forge_prs(std::path::Path::new(&project.path)).await?;
    let ForgeList {
        kind,
        host,
        repository,
        prs,
    } = list;
    let pr = prs
        .into_iter()
        .find(|pr| pr.number == number)
        .ok_or_else(|| "Pull request not found".to_string())?;
    let list = ForgeList {
        kind,
        host,
        repository,
        prs: Vec::new(),
    };
    Ok((project, list, pr))
}

/// Cursor Origin detail: the REST detail read (checks, real mergeability,
/// merge settings) instead of the listed-row mapping other forges get.
/// `Ok(None)` when the project is not a Cursor Origin checkout.
async fn cursor_origin_detail_value(app: &App, payload: &Value) -> Result<Option<Value>, String> {
    let project_id = parse_id(payload.get("projectId"))
        .ok_or_else(|| "projectId required".to_string())?;
    let number = payload
        .get("number")
        .and_then(Value::as_i64)
        .ok_or_else(|| "number required".to_string())?;
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    let cwd = std::path::Path::new(&project.path);
    // Direct detect (not the full forge_identity chain): this handler is
    // already deep in the RPC poll chain in debug builds.
    let Some(repo) = crate::cursor_origin::detect(cwd)
        .await
        .map_err(|error| format!("{error:#}"))?
    else {
        return Ok(None);
    };
    let identity = ForgeIdentity {
        kind: "cursor-origin".to_string(),
        host: repo.host.clone(),
        repository: repo.repository.clone(),
    };
    let detail = crate::cursor_origin::detail(cwd, &repo, number)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let pull = &detail.pull;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let labels: Vec<Value> = pull
        .labels
        .iter()
        .map(|label| {
            json!({
                "name": label.name,
                "color": label.color,
                "description": label.description,
            })
        })
        .collect();
    let checks: Vec<Value> = detail
        .checks
        .iter()
        .map(|check| {
            json!({
                "name": check.name,
                "status": check.status,
                "description": check.description,
                "url": check.url,
            })
        })
        .collect();
    let mut value = json!({
        "provider": "cursor-origin",
        "capabilities": {
            "diff": true,
            "comment": true,
            "actions": ["merge", "ready", "draft", "close", "reopen"],
            "mergeMethods": ["merge", "squash"],
            "search": false,
            "reactions": false,
            "review": { "inlineComment": true, "reply": true, "resolve": true, "verdicts": ["comment", "approve", "request-changes"] },
            "reviewers": { "request": false, "listCandidates": false },
            "edit": { "changeRequest": true, "comment": true },
        },
        "viewerPermissions": {
            "actions": ["merge", "ready", "draft", "close", "reopen"],
            "comment": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
            "requestReviewers": false,
        },
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": identity.repository,
        "number": pull.number,
        "title": pull.title,
        "body": detail.body,
        "url": pull.url,
        "author": pr_summary_author_value(&pull.author),
        "state": pull.state,
        "isDraft": pull.is_draft,
        "mergeability": pull.mergeability,
        "additions": pull.additions.max(0),
        "deletions": pull.deletions.max(0),
        "changedFiles": pull.changed_files.max(0),
        "headBranch": pull.head_ref,
        "baseBranch": pull.base_ref,
        "headSha": pull.head_sha,
        "createdAt": pull.created_at.clone().unwrap_or_else(|| pull.updated_at.clone()),
        "updatedAt": pull.updated_at,
        "mergedAt": pull.merged_at,
        "closedAt": pull.closed_at,
        "reviewers": [],
        "labels": labels,
        "checks": checks,
        "mergeCapabilities": { "merge": detail.merge_capabilities.0, "squash": detail.merge_capabilities.1, "rebase": false },
    });
    if let Some(checks_state) = &detail.checks_state {
        value["checksState"] = json!(checks_state);
    }
    Ok(Some(value))
}

/// Upstream GitLab `CAPABILITIES` (provider definition actions).
fn gitlab_pr_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "ready", "draft", "close", "reopen",
                    "update-branch", "enable-auto-merge", "disable-auto-merge",
                    "revert", "delete-branch"],
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["rebase"],
        "search": true,
        "reactions": true,
        "mentions": true,
        "referenceSigils": ["#", "!"],
        "viewedFiles": "environment",
        "review": {
            "inlineComment": true,
            "rangeComment": false,
            "reply": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": { "request": true, "listCandidates": true, "searchCandidates": true },
        "labels": true,
        "edit": { "changeRequest": true, "comment": true, "maintainerEdits": true },
        "withheldFileDiff": true,
    })
}

/// Port of upstream `gitLabViewerPermissions`: merge-class actions gate
/// on `user.can_merge`; delete-branch/labels/maintainer-edits have no
/// REST signal in our read and stay off.
fn gitlab_viewer_permissions(detail: &crate::extra_forges::GitlabMrDetail) -> Value {
    let mut actions: Vec<&str> = vec!["ready", "draft", "close", "reopen"];
    if detail.viewer_can_merge {
        actions.extend([
            "merge",
            "update-branch",
            "enable-auto-merge",
            "disable-auto-merge",
            "revert",
        ]);
    }
    let mut permissions = json!({
        "actions": actions,
        "comment": true,
        "resolve": true,
        "verdicts": ["comment", "approve", "request-changes"],
        "requestReviewers": true,
        "labels": false,
        "maintainerEdits": false,
    });
    if detail.viewer_can_merge {
        permissions["updateMethods"] = json!(["rebase"]);
    }
    permissions
}

fn gitlab_checks_state(checks: &[crate::extra_forges::GitlabCheck]) -> Option<&'static str> {
    if checks.iter().any(|check| check.status == "failure" || check.status == "cancelled") {
        Some("failing")
    } else if checks.iter().any(|check| check.status == "pending") {
        Some("pending")
    } else if checks.iter().any(|check| check.status == "success") {
        Some("passing")
    } else {
        None
    }
}

fn gitlab_pr_detail_value(
    project: &crate::store::Project,
    repository: &str,
    detail: &crate::extra_forges::GitlabMrDetail,
) -> Value {
    let pr = &detail.review;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let mut value = json!({
        "provider": "gitlab",
        "capabilities": gitlab_pr_capabilities(),
        "viewerPermissions": gitlab_viewer_permissions(detail),
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "body": pr.body.clone().unwrap_or_default(),
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": detail.additions,
        "deletions": detail.deletions,
        "changedFiles": detail.changed_files,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "createdAt": pr.created_at.clone().unwrap_or_else(|| pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "mergedAt": detail.merged_at,
        "closedAt": detail.closed_at,
        "reviewers": detail.reviewers.iter().map(|reviewer| {
            json!({
                "login": reviewer.login,
                "name": reviewer.name,
                "avatarUrl": Value::Null,
            })
        }).collect::<Vec<_>>(),
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "checks": detail.checks.iter().map(|check| json!({
            "name": check.name,
            "status": check.status,
            "description": check.description,
            "url": check.url,
        })).collect::<Vec<_>>(),
        "mergeCapabilities": {
            "merge": detail.viewer_can_merge,
            "squash": detail.viewer_can_merge,
            "rebase": detail.viewer_can_merge,
        },
    });
    if let Some(head_sha) = &detail.head_sha {
        value["headSha"] = json!(head_sha);
    }
    if let Some(checks_state) = gitlab_checks_state(&detail.checks) {
        value["checksState"] = json!(checks_state);
    }
    value
}

/// Upstream Forgejo `CAPABILITIES` (definition actions, no stacks keys).
fn forgejo_pr_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "close", "reopen", "update-branch",
                    "enable-auto-merge", "disable-auto-merge"],
        "mergeMethods": ["merge", "squash", "rebase", "fast-forward"],
        "updateMethods": ["merge", "rebase"],
        "search": false,
        "reactions": true,
        "mentions": true,
        "viewedFiles": "environment",
        "review": {
            "inlineComment": true,
            "reply": false,
            "resolve": false,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": { "request": true, "listCandidates": true, "searchCandidates": false },
        "labels": true,
        "edit": { "changeRequest": true, "comment": true },
    })
}

/// Port of upstream Forgejo `permissions(repo, pr, viewer)`.
fn forgejo_viewer_permissions(detail: &crate::extra_forges::ForgejoDetail) -> Value {
    let can_write = detail.viewer_can_write;
    let viewer = detail.viewer_login.as_deref().unwrap_or_default();
    let author_login = detail
        .review
        .author
        .as_ref()
        .map(|author| author.login.as_str())
        .unwrap_or_default();
    let can_edit = can_write || (!viewer.is_empty() && author_login == viewer);
    let active = !detail.archived;
    const WRITE_ACTIONS: [&str; 4] = [
        "merge",
        "update-branch",
        "enable-auto-merge",
        "disable-auto-merge",
    ];
    let actions: Vec<&str> = if active {
        ["merge", "close", "reopen", "update-branch", "enable-auto-merge", "disable-auto-merge"]
            .into_iter()
            .filter(|action| {
                if WRITE_ACTIONS.contains(action) {
                    can_write
                } else {
                    can_edit
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let verdicts: Vec<&str> = if !active {
        Vec::new()
    } else if !viewer.is_empty() && author_login == viewer {
        vec!["comment"]
    } else {
        vec!["comment", "approve", "request-changes"]
    };
    let mut permissions = json!({
        "actions": actions,
        "comment": active && (!detail.is_locked || can_write),
        "resolve": false,
        "verdicts": verdicts,
        "requestReviewers": active && can_edit,
        "labels": active && can_write,
    });
    if active && can_write {
        permissions["updateMethods"] = if detail.allow_rebase_update {
            json!(["merge", "rebase"])
        } else {
            json!(["merge"])
        };
    }
    permissions
}

fn forgejo_pr_detail_value(
    project: &crate::store::Project,
    repository: &str,
    detail: &crate::extra_forges::ForgejoDetail,
) -> Value {
    let pr = &detail.review;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let checks_state = if detail.checks.iter().any(|c| c.status == "failure") {
        Some("failing")
    } else if detail.checks.iter().any(|c| c.status == "pending") {
        Some("pending")
    } else if detail.checks.iter().any(|c| c.status == "success") {
        Some("passing")
    } else {
        None
    };
    let mut value = json!({
        "provider": "forgejo",
        "capabilities": forgejo_pr_capabilities(),
        "viewerPermissions": forgejo_viewer_permissions(detail),
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "body": pr.body.clone().unwrap_or_default(),
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": detail.additions,
        "deletions": detail.deletions,
        "changedFiles": detail.changed_files,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "createdAt": pr.created_at.clone().unwrap_or_else(|| pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "mergedAt": detail.merged_at,
        "closedAt": if pr_state(&pr.state) == "closed" { pr.updated_at.clone() } else { None },
        "reviewers": detail.reviewers.iter().map(|reviewer| {
            json!({
                "login": reviewer.login,
                "name": reviewer.name,
                "avatarUrl": Value::Null,
            })
        }).collect::<Vec<_>>(),
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "checks": detail.checks.iter().map(|check| json!({
            "name": check.name,
            "status": check.status,
            "description": check.description,
            "url": check.url,
        })).collect::<Vec<_>>(),
        "mergeCapabilities": {
            "merge": detail.merge_methods.0,
            "squash": detail.merge_methods.1,
            "rebase": detail.merge_methods.2,
            "fast-forward": detail.merge_methods.3,
        },
        "baseComparison": detail.base_comparison,
    });
    if let Some(head_sha) = &detail.head_sha {
        value["headSha"] = json!(head_sha);
    }
    if let Some(sha) = &detail.merge_commit_sha {
        value["mergeCommitSha"] = json!(sha);
    }
    if let Some(login) = &detail.merged_by {
        value["mergedBy"] = json!({ "login": login, "name": null, "avatarUrl": null });
    }
    if let Some(checks_state) = checks_state {
        value["checksState"] = json!(checks_state);
    }
    value
}

fn bitbucket_pr_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "close"],
        "mergeMethods": ["merge", "squash", "rebase"],
        "search": true,
        "reactions": false,
        "mentions": false,
        "referenceSigils": [],
        "viewedFiles": "environment",
        "review": {
            "inlineComment": true,
            "reply": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": { "request": true, "listCandidates": true, "searchCandidates": true },
        "edit": { "changeRequest": true, "comment": true },
    })
}

fn azure_pr_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": false,
        "actions": ["merge", "ready", "draft", "close", "reopen", "enable-auto-merge", "disable-auto-merge"],
        "mergeMethods": ["merge", "squash"],
        "search": false,
        "reactions": false,
        "mentions": false,
        "referenceSigils": [],
        "viewedFiles": "environment",
        "review": { "inlineComment": false, "reply": false, "resolve": false, "verdicts": [] },
        "reviewers": { "request": true, "listCandidates": false, "searchCandidates": false },
        "edit": { "changeRequest": true, "comment": false },
    })
}

fn more_checks_state(checks: &[crate::more_forges::MoreCheck]) -> Option<&'static str> {
    if checks.iter().any(|c| c.status == "failure" || c.status == "cancelled") {
        Some("failing")
    } else if checks.iter().any(|c| c.status == "pending") {
        Some("pending")
    } else if checks.iter().any(|c| c.status == "success") {
        Some("passing")
    } else {
        None
    }
}

fn bitbucket_pr_detail_value(
    project: &crate::store::Project,
    repository: &str,
    detail: &crate::more_forges::BitbucketDetail,
) -> Value {
    let pr = &detail.review;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let mut actions = vec!["close"];
    if detail.viewer_can_write {
        actions.push("merge");
    }
    let mut value = json!({
        "provider": "bitbucket",
        "capabilities": bitbucket_pr_capabilities(),
        "viewerPermissions": {
            "actions": actions,
            "comment": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
            "requestReviewers": true,
        },
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "body": pr.body.clone().unwrap_or_default(),
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": detail.additions,
        "deletions": detail.deletions,
        "changedFiles": detail.changed_files,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "createdAt": pr.created_at.clone().unwrap_or_else(|| pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "mergedAt": if pr_state(&pr.state) == "merged" { pr.updated_at.clone() } else { None },
        "closedAt": if pr_state(&pr.state) == "closed" { pr.updated_at.clone() } else { None },
        "reviewers": detail.reviewers.iter().map(|reviewer| {
            json!({
                "login": reviewer.login,
                "name": reviewer.name,
                "avatarUrl": Value::Null,
            })
        }).collect::<Vec<_>>(),
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "checks": detail.checks.iter().map(|check| json!({
            "name": check.name,
            "status": check.status,
            "description": check.description,
            "url": check.url,
        })).collect::<Vec<_>>(),
        "mergeCapabilities": {
            "merge": detail.viewer_can_write,
            "squash": detail.viewer_can_write,
            "rebase": detail.viewer_can_write,
        },
    });
    if let Some(head_sha) = &detail.head_sha {
        value["headSha"] = json!(head_sha);
    }
    if let Some(checks_state) = more_checks_state(&detail.checks) {
        value["checksState"] = json!(checks_state);
    }
    value
}

fn azure_pr_detail_value(
    project: &crate::store::Project,
    repository: &str,
    detail: &crate::more_forges::AzureDetail,
) -> Value {
    let pr = &detail.review;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let mut value = json!({
        "provider": "azure-devops",
        "capabilities": azure_pr_capabilities(),
        "viewerPermissions": {
            "actions": ["merge", "ready", "draft", "close", "reopen", "enable-auto-merge", "disable-auto-merge"],
            "comment": false,
            "resolve": false,
            "verdicts": [],
            "requestReviewers": true,
        },
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": repository,
        "number": pr.number,
        "title": pr.title,
        "body": pr.body.clone().unwrap_or_default(),
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": 0,
        "deletions": 0,
        "changedFiles": 0,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "createdAt": pr.created_at.clone().unwrap_or_else(|| pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "mergedAt": if pr_state(&pr.state) == "merged" { pr.updated_at.clone() } else { None },
        "closedAt": if pr_state(&pr.state) == "closed" { pr.updated_at.clone() } else { None },
        "reviewers": detail.reviewers.iter().map(|reviewer| {
            json!({
                "login": reviewer.login,
                "name": reviewer.name,
                "avatarUrl": Value::Null,
            })
        }).collect::<Vec<_>>(),
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "checks": [],
        "mergeCapabilities": { "merge": true, "squash": true, "rebase": false },
    });
    if let Some(head_sha) = &detail.head_sha {
        value["headSha"] = json!(head_sha);
    }
    value
}

pub(crate) async fn pull_requests_detail(app: &App, payload: &Value) -> Result<Value, String> {
    if let Some(value) = cursor_origin_detail_value(app, payload).await? {
        return Ok(value);
    }
    // GitHub: full detail (any state, real counts/reviewers/checks/access).
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "github"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        let detail = crate::forge::pr_detail(cwd, resolved.number, &resolved.repository)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(github_pr_detail_value(
            &resolved.project,
            &resolved.repository,
            &detail,
        ));
    }
    // GitLab: REST detail read (diff stats, reviewers, pipeline check).
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "gitlab"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Gitlab
        {
            let detail = crate::extra_forges::mr_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(gitlab_pr_detail_value(
                &resolved.project,
                &resolved.repository,
                &detail,
            ));
        }
    }
    // Forgejo: REST detail read (counts, reviewers, combined statuses).
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "forgejo"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Forgejo
        {
            let detail = crate::extra_forges::forgejo_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(forgejo_pr_detail_value(
                &resolved.project,
                &resolved.repository,
                &detail,
            ));
        }
    }
    // Bitbucket/Azure: REST detail reads (diffstat / reviewers).
    if let Ok(resolved) = resolve_ref(app, payload).await
        && matches!(resolved.identity.kind.as_str(), "bitbucket" | "azure-devops")
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::more_forges::detect(cwd).await {
            match repo.kind {
                crate::more_forges::ForgeKind::BitbucketCloud => {
                    let detail = crate::more_forges::bitbucket_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    return Ok(bitbucket_pr_detail_value(
                        &resolved.project,
                        &resolved.repository,
                        &detail,
                    ));
                }
                crate::more_forges::ForgeKind::AzureDevOpsServices => {
                    let detail = crate::more_forges::azure_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    return Ok(azure_pr_detail_value(
                        &resolved.project,
                        &resolved.repository,
                        &detail,
                    ));
                }
            }
        }
    }
    let (project, list, pr) = find_pr(app, payload).await?;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let state = pr_state(&pr.state);
    let updated = pr.updated_at.clone().unwrap_or_else(|| iso_utc(0));
    Ok(json!({
        "provider": list.kind,
        "capabilities": {
            "diff": false,
            "comment": false,
            "actions": [],
            "mergeMethods": [],
            "search": false,
            "review": { "inlineComment": false, "reply": false, "resolve": false, "verdicts": [] },
            "reviewers": { "request": false, "listCandidates": false },
        },
        "viewerPermissions": {
            "actions": [],
            "comment": false,
            "resolve": false,
            "verdicts": [],
            "requestReviewers": false,
        },
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": list.repository,
        "number": pr.number,
        "title": pr.title,
        "body": pr.body.clone().unwrap_or_default(),
        "url": pr.url,
        "author": pr_actor(&pr.author),
        "state": state,
        "isDraft": pr.is_draft,
        "mergeability": pr_mergeability(&pr.mergeable),
        "additions": 0,
        "deletions": 0,
        "changedFiles": 0,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "createdAt": pr.created_at.clone().unwrap_or_else(|| iso_utc(0)),
        "updatedAt": updated,
        "mergedAt": if state == "merged" { json!(pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))) } else { Value::Null },
        "closedAt": if state == "closed" { json!(pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))) } else { Value::Null },
        "reviewers": [],
        "labels": pr.labels.iter().map(|name| json!({ "name": name })).collect::<Vec<_>>(),
        "checks": [],
        "mergeCapabilities": { "merge": false, "squash": false, "rebase": false },
    }))
}

/// Static GitHub capabilities, verbatim from upstream's
/// `GitHubPullRequestProvider` CAPABILITIES.
fn github_pr_capabilities() -> Value {
    json!({
        "diff": true,
        "comment": true,
        "actions": ["merge", "ready", "draft", "close", "reopen", "delete-branch",
                    "update-branch", "enable-auto-merge", "disable-auto-merge",
                    "revert", "approve-workflows"],
        "mergeMethods": ["merge", "squash", "rebase"],
        "deleteBranch": true,
        "updateMethods": ["merge", "rebase"],
        "search": true,
        "reactions": true,
        "mentions": true,
        "referenceSigils": ["#"],
        "viewedFiles": "host",
        "review": {
            "inlineComment": true,
            "rangeComment": true,
            "reply": true,
            "resolve": true,
            "verdicts": ["comment", "approve", "request-changes"],
        },
        "reviewers": { "request": true, "listCandidates": true, "searchCandidates": true },
        "edit": { "changeRequest": true, "comment": true, "maintainerEdits": true },
        "stacks": true,
        "stackActions": true,
        "stackAutoMerge": true,
        "labels": true,
        "checksAlwaysReport": true,
        "withheldFileDiff": true,
    })
}

fn github_pr_detail_value(
    project: &crate::store::Project,
    repository: &str,
    detail: &crate::forge::PrDetail,
) -> Value {
    let s = &detail.summary;
    let a = &detail.access;
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    let author = match &s.author {
        Some(author) => json!({
            "login": author.login,
            "name": author.name,
            "avatarUrl": author.avatar_url,
        }),
        None => Value::Null,
    };
    // Upstream `gitHubViewerPermissions` port.
    let can_write = crate::forge::permission_can_write(a.viewer_permission.as_deref());
    let can_triage = crate::forge::permission_can_triage(a.viewer_permission.as_deref());
    let can_delete_branch = crate::forge::permission_can_write(a.head_viewer_permission.as_deref())
        && !s.head_ref_name.is_empty();
    let can_update_branch = a.viewer_can_update_branch && a.behind_by.is_some();
    let mut actions: Vec<&str> = Vec::new();
    if can_delete_branch {
        actions.push("delete-branch");
    }
    if can_write {
        actions.push("merge");
        if a.auto_merge_allowed && !a.can_merge_now {
            actions.push("enable-auto-merge");
        }
        actions.push("disable-auto-merge");
        actions.push("revert");
        actions.push("approve-workflows");
    }
    if a.viewer_can_update {
        actions.extend(["ready", "draft", "close", "reopen"]);
    }
    if can_update_branch {
        actions.push("update-branch");
    }
    let mut permissions = json!({
        "actions": actions,
        "comment": true,
        "resolve": can_write || a.viewer_did_author,
        "verdicts": if a.viewer_did_author {
            json!(["comment"])
        } else {
            json!(["comment", "approve", "request-changes"])
        },
        "requestReviewers": can_write,
        "labels": can_triage,
        "maintainerEdits": a.can_edit_maintainer_edits,
    });
    if can_write {
        permissions["stackRebase"] = json!(true);
    }
    if can_update_branch {
        permissions["updateMethods"] = json!(["merge", "rebase"]);
    }
    let base_comparison = if s.state != "open" {
        "unknown"
    } else {
        match a.behind_by {
            Some(behind) if behind > 0 => "behind",
            Some(_) => "up-to-date",
            None => "unknown",
        }
    };
    let mut value = json!({
        "provider": "github",
        "capabilities": github_pr_capabilities(),
        "viewerPermissions": permissions,
        "projectId": project.id.to_string(),
        "projectTitle": title,
        "workspaceRoot": project.path,
        "repository": repository,
        "number": s.number,
        "title": s.title,
        "body": detail.body,
        "url": s.url,
        "author": author,
        "state": s.state,
        "isDraft": s.is_draft,
        "mergeability": pr_mergeability(&s.mergeable),
        "additions": s.additions,
        "deletions": s.deletions,
        "changedFiles": s.changed_files,
        "headBranch": s.head_ref_name,
        "baseBranch": s.base_ref_name,
        "createdAt": s.created_at.clone().unwrap_or_else(|| s.updated_at.clone()),
        "updatedAt": s.updated_at,
        "observedAt": now_millis(),
        "mergedAt": s.merged_at,
        "closedAt": s.closed_at,
        "reviewers": detail.reviewers.iter().map(|r| {
            let mut actor = json!({
                "login": r.login,
                "name": r.name,
                "avatarUrl": r.avatar_url,
            });
            if r.is_bot {
                actor["isBot"] = json!(true);
            }
            actor
        }).collect::<Vec<_>>(),
        "labels": detail.labels.iter().map(|l| {
            let mut label = json!({ "name": l.name, "color": l.color });
            if let Some(description) = &l.description {
                label["description"] = json!(description);
            }
            label
        }).collect::<Vec<_>>(),
        "checks": detail.checks.iter().map(|c| json!({
            "name": c.name,
            "status": c.status,
            "description": c.description,
            "url": c.url,
        })).collect::<Vec<_>>(),
        "mergeCapabilities": {
            "merge": a.merge_allowed,
            "squash": a.squash_allowed,
            "rebase": a.rebase_allowed,
        },
        "baseComparison": base_comparison,
        "autoMergeEnabled": a.auto_merge_enabled,
    });
    if let Some(head_sha) = &s.head_sha {
        value["headSha"] = json!(head_sha);
    }
    if let Some(name_with_owner) = &a.head_repository_name_with_owner {
        value["headRepositoryNameWithOwner"] = json!(name_with_owner);
    }
    if let Some(sha) = &a.merge_commit_sha {
        value["mergeCommitSha"] = json!(sha);
    }
    if let Some(login) = &a.merged_by_login {
        value["mergedBy"] = json!({ "login": login, "name": null, "avatarUrl": null });
    }
    if let Some(behind_by) = a.behind_by {
        value["behindBy"] = json!(behind_by);
    }
    if let Some(method) = &a.auto_merge_method {
        value["autoMergeMethod"] = json!(method);
    }
    if let Some(maintainer) = a.maintainer_can_modify {
        value["maintainerCanModify"] = json!(maintainer);
    }
    value
}

async fn pull_requests_diff_file_contents(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let old_path = payload_str(payload, "oldPath")?.trim().to_string();
    let new_path = payload_str(payload, "newPath")?.trim().to_string();
    if old_path.is_empty() || new_path.is_empty() {
        return Err("oldPath and newPath must be non-empty".to_string());
    }
    let change_type = payload_str(payload, "changeType")?.trim().to_string();
    let commit = payload
        .get("commit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cwd = std::path::Path::new(&resolved.project.path);
    let (old_contents, new_contents) = crate::forge::pr_diff_file_contents(
        cwd,
        &resolved.repository,
        resolved.number,
        commit,
        &change_type,
        &old_path,
        &new_path,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(json!({ "oldContents": old_contents, "newContents": new_contents }))
}

/// Shared core for upstream `POST /api/pull-requests/diff`.
pub(crate) async fn pull_requests_diff(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let cursor = payload.get("cursor").and_then(Value::as_str);
    let path = payload
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cwd = std::path::Path::new(&resolved.project.path);
    let diff = crate::forge::pr_diff_patch(
        cwd,
        &resolved.repository,
        resolved.number,
        cursor,
        path,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "patch": diff.patch,
        "truncated": diff.truncated,
        "nextCursor": diff.next_cursor,
        "withheldFilesReadable": true,
    }))
}

pub(crate) async fn pull_requests_checks(app: &App, payload: &Value) -> Result<Value, String> {
    // Cursor Origin reads its head commit's real check runs.
    {
        let project_id = parse_id(payload.get("projectId"));
        let number = payload.get("number").and_then(Value::as_i64);
        if let (Some(project_id), Some(number)) = (project_id, number) {
            if let Ok(Some(project)) = app.store.project(project_id) {
                let cwd = std::path::Path::new(&project.path);
                if let Ok(Some(repo)) = crate::cursor_origin::detect(cwd).await {
                    {
                        let (checks, _rollup, state) = crate::cursor_origin::checks(cwd, &repo, number)
                            .await
                            .map_err(|error| format!("{error:#}"))?;
                        return Ok(json!({
                            "state": state,
                            "checks": checks
                                .iter()
                                .map(|check| json!({
                                    "name": check.name,
                                    "status": check.status,
                                    "description": check.description,
                                    "url": check.url,
                                }))
                                .collect::<Vec<_>>(),
                        }));
                    }
                }
            }
        }
    }
    // Forgejo: combined statuses of the head SHA; upstream reports the
    // PR state alongside them.
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "forgejo"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Forgejo
        {
            let detail = crate::extra_forges::forgejo_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(json!({
                "state": pr_state(&detail.review.state),
                "checks": detail.checks.iter().map(|check| json!({
                    "name": check.name,
                    "status": check.status,
                    "description": check.description,
                    "url": check.url,
                })).collect::<Vec<_>>(),
            }));
        }
    }
    // Bitbucket: combined commit statuses from the same detail read.
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "bitbucket"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::more_forges::detect(cwd).await
            && repo.kind == crate::more_forges::ForgeKind::BitbucketCloud
        {
            let detail = crate::more_forges::bitbucket_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            let state = more_checks_state(&detail.checks)
                .map(str::to_string)
                .unwrap_or_else(|| pr_state(&detail.review.state).to_string());
            return Ok(json!({
                "state": state,
                "checks": detail.checks.iter().map(|check| json!({
                    "name": check.name,
                    "status": check.status,
                    "description": check.description,
                    "url": check.url,
                })).collect::<Vec<_>>(),
            }));
        }
    }
    // GitLab: the head-pipeline row from the same detail read.
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "gitlab"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Gitlab
        {
            let detail = crate::extra_forges::mr_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            let state = gitlab_checks_state(&detail.checks)
                .map(str::to_string)
                .unwrap_or_else(|| pr_state(&detail.review.state).to_string());
            return Ok(json!({
                "state": state,
                "checks": detail.checks.iter().map(|check| json!({
                    "name": check.name,
                    "status": check.status,
                    "description": check.description,
                    "url": check.url,
                })).collect::<Vec<_>>(),
            }));
        }
    }
    if let Ok(resolved) = resolve_ref(app, payload).await
        && resolved.identity.kind == "github"
    {
        let cwd = std::path::Path::new(&resolved.project.path);
        let detail = crate::forge::pr_detail(cwd, resolved.number, &resolved.repository)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let state = detail
            .summary
            .checks_state
            .clone()
            .unwrap_or_else(|| "passing".to_string());
        return Ok(json!({
            "state": state,
            "checks": detail.checks.iter().map(|c| json!({
                "name": c.name,
                "status": c.status,
                "description": c.description,
                "url": c.url,
            })).collect::<Vec<_>>(),
        }));
    }
    let (_project, _list, pr) = find_pr(app, payload).await?;
    let Some(summary) = pr.check_summary else {
        return Ok(Value::Null);
    };
    if summary.total == 0 {
        return Ok(Value::Null);
    }
    let status = if summary.failed > 0 {
        "failure"
    } else if summary.pending > 0 {
        "pending"
    } else if summary.passed == summary.total {
        "success"
    } else if summary.skipped == summary.total {
        "skipped"
    } else {
        "neutral"
    };
    let name = if summary.summary.trim().is_empty() {
        "Status checks".to_string()
    } else {
        summary.summary.clone()
    };
    Ok(json!({
        "state": pr_state(&pr.state),
        "checks": [{
            "name": name,
            "status": status,
            "description": null,
            "url": null,
            "placeholder": true,
        }],
    }))
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Upstream `PullRequestReviewDecision` vocabulary (host-reported value).
fn upstream_review_decision(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "APPROVED" => Some("approved"),
        "CHANGES_REQUESTED" => Some("changes-requested"),
        "REVIEW_REQUIRED" => Some("review-required"),
        _ => None,
    }
}

fn checks_state_from_counts(summary: &crate::forge::CheckSummary) -> Option<&'static str> {
    if summary.total == 0 {
        return None;
    }
    if summary.failed > 0 {
        Some("failing")
    } else if summary.pending > 0 {
        Some("pending")
    } else if summary.passed > 0 {
        Some("passing")
    } else {
        None
    }
}

struct ResolvedRef {
    project: crate::store::Project,
    identity: ForgeIdentity,
    repository: String,
    number: i64,
}

/// Resolve a `PullRequestRef` payload against the selected project.
/// Upstream `requireProject` (PullRequestService.ts) resolves the ref
/// against the selected project's repositories: a repository or host
/// that the selected project is not on is a `resolveRepository`
/// operation error there. We keep that defect for the selected project
/// and do not implement upstream's cross-project / public-host routing
/// to a different project. `allowStale` and `expectedAccountId` have no
/// counterpart here (no read cache, no credential routing) and are
/// ignored.
async fn resolve_ref(app: &App, payload: &Value) -> Result<ResolvedRef, String> {
    let project_id =
        parse_id(payload.get("projectId")).ok_or_else(|| "projectId required".to_string())?;
    let number = payload
        .get("number")
        .and_then(Value::as_i64)
        .ok_or_else(|| "number required".to_string())?;
    if number <= 0 {
        return Err("number must be positive".to_string());
    }
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "repository required".to_string())?
        .to_string();
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
        .filter(|text| !text.is_empty());
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    let cwd = std::path::Path::new(&project.path);
    let identity = forge_identity(cwd).await?;
    if !identity.repository.is_empty() && !identity.repository.eq_ignore_ascii_case(&repository) {
        return Err("The change request does not belong to the selected project.".to_string());
    }
    if let Some(host) = &host
        && !identity.host.is_empty()
        && !identity.host.eq_ignore_ascii_case(host)
    {
        return Err("The change request does not belong to the selected project.".to_string());
    }
    let output_repository =
        if identity.repository.is_empty() { repository } else { identity.repository.clone() };
    Ok(ResolvedRef {
        project,
        identity,
        repository: output_repository,
        number,
    })
}

fn require_github_identity(identity: &ForgeIdentity) -> Result<(), String> {
    if identity.kind != "github" {
        return Err(format!("unsupported provider for this action: {}", identity.kind));
    }
    Ok(())
}

fn cursor_origin_repo(identity: &ForgeIdentity, repository: &str) -> crate::cursor_origin::Repo {
    let (owner, name) = repository
        .split_once('/')
        .map(|(owner, name)| (owner.to_string(), name.to_string()))
        .unwrap_or_default();
    crate::cursor_origin::Repo {
        host: if identity.host.is_empty() {
            crate::cursor_origin::GIT_HOST.to_string()
        } else {
            identity.host.clone()
        },
        repository: repository.to_string(),
        owner,
        name,
    }
}

fn cursor_origin_repo_from_list(list: &ForgeList) -> crate::cursor_origin::Repo {
    cursor_origin_repo(
        &ForgeIdentity {
            kind: list.kind.clone(),
            host: list.host.clone(),
            repository: list.repository.clone(),
        },
        &list.repository,
    )
}

pub(crate) async fn pull_requests_summary(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let project = resolved.project;
    let cwd = std::path::Path::new(&project.path);
    let number = resolved.number;
    let output_repository = resolved.repository.clone();
    let identity = &resolved.identity;
    if identity.kind == "cursor-origin" {
        // One REST read for any state, carrying the line counts listings omit.
        let repo = cursor_origin_repo(identity, &output_repository);
        let summary = crate::cursor_origin::summary(cwd, &repo, number)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let mut value = json!({
            "provider": "cursor-origin",
            "projectId": project.id.to_string(),
            "repository": output_repository,
            "number": summary.number,
            "title": summary.title,
            "url": summary.url,
            "state": summary.state,
            "isDraft": summary.is_draft,
            "headBranch": summary.head_ref,
            "baseBranch": summary.base_ref,
            "closedAt": summary.closed_at,
            "mergedAt": summary.merged_at,
            "updatedAt": summary.updated_at,
            "observedAt": now_millis(),
            "author": pr_summary_author_value(&summary.author),
            "additions": summary.additions.max(0),
            "deletions": summary.deletions.max(0),
            "changedFiles": summary.changed_files.max(0),
            "mergeability": summary.mergeability,
        });
        if let Some(head_sha) = &summary.head_sha {
            value["headSha"] = json!(head_sha);
        }
        return Ok(value);
    }
    if identity.kind == "github" {
        // Real driver read: one `gh pr view` for any state (open, closed,
        // or merged), carrying the line counts listings omit.
        let summary = crate::forge::pr_summary(cwd, number)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let author = match &summary.author {
            Some(author) => json!({
                "login": author.login,
                "name": author.name,
                "avatarUrl": author.avatar_url,
            }),
            None => Value::Null,
        };
        let mut value = json!({
            "provider": "github",
            "projectId": project.id.to_string(),
            "repository": output_repository,
            "number": summary.number,
            "title": summary.title,
            "url": summary.url,
            "state": summary.state,
            "isDraft": summary.is_draft,
            "headBranch": summary.head_ref_name,
            "baseBranch": summary.base_ref_name,
            "closedAt": summary.closed_at,
            "mergedAt": summary.merged_at,
            "updatedAt": summary.updated_at,
            "observedAt": now_millis(),
            "author": author,
            "additions": summary.additions.max(0),
            "deletions": summary.deletions.max(0),
            "changedFiles": summary.changed_files.max(0),
            "reviewDecision": summary.review_decision,
            "checksState": summary.checks_state,
            "mergeability": pr_mergeability(&summary.mergeable),
            "autoMergeEnabled": summary.auto_merge_enabled,
        });
        if let Some(head_sha) = &summary.head_sha {
            value["headSha"] = json!(head_sha);
        }
        if let Some(method) = &summary.auto_merge_method {
            value["autoMergeMethod"] = json!(method);
        }
        // Stack membership is read only on github.com (upstream gates
        // stacks there); a null stack means "in no stack", absent
        // elsewhere means "not asked".
        if identity.host.eq_ignore_ascii_case("github.com") {
            let stack = crate::forge::pr_stack(cwd, &output_repository, number)
                .await
                .ok()
                .flatten()
                .and_then(|stack| {
                    let position = stack
                        .layers
                        .iter()
                        .position(|layer| layer.number == number)
                        .map(|index| index + 1)?;
                    Some(json!({
                        "number": stack.number,
                        "position": position,
                        "size": stack.layers.len(),
                        "base": stack.base,
                    }))
                });
            value["stack"] = stack.unwrap_or(Value::Null);
        }
        return Ok(value);
    }
    if identity.kind == "gitlab"
        && let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
        && repo.kind == crate::extra_forges::ForgeKind::Gitlab
    {
        // One REST read for any state, carrying diff stats and the
        // pipeline roll-up the listing omits.
        let detail = crate::extra_forges::mr_detail(&repo, number)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let pr = &detail.review;
        let mut value = json!({
            "provider": "gitlab",
            "projectId": project.id.to_string(),
            "repository": output_repository,
            "number": pr.number,
            "title": pr.title,
            "url": pr.url,
            "state": pr_state(&pr.state),
            "isDraft": pr.is_draft,
            "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
            "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
            "closedAt": detail.closed_at,
            "mergedAt": detail.merged_at,
            "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
            "observedAt": now_millis(),
            "author": match &pr.author {
                Some(author) => json!({
                    "login": author.login,
                    "name": author.name,
                    "avatarUrl": Value::Null,
                }),
                None => Value::Null,
            },
            "additions": detail.additions,
            "deletions": detail.deletions,
            "changedFiles": detail.changed_files,
            "mergeability": pr_mergeability(&pr.mergeable),
        });
        if let Some(head_sha) = &detail.head_sha {
            value["headSha"] = json!(head_sha);
        }
        if let Some(checks_state) = gitlab_checks_state(&detail.checks) {
            value["checksState"] = json!(checks_state);
        }
        return Ok(value);
    }
    if identity.kind == "forgejo"
        && let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
        && repo.kind == crate::extra_forges::ForgeKind::Forgejo
    {
        // One REST read for any state, carrying the PR's own counts.
        let detail = crate::extra_forges::forgejo_detail(&repo, number)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let pr = &detail.review;
        let mut value = json!({
            "provider": "forgejo",
            "projectId": project.id.to_string(),
            "repository": output_repository,
            "number": pr.number,
            "title": pr.title,
            "url": pr.url,
            "state": pr_state(&pr.state),
            "isDraft": pr.is_draft,
            "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
            "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
            "closedAt": if pr_state(&pr.state) == "closed" { pr.updated_at.clone() } else { None },
            "mergedAt": detail.merged_at,
            "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
            "observedAt": now_millis(),
            "author": match &pr.author {
                Some(author) => json!({
                    "login": author.login,
                    "name": author.name,
                    "avatarUrl": Value::Null,
                }),
                None => Value::Null,
            },
            "additions": detail.additions,
            "deletions": detail.deletions,
            "changedFiles": detail.changed_files,
            "mergeability": pr_mergeability(&pr.mergeable),
        });
        if let Some(head_sha) = &detail.head_sha {
            value["headSha"] = json!(head_sha);
        }
        return Ok(value);
    }
    if matches!(identity.kind.as_str(), "bitbucket" | "azure-devops")
        && let Ok(Some(repo)) = crate::more_forges::detect(cwd).await
    {
        // One REST read for any state; Bitbucket carries diffstat
        // counts, Azure counts stay zero (no additions API).
        let (pr, additions, deletions, changed_files, head_sha, merged_at) =
            match repo.kind {
                crate::more_forges::ForgeKind::BitbucketCloud => {
                    let detail = crate::more_forges::bitbucket_detail(&repo, number)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    let merged_at = if pr_state(&detail.review.state) == "merged" {
                        detail.review.updated_at.clone()
                    } else {
                        None
                    };
                    (
                        detail.review.clone(),
                        detail.additions,
                        detail.deletions,
                        detail.changed_files,
                        detail.head_sha.clone(),
                        merged_at,
                    )
                }
                crate::more_forges::ForgeKind::AzureDevOpsServices => {
                    let detail = crate::more_forges::azure_detail(&repo, number)
                        .await
                        .map_err(|error| format!("{error:#}"))?;
                    let merged_at = if pr_state(&detail.review.state) == "merged" {
                        detail.review.updated_at.clone()
                    } else {
                        None
                    };
                    (
                        detail.review.clone(),
                        0,
                        0,
                        0,
                        detail.head_sha.clone(),
                        merged_at,
                    )
                }
            };
        let mut value = json!({
            "provider": identity.kind.clone(),
            "projectId": project.id.to_string(),
            "repository": output_repository,
            "number": pr.number,
            "title": pr.title,
            "url": pr.url,
            "state": pr_state(&pr.state),
            "isDraft": pr.is_draft,
            "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
            "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
            "closedAt": if pr_state(&pr.state) == "closed" { pr.updated_at.clone() } else { None },
            "mergedAt": merged_at,
            "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
            "observedAt": now_millis(),
            "author": match &pr.author {
                Some(author) => json!({
                    "login": author.login,
                    "name": author.name,
                    "avatarUrl": Value::Null,
                }),
                None => Value::Null,
            },
            "additions": additions,
            "deletions": deletions,
            "changedFiles": changed_files,
            "mergeability": pr_mergeability(&pr.mergeable),
        });
        if let Some(head_sha) = &head_sha {
            value["headSha"] = json!(head_sha);
        }
        return Ok(value);
    }
    // Other forges: the drivers expose only the listing shape, so the
    // summary is mapped from the listed row (open rows only, as with
    // `pullRequests.detail`). Counts, timestamps, stack, auto-merge, and
    // head SHA are absent from those drivers and are omitted rather than
    // guessed; upstream omits summary fields its providers do not report
    // the same way.
    let (_project, list, pr) = find_pr(app, payload).await?;
    let author = match &pr.author {
        Some(author) => json!({
            "login": author.login,
            "name": author.name,
            "avatarUrl": Value::Null,
        }),
        None => Value::Null,
    };
    let mut value = json!({
        "provider": list.kind,
        "projectId": project.id.to_string(),
        "repository": list.repository,
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "headBranch": pr.head_ref_name.clone().unwrap_or_default(),
        "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
        "updatedAt": pr.updated_at.clone().unwrap_or_else(|| iso_utc(0)),
        "observedAt": now_millis(),
        "author": author,
        "mergeability": pr_mergeability(&pr.mergeable),
    });
    if let Some(decision) = pr
        .review_decision
        .as_deref()
        .and_then(upstream_review_decision)
    {
        value["reviewDecision"] = json!(decision);
    }
    if let Some(checks_state) = pr.check_summary.as_ref().and_then(checks_state_from_counts) {
        value["checksState"] = json!(checks_state);
    }
    Ok(value)
}

fn pr_summary_author_value(author: &Option<crate::forge::PrSummaryAuthor>) -> Value {
    match author {
        Some(author) => json!({
            "login": author.login,
            "name": author.name,
            "avatarUrl": author.avatar_url,
        }),
        None => Value::Null,
    }
}

async fn pull_requests_preview(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let project = &resolved.project;
    // Upstream `previewUncached` maps the host read through
    // `previewFields`, which keeps only the preview subset (no
    // updatedAt/observedAt, no counts).
    if resolved.identity.kind == "cursor-origin" {
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        let summary = crate::cursor_origin::summary(
            std::path::Path::new(&project.path),
            &repo,
            resolved.number,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        return Ok(json!({
            "projectId": project.id.to_string(),
            "repository": resolved.repository,
            "number": summary.number,
            "title": summary.title,
            "url": summary.url,
            "author": pr_summary_author_value(&summary.author),
            "state": summary.state,
            "isDraft": summary.is_draft,
            "createdAt": summary.created_at.unwrap_or_else(|| summary.updated_at.clone()),
        }));
    }
    if resolved.identity.kind == "github" {
        let preview = crate::forge::pr_preview(
            std::path::Path::new(&project.path),
            resolved.number,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        return Ok(json!({
            "projectId": project.id.to_string(),
            "repository": resolved.repository,
            "number": preview.number,
            "title": preview.title,
            "url": preview.url,
            "author": pr_summary_author_value(&preview.author),
            "state": preview.state,
            "isDraft": preview.is_draft,
            "createdAt": preview.created_at.unwrap_or_else(|| iso_utc(0)),
        }));
    }
    // GitLab/Forgejo previews read the same REST detail as summary.
    let preview_from = |pr: &crate::forge::PullRequest| {
        json!({
            "projectId": project.id.to_string(),
            "repository": resolved.repository.clone(),
            "number": pr.number,
            "title": pr.title,
            "url": pr.url,
            "author": pr_actor(&pr.author),
            "state": pr_state(&pr.state),
            "isDraft": pr.is_draft,
            "createdAt": pr.created_at.clone().unwrap_or_else(|| pr.updated_at.clone().unwrap_or_else(|| iso_utc(0))),
        })
    };
    if resolved.identity.kind == "gitlab" {
        let cwd = std::path::Path::new(&project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Gitlab
        {
            let detail = crate::extra_forges::mr_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(preview_from(&detail.review));
        }
    }
    if resolved.identity.kind == "forgejo" {
        let cwd = std::path::Path::new(&project.path);
        if let Ok(Some(repo)) = crate::extra_forges::detect(cwd).await
            && repo.kind == crate::extra_forges::ForgeKind::Forgejo
        {
            let detail = crate::extra_forges::forgejo_detail(&repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(preview_from(&detail.review));
        }
    }
    if matches!(resolved.identity.kind.as_str(), "bitbucket" | "azure-devops") {
        let cwd = std::path::Path::new(&project.path);
        if let Ok(Some(repo)) = crate::more_forges::detect(cwd).await {
            let pr = match repo.kind {
                crate::more_forges::ForgeKind::BitbucketCloud => {
                    crate::more_forges::bitbucket_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?
                        .review
                }
                crate::more_forges::ForgeKind::AzureDevOpsServices => {
                    crate::more_forges::azure_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?
                        .review
                }
            };
            return Ok(preview_from(&pr));
        }
    }
    let (_project, list, pr) = find_pr(app, payload).await?;
    let author = match &pr.author {
        Some(author) => json!({
            "login": author.login,
            "name": author.name,
            "avatarUrl": Value::Null,
        }),
        None => Value::Null,
    };
    Ok(json!({
        "projectId": project.id.to_string(),
        "repository": list.repository,
        "number": pr.number,
        "title": pr.title,
        "url": pr.url,
        "author": author,
        "state": pr_state(&pr.state),
        "isDraft": pr.is_draft,
        "createdAt": pr.created_at.clone().unwrap_or_else(|| iso_utc(0)),
    }))
}

async fn pull_requests_routing_identity(app: &App, payload: &Value) -> Result<Value, String> {
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "host required".to_string())?
        .to_string();
    // Upstream finds a project on the host whose provider can report a
    // routing identity; none for GitHub here means provider-unsupported.
    for project in app.store.projects().map_err(|error| error.to_string())? {
        let identity = forge_identity(std::path::Path::new(&project.path)).await?;
        if identity.kind != "github" || !identity.host.eq_ignore_ascii_case(&host) {
            continue;
        }
        let (account_id, viewer) = crate::forge::pr_routing_identity(
            std::path::Path::new(&project.path),
            &identity.host,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        return Ok(json!({
            "accountId": account_id,
            "host": identity.host,
            "provider": "github",
            "viewer": viewer,
        }));
    }
    Err(format!(
        "provider-unsupported: no GitHub project is available on host {host}"
    ))
}

async fn pull_requests_routing(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let project = &resolved.project;
    let (account_id, viewer) = crate::forge::pr_routing_identity(
        std::path::Path::new(&project.path),
        &resolved.identity.host,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    if viewer.trim().is_empty() || account_id.trim().is_empty() {
        return Err("routeIdentity: GitHub reported an empty viewer".to_string());
    }
    let title = if project.name.trim().is_empty() {
        project.path.clone()
    } else {
        project.name.clone()
    };
    Ok(json!({
        "accountId": account_id,
        "host": resolved.identity.host.clone(),
        "provider": "github",
        "viewer": viewer,
        "projectTitle": title,
        "workspaceRoot": project.path.clone(),
    }))
}

pub(crate) async fn pull_requests_stack(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    // Upstream reads stacks only on github.com and only when the provider
    // implements them; everywhere else the method answers null.
    if resolved.identity.kind != "github"
        || !resolved.identity.host.eq_ignore_ascii_case("github.com")
    {
        return Ok(Value::Null);
    }
    let stack = crate::forge::pr_stack(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    match stack {
        Some(stack) => Ok(serde_json::to_value(&stack).map_err(|error| error.to_string())?),
        None => Ok(Value::Null),
    }
}

async fn pull_requests_change_breakdown(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind != "github" {
        return Ok(Value::Null);
    }
    let stats = crate::forge::pr_file_stats(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let Some(files) = stats else {
        return Ok(Value::Null);
    };
    let buckets = crate::forge::summarize_changed_files(&files);
    let mut value = serde_json::Map::new();
    for (name, additions, deletions) in buckets {
        value.insert(
            name.to_string(),
            json!({ "additions": additions, "deletions": deletions }),
        );
    }
    Ok(Value::Object(value))
}

const PR_VIEWED_UNSUPPORTED: &str = "This host does not track which files a reader has seen.";

async fn pull_requests_files_viewed(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind != "github" {
        return Err(PR_VIEWED_UNSUPPORTED.to_string());
    }
    let (files, truncated) = crate::forge::pr_files_viewed(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "files": files
            .iter()
            .map(|(path, state)| json!({ "path": path, "state": state }))
            .collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

async fn pull_requests_set_files_viewed(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind != "github" {
        return Err(PR_VIEWED_UNSUPPORTED.to_string());
    }
    let items = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| "files required".to_string())?;
    if items.len() > 500 {
        return Err("files exceeds the 500-file limit".to_string());
    }
    let mut files: Vec<(String, bool)> = Vec::new();
    for item in items {
        let path = item
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "file path required".to_string())?
            .to_string();
        if path.encode_utf16().count() > 4096 {
            return Err("file path exceeds 4096 characters".to_string());
        }
        let viewed = item
            .get("viewed")
            .and_then(Value::as_bool)
            .ok_or_else(|| "viewed required".to_string())?;
        files.push((path, viewed));
    }
    crate::forge::pr_set_files_viewed(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &files,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(Value::Null)
}

async fn pull_requests_reviewer_candidates(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let query = payload
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(query) = query
        && query.encode_utf16().count() > 100
    {
        return Err("query exceeds 100 characters".to_string());
    }
    let (candidates, truncated) = crate::forge::pr_reviewer_candidates(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        query,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "candidates": candidates
            .iter()
            .map(|candidate| json!({
                "id": candidate.id,
                "kind": candidate.kind,
                "login": candidate.login,
                "name": candidate.name,
                "avatarUrl": candidate.avatar_url,
                "isRequested": candidate.is_requested,
            }))
            .collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

async fn pull_requests_label_candidates(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let (candidates, truncated) = crate::forge::pr_label_candidates(
        std::path::Path::new(&resolved.project.path),
        resolved.number,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(json!({
        "candidates": candidates
            .iter()
            .map(|candidate| json!({
                "name": candidate.name,
                "color": candidate.color,
                "description": candidate.description,
                "isApplied": candidate.is_applied,
            }))
            .collect::<Vec<_>>(),
        "truncated": truncated,
    }))
}

/// Build a refresh-event scope for one reference, upstream-shaped:
/// `{projectId, repositories?, reference}` with the reference carrying
/// host only when known.
fn pr_refresh_scope(project_id: i64, host: &str, repository: &str, number: i64) -> Value {
    let host = host.trim();
    let mut reference = json!({
        "projectId": project_id.to_string(),
        "repository": repository,
        "number": number,
    });
    let mut scope = json!({ "projectId": project_id.to_string() });
    if !host.is_empty() {
        reference["host"] = json!(host);
        scope["repositories"] = json!([{ "host": host, "repository": repository }]);
    }
    scope["reference"] = reference;
    scope
}

/// Emit one pull-request refresh event: bumps the revision, keeps it as
/// the latest event for scoped replay, and broadcasts it. Returns the
/// event (also used for mutation notifications).
fn emit_pr_refresh(app: &App, scope: Option<Value>, reason: &str) -> Value {
    let event = {
        let mut state = app
            .pr_refresh_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.revision += 1;
        if state.stream_id.is_empty() {
            state.stream_id = format!(
                "{:x}-{}",
                now_millis().max(0) as u64 ^ ((std::process::id() as u64) << 32),
                std::process::id()
            );
        }
        let mut event = json!({
            "revision": state.revision,
            "streamId": state.stream_id.clone(),
        });
        if let Some(scope) = scope {
            event["scope"] = scope;
        }
        event["reason"] = json!(reason);
        state.latest = Some(event.clone());
        event
    };
    let _ = app.pr_refresh.send(event.clone());
    event
}

async fn pull_requests_invalidate(app: &App, payload: &Value) -> Result<Value, String> {
    let files_viewed_only = payload.get("filesViewedOnly") == Some(&Value::Bool(true));
    if files_viewed_only {
        // Upstream only bumps its files-viewed epochs here (no refresh
        // event) — we have no such cache, so this is a successful no-op
        // apart from validating a supplied reference's project when it
        // resolves. The epoch itself is not modelled (documented gap).
        return Ok(Value::Null);
    }
    match payload.get("reference") {
        None | Some(Value::Null) => {
            emit_pr_refresh(app, None, "invalidate");
        }
        Some(reference) => {
            // Upstream resolves the canonical ref and emits scoped; when
            // resolution fails it still emits, scoped to the raw input
            // reference. Mirror both paths.
            match resolve_ref(app, reference).await {
                Ok(resolved) => {
                    let scope = pr_refresh_scope(
                        resolved.project.id,
                        &resolved.identity.host,
                        &resolved.repository,
                        resolved.number,
                    );
                    emit_pr_refresh(app, Some(scope), "invalidate");
                }
                Err(_) => {
                    let project_id = parse_id(reference.get("projectId")).unwrap_or(0);
                    let host = reference
                        .get("host")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let repository = reference
                        .get("repository")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let number = reference.get("number").and_then(Value::as_i64).unwrap_or(0);
                    let scope = pr_refresh_scope(project_id, host, repository, number);
                    emit_pr_refresh(app, Some(scope), "invalidate");
                }
            }
        }
    }
    Ok(Value::Null)
}

/// Upstream `snapshotFieldsOf` (PullRequestSyncReactor) applied to our
/// summary value: the fields a thread link snapshot carries, plus
/// `syncedAt`. Fields the provider read did not report stay absent.
fn pr_snapshot_from_summary(summary: &Value) -> Value {
    let mut snapshot = json!({
        "state": summary.get("state").cloned().unwrap_or(Value::Null),
        "title": summary.get("title").cloned().unwrap_or(Value::Null),
        "headBranch": summary.get("headBranch").cloned().unwrap_or(Value::Null),
        "baseBranch": summary.get("baseBranch").cloned().unwrap_or(Value::Null),
        "isDraft": summary.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
        "updatedAt": summary.get("updatedAt").cloned().unwrap_or(Value::Null),
        "closedAt": summary.get("closedAt").cloned().unwrap_or(Value::Null),
        "mergedAt": summary.get("mergedAt").cloned().unwrap_or(Value::Null),
        "syncedAt": iso_utc((now_millis() / 1000).max(0)),
    });
    for field in [
        "author",
        "additions",
        "deletions",
        "changedFiles",
        "reviewDecision",
        "checksState",
        "mergeability",
    ] {
        if let Some(value) = summary.get(field)
            && !value.is_null()
        {
            snapshot[field] = value.clone();
        }
    }
    snapshot
}

async fn pull_requests_report_state(app: &App, payload: &Value) -> Result<Value, String> {
    let Some(reference) = payload.get("reference") else {
        return Err("reference required".to_string());
    };
    let resolved = resolve_ref(app, reference).await?;
    let state = payload
        .get("state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "state required".to_string())?
        .to_string();
    // Upstream `PullRequestState` is exactly these three literals.
    if !matches!(state.as_str(), "open" | "closed" | "merged") {
        return Err(format!("invalid state: {state}"));
    }
    let is_draft = payload.get("isDraft").and_then(Value::as_bool);
    let host = resolved.identity.host.to_ascii_lowercase();
    let repository = resolved.repository.to_ascii_lowercase();
    let key = format!(
        "{}|{}|{}|{}",
        resolved.project.id, host, repository, resolved.number
    );
    let now = now_millis();
    let deduped = {
        let mut refresh_state = app
            .pr_refresh_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Five-minute dedupe, upstream-style: an identical (state, isDraft)
        // report inside the window changes nothing and emits nothing.
        if let Some((prev_state, prev_draft, at)) = refresh_state.reported.get(&key)
            && *prev_state == state
            && *prev_draft == is_draft
            && now.saturating_sub(*at) < 300_000
        {
            true
        } else {
            // Insertion-order eviction at the same cap upstream uses for
            // its epoch maps keeps the store bounded.
            if !refresh_state.reported.contains_key(&key)
                && refresh_state.reported.len() >= 4096
                && let Some(oldest) = refresh_state.reported.keys().next().cloned()
            {
                refresh_state.reported.remove(&oldest);
            }
            refresh_state.reported.insert(key, (state, is_draft, now));
            false
        }
    };
    if deduped {
        return Ok(Value::Null);
    }
    // Unverified reports never outrank this environment's reads (upstream
    // keeps `reportedStates` separate for exactly this reason): instead
    // the report publishes a state-change key for the sync consumer, and
    // that consumer re-reads the provider summary. Reports whose
    // canonical ref carries no host publish nothing, like upstream.
    if host.is_empty() {
        return Ok(Value::Null);
    }
    let _ = app.pr_state_changes.send(json!({
        "host": resolved.identity.host,
        "repository": resolved.repository,
        "number": resolved.number,
    }));
    // Sync consumer (PullRequestSyncReactor.requestSync analogue): when
    // threads are linked to this pull request, re-read its summary from
    // the provider and store the snapshot on the links, waking their
    // thread subscribers when it changed. A failed re-read is logged
    // upstream-side and never fails the report itself.
    let linked = app
        .store
        .pull_request_threads(&resolved.identity.host, &resolved.repository, resolved.number)
        .unwrap_or_default();
    if !linked.is_empty() {
        if let Ok(summary) = pull_requests_summary(app, reference).await {
            let snapshot = pr_snapshot_from_summary(&summary);
            if let Ok(changed) = app.store.sync_pull_request_snapshot(
                &resolved.identity.host,
                &resolved.repository,
                resolved.number,
                &snapshot.to_string(),
            ) {
                for thread_id in changed {
                    let _ = app.updates.send(thread_id);
                }
            }
        }
    }
    Ok(Value::Null)
}

async fn pull_requests_linked_threads(app: &App, payload: &Value) -> Result<Value, String> {
    // Upstream answers `{threads: []}` whenever the reference cannot be
    // canonicalised, so resolution failures are empty successes here.
    let resolved = match resolve_ref(app, payload).await {
        Ok(resolved) => resolved,
        Err(_) => return Ok(json!({ "threads": [] })),
    };
    let threads = app
        .store
        .pull_request_threads(&resolved.identity.host, &resolved.repository, resolved.number)
        .map_err(|error| error.to_string())?;
    let mut values = Vec::new();
    for thread in threads {
        let updated = app
            .store
            .snapshot(thread.id)
            .ok()
            .flatten()
            .and_then(|snapshot| snapshot.messages.last().map(|message| message.created_at))
            .unwrap_or(0);
        values.push(json!({
            "id": thread.id.to_string(),
            "projectId": thread.project_id.to_string(),
            "title": thread_title(&thread),
            "archivedAt": if thread.archived { json!(iso_utc(updated)) } else { Value::Null },
            "settled": thread.status != "running",
        }));
    }
    Ok(json!({ "threads": values }))
}

fn cursor_activity_comment_value(comment: &crate::cursor_origin::ActivityComment) -> Value {
    let mut value = json!({
        "id": comment.id,
        "kind": comment.kind,
        "author": pr_summary_author_value(&comment.author),
        "body": comment.body,
        "createdAt": comment.created_at,
        "url": comment.url,
        "path": comment.path,
        "reviewState": comment.review_state,
    });
    if let Some(edited) = &comment.edited_at {
        value["editedAt"] = json!(edited);
    }
    value
}

async fn pull_requests_activity(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind == "cursor-origin" {
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        let activity = crate::cursor_origin::activity(
            std::path::Path::new(&resolved.project.path),
            &repo,
            resolved.number,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        return Ok(json!({
            "author": Value::Null,
            "comments": activity
                .comments
                .iter()
                .map(cursor_activity_comment_value)
                .collect::<Vec<_>>(),
            "commentCount": activity.comments.len(),
            "commentsTruncated": activity.comments_truncated,
            "reviewThreadsTruncated": activity.threads_truncated,
            "reviewThreads": activity
                .threads
                .iter()
                .map(|thread| json!({
                    "id": thread.id,
                    "path": thread.path,
                    "line": thread.line,
                    "side": thread.side,
                    "isResolved": thread.is_resolved,
                    "isOutdated": thread.is_outdated,
                    "comments": thread.comments.iter().map(cursor_activity_comment_value).collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>(),
            "commits": activity
                .commits
                .iter()
                .map(|commit| {
                    let mut value = json!({
                        "oid": commit.oid,
                        "messageHeadline": commit.message_headline,
                        "committedDate": commit.committed_date,
                    });
                    if let Some(additions) = commit.additions {
                        value["additions"] = json!(additions);
                    }
                    if let Some(deletions) = commit.deletions {
                        value["deletions"] = json!(deletions);
                    }
                    value
                })
                .collect::<Vec<_>>(),
        }));
    }
    require_github_identity(&resolved.identity)?;
    let cwd = std::path::Path::new(&resolved.project.path);
    let (author, comments, commits) =
        crate::forge::pr_activity(cwd, resolved.number)
            .await
            .map_err(|error| format!("{error:#}"))?;
    // Step 2 (upstream `listReviewThreadComments`): review threads and
    // requested reviewers from GraphQL. A failed thread read falls back
    // to empty threads reported truncated, exactly like upstream's
    // catch; the step-1 read above still anchors the response.
    let (threads, reviewers, threads_truncated) =
        match crate::forge::pr_review_threads(cwd, &resolved.repository, resolved.number).await
        {
            Ok((threads, reviewers, truncated)) => (threads, reviewers, truncated),
            Err(_) => (Vec::new(), Vec::new(), true),
        };
    let thread_comment_count: usize = threads.iter().map(|thread| thread.comments.len()).sum();
    let mut value = json!({
        "author": pr_summary_author_value(&author),
        "reviewers": reviewers
            .iter()
            .map(|reviewer| {
                let mut actor = json!({
                    "login": reviewer.login,
                    "name": reviewer.name,
                    "avatarUrl": reviewer.avatar_url,
                });
                if reviewer.is_bot {
                    actor["isBot"] = json!(true);
                }
                actor
            })
            .collect::<Vec<_>>(),
        "comments": comments
            .iter()
            .map(|comment| {
                json!({
                    "id": comment.id,
                    "kind": comment.kind,
                    "author": pr_summary_author_value(&comment.author),
                    "body": comment.body,
                    "createdAt": comment.created_at,
                    "url": comment.url,
                    "path": Value::Null,
                    "reviewState": comment.review_state,
                })
            })
            .collect::<Vec<_>>(),
        "commentCount": comments.len() + thread_comment_count,
        "commentsTruncated": threads_truncated,
        "reviewThreadsTruncated": threads_truncated,
        "reviewThreads": threads
            .iter()
            .map(|thread| {
                json!({
                    "id": thread.id,
                    "path": thread.path,
                    "line": thread.line,
                    "side": thread.side,
                    "isResolved": thread.is_resolved,
                    "isOutdated": thread.is_outdated,
                    "comments": thread
                        .comments
                        .iter()
                        .map(pr_thread_comment_value)
                        .collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>(),
        "commits": commits
            .iter()
            .map(|commit| {
                let mut value = json!({
                    "oid": commit.oid,
                    "messageHeadline": commit.message_headline,
                    "committedDate": commit.committed_date,
                });
                if !commit.authors.is_empty() {
                    value["authors"] = json!(commit
                        .authors
                        .iter()
                        .map(|author| pr_summary_author_value(&Some(author.clone())))
                        .collect::<Vec<_>>());
                }
                value
            })
            .collect::<Vec<_>>(),
    });
    Ok(value)
}

/// One review-thread comment as both `pullRequests.activity` threads and
/// `pullRequests.threadComments` carry it (upstream
/// `PullRequestThreadComment`).
fn pr_thread_comment_value(comment: &crate::forge::PrThreadComment) -> Value {
    let mut entry = json!({
        "id": comment.id,
        "author": pr_summary_author_value(&comment.author),
        "body": comment.body,
        "createdAt": comment.created_at,
        "url": comment.url,
        "reactions": comment.reactions,
    });
    if let Some(edited) = &comment.edited_at {
        entry["editedAt"] = json!(edited);
    }
    if let Some(review_url) = &comment.review_url {
        entry["reviewUrl"] = json!(review_url);
    }
    if let Some(can_edit) = comment.can_edit {
        entry["canEdit"] = json!(can_edit);
    }
    entry
}

async fn pull_requests_thread_comments(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind == "cursor-origin" {
        // Origin embeds a thread's comments in its activity read; there is
        // no separate per-thread page, so the thread's comments are whole.
        let thread_id = payload
            .get("threadId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "threadId required".to_string())?;
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        let activity = crate::cursor_origin::activity(
            std::path::Path::new(&resolved.project.path),
            &repo,
            resolved.number,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        let Some(thread) = activity.threads.iter().find(|thread| thread.id == thread_id) else {
            return Err("thread not found".to_string());
        };
        return Ok(json!({
            "comments": thread
                .comments
                .iter()
                .map(|comment| json!({
                    "id": comment.id,
                    "author": pr_summary_author_value(&comment.author),
                    "body": comment.body,
                    "createdAt": comment.created_at,
                    "url": comment.url,
                    "reactions": [],
                }))
                .collect::<Vec<_>>(),
            "nextCursor": Value::Null,
        }));
    }
    require_github_identity(&resolved.identity)?;
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?
        .to_string();
    let cursor = payload
        .get("cursor")
        .and_then(Value::as_str)
        .ok_or_else(|| "cursor required".to_string())?
        .to_string();
    let (comments, next_cursor, hidden) = crate::forge::pr_thread_comments(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &thread_id,
        &cursor,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    let mut value = json!({
        "comments": comments
            .iter()
            .map(pr_thread_comment_value)
            .collect::<Vec<_>>(),
        "nextCursor": next_cursor,
    });
    if hidden > 0 {
        value["hiddenCount"] = json!(hidden);
    }
    Ok(value)
}

async fn pull_requests_refresh_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let scoped = payload.get("scoped") == Some(&Value::Bool(true));
    let mut rx = app.pr_refresh.subscribe();
    if scoped {
        // Scoped subscribers replay the latest event on connect, like
        // upstream's subscribeRefreshEvents.
        let latest = {
            let state = app
                .pr_refresh_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.latest.clone()
        };
        if let Some(event) = latest {
            tx.send(chunk_frame(id, vec![event]))
                .await
                .map_err(|_| "connection closed".to_string())?;
        }
    }
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            received = rx.recv() => {
                match received {
                    Ok(event) => {
                        let value = if scoped {
                            event
                        } else {
                            event.get("revision").cloned().unwrap_or(json!(0))
                        };
                        tx.send(chunk_frame(id, vec![value]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Coalesce the gap into the latest revision,
                        // upstream-style.
                        let latest = {
                            let state = app.pr_refresh_state.lock().unwrap_or_else(|p| p.into_inner());
                            state.latest.clone()
                        };
                        if let Some(event) = latest {
                            let value = if scoped {
                                event
                            } else {
                                event.get("revision").cloned().unwrap_or(json!(0))
                            };
                            tx.send(chunk_frame(id, vec![value]))
                                .await
                                .map_err(|_| "connection closed".to_string())?;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
}

async fn pull_requests_linked_refresh_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let mut rx = app.pr_linked.subscribe();
    // Replay the current counter when it is already past zero, the way
    // upstream's SubscriptionRef stream emits its current value first —
    // a bump that lands before this task subscribes is not lost.
    let current = *rx.borrow();
    if current > 0 {
        tx.send(chunk_frame(id, vec![json!(current)]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            changed = rx.changed() => {
                match changed {
                    Ok(()) => {
                        let value = *rx.borrow();
                        if value > 0 {
                            tx.send(chunk_frame(id, vec![json!(value)]))
                                .await
                                .map_err(|_| "connection closed".to_string())?;
                        }
                    }
                    Err(_) => return Ok(()),
                }
            }
        }
    }
}

fn pr_comment_body(payload: &Value) -> Result<String, String> {
    let body = payload
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| "body required".to_string())?;
    if body.trim().is_empty() {
        return Err("body must not be empty".to_string());
    }
    if body.encode_utf16().count() > 65_536 {
        return Err("body exceeds 65536 characters".to_string());
    }
    Ok(body.to_string())
}

fn pr_required_id(payload: &Value, field: &str) -> Result<String, String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("{field} required"))
        .map(str::to_string)
}

async fn pull_requests_update_comment(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind == "cursor-origin" {
        let comment_id = pr_required_id(payload, "commentId")?;
        let body = pr_comment_body(payload)?;
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        crate::cursor_origin::update_comment(
            std::path::Path::new(&resolved.project.path),
            &repo,
            &comment_id,
            &body,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        emit_pr_refresh(
            app,
            Some(pr_refresh_scope(
                resolved.project.id,
                &resolved.identity.host,
                &resolved.repository,
                resolved.number,
            )),
            "mutation",
        );
        return Ok(Value::Null);
    }
    require_github_identity(&resolved.identity)?;
    let comment_id = pr_required_id(payload, "commentId")?;
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if kind != "issue-comment" && kind != "review-comment" {
        return Err("kind must be issue-comment or review-comment".to_string());
    }
    let body = pr_comment_body(payload)?;
    crate::forge::pr_update_comment(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &comment_id,
        &kind,
        &body,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

fn pr_review_position(value: &Value) -> Result<crate::forge::ReviewPosition, String> {
    let kind = value.get("kind").and_then(Value::as_str).unwrap_or_default().trim();
    let positive = |field: &str| -> Result<i64, String> {
        value
            .get(field)
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("position.{field} must be positive"))
    };
    match kind {
        "added" => Ok(crate::forge::ReviewPosition::Added { new_line: positive("newLine")? }),
        "deleted" => {
            Ok(crate::forge::ReviewPosition::Deleted { old_line: positive("oldLine")? })
        }
        "context" => {
            let side = value.get("side").and_then(Value::as_str).unwrap_or_default().trim();
            if side != "left" && side != "right" {
                return Err("position.side must be left or right".to_string());
            }
            Ok(crate::forge::ReviewPosition::Context {
                old_line: positive("oldLine")?,
                new_line: positive("newLine")?,
                left: side == "left",
            })
        }
        other => Err(format!("unsupported review position kind: {other}")),
    }
}

async fn pull_requests_submit_review(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let verdict = payload
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !matches!(verdict.as_str(), "comment" | "approve" | "request-changes") {
        return Err("verdict must be comment, approve, or request-changes".to_string());
    }
    let body = payload.get("body").and_then(Value::as_str).unwrap_or_default().to_string();
    if body.encode_utf16().count() > 65_536 {
        return Err("body exceeds 65536 characters".to_string());
    }
    let mut comments: Vec<crate::forge::ReviewCommentDraft> = Vec::new();
    if let Some(items) = payload.get("comments").and_then(Value::as_array) {
        for item in items {
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "comment path required".to_string())?
                .to_string();
            let item_body = item
                .get("body")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "comment body required".to_string())?
                .to_string();
            let position = item
                .get("position")
                .ok_or_else(|| "comment position required".to_string())?;
            let start_position = match item.get("startPosition") {
                None | Some(Value::Null) => None,
                Some(start) => Some(pr_review_position(start)?),
            };
            comments.push(crate::forge::ReviewCommentDraft {
                path,
                position: pr_review_position(position)?,
                start_position,
                body: item_body,
            });
        }
    }
    if verdict != "approve" && body.trim().is_empty() && comments.is_empty() {
        return Err("a non-approve review needs a body or inline comments".to_string());
    }
    let expected_head_sha = payload
        .get("expectedHeadSha")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    if resolved.identity.kind == "cursor-origin" {
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        let cwd = std::path::Path::new(&resolved.project.path);
        if let Some(expected) = &expected_head_sha {
            let current = crate::cursor_origin::summary(cwd, &repo, resolved.number)
                .await
                .map_err(|error| format!("{error:#}"))?
                .head_sha
                .unwrap_or_else(|| "unknown".to_string());
            if current != *expected {
                return Err(format!(
                    "The head is now {current}, not {expected}. Review the new commits first."
                ));
            }
        }
        crate::cursor_origin::submit_review(cwd, &repo, resolved.number, &verdict, &body, &comments)
            .await
            .map_err(|error| format!("{error:#}"))?;
        emit_pr_refresh(
            app,
            Some(pr_refresh_scope(
                resolved.project.id,
                &resolved.identity.host,
                &resolved.repository,
                resolved.number,
            )),
            "mutation",
        );
        return Ok(Value::Null);
    }
    require_github_identity(&resolved.identity)?;
    if let Some(expected) = &expected_head_sha {
        let summary = crate::forge::pr_summary(
            std::path::Path::new(&resolved.project.path),
            resolved.number,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        let current = summary.head_sha.as_deref().unwrap_or("unknown");
        if current != expected {
            return Err(format!(
                "The head is now {current}, not {expected}. Review the new commits first."
            ));
        }
    }
    crate::forge::pr_submit_review(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &verdict,
        &body,
        &comments,
        expected_head_sha.as_deref(),
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

async fn pull_requests_reply_to_thread(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let thread_id = pr_required_id(payload, "threadId")?;
    let body = pr_comment_body(payload)?;
    if resolved.identity.kind == "cursor-origin" {
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        crate::cursor_origin::reply_to_thread(
            std::path::Path::new(&resolved.project.path),
            &repo,
            resolved.number,
            &thread_id,
            &body,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        emit_pr_refresh(
            app,
            Some(pr_refresh_scope(
                resolved.project.id,
                &resolved.identity.host,
                &resolved.repository,
                resolved.number,
            )),
            "mutation",
        );
        return Ok(Value::Null);
    }
    require_github_identity(&resolved.identity)?;
    crate::forge::pr_reply_to_thread(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &thread_id,
        &body,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

async fn pull_requests_set_thread_resolution(
    app: &App,
    payload: &Value,
) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let thread_id = pr_required_id(payload, "threadId")?;
    let resolved_flag = payload
        .get("resolved")
        .and_then(Value::as_bool)
        .ok_or_else(|| "resolved required".to_string())?;
    if resolved.identity.kind == "cursor-origin" {
        let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
        crate::cursor_origin::set_thread_resolution(
            std::path::Path::new(&resolved.project.path),
            &repo,
            &thread_id,
            resolved_flag,
        )
        .await
        .map_err(|error| format!("{error:#}"))?;
        emit_pr_refresh(
            app,
            Some(pr_refresh_scope(
                resolved.project.id,
                &resolved.identity.host,
                &resolved.repository,
                resolved.number,
            )),
            "mutation",
        );
        return Ok(Value::Null);
    }
    require_github_identity(&resolved.identity)?;
    crate::forge::pr_set_thread_resolution(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        &thread_id,
        resolved_flag,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

async fn pull_requests_set_reaction(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    if resolved.identity.kind == "cursor-origin" {
        return Err("Reactions are not supported for Cursor Origin yet.".to_string());
    }
    require_github_identity(&resolved.identity)?;
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let reacted = payload
        .get("reacted")
        .and_then(Value::as_bool)
        .ok_or_else(|| "reacted required".to_string())?;
    let subject_id = payload
        .get("subjectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    crate::forge::pr_set_reaction(
        std::path::Path::new(&resolved.project.path),
        &resolved.repository,
        resolved.number,
        subject_id.as_deref(),
        &content,
        reacted,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

/// `pullRequests.runAction`: merge / ready / draft / close / reopen and
/// their provider kin, dispatched by the resolved forge kind. Providers
/// without an action read answer with their own refusal; kinds with no
/// action support at all are defects here.
async fn pull_requests_run_action(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "action required".to_string())?;
    if !matches!(
        action,
        "merge"
            | "ready"
            | "draft"
            | "close"
            | "reopen"
            | "delete-branch"
            | "update-branch"
            | "enable-auto-merge"
            | "disable-auto-merge"
            | "revert"
            | "approve-workflows"
    ) {
        return Err(format!("invalid pull request action: {action}"));
    }
    let merge_method = payload
        .get("mergeMethod")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let expected_head_sha = payload
        .get("expectedHeadSha")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let update_method = payload
        .get("updateMethod")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(method) = update_method
        && !matches!(method, "merge" | "rebase")
    {
        return Err(format!("invalid pull request update method: {method}"));
    }
    // Stack scope (`stackNumber` + `expectedStackHeads`), gated as upstream
    // `PullRequestService.runAction` gates it: GitHub stack actions and
    // stack auto-merge capabilities only, merge/update-branch (or the
    // auto-merge pair), expected heads pinned (except disabling), and
    // stack update-branch is always a rebase.
    let stack_number = payload
        .get("stackNumber")
        .and_then(Value::as_i64)
        .filter(|number| *number > 0);
    if payload.get("stackNumber").is_some() && stack_number.is_none() {
        return Err("invalid pull request stack number".to_string());
    }
    let expected_stack_heads: Vec<(i64, String)> = match payload.get("expectedStackHeads") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            let mut parsed = Vec::with_capacity(items.len());
            for item in items {
                let number = item.get("number").and_then(Value::as_i64).filter(|n| *n > 0);
                let head_sha = item
                    .get("headSha")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty());
                match (number, head_sha) {
                    (Some(number), Some(head_sha)) => {
                        parsed.push((number, head_sha.to_string()));
                    }
                    _ => return Err("invalid expected stack heads".to_string()),
                }
            }
            parsed
        }
        Some(_) => return Err("invalid expected stack heads".to_string()),
    };
    if stack_number.is_some() {
        let stack_auto_merge = matches!(action, "enable-auto-merge" | "disable-auto-merge");
        if resolved.identity.kind != "github"
            || !(matches!(action, "merge" | "update-branch") || stack_auto_merge)
            || (expected_stack_heads.is_empty() && action != "disable-auto-merge")
            || (action == "update-branch" && update_method != Some("rebase"))
        {
            return Err(
                "This stack action is not supported or has no expected head revision."
                    .to_string(),
            );
        }
    }
    let cwd = std::path::Path::new(&resolved.project.path);
    match resolved.identity.kind.as_str() {
        "cursor-origin" => {
            let repo = cursor_origin_repo(&resolved.identity, &resolved.repository);
            crate::cursor_origin::run_action(cwd, &repo, resolved.number, action, merge_method)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        crate::tanstack_source::KIND => {
            Box::pin(crate::tanstack_source::run_action(
                &resolved.repository,
                resolved.number,
                action,
                payload,
            ))
            .await
            .map_err(|error| format!("{error:#}"))?;
        }
        "github" => {
            let options = crate::forge::PrRunActionOptions {
                merge_method: merge_method.map(str::to_string),
                expected_head_sha: expected_head_sha.map(str::to_string),
                stack_number,
                expected_stack_heads: expected_stack_heads.clone(),
                update_method: update_method.map(str::to_string),
                host: Some(resolved.identity.host.clone()),
            };
            crate::forge::pr_run_action(cwd, &resolved.repository, resolved.number, action, &options)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "gitlab" | "forgejo" => {
            let Some(repo) = crate::extra_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no GitLab/Forgejo repository detected".to_string());
            };
            // Draft toggles, branch deletion and the expected-head
            // guard need the current detail row.
            let (current_title, head_branch, head_sha) = if repo.kind
                == crate::extra_forges::ForgeKind::Gitlab
            {
                let detail = crate::extra_forges::mr_detail(&repo, resolved.number)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                (
                    Some(detail.review.title.clone()),
                    detail.review.head_ref_name.clone(),
                    detail.head_sha.clone(),
                )
            } else {
                let detail = crate::extra_forges::forgejo_detail(&repo, resolved.number)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
                (
                    Some(detail.review.title.clone()),
                    detail.review.head_ref_name.clone(),
                    detail.head_sha.clone(),
                )
            };
            if let (Some(expected), Some(actual)) = (expected_head_sha, head_sha.as_deref())
                && expected != actual
            {
                return Err(format!(
                    "head commit has changed (expected {expected}, got {actual})"
                ));
            }
            crate::extra_forges::run_action(
                &repo,
                resolved.number,
                action,
                merge_method,
                update_method,
                expected_head_sha,
                current_title.as_deref(),
                head_branch.as_deref(),
            )
            .await
            .map_err(|error| format!("{error:#}"))?;
        }
        "bitbucket" | "azure-devops" => {
            let Some(repo) = crate::more_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no Bitbucket/Azure repository detected".to_string());
            };
            if let Some(expected) = expected_head_sha {
                let actual = if repo.kind == crate::more_forges::ForgeKind::BitbucketCloud {
                    crate::more_forges::bitbucket_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?
                        .head_sha
                } else {
                    crate::more_forges::azure_detail(&repo, resolved.number)
                        .await
                        .map_err(|error| format!("{error:#}"))?
                        .head_sha
                };
                if let Some(actual) = actual.as_deref() {
                    if expected != actual {
                        return Err(format!(
                            "head commit has changed (expected {expected}, got {actual})"
                        ));
                    }
                }
            }
            crate::more_forges::run_action(&repo, resolved.number, action, merge_method)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        other => {
            return Err(format!("unsupported provider for this action: {other}"));
        }
    }
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "mutation",
    );
    if payload.get("replyWithSummary") == Some(&Value::Bool(true)) {
        let summary = pull_requests_summary(app, payload).await?;
        return Ok(summary);
    }
    Ok(Value::Null)
}

fn pr_guide_key(identity: &ForgeIdentity, repository: &str, number: i64) -> String {
    format!("{}|{}|{}", identity.host, repository, number)
}

async fn pr_guide_stored(app: &App, resolved: &ResolvedRef) -> Result<Value, String> {
    match app
        .store
        .review_guide(&resolved.identity.host, &resolved.repository, resolved.number)
        .map_err(|error| error.to_string())?
    {
        Some((_head_sha, guide_json)) => serde_json::from_str(&guide_json)
            .map_err(|error| format!("stored review guide is unreadable: {error}")),
        None => Ok(Value::Null),
    }
}

async fn pr_current_head_sha(resolved: &ResolvedRef) -> Result<Option<String>, String> {
    if resolved.identity.kind != "github" {
        return Ok(None);
    }
    let summary = crate::forge::pr_summary(
        std::path::Path::new(&resolved.project.path),
        resolved.number,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(summary.head_sha)
}

fn pr_guide_run(app: &App, key: &str) -> Option<Value> {
    let runs = app.guide_runs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    runs.get(key).cloned()
}

fn pr_guide_result(guide: Value, run: Option<Value>, current_head_sha: Option<String>) -> Value {
    json!({
        "guide": guide,
        "run": run,
        "currentHeadSha": current_head_sha,
    })
}

async fn pull_requests_review_guide(app: &App, payload: &Value) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    let guide = pr_guide_stored(app, &resolved).await?;
    let current = pr_current_head_sha(&resolved).await?;
    let key = pr_guide_key(&resolved.identity, &resolved.repository, resolved.number);
    Ok(pr_guide_result(guide, pr_guide_run(app, &key), current))
}

async fn pull_requests_generate_review_guide(
    app: &App,
    payload: &Value,
) -> Result<Value, String> {
    let resolved = resolve_ref(app, payload).await?;
    require_github_identity(&resolved.identity)?;
    let settings = merged_server_settings(app)?;
    if settings.get("reviewGuidesEnabled") != Some(&Value::Bool(true)) {
        return Err(
            "Review guides are off. Turn them on in Settings → Source control & issues."
                .to_string(),
        );
    }
    let guide = pr_guide_stored(app, &resolved).await?;
    let current = pr_current_head_sha(&resolved).await?;
    let Some(head_sha) = current.clone().filter(|text| !text.trim().is_empty()) else {
        return Err("This pull request has no head commit to guide a review of.".to_string());
    };
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            resolved.project.id,
            &resolved.identity.host,
            &resolved.repository,
            resolved.number,
        )),
        "invalidate",
    );
    let key = pr_guide_key(&resolved.identity, &resolved.repository, resolved.number);
    let started_at = iso_utc(now_millis() / 1000);
    let running = json!({
        "_tag": "Running",
        "headSha": head_sha,
        "startedAt": started_at,
    });
    {
        let mut runs = app.guide_runs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.insert(key.clone(), running.clone());
    }
    // Stage A: no text-generation backend exists on this server yet, so
    // the claimed run finishes as a Failed run with an honest detail
    // instead of a fabricated guide. Upstream shapes this the same way
    // for generation failures.
    let runs = app.guide_runs.clone();
    let failed_key = key.clone();
    let failed_head = head_sha.clone();
    tokio::spawn(async move {
        let failed = json!({
            "_tag": "Failed",
            "headSha": failed_head,
            "failedAt": iso_utc(now_millis() / 1000),
            "detail": "Review guide generation is not available on this server.",
        });
        let mut runs = runs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.insert(failed_key, failed);
    });
    Ok(pr_guide_result(guide, Some(running), current))
}

pub(crate) async fn pull_requests_list_stats(app: &App, payload: &Value) -> Result<Value, String> {
    let refs = payload
        .get("refs")
        .and_then(Value::as_array)
        .ok_or_else(|| "refs required".to_string())?;
    // Upstream `PullRequestListStatsInput` caps refs at 500.
    if refs.len() > 500 {
        return Err("refs exceeds the 500-ref limit".to_string());
    }
    if refs.is_empty() {
        return Ok(json!({ "stats": [] }));
    }
    // Resolve refs per project first, upstream-style: refs whose project
    // is unknown/unsupported, whose repository or host does not match the
    // project, or whose number is not positive are skipped silently, and
    // identical refs collapse to one read. Each remaining project still
    // gets its own row when several projects track the same pull request.
    let mut identities: std::collections::HashMap<
        i64,
        Option<(crate::store::Project, ForgeIdentity)>,
    > = std::collections::HashMap::new();
    let mut wanted: Vec<(crate::store::Project, ForgeIdentity, String, i64)> = Vec::new();
    let mut seen: std::collections::HashSet<(i64, String, String, i64)> =
        std::collections::HashSet::new();
    for reference in refs {
        let Some(project_id) = parse_id(reference.get("projectId")) else {
            continue;
        };
        let Some(repository) = reference
            .get("repository")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
        else {
            continue;
        };
        let Some(number) = reference.get("number").and_then(Value::as_i64) else {
            continue;
        };
        if number <= 0 {
            continue;
        }
        let host = reference
            .get("host")
            .and_then(Value::as_str)
            .map(|text| text.trim().to_ascii_lowercase())
            .filter(|text| !text.is_empty());
        let resolved = match identities.get(&project_id) {
            Some(resolved) => resolved.clone(),
            None => {
                let resolved = match app.store.project(project_id) {
                    Ok(Some(project)) => {
                        let cwd = std::path::Path::new(&project.path);
                        match forge_identity(cwd).await {
                            Ok(identity) => Some((project, identity)),
                            Err(_) => None,
                        }
                    }
                    _ => None,
                };
                identities.insert(project_id, resolved.clone());
                resolved
            }
        };
        let Some((project, identity)) = resolved else {
            continue;
        };
        // Only drivers with a stats read report counts (GitHub via
        // `gh pr view`, Cursor Origin via its detail read, GitLab via
        // MR `diff_stats`, Forgejo via the PR row's own counts); other
        // forges' refs are skipped, upstream-style.
        if identity.kind != "github"
            && identity.kind != "cursor-origin"
            && identity.kind != "gitlab"
            && identity.kind != "forgejo"
            && identity.kind != "bitbucket"
        {
            continue;
        }
        if !identity.repository.is_empty() && !identity.repository.eq_ignore_ascii_case(repository)
        {
            continue;
        }
        if let Some(host) = &host
            && !identity.host.is_empty()
            && !identity.host.eq_ignore_ascii_case(host)
        {
            continue;
        }
        let output_repository = if identity.repository.is_empty() {
            repository.to_string()
        } else {
            identity.repository.clone()
        };
        let key = (
            project.id,
            identity.host.to_ascii_lowercase(),
            output_repository.to_ascii_lowercase(),
            number,
        );
        if !seen.insert(key) {
            continue;
        }
        wanted.push((project, identity, output_repository, number));
    }
    // One read-only `gh pr view` per wanted ref (upstream batches these
    // into aliased GraphQL requests; `gh` has no batch form). A failed
    // read drops only its own row, matching upstream's per-ref handling.
    let mut stats: Vec<Value> = Vec::new();
    for (project, identity, repository, number) in wanted {
        let cwd = std::path::Path::new(&project.path);
        let counts = if identity.kind == "cursor-origin" {
            let repo = cursor_origin_repo(&identity, &repository);
            match crate::cursor_origin::summary(cwd, &repo, number).await {
                Ok(summary) => (summary.additions, summary.deletions),
                Err(_) => continue,
            }
        } else if identity.kind == "gitlab" {
            let Some(repo) = crate::extra_forges::detect(cwd).await.ok().flatten() else {
                continue;
            };
            match crate::extra_forges::mr_detail(&repo, number).await {
                Ok(detail) => (detail.additions, detail.deletions),
                Err(_) => continue,
            }
        } else if identity.kind == "forgejo" {
            let Some(repo) = crate::extra_forges::detect(cwd).await.ok().flatten() else {
                continue;
            };
            match crate::extra_forges::forgejo_detail(&repo, number).await {
                Ok(detail) => (detail.additions, detail.deletions),
                Err(_) => continue,
            }
        } else if identity.kind == "bitbucket" {
            let Some(repo) = crate::more_forges::detect(cwd).await.ok().flatten() else {
                continue;
            };
            match crate::more_forges::bitbucket_detail(&repo, number).await {
                Ok(detail) => (detail.additions, detail.deletions),
                Err(_) => continue,
            }
        } else {
            let Ok(counts) = crate::forge::pr_stats(cwd, number).await else {
                continue;
            };
            (counts.additions, counts.deletions)
        };
        stats.push(json!({
            "projectId": project.id.to_string(),
            "host": identity.host,
            "repository": repository,
            "number": number,
            "additions": counts.0.max(0),
            "deletions": counts.1.max(0),
        }));
    }
    Ok(json!({ "stats": stats }))
}

fn database_storage_value(app: &App) -> Result<Value, String> {
    let (bytes, reclaimable, incremental) = app
        .store
        .database_storage()
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "databaseBytes": bytes,
        "reclaimableBytes": reclaimable,
        "incrementalVacuumEnabled": incremental,
        "compactCommand": "workbench doctor",
        "canReclaim": true,
    }))
}

fn reclaim_database_space(app: &App) -> Result<Value, String> {
    app.store
        .reclaim_database_space()
        .map_err(|error| error.to_string())?;
    Ok(Value::Null)
}

fn dir_size_capped(root: &std::path::Path, budget: &mut usize) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(mut read) = std::fs::read_dir(&dir) else {
            continue;
        };
        while let Some(Ok(entry)) = read.next() {
            if *budget == 0 {
                return total;
            }
            *budget -= 1;
            let path = entry.path();
            match std::fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => stack.push(path),
                Ok(meta) => total += meta.len(),
                Err(_) => {}
            }
        }
    }
    total
}

pub(crate) fn stored_cleanup_report(app: &App) -> Option<Value> {
    stored_server_settings(app)
        .ok()?
        .get("__storage_cleanup_report")
        .cloned()
}

fn persist_cleanup_report(app: &App, report: &Value) -> Result<(), String> {
    let mut stored = stored_server_settings(app)?;
    stored.insert("__storage_cleanup_report".to_string(), report.clone());
    save_server_settings(app, &mut stored)
}

pub(crate) async fn run_storage_cleanup(app: &App) -> Result<Value, String> {
    let started_at = now_iso();
    let settings = merged_server_settings(app)?;
    let cleanup = settings.get("storageCleanup").cloned().unwrap_or(json!({}));
    let after_days = cleanup
        .get("worktreeAfterDays")
        .and_then(Value::as_i64)
        .filter(|days| *days > 0);
    let keep_when = cleanup
        .get("worktreeKeepWhen")
        .and_then(Value::as_str)
        .unwrap_or("uncommitted-changes")
        .to_string();
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let mut entries: Vec<Value> = Vec::new();
    let (mut removed, mut kept, mut failed) = (0u64, 0u64, 0u64);
    let mut bytes_freed = 0u64;
    let root = app.worktrees.clone();
    if root.exists() {
        let mut budget = 5000usize;
        for project_entry in std::fs::read_dir(&root).map_err(|e| e.to_string())?.flatten() {
            let project_dir = project_entry.path();
            if !project_dir.is_dir() {
                continue;
            }
            for wt_entry in std::fs::read_dir(&project_dir).map_err(|e| e.to_string())?.flatten() {
                let path = wt_entry.path();
                if !path.is_dir() {
                    continue;
                }
                let path_str = path.to_string_lossy().into_owned();
                let bytes = dir_size_capped(&path, &mut budget);
                let modified = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(now_secs, |d| d.as_secs() as i64);
                let age_days = (now_secs - modified).max(0) / 86_400;
                let (outcome, reason): (&str, String) = match after_days {
                    None => ("kept", "retention not configured".to_string()),
                    Some(days) if age_days < days => {
                        ("kept", "within retention window".to_string())
                    }
                    Some(_) => {
                        let dirty = crate::workspace::status_detail(&path)
                            .await
                            .map(|detail| detail.is_repo && !detail.files.is_empty())
                            .unwrap_or(false);
                        if dirty {
                            let reason = match keep_when.as_str() {
                                "any-local-files" => {
                                    "has local files (any-local-files retention)".to_string()
                                }
                                "tracked-changes" => {
                                    "has tracked changes (tracked-changes retention)".to_string()
                                }
                                _ => "has uncommitted changes".to_string(),
                            };
                            ("kept", reason)
                        } else {
                            match tokio::fs::remove_dir_all(&path).await {
                                Ok(()) => ("removed", "past retention and clean".to_string()),
                                Err(error) => ("failed", format!("removal failed: {error}")),
                            }
                        }
                    }
                };
                match outcome {
                    "removed" => {
                        removed += 1;
                        bytes_freed += bytes;
                    }
                    "failed" => failed += 1,
                    _ => kept += 1,
                }
                entries.push(json!({
                    "kind": "worktree",
                    "outcome": outcome,
                    "reason": reason,
                    "path": path_str,
                    "projectPath": null,
                    "threadId": null,
                    "threadTitle": null,
                    "bytes": bytes,
                    "files": null,
                }));
            }
        }
    }
    let report = json!({
        "trigger": "manual",
        "startedAt": started_at,
        "finishedAt": now_iso(),
        "entries": entries,
        "counts": { "removed": removed, "kept": kept, "failed": failed },
        "omittedCount": 0,
        "bytesFreed": bytes_freed,
    });
    persist_cleanup_report(app, &report)?;
    let _ = app.updates.send(0);
    Ok(report)
}

async fn database_storage_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    tx.send(chunk_frame(id, vec![database_storage_value(app)?]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
            _ = tick.tick() => {}
        }
        tx.send(chunk_frame(id, vec![database_storage_value(app)?]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
}

async fn storage_cleanup_report_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    // Null until the first manual/automatic cleanup; after that the last
    // persisted report, and every later run pushes its replacement.
    let mut last = stored_cleanup_report(app);
    tx.send(chunk_frame(
        id,
        vec![last.clone().unwrap_or(Value::Null)],
    ))
    .await
    .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
        let current = stored_cleanup_report(app);
        if current != last {
            last = current.clone();
            tx.send(chunk_frame(id, vec![current.unwrap_or(Value::Null)]))
                .await
                .map_err(|_| "connection closed".to_string())?;
        }
    }
}

async fn server_lifecycle_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string());
    let welcome = json!({
        "version": 1,
        "sequence": 0,
        "type": "welcome",
        "payload": {
            "environment": crate::auth::environment_descriptor_value(&app.store),
            "cwd": cwd,
            "projectName": "Workbench",
            "bootstrapStatus": "complete",
        },
    });
    let ready = json!({
        "version": 1,
        "sequence": 1,
        "type": "ready",
        "payload": {
            "at": now_iso(),
            "environment": crate::auth::environment_descriptor_value(&app.store),
        },
    });
    tx.send(chunk_frame(id, vec![welcome, ready]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
}

async fn threads_move_workspace(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let thread = app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    if thread.status == "running" {
        return Err("Wait for the run to finish before moving the workspace".to_string());
    }
    let target = payload.get("target").cloned().unwrap_or(Value::Null);
    let target_type = target.get("type").and_then(Value::as_str).unwrap_or("");
    let (project_id, cwd): (Option<i64>, String) = match target_type {
        "project" => {
            let project_id = parse_id(target.get("projectId"))
                .ok_or_else(|| "projectId required".to_string())?;
            let project = app
                .store
                .project(project_id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Project not found".to_string())?;
            (Some(project_id), project.path.clone())
        }
        "scratch" => {
            let created = projects_ensure_scratch(app).await?;
            let project_id = parse_id(created.get("projectId"))
                .ok_or_else(|| "scratch project missing".to_string())?;
            let project = app
                .store
                .project(project_id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Project not found".to_string())?;
            (Some(project_id), project.path.clone())
        }
        "directory" => {
            let path = payload_str(&target, "path")?.to_string();
            let canonical = tokio::fs::canonicalize(&path)
                .await
                .map_err(|error| error.to_string())?;
            if !canonical.is_dir() {
                return Err("target path must be a directory".to_string());
            }
            (None, canonical.to_string_lossy().into_owned())
        }
        "project-directory" => {
            let path = payload_str(&target, "path")?.to_string();
            let canonical = tokio::fs::canonicalize(&path)
                .await
                .map_err(|error| error.to_string())?;
            if !canonical.is_dir() {
                return Err("target path must be a directory".to_string());
            }
            let canonical_str = canonical.to_string_lossy().into_owned();
            let projects = app
                .store
                .projects()
                .map_err(|error| error.to_string())?;
            let owner = projects
                .iter()
                .filter(|p| canonical_str.starts_with(&p.path))
                .max_by_key(|p| p.path.len())
                .ok_or_else(|| "path is not inside any project".to_string())?;
            (Some(owner.id), canonical_str)
        }
        other => return Err(format!("unsupported workspace target: {other}")),
    };
    if !app
        .store
        .update_thread_workspace(thread_id, project_id, &cwd)
        .map_err(|error| error.to_string())?
    {
        return Err("Thread not found".to_string());
    }
    let _ = app.updates.send(thread_id);
    let final_project = project_id.unwrap_or(thread.project_id);
    Ok(json!({
        "projectId": final_project.to_string(),
        "cwd": cwd,
    }))
}

async fn prepare_pull_request_thread(app: &App, payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let reference = payload_str(payload, "reference")?.to_string();
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("local");
    let root = std::path::Path::new(&cwd);
    let list = list_forge_prs(root).await?;
    let number_hint: Option<i64> = if list.kind == "cursor-origin" {
        let (repository, number) = crate::cursor_origin::pull_reference(&reference);
        if repository.as_deref().is_some_and(|repository| !repository.eq_ignore_ascii_case(&list.repository)) {
            return Err("Pull request belongs to a different Cursor Origin repository".to_string());
        }
        number
    } else {
        reference.trim_start_matches('#').parse().ok()
    };
    let pr = list
        .prs
        .iter()
        .find(|pr| Some(pr.number) == number_hint || pr.head_ref_name.as_deref() == Some(reference.as_str()))
        .ok_or_else(|| "Pull request not found".to_string())?;
    let branch = pr
        .head_ref_name
        .clone()
        .ok_or_else(|| "pull request has no head branch".to_string())?;
    let (worktree_path, on_head): (Value, bool) = match mode {
        "local" => {
            if list.kind == "cursor-origin" {
                let repo = cursor_origin_repo_from_list(&list);
                crate::cursor_origin::checkout(root, &repo, &pr.number.to_string(), false, None)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
            } else {
                crate::workspace::switch_ref(root, &branch)
                    .await
                    .map_err(|error| format!("{error:#}"))?;
            }
            (Value::Null, true)
        }
        "worktree" => {
            let destination = app
                .worktrees
                .join(crate::server::random_hex::<16>().map_err(|e| e.to_string())?);
            tokio::fs::create_dir_all(app.worktrees.clone())
                .await
                .map_err(|error| error.to_string())?;
            crate::workspace::worktree(root, &destination, &branch, None)
                .await
                .map_err(|error| format!("{error:#}"))?;
            (json!(destination.to_string_lossy()), true)
        }
        other => return Err(format!("unsupported mode: {other}")),
    };
    Ok(json!({
        "pullRequest": {
            "number": pr.number,
            "title": pr.title,
            "url": pr.url,
            "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
            "headBranch": branch.clone(),
            "state": pr_state(&pr.state),
        },
        "branch": branch,
        "worktreePath": worktree_path,
        "isOnPullRequestHead": on_head,
    }))
}

const TRACE_MAX_BYTES: u64 = 10 * 1024 * 1024;
const TRACE_MAX_FILES: usize = 10;
const TRACE_SLOW_THRESHOLD_MS: f64 = 1000.0;

fn trace_unix_nano() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

pub(crate) fn trace_file_path(app: &App) -> std::path::PathBuf {
    data_base(app).join("logs/server.trace.ndjson")
}

/// Rotated paths oldest-first: `<path>.<maxFiles>` … `<path>.1`, `<path>`
/// (upstream `toRotatedTracePaths`).
fn trace_rotated_paths(main: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut paths: Vec<std::path::PathBuf> = (1..=TRACE_MAX_FILES)
        .rev()
        .map(|i| {
            let mut text = main.to_string_lossy().into_owned();
            text.push_str(&format!(".{i}"));
            std::path::PathBuf::from(text)
        })
        .collect();
    paths.push(main.to_path_buf());
    paths
}

enum TraceOutcome {
    Success,
    Failure(String),
    Interrupted,
}

/// Append one NDJSON span record for a completed RPC (unary success /
/// failure, or a stream closing), rotating at 10 MiB like upstream's
/// file tracer. Best-effort: tracing never breaks request handling.
fn emit_trace_span(
    app: &App,
    name: &str,
    start_ns: u128,
    duration_ms: f64,
    outcome: TraceOutcome,
) {
    let end_ns = start_ns.saturating_add((duration_ms * 1_000_000.0) as u128);
    let trace_id = crate::server::random_hex::<16>().unwrap_or_default();
    let span_id = crate::server::random_hex::<8>().unwrap_or_default();
    let (exit, status, interrupted) = match &outcome {
        TraceOutcome::Success => (
            json!({ "_tag": "Success" }),
            json!({ "code": "0" }),
            false,
        ),
        TraceOutcome::Failure(cause) => (
            json!({ "_tag": "Failure", "cause": cause }),
            json!({ "code": "2", "message": cause }),
            false,
        ),
        TraceOutcome::Interrupted => (
            json!({ "_tag": "Interrupted" }),
            json!({ "code": "1", "message": "Interrupted" }),
            true,
        ),
    };
    let mut attributes = json!({ "rpc.method": name });
    if interrupted {
        attributes["effect.fiber.interrupted"] = json!(true);
    }
    let record = json!({
        "name": name,
        "traceId": trace_id,
        "spanId": span_id,
        "startTimeUnixNano": start_ns.to_string(),
        "endTimeUnixNano": end_ns.to_string(),
        "durationMs": duration_ms,
        "exit": exit,
        "status": status,
        "attributes": attributes,
        "events": [],
    });
    let path = trace_file_path(app);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(&path)
        && meta.len() >= TRACE_MAX_BYTES
    {
        for i in (1..=TRACE_MAX_FILES).rev() {
            let from = std::path::PathBuf::from(format!("{}.{}", path.display(), i));
            if from.exists() {
                let to = std::path::PathBuf::from(format!("{}.{}", path.display(), i + 1));
                let _ = std::fs::rename(&from, &to);
            }
        }
        let first_backup = std::path::PathBuf::from(format!("{}.1", path.display()));
        let _ = std::fs::rename(&path, &first_backup);
    }
    use std::io::Write as _;
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{record}");
    }
}

#[derive(Clone)]
struct SpanOccurrence {
    name: String,
    duration_ms: f64,
    ended_ms: i64,
    trace_id: String,
    span_id: String,
}

#[derive(Clone)]
struct RecentFailure {
    occurrence: SpanOccurrence,
    cause: String,
}

#[derive(Clone)]
struct LogEvent {
    span_name: String,
    level: String,
    message: String,
    seen_ms: i64,
    trace_id: String,
    span_id: String,
}

fn insert_bounded<T>(items: &mut Vec<T>, item: T, limit: usize, order: impl Fn(&T, &T) -> std::cmp::Ordering) {
    use std::cmp::Ordering;
    if items.len() >= limit
        && let Some(last) = items.last()
        && order(&item, last) != Ordering::Less
    {
        return;
    }
    items.push(item);
    items.sort_by(order);
    items.truncate(limit);
}

fn nano_to_ms(value: Option<&str>) -> Option<i64> {
    let text = value?.trim();
    if text.is_empty() {
        return None;
    }
    text.parse::<u128>().ok().map(|n| (n / 1_000_000) as i64)
}

fn json_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Port of upstream `makeTraceDiagnosticsAggregator` + rotated-file read
/// (`TraceDiagnostics.ts`): counts, top-10 by count, slowest-10 (closed
/// subscriptions excluded), common/recent failures, warning/error logs.
pub(crate) fn trace_diagnostics_value(app: &App) -> Value {
    let main = trace_file_path(app);
    let paths = trace_rotated_paths(&main);
    let scanned: Vec<String> = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
    let read_at = now_iso();

    let mut parse_error_count = 0usize;
    let mut record_count = 0usize;
    let mut failure_count = 0usize;
    let mut interruption_count = 0usize;
    let mut slow_span_count = 0usize;
    let mut first_span_ms: Option<i64> = None;
    let mut last_span_ms: Option<i64> = None;
    let mut spans_by_name: std::collections::HashMap<String, (usize, usize, f64, f64)> =
        Default::default();
    let mut failures_by_key: std::collections::HashMap<
        String,
        (String, String, usize, i64, String, String),
    > = Default::default();
    let mut latest_failures: Vec<RecentFailure> = Vec::new();
    let mut slowest: Vec<SpanOccurrence> = Vec::new();
    let mut latest_logs: Vec<LogEvent> = Vec::new();
    let mut log_level_counts: std::collections::BTreeMap<String, usize> = Default::default();

    let mut found_file = false;
    let mut read_failure: Option<String> = None;
    for path in &paths {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => {
                found_file = true;
                bytes
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                if read_failure.is_none() {
                    read_failure = Some(format!(
                        "Failed to read local trace file '{}': {error}",
                        path.display()
                    ));
                }
                continue;
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                parse_error_count += 1;
                continue;
            };
            if !parsed.is_object() {
                parse_error_count += 1;
                continue;
            }
            let name = json_text(parsed.get("name"));
            let trace_id = json_text(parsed.get("traceId"));
            let span_id = json_text(parsed.get("spanId"));
            let duration_ms = parsed.get("durationMs").and_then(Value::as_f64).filter(|n| n.is_finite());
            let ended_ms = nano_to_ms(parsed.get("endTimeUnixNano").and_then(Value::as_str));
            let started_ms = nano_to_ms(parsed.get("startTimeUnixNano").and_then(Value::as_str));
            let (Some(name), Some(trace_id), Some(span_id), Some(duration_ms), Some(ended_ms)) =
                (name, trace_id, span_id, duration_ms, ended_ms)
            else {
                parse_error_count += 1;
                continue;
            };
            record_count += 1;
            if let Some(started) = started_ms {
                first_span_ms = Some(first_span_ms.map_or(started, |f: i64| f.min(started)));
            }
            last_span_ms = Some(last_span_ms.map_or(ended_ms, |l: i64| l.max(ended_ms)));
            let exit = parsed.get("exit");
            let exit_tag = exit
                .and_then(|e| e.get("_tag"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let status = parsed.get("status").cloned().unwrap_or(Value::Null);
            let attributes = parsed.get("attributes").cloned().unwrap_or(Value::Null);
            let status_code = status.get("code").and_then(Value::as_str).unwrap_or_default();
            let is_failure = exit_tag == "Failure" || status_code == "2";
            let is_interrupted = exit_tag == "Interrupted"
                || attributes.get("effect.fiber.interrupted") == Some(&Value::Bool(true))
                || (status_code == "1"
                    && status.get("message").and_then(Value::as_str) == Some("Interrupted"));
            if is_failure {
                failure_count += 1;
            }
            if is_interrupted {
                interruption_count += 1;
            }
            let entry = spans_by_name.entry(name.clone()).or_default();
            entry.0 += 1;
            entry.2 += duration_ms;
            entry.3 = entry.3.max(duration_ms);
            if is_failure {
                entry.1 += 1;
            }
            let occurrence = SpanOccurrence {
                name: name.clone(),
                duration_ms,
                ended_ms,
                trace_id: trace_id.clone(),
                span_id: span_id.clone(),
            };
            let rpc_method = attributes
                .get("rpc.method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_closed_subscription =
                is_interrupted && STREAM_METHODS.contains(&rpc_method);
            if !is_closed_subscription {
                if duration_ms >= TRACE_SLOW_THRESHOLD_MS {
                    slow_span_count += 1;
                }
                insert_bounded(&mut slowest, occurrence.clone(), 10, |a, b| {
                    b.duration_ms.partial_cmp(&a.duration_ms).unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            if is_failure {
                let cause = if exit_tag == "Failure" {
                    exit
                        .and_then(|e| e.get("cause"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Failure")
                        .to_string()
                } else {
                    status
                        .get("message")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Failure")
                        .to_string()
                };
                insert_bounded(&mut latest_failures, RecentFailure { occurrence: occurrence.clone(), cause: cause.clone() }, 20, |a, b| {
                    b.occurrence.ended_ms.cmp(&a.occurrence.ended_ms)
                });
                let key = format!("{name}\0{cause}");
                let existing = failures_by_key.get(&key);
                let is_latest = existing.is_none_or(|e| ended_ms > e.3);
                let next = match existing {
                    Some(e) => (
                        name.clone(),
                        cause.clone(),
                        e.2 + 1,
                        if is_latest { ended_ms } else { e.3 },
                        if is_latest { trace_id.clone() } else { e.4.clone() },
                        if is_latest { span_id.clone() } else { e.5.clone() },
                    ),
                    None => (name.clone(), cause.clone(), 1, ended_ms, trace_id.clone(), span_id.clone()),
                };
                failures_by_key.insert(key, next);
            }
            if let Some(events) = parsed.get("events").and_then(Value::as_array) {
                for event in events {
                    let Some(level) = event
                        .get("attributes")
                        .and_then(|a| a.get("effect.logLevel"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    *log_level_counts.entry(level.to_string()).or_default() += 1;
                    let normalized = level.to_ascii_lowercase();
                    if !matches!(normalized.as_str(), "warning" | "warn" | "error" | "fatal") {
                        continue;
                    }
                    let seen_ms = nano_to_ms(event.get("timeUnixNano").and_then(Value::as_str))
                        .unwrap_or(ended_ms);
                    let message = event
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Log event")
                        .to_string();
                    insert_bounded(&mut latest_logs, LogEvent {
                        span_name: name.clone(),
                        level: level.to_string(),
                        message,
                        seen_ms,
                        trace_id: trace_id.clone(),
                        span_id: span_id.clone(),
                    }, 20, |a, b| b.seen_ms.cmp(&a.seen_ms));
                }
            }
        }
    }

    let trace_file_path = main.to_string_lossy().into_owned();
    if !found_file {
        let (kind, message) = match &read_failure {
            Some(message) => ("trace-file-read-failed", message.clone()),
            None => ("trace-file-not-found", "No local trace files were found.".to_string()),
        };
        return json!({
            "traceFilePath": trace_file_path,
            "scannedFilePaths": scanned,
            "readAt": read_at,
            "recordCount": 0,
            "parseErrorCount": 0,
            "firstSpanAt": Value::Null,
            "lastSpanAt": Value::Null,
            "failureCount": 0,
            "interruptionCount": 0,
            "slowSpanThresholdMs": TRACE_SLOW_THRESHOLD_MS as i64,
            "slowSpanCount": 0,
            "logLevelCounts": {},
            "topSpansByCount": [],
            "slowestSpans": [],
            "commonFailures": [],
            "latestFailures": [],
            "latestWarningAndErrorLogs": [],
            "partialFailure": Value::Null,
            "error": { "kind": kind, "message": message },
        });
    }

    let mut top: Vec<Value> = spans_by_name
        .into_iter()
        .map(|(name, (count, failures, total, max))| {
            json!({
                "name": name,
                "count": count,
                "failureCount": failures,
                "totalDurationMs": total,
                "averageDurationMs": if count > 0 { total / count as f64 } else { 0.0 },
                "maxDurationMs": max,
            })
        })
        .collect();
    top.sort_by(|a, b| {
        let count_cmp = b["count"].as_u64().cmp(&a["count"].as_u64());
        if count_cmp != std::cmp::Ordering::Equal {
            return count_cmp;
        }
        b["maxDurationMs"]
            .as_f64()
            .partial_cmp(&a["maxDurationMs"].as_f64())
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    top.truncate(10);
    let mut common: Vec<Value> = failures_by_key
        .into_values()
        .map(|(name, cause, count, last_seen, trace_id, span_id)| {
            json!({
                "name": name,
                "cause": cause,
                "count": count,
                "lastSeenAt": iso_utc(last_seen / 1000),
                "traceId": trace_id,
                "spanId": span_id,
            })
        })
        .collect();
    common.sort_by(|a, b| {
        let count_cmp = b["count"].as_u64().cmp(&a["count"].as_u64());
        if count_cmp != std::cmp::Ordering::Equal {
            return count_cmp;
        }
        b["lastSeenAt"].as_str().cmp(&a["lastSeenAt"].as_str())
    });
    common.truncate(10);

    let mut result = json!({
        "traceFilePath": trace_file_path,
        "scannedFilePaths": scanned,
        "readAt": read_at,
        "recordCount": record_count,
        "parseErrorCount": parse_error_count,
        "firstSpanAt": first_span_ms.map(|ms| Value::String(iso_utc(ms / 1000))),
        "lastSpanAt": last_span_ms.map(|ms| Value::String(iso_utc(ms / 1000))),
        "failureCount": failure_count,
        "interruptionCount": interruption_count,
        "slowSpanThresholdMs": TRACE_SLOW_THRESHOLD_MS as i64,
        "slowSpanCount": slow_span_count,
        "logLevelCounts": log_level_counts,
        "topSpansByCount": top,
        "slowestSpans": slowest.iter().map(|o| json!({
            "name": o.name,
            "durationMs": o.duration_ms,
            "endedAt": iso_utc(o.ended_ms / 1000),
            "traceId": o.trace_id,
            "spanId": o.span_id,
        })).collect::<Vec<_>>(),
        "commonFailures": common,
        "latestFailures": latest_failures.iter().map(|f| json!({
            "name": f.occurrence.name,
            "cause": f.cause,
            "durationMs": f.occurrence.duration_ms,
            "endedAt": iso_utc(f.occurrence.ended_ms / 1000),
            "traceId": f.occurrence.trace_id,
            "spanId": f.occurrence.span_id,
        })).collect::<Vec<_>>(),
        "latestWarningAndErrorLogs": latest_logs.iter().map(|l| json!({
            "spanName": l.span_name,
            "level": l.level,
            "message": l.message,
            "seenAt": iso_utc(l.seen_ms / 1000),
            "traceId": l.trace_id,
            "spanId": l.span_id,
        })).collect::<Vec<_>>(),
        "partialFailure": Value::Null,
        "error": Value::Null,
    });
    if let Some(message) = read_failure {
        result["partialFailure"] = json!(true);
        result["error"] = json!({ "kind": "trace-file-read-failed", "message": message });
    }
    result
}

/// One process row in a retained telemetry sample.
#[derive(Debug, Clone)]
pub(crate) struct RingProcess {
    pub pid: u32,
    pub start_time_ms: u64,
    pub ppid: u32,
    pub depth: usize,
    pub name: String,
    pub command: String,
    pub cpu_percent: f64,
    /// Cumulative counters at sample time (interval deltas are derived
    /// between consecutive samples, as upstream's merged deltas do).
    pub cpu_time_ms: Option<u64>,
    pub rss_bytes: u64,
    pub io_read_bytes: Option<u64>,
    pub io_write_bytes: Option<u64>,
}

/// One retained sampler snapshot (`sampledAt` epoch ms).
#[derive(Debug, Clone)]
pub(crate) struct RingSample {
    pub at_ms: i64,
    pub processes: Vec<RingProcess>,
}

const TELEMETRY_SAMPLE_INTERVAL_MS: i64 = 1000;
const TELEMETRY_MAX_WINDOW_MS: i64 = 60 * 60_000;

/// Lazily start the in-process sampler (first history read starts it, so
/// test servers that never read history never spawn it).
/// Convert one diagnostics snapshot into ring process rows (server row
/// included from cumulative totals).
fn ring_processes_from_snapshot(snapshot: &crate::diagnostics::Snapshot) -> Vec<RingProcess> {
    let totals: std::collections::HashMap<u32, &crate::diagnostics::ProcessTotal> =
        snapshot.process_totals.iter().map(|t| (t.pid, t)).collect();
    let mut processes: Vec<RingProcess> = Vec::new();
    let server_pid = snapshot.processes.server_pid;
    if let Some(total) = totals.get(&server_pid) {
        processes.push(RingProcess {
            pid: server_pid,
            start_time_ms: total.start_time_ms,
            ppid: 0,
            depth: 0,
            name: "workbench".to_string(),
            command: "workbench".to_string(),
            cpu_percent: snapshot.server_cpu_percent.unwrap_or(0.0),
            cpu_time_ms: Some(total.cpu_time_ms),
            rss_bytes: snapshot.server_rss_bytes.unwrap_or(0),
            io_read_bytes: total.io_read_bytes,
            io_write_bytes: total.io_write_bytes,
        });
    }
    for proc in &snapshot.processes.processes {
        let total = totals.get(&proc.pid);
        let name = proc
            .command
            .split_whitespace()
            .next()
            .unwrap_or("unknown")
            .rsplit('/')
            .next()
            .unwrap_or("unknown")
            .to_string();
        processes.push(RingProcess {
            pid: proc.pid,
            start_time_ms: total.map_or(proc.start_time_ms, |t| t.start_time_ms),
            ppid: proc.ppid,
            depth: proc.depth,
            name,
            command: proc.command.clone(),
            cpu_percent: proc.cpu_percent,
            cpu_time_ms: total.map(|t| t.cpu_time_ms),
            rss_bytes: proc.rss_bytes,
            io_read_bytes: total.and_then(|t| t.io_read_bytes),
            io_write_bytes: total.and_then(|t| t.io_write_bytes),
        });
    }
    processes
}

fn ensure_telemetry_sampler(app: &App) {
    use std::sync::atomic::Ordering;
    if app.telemetry_started.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_millis(
            TELEMETRY_SAMPLE_INTERVAL_MS as u64,
        ));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = app.shutdown.cancelled() => return,
                _ = tick.tick() => {}
            }
            let snapshot = crate::diagnostics::sample().await;
            let processes = ring_processes_from_snapshot(&snapshot);
            let at_ms = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis(),
            )
            .unwrap_or(0);
            let mut ring = app
                .telemetry_ring
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            ring.push_back(RingSample { at_ms, processes });
            let cutoff = at_ms - TELEMETRY_MAX_WINDOW_MS;
            while ring.front().is_some_and(|s| s.at_ms < cutoff) {
                ring.pop_front();
            }
            while ring.len() > 3600 {
                ring.pop_front();
            }
        }
    });
}

fn telemetry_category(pid: u32, server_pid: u32, depth: usize, command: &str) -> &'static str {
    if pid == server_pid {
        return "server";
    }
    let base = command
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if depth <= 1 {
        if matches!(base, "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh") {
            return "terminal-root";
        }
        if matches!(
            base,
            "codex" | "claude" | "opencode" | "cursor" | "pi" | "kiro" | "muse" | "fx"
                | "gemini" | "aider" | "amp"
        ) {
            return "provider-root";
        }
    }
    "server-child"
}

struct BuiltHistory {
    buckets: Vec<Value>,
    summaries: Vec<Value>,
    retained: usize,
}

/// Port of upstream `buildResourceTelemetryHistory` over the retained
/// ring: aligned buckets from window start, per-identity process
/// summaries from cumulative-counter interval deltas (boundary sample
/// fraction-scaled), sorted by cpuTimeMs then peak RSS.
fn build_telemetry_history(
    samples: &[RingSample],
    read_at_ms: i64,
    raw_window_ms: i64,
    raw_bucket_ms: i64,
    since_timestamp: Option<i64>,
    server_pid: u32,
    legacy_only: bool,
) -> BuiltHistory {
    let window_ms = raw_window_ms.clamp(1000, TELEMETRY_MAX_WINDOW_MS);
    let bucket_ms = raw_bucket_ms.clamp(1000, window_ms);
    let window_start = read_at_ms - window_ms;
    let eligible: Vec<&RingSample> = samples
        .iter()
        .filter(|s| s.at_ms <= read_at_ms)
        .collect();
    let preceding = eligible.iter().rev().find(|s| s.at_ms < window_start);
    let in_window: Vec<&RingSample> = eligible
        .iter()
        .copied()
        .filter(|s| s.at_ms >= window_start)
        .collect();
    let mut ordered: Vec<&RingSample> = Vec::new();
    if let Some(pre) = preceding {
        ordered.push(pre);
    }
    ordered.extend(in_window.iter().copied());
    let keep = |proc: &RingProcess| {
        !legacy_only
            || matches!(
                telemetry_category(proc.pid, server_pid, proc.depth, &proc.command),
                "server" | "server-child" | "provider-root" | "terminal-root"
            )
    };
    // Per-identity cumulative baselines + interval deltas.
    #[derive(Default)]
    struct Agg {
        cpu_ms: i64,
        io_read: i64,
        io_write: i64,
    }
    let mut previous: std::collections::HashMap<(u32, u64), (Option<u64>, Option<u64>, Option<u64>)> =
        Default::default();
    let mut aggregate: Vec<(i64, f64, u64, usize, i64, i64)> = Vec::new();
    let mut summaries: std::collections::HashMap<(u32, u64), (Vec<(i64, &RingProcess)>, Agg)> =
        Default::default();
    let mut previous_at: Option<i64> = None;
    for sample in &ordered {
        let in_window = sample.at_ms >= window_start;
        let fraction: f64 = match previous_at {
            Some(prev) if prev < window_start && sample.at_ms > prev => {
                ((sample.at_ms - window_start) as f64 / (sample.at_ms - prev) as f64)
                    .clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        previous_at = Some(sample.at_ms);
        let mut cpu_percent = 0.0;
        let mut rss_total: u64 = 0;
        let mut count: usize = 0;
        let mut io_read_delta: i64 = 0;
        let mut io_write_delta: i64 = 0;
        for proc in &sample.processes {
            if !keep(proc) {
                continue;
            }
            let key = (proc.pid, proc.start_time_ms);
            let prev = previous.get(&key).copied();
            let delta = |now: Option<u64>, before: Option<u64>| -> i64 {
                match (now, before) {
                    (Some(n), Some(b)) => (n as i64 - b as i64).max(0),
                    _ => 0,
                }
            };
            let d_cpu = delta(proc.cpu_time_ms, prev.map(|p| p.0).flatten());
            let d_read = delta(proc.io_read_bytes, prev.map(|p| p.1).flatten());
            let d_write = delta(proc.io_write_bytes, prev.map(|p| p.2).flatten());
            previous.insert(
                key,
                (proc.cpu_time_ms, proc.io_read_bytes, proc.io_write_bytes),
            );
            if in_window {
                cpu_percent += proc.cpu_percent;
                rss_total += proc.rss_bytes;
                count += 1;
                io_read_delta += (d_read as f64 * fraction) as i64;
                io_write_delta += (d_write as f64 * fraction) as i64;
                let entry = summaries.entry(key).or_default();
                entry.0.push((sample.at_ms, proc));
                entry.1.cpu_ms += (d_cpu as f64 * fraction) as i64;
                entry.1.io_read += (d_read as f64 * fraction) as i64;
                entry.1.io_write += (d_write as f64 * fraction) as i64;
            }
        }
        if in_window {
            aggregate.push((
                sample.at_ms,
                cpu_percent,
                rss_total,
                count,
                io_read_delta,
                io_write_delta,
            ));
        }
    }
    // Aligned buckets (upstream buildBuckets cursor walk).
    let mut buckets: Vec<Value> = Vec::new();
    {
        let mut index = 0usize;
        let mut started = window_start;
        while started < read_at_ms {
            let next_grid = (started.div_euclid(bucket_ms)) * bucket_ms + bucket_ms;
            let ended = next_grid.min(read_at_ms);
            let is_last = ended == read_at_ms;
            while index < aggregate.len() && aggregate[index].0 < started {
                index += 1;
            }
            let (mut count, mut cpu_total, mut max_cpu, mut max_rss, mut max_processes) =
                (0usize, 0.0f64, 0.0f64, 0u64, 0usize);
            let (mut io_read, mut io_write) = (0i64, 0i64);
            while index < aggregate.len() {
                let s = &aggregate[index];
                if if is_last { s.0 > ended } else { s.0 >= ended } {
                    break;
                }
                count += 1;
                cpu_total += s.1;
                max_cpu = max_cpu.max(s.1);
                max_rss = max_rss.max(s.2);
                max_processes = max_processes.max(s.3);
                io_read += s.4;
                io_write += s.5;
                index += 1;
            }
            let mut bucket = json!({
                "startedAt": iso_utc(started / 1000),
                "endedAt": iso_utc(ended / 1000),
                "avgCpuPercent": if count == 0 { 0.0 } else { cpu_total / count as f64 },
                "maxCpuPercent": if count == 0 { 0.0 } else { max_cpu },
                "maxRssBytes": if count == 0 { 0 } else { max_rss },
                "ioReadBytes": io_read.max(0),
                "ioWriteBytes": io_write.max(0),
                "maxProcessCount": if count == 0 { 0 } else { max_processes },
            });
            if legacy_only {
                bucket.as_object_mut().map(|o| {
                    o.remove("ioReadBytes");
                    o.remove("ioWriteBytes");
                });
            }
            buckets.push(bucket);
            started = ended;
        }
    }
    if let Some(since) = since_timestamp {
        buckets.retain(|b| {
            let ended_text = b.get("endedAt").and_then(Value::as_str).unwrap_or_default();
            // ISO strings compare lexicographically at second precision;
            // compare against the since instant rendered the same way.
            ended_text > iso_utc(since / 1000).as_str()
        });
    }
    let mut summary_values: Vec<(i64, u64, Value)> = summaries
        .into_iter()
        .map(|((pid, start_time_ms), (samples_in, agg))| {
            let first = &samples_in[0];
            let latest = &samples_in[samples_in.len() - 1];
            let proc = latest.1;
            let cpu_total: f64 = samples_in.iter().map(|(_, p)| p.cpu_percent).sum();
            let summary = if legacy_only {
                json!({
                        "processKey": format!("{pid}:{start_time_ms}"),
                        "pid": pid,
                        "ppid": proc.ppid,
                        "command": if proc.command.is_empty() { proc.name.clone() } else { proc.command.clone() },
                        "depth": proc.depth,
                        "isServerRoot": pid == server_pid,
                        "firstSeenAt": iso_utc(first.0 / 1000),
                        "lastSeenAt": iso_utc(latest.0 / 1000),
                        "currentCpuPercent": proc.cpu_percent,
                        "avgCpuPercent": cpu_total / samples_in.len() as f64,
                        "maxCpuPercent": samples_in.iter().map(|(_, p)| p.cpu_percent).fold(0.0f64, f64::max),
                        "cpuSecondsApprox": agg.cpu_ms as f64 / 1000.0,
                        "currentRssBytes": proc.rss_bytes,
                        "maxRssBytes": samples_in.iter().map(|(_, p)| p.rss_bytes).max().unwrap_or(0),
                        "sampleCount": samples_in.len(),
                    })
            } else {
                json!({
                        "identity": { "pid": pid, "startTimeMs": start_time_ms },
                        "ppid": proc.ppid,
                        "depth": proc.depth,
                        "name": proc.name,
                        "command": proc.command,
                        "category": telemetry_category(pid, server_pid, proc.depth, &proc.command),
                        "firstSeenAt": iso_utc(first.0 / 1000),
                        "lastSeenAt": iso_utc(latest.0 / 1000),
                        "currentCpuPercent": proc.cpu_percent,
                        "avgCpuPercent": cpu_total / samples_in.len() as f64,
                        "maxCpuPercent": samples_in.iter().map(|(_, p)| p.cpu_percent).fold(0.0f64, f64::max),
                        "cpuTimeMs": agg.cpu_ms.max(0),
                        "currentRssBytes": proc.rss_bytes,
                        "peakRssBytes": samples_in.iter().map(|(_, p)| p.rss_bytes).max().unwrap_or(0),
                        "ioReadBytes": agg.io_read.max(0),
                        "ioWriteBytes": agg.io_write.max(0),
                        "ioSemantics": "cumulative-delta",
                        "sampleCount": samples_in.len(),
                    })
            };
            let peak = samples_in.iter().map(|(_, p)| p.rss_bytes).max().unwrap_or(0);
            (agg.cpu_ms, peak, summary)
        })
        .collect();
    summary_values.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    BuiltHistory {
        buckets,
        summaries: summary_values.into_iter().map(|(_, _, v)| v).collect(),
        retained: in_window.len(),
    }
}

fn telemetry_health_value() -> Value {
    let source = json!({ "status": "unavailable", "lastSampleAt": null, "lastError": null });
    json!({
        "native": source.clone(),
        "desktop": source,
        "sidecarVersion": null,
        "sidecarPid": null,
        "restartCount": 0,
        "collectionDurationMicros": 0,
        "scannedProcessCount": 0,
        "retainedProcessCount": 0,
        "inaccessibleProcessCount": 0,
    })
}

fn normalize_history_window(payload: &Value) -> (i64, i64, Option<i64>) {
    let window = payload.get("windowMs").and_then(Value::as_i64).unwrap_or(0);
    let bucket = payload.get("bucketMs").and_then(Value::as_i64).unwrap_or(0);
    let window_ms = window.clamp(1000, TELEMETRY_MAX_WINDOW_MS);
    let bucket_ms = bucket.clamp(1000, window_ms);
    let since = payload.get("sinceTimestamp").and_then(Value::as_i64);
    (window_ms, bucket_ms, since)
}

fn ring_snapshot(app: &App) -> Vec<RingSample> {
    app.telemetry_ring
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .cloned()
        .collect()
}

fn now_ms_i64() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

async fn process_resource_history_value(app: &App, payload: &Value) -> Value {
    ensure_telemetry_sampler(app);
    let samples = ring_snapshot(app);
    let (window_ms, bucket_ms, since) = normalize_history_window(payload);
    let built = build_telemetry_history(
        &samples,
        now_ms_i64(),
        window_ms,
        bucket_ms,
        since,
        std::process::id(),
        true,
    );
    let total_cpu_seconds: f64 = built
        .summaries
        .iter()
        .filter_map(|s| s.get("cpuSecondsApprox").and_then(Value::as_f64))
        .sum();
    let mut result = json!({
        "readAt": now_iso(),
        "windowMs": window_ms,
        "bucketMs": bucket_ms,
        "sampleIntervalMs": TELEMETRY_SAMPLE_INTERVAL_MS,
        "retainedSampleCount": built.retained,
        "totalCpuSecondsApprox": total_cpu_seconds,
        "buckets": built.buckets,
        "topProcesses": built.summaries,
        "error": null,
    });
    if since.is_some() {
        result["incremental"] = json!(true);
    }
    result
}

pub(crate) async fn resource_telemetry_history_value(app: &App, payload: &Value) -> Value {
    ensure_telemetry_sampler(app);
    let samples = ring_snapshot(app);
    let (window_ms, bucket_ms, since) = normalize_history_window(payload);
    let built = build_telemetry_history(
        &samples,
        now_ms_i64(),
        window_ms,
        bucket_ms,
        since,
        std::process::id(),
        false,
    );
    let mut result = json!({
        "readAt": now_iso(),
        "windowMs": window_ms,
        "bucketMs": bucket_ms,
        "sampleIntervalMs": TELEMETRY_SAMPLE_INTERVAL_MS,
        "retainedSampleCount": built.retained,
        "buckets": built.buckets,
        "topProcesses": built.summaries,
        "health": telemetry_health_value(),
    });
    if since.is_some() {
        result["incremental"] = json!(true);
    }
    result
}

fn list_text_generator_models(payload: &Value) -> Result<Value, String> {
    if payload.get("test") == Some(&Value::Bool(true)) {
        return Err("text generator testing is not supported".to_string());
    }
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let known = crate::provider::providers()
        .iter()
        .any(|provider| provider.id == id);
    if !known {
        return Err(format!("unknown provider instance: {id}"));
    }
    Ok(json!({ "models": [] }))
}

fn mcp_gateway_servers(app: &App) -> Result<Value, String> {
    let settings = merged_server_settings(app)?;
    let enabled = settings.get("mcpGatewayEnabled") == Some(&Value::Bool(true));
    Ok(json!({ "enabled": enabled, "servers": [] }))
}

async fn check_otlp_endpoint(payload: &Value) -> Result<Value, String> {
    let url = payload_str(payload, "url")?.to_string();
    let signal = payload_str(payload, "signal")?.to_string();
    let body = match signal.as_str() {
        "traces" => json!({ "resourceSpans": [] }),
        "metrics" => json!({ "resourceMetrics": [] }),
        "logs" => json!({ "resourceLogs": [] }),
        other => return Err(format!("unsupported OTLP signal: {other}")),
    };
    let parsed = reqwest::Url::parse(&url).map_err(|error| error.to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("url must be http(s)".to_string());
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|error| error.to_string())?;
    let started = std::time::Instant::now();
    match client
        .post(parsed)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
    {
        Ok(response) => {
            let status = response.status().as_u16();
            if (200..300).contains(&status) {
                Ok(json!({
                    "_tag": "Accepted",
                    "latencyMs": started.elapsed().as_millis() as f64,
                }))
            } else {
                Ok(json!({ "_tag": "Rejected", "status": status }))
            }
        }
        Err(error) => Ok(json!({
            "_tag": "Unreachable",
            "timedOut": error.is_timeout(),
        })),
    }
}

fn shortcut_from_value(raw: &str) -> Value {
    let mut meta = false;
    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut modifier = false;
    let mut key = String::new();
    for part in raw.split('+') {
        let part = part.trim().to_ascii_lowercase();
        match part.as_str() {
            "meta" | "cmd" | "command" | "super" => meta = true,
            "ctrl" | "control" => ctrl = true,
            "shift" => shift = true,
            "alt" | "option" => alt = true,
            "mod" => modifier = true,
            "" => {}
            other => key = other.to_string(),
        }
    }
    if key.is_empty() {
        key = raw.trim().to_ascii_lowercase();
    }
    json!({
        "key": key,
        "metaKey": meta,
        "ctrlKey": ctrl,
        "shiftKey": shift,
        "altKey": alt,
        "modKey": modifier,
    })
}

pub(crate) fn raw_keybinding_rules(app: &App) -> Result<Vec<Value>, String> {
    let stored = stored_server_settings(app)?;
    Ok(match stored.get("__keybindings") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    })
}

/// Upstream default keybindings (`DEFAULT_KEYBINDINGS` in
/// `packages/shared/src/keybindings.ts`): `(key, command, when)`.
/// Jump commands (`thread.jump.N` / `modelPicker.jump.N`) expand in
/// `default_keybinding_rules`.
const DEFAULT_KEYBINDINGS_TABLE: &[(&str, &str, Option<&str>)] = &[
    ("mod+b", "sidebar.toggle", None),
    ("f6", "workspace.focusNext", None),
    ("shift+f6", "workspace.focusPrevious", None),
    ("mod+f6", "workspace.focusNext", None),
    ("mod+shift+f6", "workspace.focusPrevious", None),
    ("mod+[", "navigation.back", Some("!terminalFocus")),
    ("mod+]", "navigation.forward", Some("!terminalFocus")),
    ("mod+j", "terminal.toggle", None),
    ("mod+alt+b", "rightPanel.toggle", None),
    ("mod+alt+e", "rightPanel.toggleMaximized", None),
    ("mod+shift+b", "threadPanel.toggle", Some("!terminalFocus")),
    ("mod+t", "rightPanel.new", Some("rightPanelOpen && !terminalFocus")),
    ("mod+d", "terminal.split", Some("terminalFocus")),
    ("mod+shift+d", "terminal.splitVertical", Some("terminalFocus")),
    ("mod+shift+d", "composer.dictation", Some("!terminalFocus")),
    ("mod+n", "terminal.new", Some("terminalFocus")),
    ("mod+w", "terminal.close", Some("terminalFocus")),
    ("ctrl+alt+[", "terminal.previous", Some("terminalFocus && !isMac")),
    ("ctrl+alt+]", "terminal.next", Some("terminalFocus && !isMac")),
    ("mod+w", "rightPanel.close", Some("!terminalFocus")),
    ("mod+shift+t", "view.reopenClosed", None),
    ("mod+d", "diff.toggle", Some("!terminalFocus")),
    ("mod+shift+j", "preview.toggle", None),
    ("mod+r", "preview.refresh", Some("previewFocus")),
    ("mod+l", "preview.focusUrl", Some("previewFocus")),
    ("mod+=", "preview.zoomIn", Some("previewFocus")),
    ("mod++", "preview.zoomIn", Some("previewFocus")),
    ("mod+-", "preview.zoomOut", Some("previewFocus")),
    ("mod+0", "preview.resetZoom", Some("previewFocus")),
    ("mod+f", "preview.find", Some("previewFocus")),
    ("mod+k", "commandPalette.toggle", Some("!terminalFocus")),
    ("mod+p", "filePicker.toggle", Some("!terminalFocus")),
    ("mod+shift+f", "projectSearch.toggle", Some("!terminalFocus")),
    ("mod+u", "usage.open", Some("!terminalFocus")),
    ("mod+alt+a", "theme.select", Some("!terminalFocus")),
    ("mod+alt+shift+a", "appearance.cycle", Some("!terminalFocus")),
    ("mod+alt+shift+t", "themeEditor.toggle", None),
    ("mod+s", "composer.stash", Some("!terminalFocus")),
    ("mod+shift+enter", "thread.steerQueuedMessage", Some("!terminalFocus")),
    ("alt+arrowup", "thread.editQueuedMessage", Some("composerFocus")),
    ("mod+enter", "composer.sendAlternate", Some("composerFocus && turnRunning")),
    ("mod+enter", "composer.sendBackground", Some("composerFocus && draftThreadRoute")),
    ("mod+alt+enter", "composer.sendBackground", Some("composerFocus && draftThreadRoute")),
    ("mod+alt+enter", "composer.sendAndNewThread", Some("composerFocus && !draftThreadRoute")),
    ("mod+enter", "composer.sendAndNextThread", Some("composerFocus && !draftThreadRoute && !turnRunning")),
    ("ctrl+enter", "thread.steerQueuedMessage", Some("!terminalFocus && (!editableFocus || composerFocus) && (isMac || !composerFocus || composerEmpty)")),
    ("mod+n", "chat.new", Some("!terminalFocus")),
    ("mod+shift+o", "chat.new", Some("!terminalFocus")),
    ("mod+shift+n", "chat.newLocal", Some("!terminalFocus")),
    ("mod+alt+n", "chat.newWithoutProject", Some("!terminalFocus")),
    ("mod+f", "chat.find", Some("!terminalFocus && !previewFocus")),
    ("mod+shift+m", "modelPicker.toggle", Some("!terminalFocus")),
    ("mod+shift+h", "composer.host", Some("!terminalFocus")),
    ("mod+shift+e", "composer.effort", Some("!terminalFocus")),
    ("mod+shift+a", "composer.mode", Some("!terminalFocus")),
    ("mod+shift+x", "composer.workspace", Some("!terminalFocus")),
    ("mod+shift+g", "composer.branch", Some("!terminalFocus")),
    ("mod+shift+l", "composer.previousWorktree", Some("!terminalFocus")),
    ("mod+shift+k", "pullRequest.copyNumber", Some("!terminalFocus")),
    ("mod+shift+arrowup", "modelPicker.previousProvider", Some("modelPickerOpen")),
    ("mod+shift+arrowdown", "modelPicker.nextProvider", Some("modelPickerOpen")),
    ("mod+o", "editor.openFavorite", None),
    ("mod+shift+[", "thread.previous", None),
    ("mod+shift+]", "thread.next", None),
    ("cmd+shift+[", "terminal.previous", Some("terminalFocus && isMac")),
    ("cmd+shift+]", "terminal.next", Some("terminalFocus && isMac")),
    ("mod+shift+c", "thread.copyReference", Some("!terminalFocus")),
    ("mod+shift+s", "thread.settle", Some("!terminalFocus")),
    ("mod+shift+p", "thread.pin", Some("!terminalFocus")),
    ("mod+z", "thread.undo", Some("!terminalFocus && !editableFocus")),
    ("c", "usage.cost", Some("usagePageOpen")),
    ("t", "usage.tokens", Some("usagePageOpen")),
    ("l", "usage.limits", Some("usagePageOpen")),
    ("mod+shift+1", "usage.period.day", Some("usagePageOpen")),
    ("mod+shift+2", "usage.period.week", Some("usagePageOpen")),
    ("mod+shift+3", "usage.period.month", Some("usagePageOpen")),
    ("mod+shift+4", "usage.period.quarter", Some("usagePageOpen")),
];

/// The full default rule set (upstream `DEFAULT_KEYBINDINGS` plus the
/// generated thread/model-picker jump commands) as stored-rule JSON.
pub(crate) fn default_keybinding_rules() -> Vec<Value> {
    let mut rules: Vec<Value> = DEFAULT_KEYBINDINGS_TABLE
        .iter()
        .map(|(key, command, when)| {
            let mut rule = json!({ "key": key, "command": command });
            if let Some(when) = when {
                rule["when"] = json!(when);
            }
            rule
        })
        .collect();
    for index in 1..=9 {
        rules.push(json!({
            "key": format!("mod+{index}"),
            "command": format!("thread.jump.{index}"),
            "when": "!modelPickerOpen && isDesktop",
        }));
        rules.push(json!({
            "key": format!("mod+{index}"),
            "command": format!("modelPicker.jump.{index}"),
            "when": "modelPickerOpen && isDesktop",
        }));
    }
    rules
}

/// Every command the catalogue names (static commands plus the
/// generated jump commands), for validation and pickers.
pub(crate) fn keybinding_catalogue_commands() -> Vec<&'static str> {
    let mut commands: Vec<&'static str> = Vec::new();
    for (_, command, _) in DEFAULT_KEYBINDINGS_TABLE {
        if !commands.contains(command) {
            commands.push(command);
        }
    }
    for index in 1..=9 {
        commands.push(match index {
            1 => "thread.jump.1",
            2 => "thread.jump.2",
            3 => "thread.jump.3",
            4 => "thread.jump.4",
            5 => "thread.jump.5",
            6 => "thread.jump.6",
            7 => "thread.jump.7",
            8 => "thread.jump.8",
            _ => "thread.jump.9",
        });
        commands.push(match index {
            1 => "modelPicker.jump.1",
            2 => "modelPicker.jump.2",
            3 => "modelPicker.jump.3",
            4 => "modelPicker.jump.4",
            5 => "modelPicker.jump.5",
            6 => "modelPicker.jump.6",
            7 => "modelPicker.jump.7",
            8 => "modelPicker.jump.8",
            _ => "modelPicker.jump.9",
        });
    }
    commands
}

/// Upstream `KeybindingCommand` validity: a catalogue command, or
/// `script.<id>.run` with a 1–24 char `[a-z0-9][a-z0-9-]*` id.
pub(crate) fn keybinding_command_valid(command: &str) -> bool {
    if keybinding_catalogue_commands().contains(&command) {
        return true;
    }
    let Some(id) = command
        .strip_prefix("script.")
        .and_then(|rest| rest.strip_suffix(".run"))
    else {
        return false;
    };
    !id.is_empty()
        && id.chars().count() <= 24
        && id.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn keybinding_title_segment(segment: &str) -> String {
    let mut spaced = String::new();
    let mut previous: Option<char> = None;
    for ch in segment.chars() {
        if ch.is_uppercase()
            && previous.is_some_and(|prev| prev.is_ascii_lowercase() || prev.is_ascii_digit())
        {
            spaced.push(' ');
        }
        spaced.push(ch);
        previous = Some(ch);
    }
    spaced
        .split(|c: char| c == '-' || c == '_' || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Upstream `commandLabel`: explicit map for the commands whose
/// labels differ from the segment fallback, jump/script patterns,
/// then title-cased dot segments.
pub(crate) fn keybinding_command_label(command: &str) -> String {
    let labelled = match command {
        "workspace.focusNext" => "Focus Next Workspace Area",
        "workspace.focusPrevious" => "Focus Previous Workspace Area",
        "composer.sendAlternate" => "Composer: Opposite Queue or Steer Action",
        "composer.sendBackground" => "Composer: Start in Background",
        "composer.sendAndNewThread" => "Composer: Send and Start New Thread",
        "composer.sendAndNextThread" => "Composer: Send and Go to Next Thread",
        "composer.dictation" => "Composer: Start or Finish Dictation",
        "thread.steerQueuedMessage" => "Queue: Send First Queued Message",
        "thread.editQueuedMessage" => "Queue: Edit Last Queued Message",
        "thread.copyReference" => "Pull Request: Copy Link or Thread",
        "usage.cost" => "Usage: Cost",
        "usage.tokens" => "Usage: Tokens",
        "usage.limits" => "Usage: Limits",
        "usage.period.day" => "Usage: Period: Past 24h",
        "usage.period.week" => "Usage: Period: 7 days",
        "usage.period.month" => "Usage: Period: 30 days",
        "usage.period.quarter" => "Usage: Period: 90 days",
        "view.reopenClosed" => "Reopen Closed Tab",
        "preview.find" => "Preview: Find on Page",
        _ => "",
    };
    if !labelled.is_empty() {
        return labelled.to_string();
    }
    if let Some(n) = command.strip_prefix("thread.jump.") {
        return format!("Thread: Jump: {n}");
    }
    if let Some(n) = command.strip_prefix("modelPicker.jump.") {
        return format!("Model Picker: Jump: {n}");
    }
    if let Some(name) = command
        .strip_prefix("script.")
        .and_then(|rest| rest.strip_suffix(".run"))
    {
        return format!("Run Script: {}", keybinding_title_segment(name));
    }
    command
        .split('.')
        .map(keybinding_title_segment)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Effective rules (upstream `mergeWithDefaultKeybindings`): stored
/// rules replace every default for commands they name; the merged
/// list caps at the last 256 rules.
pub(crate) fn effective_keybinding_rules(app: &App) -> Result<Vec<Value>, String> {
    let custom = raw_keybinding_rules(app)?;
    let overridden: std::collections::HashSet<String> = custom
        .iter()
        .filter_map(|rule| rule.get("command").and_then(Value::as_str).map(str::to_string))
        .collect();
    let mut merged: Vec<Value> = default_keybinding_rules()
        .into_iter()
        .filter(|rule| {
            !rule
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|command| overridden.contains(command))
        })
        .collect();
    merged.extend(custom);
    if merged.len() > 256 {
        merged = merged.split_off(merged.len() - 256);
    }
    Ok(merged)
}

/// Effective resolved bindings for clients that execute commands
/// (the web palette): defaults merged with stored overrides.
pub(crate) fn effective_keybindings_value(app: &App) -> Value {
    match effective_keybinding_rules(app) {
        Ok(rules) => Value::Array(resolved_keybindings(&rules)),
        Err(_) => json!([]),
    }
}

pub(crate) fn resolved_keybindings(rules: &[Value]) -> Vec<Value> {
    rules
        .iter()
        .filter_map(|rule| {
            let obj = rule.as_object()?;
            let command = obj.get("command")?.as_str()?;
            let key = obj.get("key").and_then(Value::as_str).unwrap_or("");
            let mut entry = json!({
                "command": command,
                "shortcut": shortcut_from_value(key),
            });
            if let Some(when) = obj
                .get("when")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|when| !when.is_empty())
            {
                entry["when"] = json!(when);
            }
            Some(entry)
        })
        .collect()
}

fn keybindings_value(app: &App) -> Value {
    match raw_keybinding_rules(app) {
        Ok(rules) => Value::Array(resolved_keybindings(&rules)),
        Err(_) => json!([]),
    }
}

fn rule_identity(rule: &Value) -> (String, String, String) {
    let get = |field: &str| {
        rule.get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    (get("key"), get("command"), get("when"))
}

fn persist_keybindings(app: &App, rules: Vec<Value>) -> Result<Value, String> {
    let mut stored = stored_server_settings(app)?;
    stored.insert("__keybindings".to_string(), Value::Array(rules));
    save_server_settings(app, &mut stored)?;
    Ok(json!({
        "keybindings": keybindings_value(app),
        "issues": [],
    }))
}

pub(crate) async fn upsert_keybinding(app: &App, payload: &Value) -> Result<Value, String> {
    let key = payload_str(payload, "key")?.trim().to_string();
    let command = payload_str(payload, "command")?.trim().to_string();
    if key.is_empty() || key.chars().count() > 64 {
        return Err("keybinding key must be 1-64 characters".to_string());
    }
    if !keybinding_command_valid(&command) {
        return Err(format!("unknown keybinding command: {command}"));
    }
    if payload
        .get("when")
        .and_then(Value::as_str)
        .is_some_and(|when| when.chars().count() > 256)
    {
        return Err("keybinding when clause is too long".to_string());
    }
    let when = payload
        .get("when")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|w| !w.is_empty());
    let mut rules = raw_keybinding_rules(app)?;
    let replace_identity = payload
        .get("replace")
        .map(|target| rule_identity(target));
    let new_rule = {
        let mut rule = json!({ "key": key, "command": command });
        if let Some(when) = when {
            rule["when"] = json!(when);
        }
        rule
    };
    let new_identity = rule_identity(&new_rule);
    rules.retain(|rule| {
        let identity = rule_identity(rule);
        identity != new_identity && Some(&identity) != replace_identity.as_ref()
    });
    if rules.len() >= 256 {
        return Err("keybinding limit reached".to_string());
    }
    rules.push(new_rule);
    persist_keybindings(app, rules)
}

pub(crate) async fn remove_keybinding(app: &App, payload: &Value) -> Result<Value, String> {
    let target = rule_identity(payload);
    let mut rules = raw_keybinding_rules(app)?;
    rules.retain(|rule| rule_identity(rule) != target);
    persist_keybindings(app, rules)
}

/// Remove every stored override for one command, restoring its
/// upstream defaults in the effective set.
pub(crate) async fn reset_keybinding_command(app: &App, command: &str) -> Result<Value, String> {
    let mut rules = raw_keybinding_rules(app)?;
    rules.retain(|rule| rule.get("command").and_then(Value::as_str) != Some(command));
    persist_keybindings(app, rules)
}

/// (commands, baseArgs, launchStyle) per upstream `EDITORS` (editor.ts).
fn editor_definition(id: &str) -> Option<(&'static [&'static str], &'static [&'static str], &'static str)> {
    Some(match id {
        "cursor" => (&["cursor"][..], &["--classic"][..], "goto"),
        "trae" => (&["trae"][..], &[][..], "goto"),
        "kiro" => (&["kiro"][..], &["ide"][..], "goto"),
        "vscode" => (&["code"][..], &[][..], "goto"),
        "vscode-insiders" => (&["code-insiders"][..], &[][..], "goto"),
        "vscodium" => (&["codium"][..], &[][..], "goto"),
        "zed" => (&["zed", "zeditor"][..], &[][..], "direct-path"),
        "antigravity" => (&["antigravity-ide", "agy-ide"][..], &[][..], "goto"),
        "idea" => (&["idea"][..], &[][..], "line-column"),
        "aqua" => (&["aqua"][..], &[][..], "line-column"),
        "clion" => (&["clion"][..], &[][..], "line-column"),
        "datagrip" => (&["datagrip"][..], &[][..], "line-column"),
        "dataspell" => (&["dataspell"][..], &[][..], "line-column"),
        "goland" => (&["goland"][..], &[][..], "line-column"),
        "phpstorm" => (&["phpstorm"][..], &[][..], "line-column"),
        "pycharm" => (&["pycharm"][..], &[][..], "line-column"),
        "rider" => (&["rider"][..], &[][..], "line-column"),
        "rubymine" => (&["rubymine"][..], &[][..], "line-column"),
        "rustrover" => (&["rustrover"][..], &[][..], "line-column"),
        "webstorm" => (&["webstorm"][..], &[][..], "line-column"),
        "file-manager" => (&["xdg-open"][..], &[][..], "direct-path"),
        "devin" => (&["devin-desktop"][..], &[][..], "goto"),
        _ => return None,
    })
}

const EDITOR_IDS: [&str; 22] = [
    "cursor", "trae", "kiro", "vscode", "vscode-insiders", "vscodium", "zed",
    "antigravity", "idea", "aqua", "clion", "datagrip", "dataspell", "goland",
    "phpstorm", "pycharm", "rider", "rubymine", "rustrover", "webstorm",
    "file-manager", "devin",
];

pub(crate) fn available_editor_ids() -> Vec<&'static str> {
    EDITOR_IDS
        .iter()
        .filter(|id| {
            let Some((commands, _, _)) = editor_definition(id) else {
                return false;
            };
            commands.iter().any(|cmd| path_executable(cmd))
        })
        .copied()
        .collect()
}

pub(crate) async fn open_in_editor(payload: &Value) -> Result<Value, String> {
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "cwd required".to_string())?
        .to_string();
    let editor_id = payload
        .get("editor")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    let Some((commands, base_args, style)) = editor_definition(&editor_id) else {
        return Err(format!("unknown editor: {editor_id}"));
    };
    let binary = commands
        .iter()
        .find(|cmd| path_executable(cmd))
        .ok_or_else(|| format!("editor not available: {editor_id}"))?;
    let position = payload.get("position").and_then(Value::as_object);
    let line = position
        .and_then(|p| p.get("line"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let column = position
        .and_then(|p| p.get("column"))
        .and_then(Value::as_i64)
        .unwrap_or(1);
    let target_explicit = position.is_some();
    let mut args: Vec<String> = base_args.iter().map(|a| a.to_string()).collect();
    match style {
        "goto" if target_explicit => {
            args.push("--goto".to_string());
            args.push(format!("{cwd}:{line}:{column}"));
        }
        "line-column" if target_explicit => {
            args.push("--line".to_string());
            args.push(line.to_string());
            args.push("--column".to_string());
            args.push(column.to_string());
            args.push(cwd.clone());
        }
        "direct-path" if target_explicit && editor_id == "zed" => {
            args.push(format!("{cwd}:{line}:{column}"));
        }
        _ => args.push(cwd.clone()),
    }
    let mut command = std::process::Command::new(binary);
    command
        .args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let cwd_path = std::path::Path::new(&cwd);
    if cwd_path.is_dir() {
        command.current_dir(cwd_path);
    }
    command
        .spawn()
        .map_err(|error| format!("could not launch {editor_id}: {error}"))?;
    Ok(Value::Null)
}

/// Upstream publish flow for Cursor Origin: create the (private)
/// repository through the API, ensure the remote, then push the current
/// branch — or report `remote_added` when the checkout has no commits.
async fn publish_cursor_repository(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let name = payload_str(payload, "repository")?.to_string();
    let visibility = payload
        .get("visibility")
        .and_then(Value::as_str)
        .unwrap_or("private")
        .trim()
        .to_ascii_lowercase();
    let remote_name = payload
        .get("remoteName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("origin")
        .to_string();
    let root = std::path::Path::new(&cwd);
    let urls = crate::cursor_origin::create_repository(root, &name, &visibility)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let remote_name = crate::workspace::ensure_remote(root, &remote_name, &urls.url)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let (branch, status) = match crate::workspace::head_sha(root).await {
        Ok(_) => (
            crate::workspace::push_to_remote(root, &remote_name)
                .await
                .map_err(|error| format!("{error:#}"))?,
            "pushed",
        ),
        Err(_) => (
            crate::workspace::current_branch(root)
                .await
                .unwrap_or_else(|_| "main".to_string()),
            "remote_added",
        ),
    };
    Ok(json!({
        "repository": {
            "provider": "cursor-origin",
            "nameWithOwner": urls.name_with_owner,
            "url": urls.url,
            "sshUrl": urls.ssh_url,
        },
        "remoteName": remote_name,
        "remoteUrl": urls.url,
        "branch": branch,
        "status": status,
    }))
}

async fn publish_repository(payload: &Value) -> Result<Value, String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if provider == "cursor-origin" {
        return publish_cursor_repository(payload).await;
    }
    if provider != "github" {
        return Err(format!("unsupported provider for publish: {provider}"));
    }
    let name = payload_str(payload, "repository")?.to_string();
    let visibility = payload
        .get("visibility")
        .and_then(Value::as_str)
        .unwrap_or("private")
        .trim()
        .to_ascii_lowercase();
    let remote_name = payload
        .get("remoteName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("origin")
        .to_string();
    let root = std::path::Path::new(&cwd);
    let branch = crate::workspace::current_branch(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let url = crate::forge::publish_repository(root, &name, &visibility, &remote_name)
        .await
        .map_err(|error| format!("{error:#}"))?;
    let slug = url
        .trim_end_matches('/')
        .rsplit_once("github.com/")
        .map_or_else(|| name.clone(), |(_, rest)| rest.to_string());
    Ok(json!({
        "repository": {
            "provider": "github",
            "nameWithOwner": slug,
            "url": url,
            "sshUrl": format!("git@github.com:{slug}.git"),
        },
        "remoteName": remote_name,
        "remoteUrl": url,
        "branch": branch,
        "status": "pushed",
    }))
}

fn jsonl_cwd(path: &std::path::Path, budget: &mut usize) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.take(1024 * 1024).lines().take(40) {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let cwd = value
            .get("cwd")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/payload/cwd").and_then(Value::as_str))
            .map(str::trim)
            .filter(|cwd| std::path::Path::new(cwd).is_absolute());
        if let Some(cwd) = cwd {
            return Some(cwd.to_string());
        }
    }
    None
}

type AgentHistoryProjects = std::collections::BTreeMap<
    String,
    (std::collections::BTreeSet<&'static str>, u64, i64),
>;

/// Pi's session directory (upstream `resolvePiSessionsDir`):
/// `$PI_CODING_AGENT_SESSION_DIR`, else `$PI_CODING_AGENT_DIR/sessions`,
/// else `~/.pi/agent/sessions`. `~` expands against `home`.
fn pi_sessions_root(home: &std::path::Path) -> std::path::PathBuf {
    let expand = |value: &str| -> std::path::PathBuf {
        let value = value.trim();
        if value == "~" {
            home.to_path_buf()
        } else if let Some(rest) = value.strip_prefix("~/") {
            home.join(rest)
        } else {
            std::path::PathBuf::from(value)
        }
    };
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_SESSION_DIR")
        && !dir.trim().is_empty()
    {
        return expand(&dir);
    }
    if let Ok(dir) = std::env::var("PI_CODING_AGENT_DIR")
        && !dir.trim().is_empty()
    {
        return expand(&dir).join("sessions");
    }
    home.join(".pi/agent/sessions")
}

fn scan_agent_histories(home: &std::path::Path) -> (AgentHistoryProjects, bool) {
    let mut by_path = AgentHistoryProjects::new();
    let mut truncated = false;
    let mut budget = 500usize;
    let scan_dir = |root: &std::path::Path,
                        source: &'static str,
                        by_path: &mut AgentHistoryProjects,
                        budget: &mut usize,
                        truncated: &mut bool| {
        let Ok(top) = std::fs::read_dir(root) else {
            return;
        };
        for project_entry in top.flatten() {
            if !project_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(project_entry.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                    || !file.file_type().is_ok_and(|kind| kind.is_file())
                {
                    continue;
                }
                if *budget == 0 {
                    *truncated = true;
                    return;
                }
                let Some(cwd) = jsonl_cwd(&path, budget) else {
                    continue;
                };
                let mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                let slot = by_path.entry(cwd).or_default();
                slot.0.insert(source);
                slot.1 += 1;
                slot.2 = slot.2.max(mtime);
            }
        }
    };
    scan_dir(
        &home.join(".claude/projects"),
        "claudeAgent",
        &mut by_path,
        &mut budget,
        &mut truncated,
    );
    scan_dir(
        &pi_sessions_root(home),
        "pi",
        &mut by_path,
        &mut budget,
        &mut truncated,
    );
    // Codex sessions nest by date: sessions/YYYY/MM/DD/*.jsonl — walk those.
    let codex_root = home.join(".codex/sessions");
    if let Ok(years) = std::fs::read_dir(&codex_root) {
        'years: for year in years.flatten() {
            if !year.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            for month in std::fs::read_dir(year.path()).into_iter().flatten().flatten() {
                if month.file_type().is_ok_and(|kind| kind.is_dir()) {
                    scan_dir(&month.path(), "codex", &mut by_path, &mut budget, &mut truncated);
                }
                if truncated {
                    break 'years;
                }
            }
        }
    }
    (by_path, truncated)
}

#[cfg(test)]
#[test]
fn agent_history_discovery_includes_dated_codex_and_claude_sessions() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    let codex = home.path().join(".codex/sessions/2026/12/09");
    let claude = home.path().join(".claude/projects/fixture");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(codex.join("session.jsonl"), json!({"payload": {"cwd": project}}).to_string()).unwrap();
    std::fs::write(claude.join("session.jsonl"), json!({"cwd": project}).to_string()).unwrap();
    std::fs::write(claude.join("invalid.jsonl"), r#"{"cwd":"relative/path"}"#).unwrap();
    let pi = home.path().join(".pi/agent/sessions/--fixture--");
    std::fs::create_dir_all(&pi).unwrap();
    std::fs::write(
        pi.join("pi-session.jsonl"),
        format!(
            "{{\"type\":\"session\",\"id\":\"pi-uuid-1\",\"cwd\":{}}}\n",
            serde_json::to_string(project.to_str().unwrap()).unwrap()
        ),
    )
    .unwrap();
    let (projects, truncated) = scan_agent_histories(home.path());
    assert!(!truncated);
    assert_eq!(projects.len(), 1);
    let (sources, count, _) = projects.get(project.to_str().unwrap()).unwrap();
    assert_eq!(*count, 3);
    assert_eq!(
        sources.iter().copied().collect::<Vec<_>>(),
        ["claudeAgent", "codex", "pi"]
    );
}

#[cfg(test)]
#[test]
fn pi_session_messages_follow_active_branch_and_latest_title() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let lines = [
        json!({"type":"session","id":"pi-1","cwd":"/repo"}).to_string(),
        json!({"type":"message","id":"a1","parentId":null,"message":{"role":"user","content":[{"type":"text","text":"first prompt"}]}}).to_string(),
        json!({"type":"message","id":"a2","parentId":"a1","message":{"role":"assistant","content":[{"type":"text","text":"first answer"}]}}).to_string(),
        // Abandoned branch entry (not on the active chain from the leaf).
        json!({"type":"message","id":"b1","parentId":"a1","message":{"role":"assistant","content":[{"type":"text","text":"abandoned branch"}]}}).to_string(),
        json!({"type":"session_info","id":"s1","parentId":"b1","name":"Abandoned title"}).to_string(),
        json!({"type":"message","id":"a3","parentId":"a2","message":{"role":"user","content":[{"type":"text","text":"second prompt"}]}}).to_string(),
        json!({"type":"session_info","id":"s2","parentId":"a3","name":"Active title"}).to_string(),
    ];
    std::fs::write(&path, lines.join("\n")).unwrap();
    let messages = pi_session_messages(&path);
    assert_eq!(
        messages,
        vec![
            ("user".to_string(), "first prompt".to_string()),
            ("assistant".to_string(), "first answer".to_string()),
            ("user".to_string(), "second prompt".to_string()),
        ],
        "active branch excludes the abandoned b1 entry"
    );
    assert_eq!(pi_session_id(&path).as_deref(), Some("pi-1"));
    assert_eq!(pi_session_title(&path).as_deref(), Some("Active title"));
}

pub(crate) async fn agent_sessions_scan(app: &App) -> Value {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let (by_path, truncated) = tokio::task::spawn_blocking(move || scan_agent_histories(&home))
        .await
        .unwrap_or_default();
    let projects = app.store.projects().unwrap_or_default();
    let mut candidates = Vec::new();
    for (path, (sources, thread_count, last_active)) in by_path {
        let existing_project = projects.iter().find(|p| p.path == path);
        let already_imported = existing_project.is_some_and(|project| {
            app.store
                .threads(false)
                .map(|threads| {
                    threads
                        .iter()
                        .any(|t| t.project_id == project.id && t.session_id.is_some())
                })
                .unwrap_or(false)
        });
        let repository = match crate::workspace::remote_origin(std::path::Path::new(&path)).await {
            Ok(origin) if !origin.is_empty() => {
                let (_, slug) = parse_origin(&origin);
                (!slug.is_empty()).then_some(slug)
            }
            _ => None,
        };
        let name = std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| path.clone());
        let mut candidate = json!({
            "path": path,
            "title": name,
            "sources": sources.into_iter().collect::<Vec<_>>(),
            "threadCount": thread_count,
            "lastActiveAt": if last_active > 0 { json!(iso_utc(last_active)) } else { Value::Null },
            "alreadyImported": already_imported,
            "git": {
                "remoteKey": null,
                "repository": repository,
            },
        });
        if let Some(project) = existing_project {
            candidate["projectId"] = json!(project.id.to_string());
        }
        candidates.push(candidate);
    }
    let mut result = json!({
        "candidates": candidates,
        "scannedAt": now_iso(),
    });
    if truncated {
        result["truncated"] = json!(true);
    }
    result
}

async fn scheduled_tasks_rotate_webhook_token(
    app: &App,
    payload: &Value,
) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    if schedule.webhook_token.is_none() {
        return Err("schedule has no webhook token".to_string());
    }
    let token = crate::server::random_hex::<24>().map_err(|e| e.to_string())?;
    app.store
        .set_schedule_webhook_token(schedule.thread_id, schedule.id, Some(&token))
        .map_err(|error| error.to_string())?;
    let refreshed = app
        .store
        .all_schedules()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|s| s.id == schedule.id)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    let value = scheduled_task_value(app, &refreshed)
        .ok_or_else(|| "Scheduled task not found".to_string())?;
    Ok(json!({ "task": value }))
}

fn delivery_summary_value(delivery: &crate::store::WebhookDelivery) -> Value {
    json!({
        "id": delivery.id.to_string(),
        "taskId": delivery.schedule_id.to_string(),
        "receivedAt": iso_utc(delivery.received_at),
        "method": delivery.method,
        "contentType": delivery.content_type,
        "bodyBytes": delivery.body_bytes,
        "outcome": delivery.outcome,
        "signatureVerified": false,
        "missingFields": [],
        "error": delivery.error,
    })
}

async fn scheduled_tasks_list_deliveries(app: &App, payload: &Value) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    let deliveries = app
        .store
        .webhook_deliveries(schedule.id)
        .map_err(|error| error.to_string())?;
    Ok(json!({
        "deliveries": deliveries.iter().map(delivery_summary_value).collect::<Vec<_>>(),
    }))
}

async fn scheduled_tasks_get_delivery(app: &App, payload: &Value) -> Result<Value, String> {
    let schedule = find_schedule(app, payload)?;
    let delivery_id = parse_id(payload.get("deliveryId"))
        .ok_or_else(|| "deliveryId required".to_string())?;
    let delivery = app
        .store
        .webhook_delivery(delivery_id)
        .map_err(|error| error.to_string())?
        .filter(|d| d.schedule_id == schedule.id)
        .ok_or_else(|| "Delivery not found".to_string())?;
    let mut value = delivery_summary_value(&delivery);
    value["query"] = json!(delivery.query);
    value["headers"] = serde_json::from_str::<Value>(&delivery.headers_json)
        .unwrap_or_else(|_| json!({}));
    value["body"] = json!(delivery.body);
    value["bodyTruncated"] = json!(false);
    value["renderedPrompt"] = match &delivery.rendered_prompt {
        Some(prompt) => json!(prompt),
        None => Value::Null,
    };
    Ok(json!({ "delivery": value }))
}

pub(crate) fn server_epoch() -> String {
    use std::sync::OnceLock;
    static START: OnceLock<String> = OnceLock::new();
    START
        .get_or_init(|| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            format!("{}-{now}", std::process::id())
        })
        .clone()
}

fn worktree_setup_cancel(payload: &Value) -> Result<Value, String> {
    let _thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?;
    // No worktree setup runs are tracked on this server (worktree
    // creation is synchronous), so there is never anything to cancel.
    Ok(json!({ "cancelled": false }))
}

async fn hold_open_stream(app: &App) -> Result<(), String> {
    let mut updates = app.updates.subscribe();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            update = updates.recv() => {
                match update {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
            }
        }
    }
}

async fn worktree_setup_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let _thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?;
    // Upstream emits `null` when no setup attempt is active for the
    // thread; worktree creation here is synchronous, so that is always
    // the case. The stream then holds open like the other subscriptions.
    tx.send(chunk_frame(id, vec![Value::Null]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    hold_open_stream(app).await
}

async fn prompt_suggestion_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let _thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?;
    // No prompt-suggestion model exists on this server, so the current
    // suggestion is always null (the stream's "none" value).
    tx.send(chunk_frame(id, vec![Value::Null]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    hold_open_stream(app).await
}

async fn device_state_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    // Local adb device host: send the current state, then a fresh one on
    // every host revision bump (list/open/close/configure).
    tx.send(chunk_frame(id, vec![device_service_state_value(app)]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut changed = app.device_host.subscribe_changed();
    loop {
        tokio::select! {
            result = changed.changed() => {
                if result.is_err() {
                    break;
                }
            }
            _ = app.shutdown.cancelled() => break,
        }
        tx.send(chunk_frame(id, vec![device_service_state_value(app)]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
    Ok(())
}

fn html_preview_color_ok(value: &str) -> bool {
    // Upstream `HtmlPreviewColor`: hex, a named color, or a functional
    // notation, at most 96 chars.
    if value.is_empty() || value.encode_utf16().count() > 96 {
        return false;
    }
    let lower = value.to_ascii_lowercase();
    if let Some(hex) = lower.strip_prefix('#') {
        return (3..=8).contains(&hex.len()) && hex.bytes().all(|c| c.is_ascii_hexdigit());
    }
    if lower.starts_with("rgb(")
        || lower.starts_with("rgba(")
        || lower.starts_with("hsl(")
        || lower.starts_with("hsla(")
        || lower.starts_with("oklch(")
        || lower.starts_with("oklab(")
        || lower.starts_with("lch(")
        || lower.starts_with("lab(")
        || lower.starts_with("hwb(")
        || lower.starts_with("color(")
    {
        return value.ends_with(')');
    }
    lower.bytes().all(|c| c.is_ascii_alphabetic())
}

async fn html_preview_theme_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?
        .to_string();
    let theme = payload
        .get("theme")
        .cloned()
        .ok_or_else(|| "theme required".to_string())?;
    let appearance = theme
        .get("appearance")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if appearance != "dark" && appearance != "light" {
        return Err("theme.appearance must be dark or light".to_string());
    }
    let colors = theme
        .get("colors")
        .and_then(Value::as_object)
        .ok_or_else(|| "theme.colors required".to_string())?;
    if colors.len() > 48 {
        return Err("theme.colors exceeds 48 entries".to_string());
    }
    for (name, value) in colors {
        let valid_name = name.strip_prefix("--").is_some_and(|rest| {
            !rest.is_empty()
                && rest.len() <= 40
                && rest.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        });
        let valid_value = value
            .as_str()
            .is_some_and(html_preview_color_ok);
        if !valid_name || !valid_value {
            return Err("theme.colors entries must be --custom properties with valid colors".to_string());
        }
    }
    {
        let mut themes = app
            .html_preview_themes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        themes.insert(thread_id, theme);
    }
    // Upstream answers this subscription with a single `true` (the theme
    // registration is accepted), then holds the stream open.
    tx.send(chunk_frame(id, vec![Value::Bool(true)]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    hold_open_stream(app).await
}

fn telemetry_zero_aggregate() -> Value {
    json!({
        "processCount": 0,
        "currentCpuPercent": 0.0,
        "cpuTimeMs": 0,
        "currentRssBytes": 0,
        "peakRssBytes": 0,
        "ioReadBytes": 0,
        "ioWriteBytes": 0,
        "ioReadBytesPerSecond": 0.0,
        "ioWriteBytesPerSecond": 0.0,
        "processStarts": 0,
        "processExits": 0,
    })
}

async fn resource_telemetry_snapshot_value(app: &App) -> Value {
    ensure_telemetry_sampler(app);
    let ring = ring_snapshot(app);
    let (latest_processes, previous_processes, read_at_ms): (
        Vec<RingProcess>,
        Vec<RingProcess>,
        i64,
    ) = match ring.last() {
        Some(latest) => {
            let prev = if ring.len() >= 2 {
                ring[ring.len() - 2].processes.clone()
            } else {
                Vec::new()
            };
            (latest.processes.clone(), prev, latest.at_ms)
        }
        None => {
            let snapshot = crate::diagnostics::sample().await;
            let at = now_ms_i64();
            (ring_processes_from_snapshot(&snapshot), Vec::new(), at)
        }
    };
    let read_at = iso_utc(read_at_ms / 1000);
    let server_pid = std::process::id();
    // Peak RSS per identity over the retained ring.
    let mut peak_rss: std::collections::HashMap<(u32, u64), u64> = Default::default();
    for sample in &ring {
        for proc in &sample.processes {
            let entry = peak_rss.entry((proc.pid, proc.start_time_ms)).or_insert(0);
            *entry = (*entry).max(proc.rss_bytes);
        }
    }
    let total_cpu_span_secs = 1.0f64;
    let _ = total_cpu_span_secs;
    let processes: Vec<Value> = latest_processes
        .iter()
        .map(|proc| {
            let prev = previous_processes
                .iter()
                .find(|p| p.pid == proc.pid && p.start_time_ms == proc.start_time_ms);
            let io_rate = |now: Option<u64>, before: Option<u64>| -> f64 {
                match (now, before) {
                    (Some(n), Some(b)) => (n.saturating_sub(b)) as f64
                        / (TELEMETRY_SAMPLE_INTERVAL_MS as f64 / 1000.0),
                    _ => 0.0,
                }
            };
            json!({
                "identity": {
                    "pid": proc.pid.max(1),
                    "startTimeMs": proc.start_time_ms,
                },
                "ppid": proc.ppid,
                "childPids": [],
                "depth": proc.depth,
                "name": proc.name,
                "command": proc.command,
                "status": "running",
                "category": telemetry_category(proc.pid, server_pid, proc.depth, &proc.command),
                "cpuPercent": proc.cpu_percent,
                "cpuTimeMs": proc.cpu_time_ms.unwrap_or(0),
                "residentBytes": proc.rss_bytes,
                "peakResidentBytes": peak_rss
                    .get(&(proc.pid, proc.start_time_ms))
                    .copied()
                    .unwrap_or(proc.rss_bytes),
                "virtualBytes": 0,
                "ioReadBytes": proc.io_read_bytes.unwrap_or(0),
                "ioWriteBytes": proc.io_write_bytes.unwrap_or(0),
                "ioReadBytesPerSecond": io_rate(proc.io_read_bytes, prev.and_then(|p| p.io_read_bytes)),
                "ioWriteBytesPerSecond": io_rate(proc.io_write_bytes, prev.and_then(|p| p.io_write_bytes)),
            })
        })
        .collect();
    let total_rss: u64 = latest_processes.iter().map(|p| p.rss_bytes).sum();
    let total_cpu: f64 = latest_processes.iter().map(|p| p.cpu_percent).sum();
    let total_cpu_time: u64 = latest_processes.iter().filter_map(|p| p.cpu_time_ms).sum();
    let total_peak: u64 = latest_processes
        .iter()
        .map(|p| peak_rss.get(&(p.pid, p.start_time_ms)).copied().unwrap_or(p.rss_bytes))
        .sum();
    let total_io_read: u64 = latest_processes.iter().filter_map(|p| p.io_read_bytes).sum();
    let total_io_write: u64 = latest_processes.iter().filter_map(|p| p.io_write_bytes).sum();
    let mut backend = telemetry_zero_aggregate();
    backend["processCount"] = json!(latest_processes.len());
    backend["currentCpuPercent"] = json!(total_cpu);
    backend["cpuTimeMs"] = json!(total_cpu_time);
    backend["currentRssBytes"] = json!(total_rss);
    backend["peakRssBytes"] = json!(total_peak);
    backend["ioReadBytes"] = json!(total_io_read);
    backend["ioWriteBytes"] = json!(total_io_write);
    let zero = telemetry_zero_aggregate();
    json!({
        "readAt": read_at,
        "sampleIntervalMs": TELEMETRY_SAMPLE_INTERVAL_MS,
        "processes": processes,
        "groups": {
            "backend": backend,
            "electron": zero.clone(),
            "monitor": zero.clone(),
            "allT3": {
                "processCount": latest_processes.len(),
                "currentCpuPercent": total_cpu,
                "cpuTimeMs": total_cpu_time,
                "currentRssBytes": total_rss,
                "peakRssBytes": total_peak,
                "ioReadBytes": total_io_read,
                "ioWriteBytes": total_io_write,
                "ioReadBytesPerSecond": 0.0,
                "ioWriteBytesPerSecond": 0.0,
                "processStarts": 0,
                "processExits": 0,
            },
        },
        "power": {
            "source": "unknown",
            "idle": "unknown",
            "idleSeconds": Value::Null,
            "locked": "unknown",
            "suspended": false,
            "onBattery": "unknown",
            "lowPowerMode": "unknown",
            "thermalState": "unknown",
            "stale": true,
            "updatedAt": read_at,
        },
        "speedLimitPercent": Value::Null,
        "attribution": { "readAt": read_at, "entries": [] },
        "health": {
            "native": {
                "status": "degraded",
                "lastSampleAt": read_at,
                "lastError": Value::Null,
            },
            "desktop": {
                "status": "unavailable",
                "lastSampleAt": Value::Null,
                "lastError": Value::Null,
            },
            "sidecarVersion": Value::Null,
            "sidecarPid": Value::Null,
            "restartCount": 0,
            "collectionDurationMicros": 0,
            "scannedProcessCount": latest_processes.len(),
            "retainedProcessCount": latest_processes.len(),
            "inaccessibleProcessCount": 0,
        },
    })
}

async fn resource_telemetry_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    // On-demand sampling only (no native collector): each tick takes a
    // fresh diagnostics sample and reports it, with health marked
    // degraded to say exactly that.
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let snapshot = resource_telemetry_snapshot_value(app).await;
        tx.send(chunk_frame(id, vec![snapshot]))
            .await
            .map_err(|_| "connection closed".to_string())?;
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
    }
}

async fn preview_rpc(app: &App, tag: &str, payload: &Value) -> Result<Value, String> {
    let thread = parse_id(payload.get("threadId")).ok_or("threadId required")?;
    app.thread(thread).map_err(|error| error.message().to_owned())?;
    match tag {
        "preview.list" => Ok(app.previews.list(thread)),
        "preview.open" => app.previews.open(thread, payload).await,
        "preview.resize" => app.previews.resize(thread, payload).await,
        "preview.adjust" => app.previews.adjust(thread, payload).await,
        "preview.close" => app.previews.close(thread, payload).await.map(|_| Value::Null),
        "preview.reportStatus" => app.previews.report_status(thread, payload).await.map(|_| Value::Null),
        _ => unreachable!(),
    }.map_err(|error| format!("{error:#}"))
}

async fn preview_stop_local_server(app: &App, payload: &Value) -> Result<Value, String> {
    let pid = payload
        .get("pid")
        .and_then(Value::as_u64)
        .filter(|pid| *pid > 0)
        .ok_or_else(|| "pid must be positive".to_string())? as u32;
    let port = payload
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| (1..65536).contains(port))
        .ok_or_else(|| "port must be between 1 and 65535".to_string())? as u16;
    if !cfg!(target_os = "linux") {
        return Err(
            "unsupported: Stopping servers is not supported on this platform".to_string(),
        );
    }
    let servers = crate::local_servers::scan(app, None).await;
    if !servers.iter().any(|server| server.pid == pid && server.port == port) {
        return Err("not-found: This server is no longer running".to_string());
    }
    let Some(start_time_ms) = crate::diagnostics::process_start_time_ms(pid) else {
        return Err("not-found: This server is no longer running".to_string());
    };
    // Upstream stop flow: signal the listener's whole process group
    // (SIGTERM, grace, SIGKILL), refusing groups shared with this
    // server or its ancestors. Deviation: upstream also refuses
    // groups containing server-spawned children, but our PTY shells
    // are direct server children, so that guard would refuse every
    // terminal-owned server; we guard only the server + ancestors.
    let table = crate::diagnostics::process_table();
    let Some(row) = table.get(&pid) else {
        return Ok(Value::Null); // exited after the scan; nothing to stop
    };
    if row.start_time_ms != start_time_ms {
        return Err("not-found: This server is no longer running".to_string());
    }
    let group = row.pgid;
    if group <= 1 {
        return Err("shared-group: This server shares a process group with the server".to_string());
    }
    let server_pid = std::process::id();
    let mut guarded: std::collections::HashSet<u32> = std::collections::HashSet::from([server_pid]);
    let mut ancestor = table.get(&server_pid).map(|row| row.ppid).unwrap_or(0);
    while ancestor > 1 && !guarded.contains(&ancestor) {
        guarded.insert(ancestor);
        ancestor = table.get(&ancestor).map(|row| row.ppid).unwrap_or(0);
    }
    if table
        .iter()
        .any(|(member_pid, member)| member.pgid == group && guarded.contains(member_pid))
    {
        return Err("shared-group: This server shares a process group with the server".to_string());
    }
    let members: Vec<u32> = table
        .iter()
        .filter(|(_, member)| member.pgid == group)
        .map(|(member_pid, _)| *member_pid)
        .collect();
    let signal_group = |signal| {
        crate::diagnostics::signal_process_group(group, signal)
            .map_err(|error| format!("signal-failed: {error}"))
    };
    // False when the whole group already exited (ESRCH): done.
    if signal_group(crate::diagnostics::ProcessSignal::Terminate).is_err() {
        return Ok(Value::Null);
    }
    // While any original member is still in the group, the group has
    // not been reused; after the grace, SIGKILL goes to that group.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let current = crate::diagnostics::process_table();
        let still_running = members
            .iter()
            .any(|member| current.get(member).is_some_and(|row| row.pgid == group));
        if !still_running {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = signal_group(crate::diagnostics::ProcessSignal::Kill);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    Ok(Value::Null)
}

fn stop_workflow(payload: &Value) -> Result<Value, String> {
    let _thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?;
    let _subagent_id = payload
        .get("subagentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "subagentId required".to_string())?;
    Err("Workflow subagent not found: no native subagents run on this server".to_string())
}

fn get_workflow_script(payload: &Value) -> Result<Value, String> {
    let _thread_id = payload
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "threadId required".to_string())?;
    let script_path = payload
        .get("scriptPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "scriptPath required".to_string())?;
    // Upstream reads Claude workflow scripts from ~/.claude/projects,
    // absolute .js paths only, contained under that root (realpath).
    let path = std::path::Path::new(script_path);
    if !path.is_absolute() || path.extension().and_then(|ext| ext.to_str()) != Some("js") {
        return Err(format!("invalid-path: {script_path}"));
    }
    let home = dirs_home().ok_or_else(|| "root-unavailable: no home directory".to_string())?;
    let root = home.join(".claude").join("projects");
    let root = std::fs::canonicalize(&root)
        .map_err(|error| format!("root-unavailable: {error}"))?;
    let resolved =
        std::fs::canonicalize(path).map_err(|error| format!("not-found: {error}"))?;
    if resolved != root && !resolved.starts_with(&root) {
        return Err(format!(
            "outside-root: {}",
            resolved.to_string_lossy()
        ));
    }
    if resolved.extension().and_then(|ext| ext.to_str()) != Some("js") {
        return Err(format!("not-js: {}", resolved.to_string_lossy()));
    }
    const BYTE_CAP: usize = 256 * 1024;
    let bytes = std::fs::read(&resolved).map_err(|error| format!("{error}"))?;
    let truncated = bytes.len() > BYTE_CAP;
    let slice = &bytes[..bytes.len().min(BYTE_CAP)];
    // Cut at a char boundary so the contents stay valid UTF-8.
    let mut end = slice.len();
    while end > 0 && std::str::from_utf8(&slice[..end]).is_err() {
        end -= 1;
    }
    let contents = String::from_utf8_lossy(&slice[..end]).into_owned();
    Ok(json!({
        "scriptPath": resolved.to_string_lossy(),
        "contents": contents,
        "truncated": truncated,
    }))
}

pub(crate) fn dirs_home() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
}

fn sha256_hex(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn layout_commands_value(app: &App, project_id: i64) -> Result<Value, String> {
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    let config_path = std::path::Path::new(&project.path).join("t3.json");
    let mut commands: Vec<Value> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(&config_path)
        && let Ok(config) = serde_json::from_str::<Value>(&text)
        && let Some(layout) = config.get("worktreeLayout").and_then(Value::as_object)
    {
        for kind in ["create", "remove"] {
            let Some(command) = layout.get(kind).and_then(Value::as_str) else {
                continue;
            };
            let approved_hash = app
                .store
                .layout_command_approval_hash(project_id, kind)
                .map_err(|error| error.to_string())?;
            let approved = approved_hash.is_some_and(|hash| hash == sha256_hex(command));
            commands.push(json!({
                "kind": kind,
                "command": command,
                "approved": approved,
            }));
        }
    }
    Ok(json!({ "commands": commands }))
}

fn workspace_layout_commands(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = parse_id(payload.get("projectId"))
        .ok_or_else(|| "projectId required".to_string())?;
    layout_commands_value(app, project_id)
}

fn workspace_approve_layout_commands(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = parse_id(payload.get("projectId"))
        .ok_or_else(|| "projectId required".to_string())?;
    // Project must exist before recording approvals for it.
    let _project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Project not found".to_string())?;
    let approvals = payload
        .get("approvals")
        .and_then(Value::as_array)
        .ok_or_else(|| "approvals required".to_string())?;
    for approval in approvals {
        let kind = approval
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if kind != "create" && kind != "remove" {
            return Err("approval kind must be create or remove".to_string());
        }
        match approval.get("command") {
            None | Some(Value::Null) => {
                app.store
                    .set_layout_command_approval(project_id, kind, None, "")
                    .map_err(|error| error.to_string())?;
            }
            Some(Value::String(command)) => {
                if command.encode_utf16().count() > 4096 {
                    return Err("approval command exceeds 4096 characters".to_string());
                }
                let hash = sha256_hex(command);
                app.store
                    .set_layout_command_approval(project_id, kind, Some(&hash), &now_iso())
                    .map_err(|error| error.to_string())?;
            }
            Some(_) => return Err("approval command must be a string or null".to_string()),
        }
    }
    layout_commands_value(app, project_id)
}

async fn git_resolve_pull_request(payload: &Value) -> Result<Value, String> {
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "cwd required".to_string())?
        .to_string();
    let reference = payload
        .get("reference")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "reference required".to_string())?
        .to_string();
    let root = std::path::Path::new(&cwd);
    let identity = forge_identity(root).await?;
    // A reference is a number, a change-request URL, or a head branch.
    let number: Option<i64> = if let Ok(n) = reference.parse::<i64>() {
        Some(n)
    } else {
        reference
            .split('/')
            .collect::<Vec<_>>()
            .windows(2)
            .find_map(|pair| match pair[0] {
                "pull" | "merge_requests" | "pull-requests" | "pulls" => {
                    pair[1].parse::<i64>().ok()
                }
                _ => None,
            })
    };
    let resolved_pr = |number: i64, title: String, url: String, base: String, head: String, state: &str| {
        json!({ "pullRequest": {
            "number": number,
            "title": title,
            "url": url,
            "baseBranch": base,
            "headBranch": head,
            "state": state,
        }})
    };
    if identity.kind == "cursor-origin" {
        let (repository, number) = crate::cursor_origin::pull_reference(&reference);
        if repository.as_deref().is_some_and(|repository| !repository.eq_ignore_ascii_case(&identity.repository)) {
            return Err("Pull request belongs to a different Cursor Origin repository".to_string());
        }
        if let Some(number) = number {
            let repo = cursor_origin_repo(&identity, &identity.repository);
            let summary = crate::cursor_origin::summary(root, &repo, number)
                .await
                .map_err(|error| format!("{error:#}"))?;
            return Ok(resolved_pr(
                summary.number, summary.title, summary.url, summary.base_ref,
                summary.head_ref, pr_state(&summary.state),
            ));
        }
    }
    if identity.kind == "github"
        && let Some(number) = number
    {
        let summary = crate::forge::pr_summary(root, number)
            .await
            .map_err(|error| format!("{error:#}"))?;
        return Ok(resolved_pr(
            summary.number,
            summary.title,
            summary.url,
            summary.base_ref_name,
            summary.head_ref_name,
            &summary.state,
        ));
    }
    let branch = reference.trim_start_matches("refs/heads/");
    let list = list_forge_prs(root).await?;
    let found = list.prs.iter().find(|pr| {
        number.is_some_and(|n| pr.number == n)
            || pr.head_ref_name.as_deref() == Some(branch)
    });
    let Some(pr) = found else {
        return Err(format!("Pull request not found for reference {reference}"));
    };
    Ok(resolved_pr(
        pr.number,
        pr.title.clone(),
        pr.url.clone(),
        pr.base_ref_name.clone().unwrap_or_default(),
        pr.head_ref_name.clone().unwrap_or_default(),
        pr_state(&pr.state),
    ))
}

fn slugify_branch_hint(message: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in message.chars().take(120) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 50 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "feature".to_string()
    } else {
        slug
    }
}

async fn git_stacked_action_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let action_id = payload
        .get("actionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "actionId required".to_string())?
        .to_string();
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "cwd required".to_string())?
        .to_string();
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if !matches!(
        action.as_str(),
        "commit" | "push" | "create_pr" | "commit_push" | "commit_push_pr"
    ) {
        return Err(format!("unsupported stacked action: {action}"));
    }
    let commit_message = payload
        .get("commitMessage")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let feature_branch = payload.get("featureBranch") == Some(&Value::Bool(true));
    let expected_branch = payload
        .get("expectedBranch")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let file_paths: Vec<String> = payload
        .get("filePaths")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let root = std::path::Path::new(&cwd);
    let send = |event: Value| {
        let tx = tx.clone();
        let id = id.clone();
        async move {
            tx.send(chunk_frame(&id, vec![event]))
                .await
                .map_err(|_| "connection closed".to_string())
        }
    };
    let base_event = |kind: &str| {
        json!({
            "actionId": action_id,
            "cwd": cwd,
            "action": action,
            "kind": kind,
        })
    };
    let fail = |phase: Option<&str>, message: String, created_branch: Option<String>| {
        let mut event = base_event("action_failed");
        event["phase"] = phase.map_or(Value::Null, |phase| json!(phase));
        event["message"] = json!(message);
        if let Some(branch) = created_branch {
            event["createdBranch"] = json!(branch);
        }
        event
    };

    let initial = crate::workspace::status_detail(root)
        .await
        .map_err(|error| format!("{error:#}"))?;
    if !initial.is_repo {
        send(fail(None, format!("{cwd} is not a Git repository"), None)).await?;
        return Ok(());
    }
    let wants_commit = matches!(action.as_str(), "commit" | "commit_push" | "commit_push_pr");
    let wants_pr = matches!(action.as_str(), "create_pr" | "commit_push_pr");
    // create_pr pushes first only when the branch has no upstream yet
    // (upstream `createPrNeedsPush` approximated by the upstream check).
    let wants_push = matches!(action.as_str(), "push" | "commit_push" | "commit_push_pr")
        || (action == "create_pr" && !initial.has_upstream);
    let mut phases: Vec<&str> = Vec::new();
    if feature_branch {
        phases.push("branch");
    }
    if wants_commit {
        phases.push("commit");
    }
    if wants_push {
        phases.push("push");
    }
    if wants_pr {
        phases.push("pr");
    }
    let mut started = base_event("action_started");
    started["phases"] = json!(phases);
    send(started).await?;

    if feature_branch && !wants_commit {
        send(fail(
            None,
            "Feature-branch checkout is only supported for commit actions.".to_string(),
            None,
        ))
        .await?;
        return Ok(());
    }
    if !feature_branch && wants_push && initial.ref_name.is_none() {
        send(fail(None, "Cannot push from detached HEAD.".to_string(), None)).await?;
        return Ok(());
    }
    if !feature_branch && wants_pr && initial.ref_name.is_none() {
        send(fail(
            None,
            "Cannot create a pull request from detached HEAD.".to_string(),
            None,
        ))
        .await?;
        return Ok(());
    }
    if let Some(expected) = &expected_branch
        && initial.ref_name.as_deref() != Some(expected.as_str())
    {
        send(fail(
            None,
            format!("{expected} is no longer checked out at {cwd}. Nothing was changed."),
            None,
        ))
        .await?;
        return Ok(());
    }

    let mut created_branch: Option<String> = None;
    let mut branch_step = json!({ "status": "skipped_not_requested" });
    if feature_branch {
        let mut phase = base_event("phase_started");
        phase["phase"] = json!("branch");
        phase["label"] = json!("Preparing feature branch...");
        send(phase).await?;
        let Some(message) = &commit_message else {
            send(fail(
                Some("branch"),
                "A commit message is required to name the feature branch".to_string(),
                None,
            ))
            .await?;
            return Ok(());
        };
        let base_name = slugify_branch_hint(message);
        let existing = crate::workspace::list_refs(root, false)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let mut name = base_name.clone();
        let mut suffix = 2;
        while existing.iter().any(|r| r.name == name && !r.is_remote) {
            name = format!("{base_name}-{suffix}");
            suffix += 1;
        }
        match crate::workspace::create_ref(root, &name, true).await {
            Ok(()) => {
                created_branch = Some(name.clone());
                branch_step = json!({ "status": "created", "name": name });
            }
            Err(error) => {
                send(fail(Some("branch"), format!("{error:#}"), None)).await?;
                return Ok(());
            }
        }
    }

    let current_branch = created_branch
        .clone()
        .or_else(|| initial.ref_name.clone())
        .unwrap_or_default();
    let mut commit_step = json!({ "status": "skipped_not_requested" });
    let mut commit_subject: Option<String> = None;
    if wants_commit {
        let mut phase = base_event("phase_started");
        phase["phase"] = json!("commit");
        phase["label"] = json!("Committing...");
        send(phase).await?;
        let Some(message) = &commit_message else {
            send(fail(
                Some("commit"),
                "A commit message is required for commit actions".to_string(),
                created_branch.clone(),
            ))
            .await?;
            return Ok(());
        };
        if message.encode_utf16().count() > 10_000 {
            send(fail(
                Some("commit"),
                "commitMessage exceeds 10000 characters".to_string(),
                created_branch.clone(),
            ))
            .await?;
            return Ok(());
        }
        let status = crate::workspace::status_detail(root)
            .await
            .map_err(|error| format!("{error:#}"))?;
        let paths: Vec<String> = if file_paths.is_empty() {
            status.files.iter().map(|(path, _, _)| path.clone()).collect()
        } else {
            file_paths.clone()
        };
        if paths.is_empty() {
            commit_step = json!({ "status": "skipped_no_changes" });
        } else {
            let mut stage_error: Option<String> = None;
            for path in &paths {
                if let Err(error) = crate::workspace::stage(root, path).await {
                    stage_error = Some(format!("{error:#}"));
                    break;
                }
            }
            if let Some(error) = stage_error {
                send(fail(Some("commit"), error, created_branch.clone())).await?;
                return Ok(());
            }
            match crate::workspace::commit(root, message).await {
                Ok(_) => {
                    let sha = crate::workspace::head_sha(root)
                        .await
                        .unwrap_or_default();
                    let subject = message.lines().next().unwrap_or_default().to_string();
                    commit_subject = Some(subject.clone());
                    commit_step = json!({
                        "status": "created",
                        "commitSha": sha,
                        "subject": subject,
                    });
                }
                Err(error) => {
                    send(fail(Some("commit"), format!("{error:#}"), created_branch.clone()))
                        .await?;
                    return Ok(());
                }
            }
        }
    }

    let mut push_step = json!({ "status": "skipped_not_requested" });
    if wants_push {
        let mut phase = base_event("phase_started");
        phase["phase"] = json!("push");
        phase["label"] = json!("Pushing...");
        send(phase).await?;
        let had_upstream = crate::workspace::branch_upstream(root, &current_branch)
            .await
            .ok()
            .flatten()
            .is_some();
        match crate::workspace::push(root).await {
            Ok(_) => {
                let upstream = crate::workspace::branch_upstream(root, &current_branch)
                    .await
                    .ok()
                    .flatten();
                push_step = json!({
                    "status": "pushed",
                    "branch": current_branch,
                    "upstreamBranch": upstream,
                    "setUpstream": !had_upstream,
                });
            }
            Err(error) => {
                send(fail(Some("push"), format!("{error:#}"), created_branch.clone())).await?;
                return Ok(());
            }
        }
    }

    let mut pr_step = json!({ "status": "skipped_not_requested" });
    let mut pr_url: Option<String> = None;
    if wants_pr {
        let mut phase = base_event("phase_started");
        phase["phase"] = json!("pr");
        phase["label"] = json!("Creating pull request...");
        send(phase).await?;
        let identity = forge_identity(root).await;
        let existing = match list_forge_prs(root).await {
            Ok(list) => list.prs.into_iter().find(|pr| {
                pr.head_ref_name.as_deref() == Some(current_branch.as_str())
                    && pr_state(&pr.state) == "open"
            }),
            Err(_) => None,
        };
        if let Some(pr) = existing {
            pr_url = Some(pr.url.clone());
            pr_step = json!({
                "status": "opened_existing",
                "url": pr.url,
                "number": pr.number,
                "baseBranch": pr.base_ref_name.clone().unwrap_or_default(),
                "headBranch": current_branch,
                "title": pr.title,
            });
        } else if identity.is_ok_and(|identity| identity.kind == "github") {
            let title = commit_subject
                .clone()
                .filter(|subject| !subject.trim().is_empty())
                .unwrap_or_else(|| current_branch.clone());
            let body = commit_message.clone().unwrap_or_default();
            match crate::forge::create_pull_request(root, &title, &body, None, false).await {
                Ok(url) => {
                    let number = url
                        .trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .and_then(|tail| tail.parse::<i64>().ok());
                    pr_url = Some(url.clone());
                    pr_step = json!({
                        "status": "created",
                        "url": url,
                        "number": number,
                        "headBranch": current_branch,
                        "title": title,
                    });
                }
                Err(error) => {
                    send(fail(Some("pr"), format!("{error:#}"), created_branch.clone())).await?;
                    return Ok(());
                }
            }
        } else {
            send(fail(
                Some("pr"),
                "Creating a pull request is only supported for GitHub repositories here".to_string(),
                created_branch.clone(),
            ))
            .await?;
            return Ok(());
        }
    }

    let toast_title = match action.as_str() {
        "commit" => "Committed",
        "push" => "Pushed",
        "create_pr" => {
            if pr_step.get("status").and_then(Value::as_str) == Some("opened_existing") {
                "Pull request already open"
            } else {
                "Pull request created"
            }
        }
        "commit_push" => "Committed and pushed",
        _ => "Committed, pushed, and pull request created",
    };
    let toast_cta = match &pr_url {
        Some(url) => json!({ "kind": "open_pr", "label": "Open pull request", "url": url }),
        None => json!({ "kind": "none" }),
    };
    let mut finished = base_event("action_finished");
    finished["result"] = json!({
        "action": action,
        "branch": branch_step,
        "commit": commit_step,
        "push": push_step,
        "pr": pr_step,
        "toast": { "title": toast_title, "cta": toast_cta },
    });
    send(finished).await?;
    let _ = app;
    Ok(())
}

fn asset_extension_kind(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg" | "bmp" | "ico" => "image",
        "mp4" | "webm" | "mov" => "video",
        "mp3" | "wav" | "ogg" => "audio",
        "html" | "htm" => "html",
        "pdf" => "pdf",
        _ => "other",
    }
}

async fn assets_create_url(app: &App, payload: &Value) -> Result<Value, String> {
    let resource = payload
        .get("resource")
        .cloned()
        .ok_or_else(|| "resource required".to_string())?;
    let tag = resource
        .get("_tag")
        .and_then(Value::as_str)
        .ok_or_else(|| "resource._tag required".to_string())?
        .trim()
        .to_string();
    let (absolute_path, is_media) = match tag.as_str() {
        "workspace-file" | "media-file" => {
            let thread_id = parse_id(resource.get("threadId"))
                .ok_or_else(|| "resource.threadId required".to_string())?;
            let thread = app
                .store
                .thread(thread_id)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "Workspace context was not found.".to_string())?;
            let relative = resource
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "resource.path required".to_string())?;
            let resolved = crate::workspace::resolve_existing_within(
                std::path::Path::new(&thread.cwd),
                relative,
            )
            .await
            .map_err(|error| {
                if format!("{error:#}").contains("escapes") || format!("{error:#}").contains("absolute") {
                    "Workspace file path must be relative to the project root.".to_string()
                } else {
                    format!("Workspace asset was not found. ({error:#})")
                }
            })?;
            (resolved, tag == "media-file")
        }
        "draft-workspace-file" => {
            let cwd = resource
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "resource.cwd required".to_string())?;
            let relative = resource
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "resource.path required".to_string())?;
            let resolved = crate::workspace::resolve_existing_within(
                std::path::Path::new(cwd),
                relative,
            )
            .await
            .map_err(|error| format!("Workspace asset was not found. ({error:#})"))?;
            (resolved, true)
        }
        "attachment" => {
            let attachment_id = resource
                .get("attachmentId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "resource.attachmentId required".to_string())?;
            let path = crate::assets::uploaded_attachment_path(app, attachment_id)
                .ok_or_else(|| "Attachment was not found.".to_string())?;
            (path, false)
        }
        "project-favicon" => {
            let cwd = resource
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| "resource.cwd required".to_string())?
                .to_string();
            let root = std::path::Path::new(&cwd);
            let candidates: Vec<String> = match resource.get("path").and_then(Value::as_str) {
                Some(path) if !path.trim().is_empty() => vec![path.to_string()],
                _ => [
                    "favicon.ico",
                    "favicon.png",
                    "favicon.svg",
                    "public/favicon.ico",
                    "public/favicon.png",
                    "public/favicon.svg",
                    "static/favicon.ico",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            };
            let mut found: Option<std::path::PathBuf> = None;
            for candidate in &candidates {
                if let Ok(resolved) =
                    crate::workspace::resolve_existing_within(root, candidate).await
                {
                    found = Some(resolved);
                    break;
                }
            }
            let Some(resolved) = found else {
                return Err("Project favicon was not found.".to_string());
            };
            (resolved, false)
        }
        other => {
            return Err(format!("{other} assets are not supported on this server"));
        }
    };
    let kind = asset_extension_kind(&absolute_path);
    // Uploaded attachments are served by their stored bytes regardless
    // of extension (the uploader chose the type at mint time); favicons
    // must be images.
    let previewable = if tag == "attachment" {
        true
    } else if tag == "project-favicon" {
        kind == "image"
    } else if is_media {
        matches!(kind, "image" | "video" | "audio" | "html" | "pdf")
    } else {
        matches!(kind, "image" | "html" | "pdf")
    };
    if !previewable {
        return Err(if is_media {
            "Only images, videos, audio, HTML, and PDF files can be previewed.".to_string()
        } else {
            "Only browser documents and images can be previewed.".to_string()
        });
    }
    let disposition = resource
        .get("disposition")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let (relative_url, expires_at) =
        crate::assets::mint_asset_url(app, &absolute_path, disposition)
            .map_err(|error| error.to_string())?;
    let bytes = tokio::fs::read(&absolute_path)
        .await
        .map_err(|error| format!("Failed to inspect the workspace asset: {error}"))?;
    if bytes.len() > crate::assets::MAX_ASSET_BYTES {
        return Err("asset exceeds the 64 MiB serving limit".to_string());
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
    let file_revision: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    Ok(json!({
        "relativeUrl": relative_url,
        "expiresAt": expires_at,
        "sourcePath": absolute_path.to_string_lossy(),
        "fileRevision": file_revision,
    }))
}

fn attachments_create_upload_url(app: &App, payload: &Value) -> Result<Value, String> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "name required".to_string())?
        .to_string();
    if name.encode_utf16().count() > 255 {
        return Err("name exceeds 255 characters".to_string());
    }
    let mime_type = payload
        .get("mimeType")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "mimeType required".to_string())?
        .to_string();
    if mime_type.encode_utf16().count() > 100 {
        return Err("mimeType exceeds 100 characters".to_string());
    }
    let size_bytes = payload
        .get("sizeBytes")
        .and_then(Value::as_i64)
        .ok_or_else(|| "sizeBytes required".to_string())?;
    let kind = payload.get("type").and_then(Value::as_str).unwrap_or("image").trim();
    match kind {
        "image" => {
            if !crate::assets::SUPPORTED_IMAGE_MIME_TYPES
                .iter()
                .any(|mime| mime.eq_ignore_ascii_case(&mime_type))
            {
                return Err(format!("unsupported image mimeType: {mime_type}"));
            }
            if !(1..=crate::assets::MAX_IMAGE_BYTES as i64).contains(&size_bytes) {
                return Err("sizeBytes must be between 1 and 10485760 for images".to_string());
            }
        }
        "file" => {
            if !(1..=crate::assets::MAX_FILE_BYTES as i64).contains(&size_bytes) {
                return Err("sizeBytes must be between 1 and 52428800 for files".to_string());
            }
        }
        other => return Err(format!("unsupported attachment type: {other}")),
    }
    let (attachment_id, relative_url, expires_at) =
        crate::assets::mint_upload_url(app, &name, &mime_type, size_bytes)
            .map_err(|error| error.to_string())?;
    Ok(json!({
        "attachmentId": attachment_id,
        "relativeUrl": relative_url,
        "expiresAt": expires_at,
    }))
}

fn attachments_delete(app: &App, payload: &Value) -> Result<Value, String> {
    let attachment_id = payload
        .get("attachmentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "attachmentId required".to_string())?;
    let uploads = crate::assets::delete_upload(app, attachment_id);
    let chat = crate::assets::delete_chat_attachment(app, attachment_id);
    let _ = (uploads, chat);
    Ok(Value::Null)
}

fn assets_persist_chat_attachments(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let message_id = parse_id(payload.get("messageId"))
        .ok_or_else(|| "messageId required".to_string())?;
    let thread = app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    let _ = thread;
    let snapshot = app
        .store
        .snapshot(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    if !snapshot.messages.iter().any(|m| m.id == message_id) {
        return Err("Message not found in this thread".to_string());
    }
    let items = payload
        .get("attachments")
        .and_then(Value::as_array)
        .ok_or_else(|| "attachments required".to_string())?;
    if items.len() > 100 {
        return Err("You can attach up to 100 files per message or question response.".to_string());
    }
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut total_image_bytes: i64 = 0;
    let mut results: Vec<Value> = Vec::new();
    for item in items {
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default().trim();
        if kind != "image" {
            return Err(format!("unsupported chat attachment type: {kind}"));
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "attachment name required".to_string())?
            .to_string();
        let mime_type = item
            .get("mimeType")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "attachment mimeType required".to_string())?
            .to_string();
        if !mime_type.to_ascii_lowercase().starts_with("image/") {
            return Err(format!("attachment mimeType must be an image type: {mime_type}"));
        }
        let size_bytes = item
            .get("sizeBytes")
            .and_then(Value::as_i64)
            .ok_or_else(|| "attachment sizeBytes required".to_string())?;
        if size_bytes <= 0 || size_bytes > crate::assets::MAX_IMAGE_BYTES as i64 {
            return Err("attachment sizeBytes exceeds the 10 MiB image limit".to_string());
        }
        total_image_bytes += size_bytes;
        if total_image_bytes > 80 * 1024 * 1024 {
            return Err(
                "Images can total up to 80 MiB per message or question response. Use smaller images or send fewer at once."
                    .to_string(),
            );
        }
        let data_url = item
            .get("dataUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| "attachment dataUrl required".to_string())?;
        if data_url.encode_utf16().count() > 14_000_000 {
            return Err("attachment dataUrl exceeds the size limit".to_string());
        }
        let Some((meta, encoded)) = data_url.split_once(',') else {
            return Err("attachment dataUrl is malformed".to_string());
        };
        if !meta.to_ascii_lowercase().contains("base64") {
            return Err("attachment dataUrl must be base64".to_string());
        }
        let cleaned: String = encoded.chars().filter(|c| !c.is_whitespace()).collect();
        let bytes = STANDARD
            .decode(cleaned.as_bytes())
            .map_err(|error| format!("attachment dataUrl is not valid base64: {error}"))?;
        if bytes.len() as i64 != size_bytes {
            return Err(format!(
                "attachment sizeBytes {size_bytes} does not match decoded length {}",
                bytes.len()
            ));
        }
        let attachment_id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| sha256_hex(&format!("{}{name}", bytes.len())));
        if !crate::assets::attachment_id_valid(&attachment_id)
            || attachment_id.encode_utf16().count() > 128
        {
            return Err(format!("invalid attachment id: {attachment_id}"));
        }
        let safe_name = crate::assets::sanitize_file_name(&name);
        crate::assets::store_chat_image(
            app,
            &thread_id.to_string(),
            &message_id.to_string(),
            &attachment_id,
            &safe_name,
            &bytes,
        )
        .map_err(|error| error.to_string())?;
        results.push(json!({
            "type": "image",
            "id": attachment_id,
            "name": name,
            "mimeType": mime_type,
            "sizeBytes": size_bytes,
        }));
    }
    Ok(json!({ "attachments": results }))
}

fn guest_share_create(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    if app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Err("This thread cannot be shared.".to_string());
    }
    let settings = merged_server_settings(app)?;
    if settings.get("guestSharingEnabled") != Some(&Value::Bool(true)) {
        return Err("Guest links are off. Turn them on in Settings > Labs.".to_string());
    }
    let created = crate::guest::create_share(app, thread_id)?;
    let share = app
        .store
        .guest_share(&created.id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "share creation failed".to_string())?;
    Ok(json!({
        "url": format!("/guest?share={}&credential={}", created.id, created.credential),
        "share": {
            "id": share.id,
            "host": share.host,
            "createdAt": iso_utc(share.created_at),
            "expiresAt": iso_utc(share.expires_at),
            "guestName": Value::Null,
            "messages": [],
        },
    }))
}

fn resolve_catalog_provider(instance_id: &str) -> Result<crate::provider::ProviderInfo, String> {
    let instance_id = instance_id.trim();
    if instance_id.is_empty() {
        return Err("instanceId required".to_string());
    }
    crate::provider::providers()
        .into_iter()
        .find(|provider| provider.id == instance_id)
        .ok_or_else(|| format!("unknown provider instance: {instance_id}"))
}

fn provider_install_state_value(
    provider: &crate::provider::ProviderInfo,
) -> Value {
    json!({
        "driver": provider.id,
        "operationId": Value::Null,
        "phase": "idle",
        "downloadedBytes": 0,
        "totalBytes": Value::Null,
        "version": Value::Null,
        "installedVersion": Value::Null,
        "executablePath": if provider.available { json!(provider.command) } else { Value::Null },
        "source": if provider.available { json!("local") } else { Value::Null },
        "canRemove": false,
        "message": if provider.available {
            format!("{} is installed locally on this host", provider.label)
        } else {
            format!("{} is not installed on this host", provider.label)
        },
    })
}

fn provider_install_state(app: &App, payload: &Value) -> Result<Value, String> {
    let _ = app;
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "instanceId required".to_string())?;
    let provider = resolve_catalog_provider(instance_id)?;
    Ok(provider_install_state_value(&provider))
}

fn provider_install_start(_app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "instanceId required".to_string())?;
    let provider = resolve_catalog_provider(instance_id)?;
    if provider.available {
        return Ok(provider_install_state_value(&provider));
    }
    Err(format!(
        "Installing {} is not supported on this host; install `{}` manually and restart the server",
        provider.label, provider.command
    ))
}

fn provider_install_remove(app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .ok_or_else(|| "instanceId required".to_string())?;
    let provider = resolve_catalog_provider(instance_id)?;
    let _ = app;
    Err(format!(
        "{} was not installed by Workbench; remove `{}` manually to uninstall it",
        provider.label, provider.command
    ))
}

fn provider_credentials_present(provider_id: &str) -> bool {
    let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) else {
        return false;
    };
    let home = std::path::PathBuf::from(home);
    let candidates: Vec<std::path::PathBuf> = match provider_id {
        "codex" | "codex-app" => {
            let mut paths = vec![home.join(".codex/auth.json")];
            if let Some(codex_home) = std::env::var_os("CODEX_HOME") {
                paths.push(std::path::PathBuf::from(codex_home).join("auth.json"));
            }
            paths
        }
        "claude" => {
            let mut paths = vec![home.join(".claude/.credentials.json")];
            if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
                paths.push(std::path::PathBuf::from(dir).join(".credentials.json"));
            }
            paths
        }
        "opencode" => {
            let mut paths = Vec::new();
            if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
                paths.push(std::path::PathBuf::from(data).join("opencode/auth.json"));
            }
            paths.push(home.join(".local/share/opencode/auth.json"));
            paths
        }
        _ => Vec::new(),
    };
    candidates.iter().any(|path| path.is_file())
}

fn required_payload_id(payload: &Value, field: &str) -> Result<String, String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("{field} required"))
        .map(str::to_string)
}

fn provider_auth_remove_method(_app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_payload_id(payload, "instanceId")?;
    let _method_id = required_payload_id(payload, "methodId")?;
    Err(format!(
        "Auth methods for {instance_id} are managed by the provider CLI on this host and cannot be removed here"
    ))
}

fn provider_auth_logout(_app: &App, payload: &Value) -> Result<Value, String> {
    let instance_id = required_payload_id(payload, "instanceId")?;
    Err(format!(
        "Sign-out for {instance_id} is managed by the provider CLI on this host"
    ))
}

fn provider_consume_reset_credit(payload: &Value) -> Result<Value, String> {
    let _instance_id = required_payload_id(payload, "instanceId")?;
    Err("Usage reset credits are not available on this server (no usage-limit sources are configured)".to_string())
}

fn provider_upload_feedback(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let thread = app
        .store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let feedback_id = format!("fb_{}", sha256_hex(&format!("{}{}", thread_id, now_millis())));
    let dir = crate::ws::data_base(app).join("feedback");
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create feedback dir: {e}"))?;
    let record = json!({
        "feedbackId": feedback_id,
        "threadId": thread.id,
        "provider": thread.provider,
        "reason": reason,
        "submittedAt": now_iso(),
    });
    std::fs::write(dir.join(format!("{feedback_id}.json")), record.to_string())
        .map_err(|e| format!("could not store feedback: {e}"))?;
    Ok(json!({ "feedbackId": feedback_id }))
}

fn mcp_signin_defect() -> String {
    "MCP sign-in is not supported on this server (no MCP client or gateway is configured)".to_string()
}

fn provider_mcp_sign_in_start(payload: &Value) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _provider_thread_id = required_payload_id(payload, "providerThreadId")?;
    let _server = required_payload_id(payload, "server")?;
    Err(mcp_signin_defect())
}

fn provider_mcp_sign_in_complete(payload: &Value) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _callback_url = required_payload_id(payload, "callbackUrl")?;
    Err(mcp_signin_defect())
}

fn mcp_gateway_sign_in_start(payload: &Value) -> Result<Value, String> {
    let _server = required_payload_id(payload, "server")?;
    Err(mcp_signin_defect())
}

fn mcp_gateway_sign_in_complete(payload: &Value) -> Result<Value, String> {
    let _server = required_payload_id(payload, "server")?;
    let _callback_url = required_payload_id(payload, "callbackUrl")?;
    Err(mcp_signin_defect())
}

fn mcp_gateway_sign_out(payload: &Value) -> Result<Value, String> {
    let _server = required_payload_id(payload, "server")?;
    // Nothing is ever signed in to a gateway on this host, so signing
    // out is a truthful no-op (upstream success is Void).
    Ok(Value::Null)
}

fn chatgpt_reconnect_profile(_app: &App, payload: &Value) -> Result<Value, String> {
    let _instance_id = required_payload_id(payload, "instanceId")?;
    // No ChatGPT profile store exists on this host.
    Ok(Value::Null)
}

fn chatgpt_import_profile(_app: &App, payload: &Value) -> Result<Value, String> {
    let _instance_id = required_payload_id(payload, "instanceId")?;
    Err("Importing ChatGPT profiles is not supported on this server".to_string())
}

async fn provider_install_subscribe_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let state = provider_install_state(app, payload)?;
    tx.send(chunk_frame(id, vec![state]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    hold_open_stream(app).await
}

async fn provider_auth_subscribe_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    // T3 streams every change of the flow; the state is cheap to build (it
    // only runs a status command when no flow is live), so this follows it on
    // a short tick and sends only what changed.
    let mut last = String::new();
    loop {
        let state = crate::provider_auth::state(app, payload).await?;
        let text = state.to_string();
        if text != last {
            tx.send(chunk_frame(id, vec![state]))
                .await
                .map_err(|_| "connection closed".to_string())?;
            last = text;
        }
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(400)) => {}
            _ = app.shutdown.cancelled() => return Ok(()),
        }
    }
}

async fn chatgpt_handoff_stream(
    app: &App,
    payload: &Value,
    _id: &Value,
    _tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let _instance_id = required_payload_id(payload, "instanceId")?;
    let _environment_id = required_payload_id(payload, "environmentId")?;
    let _attempt_id = required_payload_id(payload, "attemptId")?;
    let _return_url = required_payload_id(payload, "returnUrl")?;
    let _ = app;
    Err("ChatGPT profile handoff is not supported on this server".to_string())
}

async fn prepare_acp_registry_agent(app: &App, payload: &Value) -> Result<Value, String> {
    let agent_id = payload
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "agentId required".to_string())?;
    let tools_root = data_base(app).join("acp-tools");
    let result = app.acp_catalog.prepare(&tools_root, agent_id).await?;
    to_json_value(&result)
}

fn uninstall_acp_registry_agent(app: &App, payload: &Value) -> Result<Value, String> {
    let agent_id = payload
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "agentId required".to_string())?;
    let tools_root = data_base(app).join("acp-tools");
    let removed = crate::acp_registry::Catalog::uninstall_agent(&tools_root, agent_id)?;
    Ok(json!({ "agentId": agent_id, "removed": removed }))
}

fn secrets_answer_request(payload: &Value) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _turn_item_id = required_payload_id(payload, "turnItemId")?;
    let answer = payload
        .get("answer")
        .ok_or_else(|| "answer required".to_string())?;
    let answer_type = answer
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    match answer_type {
        "save" => {
            let has_secret = answer
                .get("secret")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
            let has_values = answer
                .get("values")
                .and_then(Value::as_object)
                .is_some_and(|values| {
                    !values.is_empty()
                        && values
                            .values()
                            .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                });
            if !has_secret && !has_values {
                return Err("answer.secret or answer.values is required".to_string());
            }
        }
        "decline" => {}
        "reference" => {
            if !answer.get("reference").is_some_and(Value::is_object) {
                return Err("answer.reference is required".to_string());
            }
        }
        other => return Err(format!("unsupported secret answer type: {other}")),
    }
    Err("No secret request is pending for this thread".to_string())
}

fn agent_feedback_answer_request(payload: &Value) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _turn_item_id = required_payload_id(payload, "turnItemId")?;
    let answer = payload
        .get("answer")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    if answer != "send" && answer != "decline" {
        return Err("answer must be send or decline".to_string());
    }
    Err("No agent feedback report is pending for this thread".to_string())
}

/// The peer links this host has recorded, kept in the same settings blob as
/// the connect preferences under their own key.
pub(crate) fn peer_links_records(store: &crate::store::Store) -> Vec<Value> {
    store
        .server_settings_json()
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("__peer_links").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

pub(crate) fn save_peer_links_records(store: &crate::store::Store, links: &[Value]) -> Result<(), String> {
    let mut stored = store
        .server_settings_json()
        .map_err(|error| error.to_string())?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    stored.insert("__peer_links".to_string(), Value::Array(links.to_vec()));
    store
        .set_server_settings_json(&Value::Object(stored).to_string())
        .map_err(|error| error.to_string())
}

fn peer_links_list(app: &App) -> Result<Value, String> {
    Ok(json!({ "links": peer_links_records(&app.store) }))
}

/// Each link's host as the page needs it: the record plus whether it answers
/// now. Probing lives here rather than in the page so the desktop does not
/// need a second HTTP path to a host it does not hold a token for.
pub(crate) async fn peer_links_with_health(store: &crate::store::Store) -> Vec<Value> {
    let links = peer_links_records(store);
    if links.is_empty() {
        return links;
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1500))
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let Ok(client) = client else {
        return links;
    };
    let mut out = Vec::with_capacity(links.len());
    for mut link in links {
        let reachable = match link.get("host").and_then(Value::as_str) {
            Some(host) => client
                .get(format!("{}/healthz", host.trim_end_matches('/')))
                .send()
                .await
                .map(|response| response.status().is_success())
                .unwrap_or(false),
            None => false,
        };
        if let Some(object) = link.as_object_mut() {
            object.insert("reachable".to_string(), Value::Bool(reachable));
        }
        out.push(link);
    }
    out
}

fn peer_links_names(app: &App) -> Result<Value, String> {
    let links: Vec<Value> = peer_links_records(&app.store)
        .into_iter()
        .map(|link| {
            json!({
                "environmentId": link.get("environmentId").cloned().unwrap_or(Value::Null),
                "label": link.get("label").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Ok(json!({ "links": links }))
}

/// The body T3's peer-link endpoint expects when one environment links to
/// another: the linking client's label and the access being asked for. Scopes
/// stay empty because the answer is a link pairing code, not the client's own
/// credential.
pub(crate) fn peer_pairing_request(label: &str, access: &str) -> Value {
    json!({ "scopes": [], "clientLabel": label, "link": { "access": access } })
}

/// Reads a peer-link answer. Pure so both the refusal and the accepted shapes
/// are testable without a peer to talk to.
pub(crate) fn peer_pairing_credential(status: u16, body: &str) -> Result<(String, Option<String>), String> {
    if !(200..300).contains(&status) {
        return Err(format!("the other host refused the pairing code ({status})"));
    }
    let value: Value = serde_json::from_str(body)
        .map_err(|_| "the other host's pairing answer was not JSON".to_string())?;
    let credential = value
        .get("credential")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "the other host's pairing answer carried no credential".to_string())?
        .to_string();
    let expires = value
        .get("expiresAt")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((credential, expires))
}

/// A link is recorded only after the other host answers its health check and
/// issues a pairing credential for the code the user typed.
async fn peer_links_link(app: &App, payload: &Value) -> Result<Value, String> {
    let url = required_payload_id(payload, "url")?;
    let pairing_code = required_payload_id(payload, "pairingCode")?;
    let access = required_payload_id(payload, "access")?;
    let label = payload.get("label").and_then(Value::as_str);
    let environment_id = payload.get("environmentId").and_then(Value::as_str);
    peer_link_create(&app.store, &url, &pairing_code, &access, label, environment_id).await
}

/// Links this host to another environment: the host must answer its health
/// check and its peer-link endpoint must issue a credential for the code, and
/// only then is a record stored. Shared by the websocket method and the HTTP
/// route so both go through the same checks.
pub(crate) async fn peer_link_create(
    store: &crate::store::Store,
    url: &str,
    pairing_code: &str,
    access: &str,
    label: Option<&str>,
    environment_id: Option<&str>,
) -> Result<Value, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "url must be an absolute URL".to_string())?;
    if parsed.scheme() != "https" && parsed.host_str() != Some("127.0.0.1") && parsed.host_str() != Some("localhost") {
        return Err("url must use https unless it points at localhost".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let probe = format!("{}/healthz", url.trim_end_matches('/'));
    let answered = client
        .get(&probe)
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false);
    if !answered {
        return Err(format!("{url} did not answer its health check, so nothing was linked"));
    }
    let environment_id = environment_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| match (parsed.host_str(), parsed.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => "peer".to_string(),
        });
    let label = label
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| environment_id.clone());
    let pairing_url = format!("{}/api/peer-link/client-pairing", url.trim_end_matches('/'));
    let request_body = peer_pairing_request(&label, access);
    let answer = client
        .post(&pairing_url)
        .bearer_auth(pairing_code)
        .json(&request_body)
        .send()
        .await
        .map_err(|error| format!("{url} did not answer its pairing endpoint: {error}"))?;
    let status = answer.status().as_u16();
    let body = answer.text().await.unwrap_or_default();
    let (credential, expires_at) = peer_pairing_credential(status, &body)?;
    // What the peer says it can do, kept with the link. Upstream's linking side
    // reads a peer's capabilities before asking it for anything a link may not
    // offer (a client pairing, for one), so the record carries them here.
    let capabilities = peer_link_capabilities(&client, url).await;
    let mut links = peer_links_records(store);
    links.retain(|link| link.get("environmentId").and_then(Value::as_str) != Some(environment_id.as_str()));
    let record = json!({
        "environmentId": environment_id,
        "label": label,
        "host": url,
        "paired": true,
        "credential": credential,
        "credentialExpiresAt": expires_at,
        "linkedAt": now_millis(),
        "access": access,
        "capabilities": capabilities,
    });
    links.push(record.clone());
    save_peer_links_records(store, &links)?;
    Ok(json!({ "link": record }))
}

/// The capabilities a peer publishes in its environment descriptor, or an empty
/// object when it does not answer that way. Nothing here is assumed: a peer from
/// before a capability simply does not have it.
async fn peer_link_capabilities(client: &reqwest::Client, url: &str) -> Value {
    let descriptor = format!("{}/.well-known/t3/environment", url.trim_end_matches('/'));
    let Ok(response) = client.get(&descriptor).send().await else {
        return json!({});
    };
    if !response.status().is_success() {
        return json!({});
    }
    let Ok(body) = response.text().await else {
        return json!({});
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return json!({});
    };
    value
        .get("capabilities")
        .filter(|capabilities| capabilities.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}))
}

/// The threads a linked environment holds, fetched from it with the
/// credential its pairing issued. This is the first thing a link is for: the
/// sidebar shows those threads beside this host's own.
async fn peer_links_threads(app: &App, payload: &Value) -> Result<Value, String> {
    let environment_id = required_payload_id(payload, "environmentId")?;
    peer_links_threads_for(&app.store, &environment_id).await
}

/// The same fetch, keyed by the store so the HTTP route and the websocket
/// method share one implementation.
pub(crate) async fn peer_links_threads_for(
    store: &crate::store::Store,
    environment_id: &str,
) -> Result<Value, String> {
    let links = peer_links_records(store);
    let link = links
        .iter()
        .find(|link| {
            link.get("environmentId").and_then(Value::as_str) == Some(environment_id)
        })
        .ok_or_else(|| format!("Unknown linked environment: {environment_id}"))?;
    let host = link
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no host".to_string())?;
    let credential = link
        .get("credential")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no credential".to_string())?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .get(format!("{}/api/v1/threads", host.trim_end_matches('/')))
        .bearer_auth(credential)
        .send()
        .await
        .map_err(|error| format!("{host} did not answer: {error}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!("the linked environment answered {status}"));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| "the linked environment's thread list was not JSON".to_string())?;
    Ok(json!({ "threads": value, "environmentId": environment_id }))
}

fn peer_links_unlink(app: &App, payload: &Value) -> Result<Value, String> {
    let environment_id = required_payload_id(payload, "environmentId")?;
    let mut links = peer_links_records(&app.store);
    let before = links.len();
    links.retain(|link| link.get("environmentId").and_then(Value::as_str) != Some(environment_id.as_str()));
    let removed = links.len() != before;
    if removed {
        save_peer_links_records(&app.store, &links)?;
    }
    Ok(json!({ "removed": removed }))
}

fn peer_links_answer_request(payload: &Value) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _turn_item_id = required_payload_id(payload, "turnItemId")?;
    let answer = payload
        .get("answer")
        .ok_or_else(|| "answer required".to_string())?;
    let answer_type = answer.get("type").and_then(Value::as_str).unwrap_or_default().trim();
    if answer_type.is_empty() {
        return Err("answer.type required".to_string());
    }
    Err("No peer-link request is pending for this thread".to_string())
}

async fn peer_links_thread_read(app: &App, payload: &Value) -> Result<Value, String> {
    let environment_id = required_payload_id(payload, "environmentId")?;
    let thread_id = required_payload_id(payload, "threadId")?;
    peer_thread_history_for(&app.store, &environment_id, &thread_id).await
}

/// The history window this build asks a linked environment for: the newest
/// messages, starting from the top of its id space.
const HISTORY_WINDOW: usize = 100;

/// One thread's history, read from the environment that owns it over the
/// link's credential. The linked thread is read-only here: this fetches what
/// the other host says, it does not write to it.
pub(crate) async fn peer_thread_history_for(
    store: &crate::store::Store,
    environment_id: &str,
    thread_id: &str,
) -> Result<Value, String> {
    let links = peer_links_records(store);
    let link = links
        .iter()
        .find(|link| link.get("environmentId").and_then(Value::as_str) == Some(environment_id))
        .ok_or_else(|| format!("Unknown linked environment: {environment_id}"))?;
    let host = link
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no host".to_string())?;
    let credential = link
        .get("credential")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no credential".to_string())?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    // The peer's history route pages by message id and wants the
    // orchestration protocol header; both are what its own desktop sends.
    // A linked thread opens at its newest turns, so the cursor is the top of
    // the peer's id space; asking from zero would return the oldest instead.
    // Upstream's linked-thread route, not the owner's own: a linked machine
    // offers its threads at /api/links/thread/history, and it starts a reader
    // at the newest window when no cursor is given.
    // T3's parameter is `thread`, and its history route wants a cursor: ours is
    // a message id, so the top of the id space starts a reader at the newest
    // window. (T3 hands a client an opaque cursor from the stream snapshot,
    // which this build does not serve yet.)
    let url = format!(
        "{}/api/links/thread/history?thread={}&cursor={}&limit={}",
        host.trim_end_matches('/'),
        thread_id,
        i64::MAX,
        HISTORY_WINDOW
    );
    let response = client
        .get(&url)
        .header("x-t3-orchestration-protocol", "2")
        .bearer_auth(credential)
        .send()
        .await
        .map_err(|error| format!("{host} did not answer: {error}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!("the linked environment answered {status} for that thread"));
    }
    let value: Value = serde_json::from_str(&body)
        .map_err(|_| "the linked environment's history was not JSON".to_string())?;
    Ok(json!({ "history": value, "environmentId": environment_id, "threadId": thread_id }))
}

/// One link, as the client pairing methods answer about it: the fields upstream's
/// `PeerLinkClientPairingResult` carries either way.
fn peer_link_target(link: &Value) -> Value {
    json!({
        "environmentId": link.get("environmentId").cloned().unwrap_or(Value::Null),
        "label": link.get("label").cloned().unwrap_or(Value::Null),
        "urls": [link.get("host").cloned().unwrap_or(Value::Null)],
    })
}

fn peer_link_unsupported(link: &Value, reason: &str) -> Value {
    let mut target = peer_link_target(link);
    target["type"] = json!("unsupported");
    target["reason"] = json!(reason);
    target
}

/// Asks a linked environment for a one-time pairing credential for a client of
/// this one (upstream `peerLinks.pairClient`). The link must be full access, and
/// the peer must say it serves this; anything else is answered as the typed
/// `unsupported` result upstream uses rather than an error.
async fn peer_links_pair_client(
    store: &crate::store::Store,
    payload: &Value,
) -> Result<Value, String> {
    peer_links_request_client_pairing(store, payload, None).await
}

/// The same request, for a link from another environment rather than for the
/// client itself (upstream `peerLinks.pairLink`).
async fn peer_links_pair_link(store: &crate::store::Store, payload: &Value) -> Result<Value, String> {
    let access = required_payload_id(payload, "access")?;
    peer_links_request_client_pairing(store, payload, Some(access)).await
}

async fn peer_links_request_client_pairing(
    store: &crate::store::Store,
    payload: &Value,
    link_access: Option<String>,
) -> Result<Value, String> {
    let environment_id = required_payload_id(payload, "environmentId")?;
    let links = peer_links_records(store);
    let link = links
        .iter()
        .find(|link| link.get("environmentId").and_then(Value::as_str) == Some(environment_id.as_str()))
        .ok_or_else(|| format!("Unknown linked environment: {environment_id}"))?
        .clone();
    if link.get("access").and_then(Value::as_str) != Some("full-access") {
        return Ok(peer_link_unsupported(&link, "link_access"));
    }
    let capability = if link_access.is_some() {
        "linkPairingForLink"
    } else {
        "linkClientPairing"
    };
    let served = link
        .get("capabilities")
        .and_then(|capabilities| capabilities.get(capability))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !served {
        return Ok(peer_link_unsupported(&link, "version"));
    }
    let host = link
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no host".to_string())?;
    let credential = link
        .get("credential")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no credential".to_string())?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let label = link
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("client");
    let mut body = json!({ "scopes": [], "clientLabel": label });
    if let Some(access) = link_access {
        body["link"] = json!({ "access": access });
    }
    let url = format!("{}/api/peer-link/client-pairing", host.trim_end_matches('/'));
    let response = match client
        .post(&url)
        .bearer_auth(credential)
        .json(&body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => return Ok(peer_link_unsupported(&link, "unreachable")),
    };
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Ok(peer_link_unsupported(&link, "refused"));
    }
    let answer: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
    let Some(credential) = answer.get("credential").and_then(Value::as_str) else {
        return Ok(peer_link_unsupported(&link, "refused"));
    };
    let mut result = peer_link_target(&link);
    result["type"] = json!("credential");
    result["credential"] = json!(credential);
    result["expiresAt"] = answer.get("expiresAt").cloned().unwrap_or(Value::Null);
    Ok(result)
}

/// Follows a linked environment's thread and forwards its stream to this
/// client, so a linked thread stays live instead of being read once. The frames
/// are the peer's own (`snapshot`, `synchronized`, `message.updated`,
/// `turn-item.updated`), passed on as they arrive.
async fn peer_links_subscribe_thread_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let environment_id = required_payload_id(payload, "environmentId")?;
    let thread_id = required_payload_id(payload, "threadId")?;
    let links = peer_links_records(&app.store);
    let link = links
        .iter()
        .find(|link| link.get("environmentId").and_then(Value::as_str) == Some(environment_id.as_str()))
        .ok_or_else(|| format!("Unknown linked environment: {environment_id}"))?;
    let host = link
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no host".to_string())?;
    let credential = link
        .get("credential")
        .and_then(Value::as_str)
        .ok_or_else(|| "that link has no credential".to_string())?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let url = format!(
        "{}/api/links/thread/stream?thread={}",
        host.trim_end_matches('/'),
        thread_id
    );
    let response = client
        .get(&url)
        .header("x-t3-orchestration-protocol", "2")
        .bearer_auth(credential)
        .send()
        .await
        .map_err(|error| format!("{host} did not answer: {error}"))?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("the linked environment answered {status} for that thread"));
    }
    let mut frames = response.bytes_stream();
    let mut buffer = String::new();
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            next = frames.next() => {
                let Some(chunk) = next else { return Ok(()) };
                let chunk = chunk.map_err(|error| error.to_string())?;
                buffer.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(end) = buffer.find("\n\n") {
                    let block: String = buffer.drain(..end + 2).collect();
                    for line in block.lines() {
                        let Some(data) = line.strip_prefix("data: ") else { continue };
                        if data.trim() == "keep-alive" {
                            continue;
                        }
                        let Ok(value) = serde_json::from_str::<Value>(data) else { continue };
                        tx.send(chunk_frame(id, vec![value]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                }
            }
        }
    }
}

/// The machines this thread could be moved to, one per link, each with the
/// reason it cannot take the thread when there is one - the same shape upstream
/// answers (`ThreadHandoffOption`). A reachable full-access link still carries a
/// reason here: this host cannot move a thread to another machine yet, and a
/// destination offered without that would be a promise it cannot keep.
async fn thread_handoff_options(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    app.store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    let mut options = Vec::new();
    for link in peer_links_with_health(&app.store).await {
        let reason = handoff_refusal(&link);
        options.push(json!({
            "environmentId": link.get("environmentId").cloned().unwrap_or(Value::Null),
            "label": link.get("label").cloned().unwrap_or(Value::Null),
            "projectId": null,
            "reason": reason,
        }));
    }
    Ok(json!({ "options": options }))
}

/// Why a linked environment cannot take a thread, in T3's own words. One
/// function for both answers: `options` lists the reason beside the link and
/// `start` refuses with the same sentence, so a client cannot read a link as
/// missing from one route and present in the other.
fn handoff_refusal(link: &Value) -> &'static str {
    let reachable = link
        .get("reachable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let full_access = link.get("access").and_then(Value::as_str) == Some("full-access");
    if !reachable {
        "Not answering right now."
    } else if !full_access {
        "This link is read-only, so nothing can be moved over it."
    } else {
        "Moving a thread to another machine is not built here yet."
    }
}

async fn thread_handoff_start(app: &App, payload: &Value) -> Result<Value, String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let environment_id = required_payload_id(payload, "environmentId")?;
    app.store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    let link = peer_links_with_health(&app.store)
        .await
        .into_iter()
        .find(|link| {
            link.get("environmentId").and_then(Value::as_str) == Some(environment_id.as_str())
        })
        .ok_or_else(|| "That environment is not linked.".to_string())?;
    Err(handoff_refusal(&link).to_string())
}

fn thread_exists(app: &App, payload: &Value) -> Result<(), String> {
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    app.store
        .thread(thread_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "Thread not found".to_string())?;
    Ok(())
}

fn thread_handoff_cancel(app: &App, payload: &Value) -> Result<Value, String> {
    thread_exists(app, payload)?;
    // No handoff is ever pending here, so cancelling is a no-op success.
    Ok(json!({}))
}

fn thread_handoff_adopt(app: &App, payload: &Value) -> Result<Value, String> {
    thread_exists(app, payload)?;
    // Threads on this server are already ordinary local threads.
    Ok(json!({}))
}

async fn cloud_get_relay_client_status(app: &App) -> Result<Value, String> {
    let mut candidates: Vec<(std::path::PathBuf, &'static str)> = Vec::new();
    if let Some(override_path) = std::env::var_os("WORKBENCH_CLOUDFLARED_BIN")
        .filter(|v| !v.is_empty())
    {
        candidates.push((std::path::PathBuf::from(override_path), "override"));
    }
    candidates.push((
        data_base(app).join("relay").join("cloudflared"),
        "managed",
    ));
    for (path, source) in candidates {
        if crate::provider::command_available(&path.to_string_lossy()) {
            let version = relay_client_version(&path).await;
            return Ok(json!({
                "status": "available",
                "executablePath": path.to_string_lossy(),
                "source": source,
                "version": version,
            }));
        }
    }
    if crate::provider::command_available("cloudflared") {
        let version = relay_client_version(std::path::Path::new("cloudflared")).await;
        return Ok(json!({
            "status": "available",
            "executablePath": "cloudflared",
            "source": "path",
            "version": version,
        }));
    }
    let platform = std::env::consts::OS;
    if matches!(platform, "linux" | "macos" | "windows") {
        Ok(json!({ "status": "missing", "version": "" }))
    } else {
        Ok(json!({
            "status": "unsupported",
            "platform": platform,
            "arch": std::env::consts::ARCH,
            "version": "",
        }))
    }
}

async fn relay_client_version(binary: &Path) -> String {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(binary)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await;
    match output {
        Ok(Ok(output)) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            text.lines()
                .next()
                .unwrap_or_default()
                .trim()
                .chars()
                .take(120)
                .collect()
        }
        _ => String::new(),
    }
}

async fn cloud_install_relay_client_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let _ = app;
    tx.send(chunk_frame(
        id,
        vec![json!({ "type": "progress", "stage": "checking" })],
    ))
    .await
    .map_err(|_| "connection closed".to_string())?;
    Err(
        "unsupported_platform: installing the relay client is not supported on this server; install cloudflared manually"
            .to_string(),
    )
}

fn mcp_app_unsupported(payload: &Value, field: &str) -> Result<Value, String> {
    let _thread_id = required_payload_id(payload, "threadId")?;
    let _item_id = required_payload_id(payload, "itemId")?;
    let _field = required_payload_id(payload, field)?;
    Err("MCP apps are not hosted on this server".to_string())
}

async fn source_control_starred(
    app: &App,
    payload: &Value,
    star: bool,
) -> Result<Value, String> {
    // Upstream answers false (never an error) when the forge cannot say.
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let host = payload
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let repository = payload
        .get("repository")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if provider != "github" || host != "github.com" || !repository.contains('/') {
        return Ok(json!(false));
    }
    let cwd = data_base(app);
    let path = format!("user/starred/{repository}");
    let result = if star {
        crate::forge::gh_api(&cwd, "PUT", &path, None).await
    } else {
        crate::forge::gh_api(&cwd, "GET", &path, None).await
    };
    Ok(json!(result.is_ok()))
}

// ---------------------------------------------------------------------------
// Project clones (tracked background clones)
// ---------------------------------------------------------------------------

pub(crate) struct ProjectCloneState {
    pub project_id: String,
    pub remote_url: String,
    pub destination_path: String,
    /// Upstream `SourceControlRepositoryInfo` when the clone was requested
    /// by provider + repository; `null` for raw URLs.
    pub repository: Option<Value>,
    pub phase: &'static str,
    pub stage: &'static str,
    pub percent: Option<i64>,
    pub detail: Option<String>,
    pub error: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub sequence: i64,
    /// Epoch seconds of the last progress line (stall detection).
    pub last_progress_at: i64,
    /// Live clone task handle; aborting it kills the git child.
    pub abort: Option<tokio::task::AbortHandle>,
}

impl ProjectCloneState {
    fn new(
        project_id: String,
        remote_url: String,
        destination_path: String,
        repository: Option<Value>,
    ) -> Self {
        let now = now_millis() / 1000;
        Self {
            project_id,
            remote_url,
            destination_path,
            repository,
            phase: "running",
            stage: "connecting",
            percent: None,
            detail: None,
            error: None,
            started_at: now,
            ended_at: None,
            sequence: 0,
            last_progress_at: now,
            abort: None,
        }
    }

    fn snapshot_value(&self) -> Value {
        json!({
            "projectId": self.project_id,
            "remoteUrl": self.remote_url,
            "destinationPath": self.destination_path,
            "repository": self.repository.clone().unwrap_or(Value::Null),
            "phase": self.phase,
            "stage": self.stage,
            "percent": self.percent,
            "stalled": self.phase == "running"
                && now_millis() / 1000 - self.last_progress_at > 20,
            "detail": self.detail,
            "error": self.error,
            "startedAt": iso_utc(self.started_at),
            "endedAt": self.ended_at.map(iso_utc),
            "sequence": self.sequence,
        })
    }
}

fn next_clone_sequence(app: &App) -> i64 {
    use std::sync::atomic::Ordering;
    app.clone_sequence.fetch_add(1, Ordering::SeqCst) + 1
}

/// Forge host for a provider kind (shared by clone URL construction and
/// repository info).
fn clone_provider_host(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "gitlab" => "gitlab.com",
        "bitbucket" => "bitbucket.org",
        "azure-devops" => "dev.azure.com",
        "forgejo" => "codeberg.org",
        "cursor-origin" => "origin.cursor.com",
        _ => "github.com",
    }
}

/// Upstream `SourceControlRepositoryInfo`, populated only when both
/// provider and repository are given.
fn clone_repository_info(provider: Option<&str>, repository: Option<&str>) -> Option<Value> {
    let provider = provider?.trim().to_ascii_lowercase();
    let repository = repository?.trim().trim_matches('/').trim_end_matches(".git");
    if provider.is_empty() || repository.is_empty() {
        return None;
    }
    let host = clone_provider_host(&provider);
    Some(json!({
        "provider": provider,
        "nameWithOwner": repository,
        "url": format!("https://{host}/{repository}"),
        "sshUrl": format!("git@{host}:{repository}.git"),
    }))
}

/// Strip URL userinfo (credentials) for display, as upstream returns a
/// redacted remote URL while cloning with the real one.
fn redact_clone_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, Some(path)),
        None => (rest, None),
    };
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    match path {
        Some(path) => format!("{scheme}://{authority}/{path}"),
        None => format!("{scheme}://{authority}"),
    }
}

fn project_clones_list_value(app: &App) -> Value {
    let clones = app
        .project_clones
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut states: Vec<&ProjectCloneState> = clones.values().collect();
    states.sort_by_key(|state| state.started_at);
    Value::Array(states.iter().map(|state| state.snapshot_value()).collect())
}

fn bump_project_clones(app: &App) {
    app.clones_watch.send_modify(|value| *value += 1);
}

fn spawn_project_clone(app: &App, mut state: ProjectCloneState) {
    let project_id = state.project_id.clone();
    let remote_url = state.remote_url.clone();
    let destination = state.destination_path.clone();
    state.sequence = next_clone_sequence(app);
    {
        let mut clones = app
            .project_clones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clones.insert(project_id.clone(), state);
    }
    bump_project_clones(app);
    let progress_app = app.clone();
    let progress_project_id = project_id.clone();
    let task_app = app.clone();
    let task_project_id = project_id.clone();
    let handle = tokio::spawn(async move {
        let app = task_app;
        let project_id = task_project_id;
        let progress_project_id = progress_project_id.clone();
        let result = crate::workspace::clone_repo_progress(
            &remote_url,
            std::path::Path::new(&destination),
            move |progress| {
                let mut clones = progress_app
                    .project_clones
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = clones.get_mut(&progress_project_id)
                    && entry.phase == "running"
                {
                    entry.stage = progress.stage;
                    entry.percent = progress.percent;
                    entry.detail = progress
                        .detail
                        .map(|d| d.chars().take(200).collect::<String>());
                    entry.sequence = next_clone_sequence(&progress_app);
                    entry.last_progress_at = now_millis() / 1000;
                }
                drop(clones);
                bump_project_clones(&progress_app);
            },
        )
        .await;
        let started_at;
        let mut clones = app
            .project_clones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = clones.get_mut(&project_id)
            && entry.phase == "running"
        {
            entry.sequence = next_clone_sequence(&app);
            entry.ended_at = Some(now_millis() / 1000);
            started_at = entry.started_at;
            match result {
                Ok(()) => {
                    entry.phase = "done";
                    entry.stage = "checkout";
                    entry.percent = Some(100);
                    entry.error = None;
                }
                Err(error) => {
                    entry.phase = "failed";
                    entry.error = Some(
                        format!("{error:#}")
                            .chars()
                            .take(1000)
                            .collect::<String>(),
                    );
                }
            }
        } else {
            started_at = 0;
        }
        let is_done = clones
            .get(&project_id)
            .is_some_and(|entry| entry.phase == "done" && entry.started_at == started_at);
        drop(clones);
        bump_project_clones(&app);
        if is_done {
            // Upstream retains done snapshots for 30s, then evicts them.
            let app = app.clone();
            let project_id = project_id.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let mut clones = app
                    .project_clones
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if clones.get(&project_id).is_some_and(|entry| {
                    entry.phase == "done" && entry.started_at == started_at
                }) {
                    clones.remove(&project_id);
                    drop(clones);
                    bump_project_clones(&app);
                }
            });
        }
    });
    let mut clones = app
        .project_clones
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(entry) = clones.get_mut(&project_id) {
        entry.abort = Some(handle.abort_handle());
    }
}

async fn project_clone_start(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id_value = payload
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "projectId required".to_string())?
        .to_string();
    let project_id = parse_id(Some(&json!(project_id_value)))
        .ok_or_else(|| "projectId required".to_string())?;
    let title = required_payload_id(payload, "title")?;
    if payload.get("createdAt").and_then(Value::as_str).is_none() {
        return Err("createdAt required".to_string());
    }
    let destination = payload_str(payload, "destinationPath")?.to_string();
    {
        let clones = app
            .project_clones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if clones.values().any(|entry| {
            entry.phase == "running"
                && (entry.project_id == project_id_value
                    || entry.destination_path == destination)
        }) {
            return Err("A clone into this destination is already in progress.".to_string());
        }
    }
    let dest_path = std::path::Path::new(&destination);
    if dest_path.exists() {
        let non_empty = !dest_path.is_dir()
            || std::fs::read_dir(dest_path)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);
        if non_empty {
            return Err(format!("clone destination already exists and is not empty: {destination}"));
        }
    }
    let provider = payload.get("provider").and_then(Value::as_str);
    let repository = payload.get("repository").and_then(Value::as_str);
    let repository_info = clone_repository_info(provider, repository);
    let remote_url = match payload
        .get("remoteUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        Some(url) => url.to_string(),
        None => {
            let provider_name = provider.unwrap_or("github");
            let repository = payload_str(payload, "repository")?;
            let host = clone_provider_host(provider_name);
            let protocol = payload
                .get("protocol")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .trim()
                .to_ascii_lowercase();
            if protocol == "ssh" {
                let repo = repository.trim_end_matches(".git");
                format!("git@{host}:{repo}.git")
            } else {
                format!("https://{host}/{repository}")
            }
        }
    };
    // Upstream creates the project before launching the clone; a missing
    // project is registered at the destination with the requested title.
    let effective_project_id = match app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
    {
        Some(project) => project.id.to_string(),
        None => {
            let title_text = title.as_str().to_string();
            let created = app
                .store
                .create_project_full(
                    &destination,
                    &title_text,
                    None,
                    None,
                    false,
                    None,
                    None,
                    "[]",
                    "[]",
                )
                .map_err(|error| error.to_string())?;
            created.id.to_string()
        }
    };
    let state = ProjectCloneState::new(
        effective_project_id.clone(),
        remote_url.clone(),
        destination.clone(),
        repository_info.clone(),
    );
    spawn_project_clone(app, state);
    Ok(json!({
        "projectId": effective_project_id,
        "cwd": destination,
        "remoteUrl": remote_url,
        "repository": repository_info.unwrap_or(Value::Null),
    }))
}

async fn project_clone_cancel(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = required_payload_id(payload, "projectId")?;
    let (applied, destination) = {
        let mut clones = app
            .project_clones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match clones.get_mut(&project_id) {
            Some(entry) if entry.phase == "running" => {
                entry.phase = "cancelled";
                entry.ended_at = Some(now_millis() / 1000);
                entry.sequence = next_clone_sequence(app);
                if let Some(abort) = entry.abort.take() {
                    // Dropping the task kills the git child (kill_on_drop).
                    abort.abort();
                }
                (true, entry.destination_path.clone())
            }
            _ => (false, String::new()),
        }
    };
    if applied {
        // Interrupting the clone discards the partial checkout, keeping
        // the (now empty) destination directory.
        let dest = std::path::PathBuf::from(&destination);
        let _ = tokio::task::spawn_blocking(move || {
            let _ = crate::workspace::discard_clone(&dest);
        })
        .await;
        bump_project_clones(app);
    }
    Ok(json!({ "applied": applied }))
}

async fn project_clone_retry(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = required_payload_id(payload, "projectId")?;
    let snapshot = {
        let clones = app
            .project_clones
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        clones.get(&project_id).map(|entry| {
            (
                entry.remote_url.clone(),
                entry.destination_path.clone(),
                entry.repository.clone(),
                entry.phase,
            )
        })
    };
    let Some((remote_url, destination, repository, phase)) = snapshot else {
        return Ok(json!({ "applied": false }));
    };
    if phase != "failed" && phase != "cancelled" {
        return Ok(json!({ "applied": false }));
    }
    let dest = std::path::PathBuf::from(&destination);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = crate::workspace::discard_clone(&dest);
    })
    .await;
    spawn_project_clone(
        app,
        ProjectCloneState::new(project_id, remote_url, destination, repository),
    );
    Ok(json!({ "applied": true }))
}

async fn project_clones_stream(
    app: &App,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let mut rx = app.clones_watch.subscribe();
    tx.send(chunk_frame(id, vec![project_clones_list_value(app)]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            changed = rx.changed() => {
                match changed {
                    Ok(()) => {
                        tx.send(chunk_frame(id, vec![project_clones_list_value(app)]))
                            .await
                            .map_err(|_| "connection closed".to_string())?;
                    }
                    Err(_) => return Ok(()),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Agent session import (project-level, from Claude/Codex JSONL history)
// ---------------------------------------------------------------------------

fn session_text_parts(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| {
                let kind = part.get("type").and_then(Value::as_str).unwrap_or("");
                if matches!(kind, "text" | "input_text" | "output_text") {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn claude_session_messages(path: &Path) -> Vec<(String, String)> {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file.take(8 * 1024 * 1024));
    let mut messages = Vec::new();
    for line in reader.lines() {
        if messages.len() >= 1000 {
            break;
        }
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let role = value.get("type").and_then(Value::as_str).unwrap_or_default();
        if role != "user" && role != "assistant" {
            continue;
        }
        if value.get("isMeta") == Some(&Value::Bool(true)) {
            continue;
        }
        let Some(content) = value.pointer("/message/content") else {
            continue;
        };
        let text = session_text_parts(content);
        let text = truncate_chars(text.trim(), 100_000);
        if !text.is_empty() {
            messages.push((role.to_string(), text));
        }
    }
    messages
}

fn codex_session_messages(path: &Path) -> Vec<(String, String)> {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file.take(8 * 1024 * 1024));
    let mut messages = Vec::new();
    for line in reader.lines() {
        if messages.len() >= 1000 {
            break;
        }
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("response_item") {
            continue;
        }
        let Some(payload) = value.get("payload") else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let role = payload
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(content) = payload.get("content") else {
            continue;
        };
        let text = truncate_chars(session_text_parts(content).trim(), 100_000);
        if !text.is_empty() {
            messages.push((role, text));
        }
    }
    messages
}

/// Pi session messages from the active branch: Pi keeps abandoned
/// branches in the file as an id/parentId tree; the active branch runs
/// from the last entry to the root (upstream `activePiBranch`).
fn pi_session_messages(path: &Path) -> Vec<(String, String)> {
    use std::io::{BufRead, BufReader, Read};
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file.take(8 * 1024 * 1024));
    let mut records: Vec<Value> = Vec::new();
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        records.push(value);
        if records.len() >= 10_000 {
            break;
        }
    }
    let entries: Vec<&Value> = records
        .iter()
        .filter(|record| record.get("type").and_then(Value::as_str) != Some("session"))
        .collect();
    let branch: Vec<&Value> = if entries.last().and_then(|e| e.get("id")).is_none() {
        entries.clone()
    } else {
        let by_id: std::collections::HashMap<&str, &Value> = entries
            .iter()
            .filter_map(|entry| {
                let id = entry.get("id").and_then(Value::as_str)?;
                Some((id, *entry))
            })
            .collect();
        let mut chain: Vec<&Value> = Vec::new();
        let mut current = entries.last().copied();
        while let Some(entry) = current {
            if chain.len() >= entries.len() {
                break;
            }
            chain.push(entry);
            current = entry
                .get("parentId")
                .and_then(Value::as_str)
                .and_then(|parent| by_id.get(parent).copied());
        }
        chain.reverse();
        chain
    };
    let mut messages = Vec::new();
    for entry in branch {
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let role = message.get("role").and_then(Value::as_str).unwrap_or_default();
        if role != "user" && role != "assistant" {
            continue;
        }
        let Some(content) = message.get("content") else {
            continue;
        };
        let text = truncate_chars(session_text_parts(content).trim(), 100_000);
        if !text.is_empty() {
            messages.push((role.to_string(), text));
        }
        if messages.len() >= 1000 {
            break;
        }
    }
    messages
}

/// Pi session id from the header record (upstream: the file's session
/// UUID names the imported thread; Pi resumes by file path).
fn pi_session_id(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file.take(1024 * 1024));
    for line in reader.lines().take(5) {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session")
            && let Some(id) = value.get("id").and_then(Value::as_str)
            && !id.trim().is_empty()
        {
            return Some(id.trim().to_string());
        }
    }
    None
}

/// Latest `session_info` name on any branch (upstream title rule;
/// an empty name clears it).
fn pi_session_title(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file.take(8 * 1024 * 1024));
    let mut title: Option<String> = None;
    for line in reader.lines() {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_info") {
            title = value
                .get("name")
                .and_then(Value::as_str)
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty());
        }
    }
    title
}

fn codex_session_id(path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    let reader = BufReader::new(file.take(1024 * 1024));
    for line in reader.lines().take(5) {
        let Ok(line) = line else { continue };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) == Some("session_meta")
            && let Some(id) = value.pointer("/payload/id").and_then(Value::as_str)
            && !id.trim().is_empty()
        {
            return Some(id.trim().to_string());
        }
    }
    None
}

fn collect_session_files(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 || out.len() >= 500 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_session_files(&path, depth - 1, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn agent_sessions_import(app: &App, payload: &Value) -> Result<Value, String> {
    let project_id = parse_id(payload.get("projectId"))
        .ok_or_else(|| "projectId required".to_string())?;
    let project = app
        .store
        .project(project_id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("Project '{project_id}' does not exist."))?;
    if let Some(expected) = payload
        .get("expectedWorkspaceRoot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        && expected != project.path
    {
        return Err(format!(
            "Project '{project_id}' changed directories. Scan for projects again before importing history."
        ));
    }
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let mut session_files: Vec<(&'static str, PathBuf)> = Vec::new();
    let claude_root = home.join(".claude/projects");
    let mut claude_files = Vec::new();
    collect_session_files(&claude_root, 2, &mut claude_files);
    session_files.extend(claude_files.into_iter().map(|path| ("claude", path)));
    let codex_root = home.join(".codex/sessions");
    let mut codex_files = Vec::new();
    collect_session_files(&codex_root, 6, &mut codex_files);
    session_files.extend(codex_files.into_iter().map(|path| ("codex", path)));
    let pi_root = pi_sessions_root(&home);
    let mut pi_files = Vec::new();
    collect_session_files(&pi_root, 2, &mut pi_files);
    session_files.extend(pi_files.into_iter().map(|path| ("pi", path)));

    let existing: std::collections::HashSet<String> = app
        .store
        .threads(false)
        .map(|threads| {
            let mut archived = app.store.threads(true).unwrap_or_default();
            threads
                .into_iter()
                .chain(archived.drain(..))
                .filter(|t| t.project_id == project.id)
                .filter_map(|t| t.session_id)
                .collect()
        })
        .unwrap_or_default();

    let (mut imported, mut skipped) = (0u64, 0u64);
    for (source, path) in session_files {
        let mut budget = 40usize;
        if jsonl_cwd(&path, &mut budget).as_deref() != Some(project.path.as_str()) {
            continue;
        }
        let session_id = match source {
            "codex" => codex_session_id(&path)
                .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())),
            "pi" => pi_session_id(&path)
                .or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())),
            _ => path.file_stem().map(|s| s.to_string_lossy().into_owned()),
        };
        let Some(session_id) = session_id.filter(|s| !s.trim().is_empty()) else {
            skipped += 1;
            continue;
        };
        if existing.contains(&session_id) {
            skipped += 1;
            continue;
        }
        let messages = if source == "codex" {
            codex_session_messages(&path)
        } else if source == "pi" {
            pi_session_messages(&path)
        } else {
            claude_session_messages(&path)
        };
        if messages.is_empty() {
            skipped += 1;
            continue;
        }
        let title = if source == "pi" {
            pi_session_title(&path)
        } else {
            None
        }
        .unwrap_or_else(|| {
            messages
                .iter()
                .find(|(role, _)| role == "user")
                .and_then(|(_, text)| text.lines().next())
                .map(|line| truncate_chars(line.trim(), 80))
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| {
                    std::path::Path::new(&project.path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| project.path.clone())
                })
        });
        let provider = match source {
            "codex" => "codex",
            "pi" => "pi",
            _ => "claude",
        };
        let thread = app
            .store
            .add_thread(
                project.id,
                &project.path,
                &crate::store::ThreadSettings {
                    title,
                    provider: provider.to_string(),
                    model: None,
                    writable: true,
                },
            )
            .map_err(|error| error.to_string())?;
        app.store
            .set_session_id(thread.id, &session_id)
            .map_err(|error| error.to_string())?;
        for (role, text) in &messages {
            app.store
                .add_message(thread.id, role, text)
                .map_err(|error| error.to_string())?;
        }
        imported += 1;
    }
    Ok(json!({ "importedCount": imported, "skippedCount": skipped }))
}

/// Device-service preferences persisted in the server settings blob
/// under `__device_service` (the local adb host's only stored config).
pub(crate) fn device_prefs(app: &App) -> crate::device_host::Prefs {
    let value = app
        .store
        .server_settings_json()
        .ok()
        .flatten()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.get("__device_service").cloned())
        .unwrap_or_else(|| json!({}));
    crate::device_host::Prefs::from_value(&value)
}

pub(crate) fn device_persist_prefs(
    app: &App,
    prefs: crate::device_host::Prefs,
) -> Result<(), String> {
    let mut stored = app
        .store
        .server_settings_json()
        .map_err(|error| error.to_string())?
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    stored.insert(
        "__device_service".to_string(),
        json!({
            "enabled": prefs.enabled,
            "agentAccessEnabled": prefs.agent_access_enabled,
            "onboardingCompleted": prefs.onboarding_completed,
        }),
    );
    save_server_settings(app, &mut stored)
}

fn device_service_state_value(app: &App) -> Value {
    app.device_host
        .state_value(device_prefs(app), &crate::device_host::Tools::resolve())
}

async fn device_refresh(app: &App) -> Value {
    let prefs = device_prefs(app);
    if prefs.enabled {
        let tools = crate::device_host::Tools::resolve();
        let listing = crate::device_host::discover(&tools).await;
        app.device_host.store_listing(&listing);
        app.device_host.bump();
    }
    device_service_state_value(app)
}

async fn device_list(app: &App, payload: &Value) -> Result<Value, String> {
    if payload.get("updateTool").is_some_and(|v| !v.is_null()) {
        return Err(
            "Updating device tools is not available on this server (the Rust host drives adb directly)"
                .to_string(),
        );
    }
    if let Some(retry) = payload.get("retryHostId").filter(|v| !v.is_null()) {
        crate::device_host::resolve_host_id(&json!({ "hostId": retry }))?;
    }
    if payload.get("inspectOnly").and_then(Value::as_bool) == Some(true) {
        return Ok(device_service_state_value(app));
    }
    // Upstream returns the current state without discovering while
    // device support is disabled; discovery alone never boots anything.
    Ok(device_refresh(app).await)
}

async fn device_configure(app: &App, payload: &Value) -> Result<Value, String> {
    let mut prefs = device_prefs(app);
    for (field, target) in [
        ("enabled", &mut prefs.enabled),
        ("agentAccessEnabled", &mut prefs.agent_access_enabled),
        ("onboardingCompleted", &mut prefs.onboarding_completed),
    ] {
        if let Some(value) = payload.get(field) {
            *target = value
                .as_bool()
                .ok_or_else(|| format!("{field} must be a boolean"))?;
        }
    }
    device_persist_prefs(app, prefs)?;
    if !prefs.enabled {
        app.device_host.clear();
        app.device_host.bump();
        return Ok(device_service_state_value(app));
    }
    Ok(device_refresh(app).await)
}

fn device_require_operator(principal: Principal) -> Result<(), String> {
    // The WS dispatch already refuses read-only principals for these
    // tags; keep the check at the handler so it cannot regress.
    if principal.operates() {
        Ok(())
    } else {
        Err("This device has read-only access".to_string())
    }
}

pub(crate) fn device_require_enabled(app: &App) -> Result<(), String> {
    if device_prefs(app).enabled {
        Ok(())
    } else {
        Err(format!(
            "{} is unavailable: Device support is turned off. Enable it in Settings → Devices.",
            crate::device_host::LOCAL_HOST_LABEL
        ))
    }
}

async fn device_resolve_android(app: &App, payload: &Value) -> Result<crate::device_host::DeviceSummary, String> {
    crate::device_host::resolve_host_id(payload)?;
    let device_id = crate::device_host::target_device_id(payload)?;
    device_require_enabled(app)?;
    let tools = crate::device_host::Tools::resolve();
    if let Some(reason) = tools.android_unavailable_reason() {
        return Err(format!(
            "android devices are unavailable on host {}: {reason}",
            crate::device_host::LOCAL_HOST_ID
        ));
    }
    let listing = crate::device_host::discover(&tools).await;
    app.device_host.store_listing(&listing);
    match crate::device_host::find_device(&listing.devices, &device_id) {
        Some(device) => Ok(device.clone()),
        None => Err(format!(
            "Device {device_id} was not found on host {}.",
            crate::device_host::LOCAL_HOST_ID
        )),
    }
}

async fn device_detail(app: &App, payload: &Value) -> Result<Value, String> {
    let device = device_resolve_android(app, payload).await?;
    let tools = crate::device_host::Tools::resolve();
    Ok(device_detail_value(&tools, &device).await)
}

async fn device_detail_value(
    tools: &crate::device_host::Tools,
    device: &crate::device_host::DeviceSummary,
) -> Value {
    let (settings, foreground) =
        crate::device_host::read_android_detail(tools, &device.id).await;
    json!({
        "hostId": crate::device_host::LOCAL_HOST_ID,
        "deviceId": device.id,
        "settings": settings,
        "foregroundApp": foreground,
        "readAt": iso_utc(crate::device_host::now_unix()),
    })
}

pub(crate) async fn device_open(app: &App, principal: Principal, payload: &Value) -> Result<Value, String> {
    device_require_operator(principal)?;
    crate::device_host::resolve_host_id(payload)?;
    let device_id = crate::device_host::target_device_id(payload)?;
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .ok_or_else(|| "platform required".to_string())?;
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let exists = app
        .store
        .snapshot(thread_id)
        .map_err(|error| error.to_string())?
        .is_some();
    if !exists {
        return Err(format!("Thread {thread_id} was not found"));
    }
    device_require_enabled(app)?;
    let tools = crate::device_host::Tools::resolve();
    if platform == "ios" {
        let reason = tools.ios_unavailable_reason().unwrap_or_else(|| {
            "iOS device support is not available on this server yet".to_string()
        });
        return Err(format!(
            "ios devices are unavailable on host {}: {reason}",
            crate::device_host::LOCAL_HOST_ID
        ));
    }
    if platform != "android" {
        return Err(format!("unsupported device platform: {platform}"));
    }
    if let Some(reason) = tools.android_unavailable_reason() {
        return Err(format!(
            "android devices are unavailable on host {}: {reason}",
            crate::device_host::LOCAL_HOST_ID
        ));
    }
    let listing = crate::device_host::discover(&tools).await;
    app.device_host.store_listing(&listing);
    let mut device = crate::device_host::find_device(&listing.devices, &device_id)
        .cloned()
        .ok_or_else(|| {
            format!(
                "Device {device_id} was not found on host {}.",
                crate::device_host::LOCAL_HOST_ID
            )
        })?;
    let boot = payload.get("boot").and_then(Value::as_bool).unwrap_or(true);
    if !device.booted && boot {
        device = crate::device_host::boot_avd(
            &app.device_host,
            &tools,
            &device,
            &thread_id.to_string(),
        )
        .await?;
    }
    let session = app
        .device_host
        .open_session(&thread_id.to_string(), &device, &device_id);
    serde_json::to_value(session).map_err(|error| error.to_string())
}

pub(crate) async fn device_close(app: &App, principal: Principal, payload: &Value) -> Result<Value, String> {
    device_require_operator(principal)?;
    crate::device_host::resolve_host_id(payload)?;
    device_require_enabled(app)?;
    let thread_id = parse_id(payload.get("threadId"))
        .ok_or_else(|| "threadId required".to_string())?;
    let device_id = payload
        .get("deviceId")
        .filter(|v| !v.is_null())
        .and_then(Value::as_str)
        .map(crate::device_host::validate_device_id)
        .transpose()?;
    let removed = app
        .device_host
        .close_sessions(&thread_id.to_string(), device_id.as_deref());
    if payload.get("shutdown").and_then(Value::as_bool) == Some(true) {
        let tools = crate::device_host::Tools::resolve();
        let listing = crate::device_host::discover(&tools).await;
        let mut seen: Vec<String> = Vec::new();
        for session in &removed {
            if seen.contains(&session.device_id) {
                continue;
            }
            seen.push(session.device_id.clone());
            app.device_host.close_device_sessions(&session.device_id);
            if let Some(device) = crate::device_host::find_device(&listing.devices, &session.device_id) {
                crate::device_host::shutdown_device(&tools, device).await?;
            }
        }
        let listing = crate::device_host::discover(&tools).await;
        app.device_host.store_listing(&listing);
        app.device_host.bump();
    }
    Ok(Value::Null)
}

async fn device_shutdown(app: &App, principal: Principal, payload: &Value) -> Result<Value, String> {
    device_require_operator(principal)?;
    let device = device_resolve_android(app, payload).await?;
    app.device_host.close_device_sessions(&device.id);
    let tools = crate::device_host::Tools::resolve();
    crate::device_host::shutdown_device(&tools, &device).await?;
    let listing = crate::device_host::discover(&tools).await;
    app.device_host.store_listing(&listing);
    app.device_host.bump();
    Ok(Value::Null)
}

async fn device_action(app: &App, principal: Principal, payload: &Value) -> Result<Value, String> {
    device_require_operator(principal)?;
    let device = device_resolve_android(app, payload).await?;
    let tools = crate::device_host::Tools::resolve();
    crate::device_host::run_android_action(&tools, &device.id, payload).await?;
    Ok(device_detail_value(&tools, &device).await)
}

fn device_test_host(payload: &Value) -> Result<Value, String> {
    // Upstream probes an SSH host config; this server has only the local
    // adb host, so a local id returns its summary and anything else is
    // an honest unavailable error.
    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
    if id == crate::device_host::LOCAL_HOST_ID {
        let tools = crate::device_host::Tools::resolve();
        return serde_json::to_value(tools.summary()).map_err(|error| error.to_string());
    }
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .filter(|label| !label.is_empty())
        .unwrap_or(id);
    Err(format!(
        "{label} is unavailable: SSH device hosts are not available on this server; only the local device host is supported."
    ))
}

/// Runtime modes this host cannot run for a provider. `auto` is not a
/// Workbench runtime mode at all; providers without a full-access path also
/// limit `full-access`.
fn provider_runtime_mode_limits(payload: &Value) -> Result<Value, String> {
    let instance = payload
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "instanceId required".to_string())?;
    if !crate::provider::providers()
        .iter()
        .any(|provider| provider.id == instance)
    {
        return Err(format!("Unknown provider instance: {instance}"));
    }
    let mut limits = vec![json!({ "mode": "auto", "reason": "settings" })];
    if !crate::provider::supports_full_access(instance) {
        limits.push(json!({ "mode": "full-access", "reason": "settings" }));
    }
    Ok(json!({ "limits": limits }))
}

fn server_update_provider(payload: &Value) -> Result<Value, String> {
    let provider_kind = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| "provider required".to_string())?;
    let provider = crate::provider::providers()
        .into_iter()
        .find(|candidate| candidate.id == provider_kind)
        .ok_or_else(|| {
            format!("Provider update failed for {provider_kind}: unknown provider")
        })?;
    if provider.available {
        return Ok(refresh_providers_value());
    }
    Err(format!(
        "Provider update failed for {}: {} is not installed on this host; install `{}` manually",
        provider.id, provider.label, provider.command
    ))
}

async fn get_npm_release(payload: &Value) -> Result<Value, String> {
    let spec = payload
        .get("spec")
        .and_then(Value::as_str)
        .unwrap_or("latest")
        .trim()
        .to_string();
    let valid = spec == "latest"
        || spec == "nightly"
        || {
            let base = spec.split('-').next().unwrap_or(&spec);
            let parts: Vec<&str> = base.split('.').collect();
            parts.len() == 3
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        };
    if !valid {
        return Err(format!("invalid spec: {spec}"));
    }

    // `npm view` honours the user's configured registry, so prefer it when npm is installed.
    if let Some(npm) = npm_program() {
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            tokio::process::Command::new(&npm)
                .args([
                    "view",
                    "--global",
                    "--json",
                    &format!("t3@{spec}"),
                    "version",
                    "t3code",
                ])
                .stdin(std::process::Stdio::null())
                .output(),
        )
        .await;
        match output {
            Ok(Ok(output)) if output.status.success() => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                return npm_manifest_value(&spec, stdout.trim())
                    .ok_or_else(|| "npm returned invalid release metadata".to_string());
            }
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if let Ok(error) = serde_json::from_str::<Value>(stdout.trim())
                    && error.pointer("/error/code").and_then(Value::as_str) == Some("E404")
                {
                    return Ok(Value::Null);
                }
                return Err("npm could not read release metadata".to_string());
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Ok(Err(error)) => return Err(format!("npm could not complete the lookup: {error}")),
            Err(_) => return Err("npm lookup timed out".to_string()),
        }
    }

    let url = format!("https://registry.npmjs.org/t3/{spec}");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| error.to_string())?;
    match client.get(&url).send().await {
        Ok(response) if response.status().is_success() => {
            let text = response.text().await.map_err(|error| error.to_string())?;
            npm_manifest_value(&spec, text.trim())
                .ok_or_else(|| "npm returned invalid release metadata".to_string())
        }
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => Ok(Value::Null),
        _ => Err("the public npm registry could not be reached".to_string()),
    }
}

fn npm_program() -> Option<String> {
    for variable in ["T3_NPM_BIN", "WORKBENCH_NPM_BIN"] {
        if let Some(program) = std::env::var_os(variable)
            && !program.is_empty()
        {
            return Some(program.to_string_lossy().into_owned());
        }
    }
    Some("npm".to_string())
}

/// Parse npm's object/array/bare-version manifests and lift `t3code.databaseMigration`.
fn npm_manifest_value(spec: &str, text: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(text).ok()?;
    let manifest = match parsed {
        Value::String(version) => return Some(json!({ "version": version })),
        Value::Array(items) => items.into_iter().next()?,
        other => other,
    };
    let version = manifest.get("version")?.as_str()?.to_string();
    if spec != "latest" && spec != "nightly" && version != spec {
        return None;
    }
    let mut value = json!({ "version": version });
    if let Some(migration) = manifest
        .pointer("/t3code/databaseMigration")
        .and_then(Value::as_i64)
    {
        value["databaseMigration"] = json!(migration);
    }
    Some(value)
}

fn prepare_triage(app: &App, payload: &Value) -> Result<Value, String> {
    let descriptor = crate::auth::environment_descriptor_value(&app.store);
    let platform = &descriptor["platform"];
    let providers: Vec<String> = crate::provider::providers()
        .iter()
        .map(|p| {
            format!(
                "- {} ({}) — {}",
                p.label,
                p.id,
                if p.available { "available" } else { "unavailable" }
            )
        })
        .collect();
    let projects = app.store.projects().map_err(|e| e.to_string())?.len();
    let active = app.store.threads(false).map_err(|e| e.to_string())?.len();
    let archived = app.store.threads(true).map_err(|e| e.to_string())?.len();
    let client_kind = payload
        .get("client")
        .and_then(|c| c.get("clientKind"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let prompt = format!(
        "Please triage this Workbench environment and suggest next steps.\n\n\
         Environment: {} ({})\nPlatform: {} {}\nServer version: {}\n\
         Client kind: {}\nProjects: {}\nThreads: {} active, {} archived\n\
         Providers:\n{}\n\n\
         Summarize likely failure modes from this context and ask for any missing details.",
        descriptor["label"].as_str().unwrap_or("Workbench"),
        descriptor["environmentId"].as_str().unwrap_or("local"),
        platform["os"].as_str().unwrap_or("unknown"),
        platform["arch"].as_str().unwrap_or("other"),
        env!("CARGO_PKG_VERSION"),
        client_kind,
        projects,
        active,
        archived,
        providers.join("\n"),
    );
    Ok(json!({ "prompt": prompt }))
}

fn auth_access_snapshot(app: &App, principal: Principal) -> Result<Value, String> {
    let pairings = app
        .auth
        .devices
        .list_pairings()
        .map_err(|error| error.to_string())?;
    let links: Vec<Value> = pairings
        .iter()
        .map(|pairing| {
            let scopes = crate::auth::scopes_for(pairing.access);
            let mut link = json!({
                "id": pairing.id.to_string(),
                "scopes": scopes,
                "permissions": scopes,
                "subject": if pairing.label.trim().is_empty() {
                    format!("pairing-{}", pairing.id)
                } else {
                    pairing.label.clone()
                },
                "createdAt": iso_utc(pairing.expires_at - 600),
                "expiresAt": iso_utc(pairing.expires_at),
            });
            if !pairing.label.trim().is_empty() {
                link["label"] = json!(pairing.label);
            }
            link
        })
        .collect();
    let sessions = app
        .auth
        .devices
        .list()
        .map_err(|error| error.to_string())?;
    let clients: Vec<Value> = sessions
        .iter()
        .map(|device| {
            let scopes = crate::auth::scopes_for(device.access);
            json!({
                "sessionId": device.id.to_string(),
                "subject": if device.label.trim().is_empty() {
                    format!("device-{}", device.id)
                } else {
                    device.label.clone()
                },
                "scopes": scopes,
                "permissions": scopes,
                "method": "bearer-access-token",
                "client": { "deviceType": "unknown" },
                "issuedAt": iso_utc(device.created_at),
                "expiresAt": iso_utc(device.last_seen_at + crate::devices::SESSION_SECONDS),
                "lastConnectedAt": iso_utc(device.last_seen_at),
                "connected": false,
                "current": principal.device_id() == Some(device.id),
            })
        })
        .collect();
    Ok(json!({
        "pairingLinks": links,
        "clientSessions": clients,
    }))
}

async fn auth_access_stream(
    app: &App,
    principal: Principal,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let mut revision = 0i64;
    let mut last = auth_access_snapshot(app, principal)?.to_string();
    let event = json!({
        "version": 1,
        "revision": revision,
        "type": "snapshot",
        "payload": serde_json::from_str::<Value>(&last).map_err(|e| e.to_string())?,
    });
    tx.send(chunk_frame(id, vec![event]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let current = auth_access_snapshot(app, principal)?.to_string();
        if current == last {
            continue;
        }
        last = current;
        revision += 1;
        let event = json!({
            "version": 1,
            "revision": revision,
            "type": "snapshot",
            "payload": serde_json::from_str::<Value>(&last).map_err(|e| e.to_string())?,
        });
        tx.send(chunk_frame(id, vec![event]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
}

fn require_github(list: &ForgeList) -> Result<(), String> {
    if list.kind != "github" {
        return Err(format!(
            "unsupported provider for this action: {}",
            list.kind
        ));
    }
    Ok(())
}

/// Refresh subscribers hear about a successful PR mutation with reason
/// `mutation`, upstream-style (`invalidatedByMutation`).
fn emit_pr_mutation(
    app: &App,
    project: &crate::store::Project,
    list: &ForgeList,
    pr: &crate::forge::PullRequest,
) {
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(project.id, &list.host, &list.repository, pr.number)),
        "mutation",
    );
}

/// Resolve a comment/update/action target: full refs resolve directly
/// (any state); refs without a repository fall back to the listed-row
/// lookup (open rows), as before.
struct PrWriteTarget {
    project: crate::store::Project,
    kind: String,
    host: String,
    repository: String,
    number: i64,
}

async fn pr_write_target(app: &App, payload: &Value) -> Result<PrWriteTarget, String> {
    if payload.get("repository").is_some() {
        let resolved = resolve_ref(app, payload).await?;
        return Ok(PrWriteTarget {
            project: resolved.project,
            kind: resolved.identity.kind,
            host: resolved.identity.host,
            repository: resolved.repository,
            number: resolved.number,
        });
    }
    let (project, list, pr) = find_pr(app, payload).await?;
    Ok(PrWriteTarget {
        project,
        kind: list.kind,
        host: list.host,
        repository: list.repository,
        number: pr.number,
    })
}

async fn pull_requests_comment(app: &App, payload: &Value) -> Result<Value, String> {
    let target = pr_write_target(app, payload).await?;
    let body = payload_str(payload, "body")?;
    let cwd = std::path::Path::new(&target.project.path);
    match target.kind.as_str() {
        "cursor-origin" => {
            let (_project, list, pr) = find_pr(app, payload).await?;
            let repo = cursor_origin_repo_from_list(&list);
            crate::cursor_origin::comment(cwd, &repo, pr.number, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "github" => {
            crate::forge::pr_comment(cwd, target.number, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "gitlab" | "forgejo" => {
            let Some(repo) = crate::extra_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no GitLab/Forgejo repository detected".to_string());
            };
            crate::extra_forges::comment_review(&repo, target.number, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "bitbucket" => {
            let Some(repo) = crate::more_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no Bitbucket repository detected".to_string());
            };
            crate::more_forges::comment_review(&repo, target.number, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        other => return Err(format!("unsupported provider for this action: {other}")),
    }
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            target.project.id,
            &target.host,
            &target.repository,
            target.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

async fn pull_requests_update(app: &App, payload: &Value) -> Result<Value, String> {
    if payload.get("maintainerCanModify").is_some_and(|v| !v.is_null()) {
        return Err("maintainerCanModify is not supported".to_string());
    }
    let title = payload.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
    let body = payload.get("body").and_then(Value::as_str);
    if title.is_none() && body.is_none() {
        return Err("nothing to update".to_string());
    }
    let target = pr_write_target(app, payload).await?;
    let cwd = std::path::Path::new(&target.project.path);
    match target.kind.as_str() {
        "cursor-origin" => {
            let (_project, list, pr) = find_pr(app, payload).await?;
            let repo = cursor_origin_repo_from_list(&list);
            crate::cursor_origin::update(cwd, &repo, pr.number, title, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "github" => {
            crate::forge::pr_update(cwd, target.number, title, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "gitlab" | "forgejo" => {
            let Some(repo) = crate::extra_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no GitLab/Forgejo repository detected".to_string());
            };
            crate::extra_forges::update_review(&repo, target.number, title, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        "bitbucket" | "azure-devops" => {
            let Some(repo) = crate::more_forges::detect(cwd)
                .await
                .map_err(|error| format!("{error:#}"))?
            else {
                return Err("no Bitbucket/Azure repository detected".to_string());
            };
            crate::more_forges::update_review(&repo, target.number, title, body)
                .await
                .map_err(|error| format!("{error:#}"))?;
        }
        other => return Err(format!("unsupported provider for this action: {other}")),
    }
    emit_pr_refresh(
        app,
        Some(pr_refresh_scope(
            target.project.id,
            &target.host,
            &target.repository,
            target.number,
        )),
        "mutation",
    );
    Ok(Value::Null)
}

async fn pull_requests_set_labels(app: &App, payload: &Value) -> Result<Value, String> {
    let (project, list, pr) = find_pr(app, payload).await?;
    require_github(&list)?;
    let labels = payload_strings(payload, "labels");
    if labels.is_empty() {
        return Err("labels required".to_string());
    }
    let applied = payload.get("applied") == Some(&Value::Bool(true));
    crate::forge::pr_set_labels(std::path::Path::new(&project.path), pr.number, &labels, applied)
        .await
        .map_err(|error| format!("{error:#}"))?;
    emit_pr_mutation(app, &project, &list, &pr);
    Ok(Value::Null)
}

async fn pull_requests_request_reviewers(app: &App, payload: &Value) -> Result<Value, String> {
    let (project, list, pr) = find_pr(app, payload).await?;
    require_github(&list)?;
    let reviewers: Vec<String> = payload
        .get("reviewers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if reviewers.is_empty() {
        return Err("reviewers required".to_string());
    }
    let requested = payload.get("requested") == Some(&Value::Bool(true));
    crate::forge::pr_request_reviewers(
        std::path::Path::new(&project.path),
        pr.number,
        &reviewers,
        requested,
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    emit_pr_mutation(app, &project, &list, &pr);
    Ok(Value::Null)
}

async fn vcs_branch_stream(
    app: &App,
    payload: &Value,
    id: &Value,
    tx: &mpsc::Sender<String>,
) -> Result<(), String> {
    let cwd = payload_str(payload, "cwd")?.to_string();
    let root = std::path::Path::new(&cwd);
    let mut last = branch_status_value(root).await;
    tx.send(chunk_frame(id, vec![last.clone()]))
        .await
        .map_err(|_| "connection closed".to_string())?;
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = tick.tick() => {}
        }
        let current = branch_status_value(root).await;
        if current == last {
            continue;
        }
        last = current;
        tx.send(chunk_frame(id, vec![last.clone()]))
            .await
            .map_err(|_| "connection closed".to_string())?;
    }
}

async fn branch_status_value(root: &std::path::Path) -> Value {
    match crate::workspace::status_detail(root).await {
        Ok(detail) => json!({
            "refName": detail.ref_name,
            "isRepo": detail.is_repo,
        }),
        Err(_) => json!({ "refName": null, "isRepo": false }),
    }
}

fn selection_parts(selection: &Value) -> (String, Option<String>) {
    let provider = provider_alias(
        selection
            .get("instanceId")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let mut model = selection
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if let Some(options) = selection.get("options").and_then(Value::as_array) {
        for option in options {
            if option.get("id").and_then(Value::as_str) == Some("reasoningEffort")
                && let Some(value) = option.get("value").and_then(Value::as_str)
                && !value.trim().is_empty()
                && !model.contains('#')
            {
                model = format!("{model}#{}", value.trim());
            }
        }
    }
    (provider, (!model.is_empty()).then_some(model))
}

fn command_thread_id(payload: &Value) -> Result<i64, String> {
    parse_id(payload.get("threadId")).ok_or_else(|| "threadId required".to_string())
}

async fn sequence_for(app: &App, principal: Principal, thread_id: i64) -> i64 {
    view_snapshot(app, thread_id, principal)
        .map(|snapshot| snapshot_sequence(&snapshot))
        .unwrap_or(0)
}

/// `orchestration.dispatchCommand` subset. Commands without a store
/// analogue fail with a defect naming the command, rather than
/// pretending to apply. Client-minted thread/message ids are accepted
/// and ignored (ours are store-assigned numeric ids).
async fn dispatch_command(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    let command = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let err = |msg: &str| msg.to_string();
    match command {
        "thread.create" => {
            let project_id =
                parse_id(payload.get("projectId")).ok_or_else(|| err("projectId required"))?;
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| err("title required"))?
                .to_string();
            let selection = payload.get("modelSelection").cloned().unwrap_or(Value::Null);
            let (provider, model) = selection_parts(&selection);
            if provider.is_empty() {
                return Err(err("modelSelection.instanceId required"));
            }
            let writable =
                payload.get("runtimeMode").and_then(Value::as_str) != Some("approval-required");
            let settings = Settings {
                title,
                provider,
                model,
                effort: None,
                writable,
            };
            let thread = if let Some(path) = payload
                .get("worktreePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
            {
                let validated = settings.validate().map_err(|e| e.message().to_string())?;
                app.store
                    .add_thread(project_id, path, &validated)
                    .map_err(|e| e.to_string())?
            } else {
                let branch = payload
                    .get("branch")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map(str::to_string);
                app.add_thread(NewThread {
                    project_id,
                    branch,
                    settings,
                })
                .await
                .map_err(|e| e.message().to_string())?
            };
            Ok(json!({ "sequence": sequence_for(app, principal, thread.id).await }))
        }
        "thread.archive" | "thread.unarchive" => {
            let id = command_thread_id(payload)?;
            app.archive(id, command == "thread.archive")
                .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.pin" | "thread.unpin" => {
            let id = command_thread_id(payload)?;
            app.pin(id, command == "thread.pin")
                .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.snooze" => {
            let id = command_thread_id(payload)?;
            let until_raw = payload
                .get("snoozedUntil")
                .and_then(Value::as_str)
                .ok_or_else(|| "snoozedUntil required".to_string())?;
            let until_millis = crate::import_t3::parse_iso8601(until_raw)
                .ok_or_else(|| "invalid snoozedUntil".to_string())?
                * 1000;
            app.store
                .snooze_thread(id, until_millis)
                .map_err(|e| e.to_string())?;
            let _ = app.updates.send(id);
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.unsnooze" => {
            let id = command_thread_id(payload)?;
            app.store
                .unsnooze_thread(id)
                .map_err(|e| e.to_string())?;
            let _ = app.updates.send(id);
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.stop" => {
            let id = command_thread_id(payload)?;
            match app.cancel(id).await {
                Ok(()) => {}
                Err(error) if error.message() == "No run is active" => {}
                Err(error) => return Err(error.message().to_string()),
            }
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.metadata.update" => {
            for field in [
                "branch",
                "worktreePath",
                "regenerateTitle",
                "continuation",
                "expectedEmpty",
                "limitRecovery",
                "linkedPullRequest",
            ] {
                if payload.get(field).is_some_and(|v| !v.is_null()) {
                    return Err(format!("unsupported command field: {field}"));
                }
            }
            let id = command_thread_id(payload)?;
            let Some(title) = payload
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            else {
                return Ok(json!({ "sequence": sequence_for(app, principal, id).await }));
            };
            let thread = app
                .store
                .thread(id)
                .ok()
                .flatten()
                .ok_or_else(|| "Thread not found".to_string())?;
            app.update_thread(
                id,
                Settings {
                    title: title.to_string(),
                    provider: thread.provider,
                    model: thread.model,
                    effort: None,
                    writable: thread.writable,
                },
            )
            .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.runtime-mode.set" => {
            let id = command_thread_id(payload)?;
            let thread = app
                .store
                .thread(id)
                .ok()
                .flatten()
                .ok_or_else(|| "Thread not found".to_string())?;
            let writable =
                payload.get("runtimeMode").and_then(Value::as_str) != Some("approval-required");
            app.update_thread(
                id,
                Settings {
                    title: thread.title,
                    provider: thread.provider,
                    model: thread.model,
                    effort: None,
                    writable,
                },
            )
            .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "thread.model-selection.set" | "provider.switch" => {
            let id = command_thread_id(payload)?;
            let thread = app
                .store
                .thread(id)
                .ok()
                .flatten()
                .ok_or_else(|| "Thread not found".to_string())?;
            let selection = payload.get("modelSelection").cloned().unwrap_or(Value::Null);
            let (provider, model) = selection_parts(&selection);
            if provider.is_empty() {
                return Err(err("modelSelection.instanceId required"));
            }
            app.update_thread(
                id,
                Settings {
                    title: thread.title,
                    provider,
                    model,
                    effort: None,
                    writable: thread.writable,
                },
            )
            .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "message.dispatch" => {
            let id = command_thread_id(payload)?;
            if payload.get("guestMessageId").is_some_and(|v| !v.is_null()) {
                return Err(err("unsupported command field: guestMessageId"));
            }
            if payload
                .get("attachments")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty())
            {
                return Err(err("unsupported command field: attachments"));
            }
            let mode = payload
                .get("dispatchMode")
                .and_then(|m| m.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match mode {
                "" | "start_immediately" | "queue_after_active" => {}
                other => return Err(format!("unsupported dispatchMode: {other}")),
            }
            if let Some(selection) = payload.get("modelSelection") {
                let thread = app
                    .store
                    .thread(id)
                    .ok()
                    .flatten()
                    .ok_or_else(|| "Thread not found".to_string())?;
                let (provider, model) = selection_parts(selection);
                if !provider.is_empty() {
                    app.update_thread(
                        id,
                        Settings {
                            title: thread.title,
                            provider,
                            model,
                            effort: None,
                            writable: thread.writable,
                        },
                    )
                    .map_err(|e| e.message().to_string())?;
                }
            }
            let text = payload
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| err("text required"))?
                .to_string();
            let steer = payload
                .get("followUpBehavior")
                .and_then(Value::as_str)
                == Some("steer");
            app.send_with_follow_up(id, text, steer)
                .await
                .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        "runtime-request.respond" => {
            let id = command_thread_id(payload)?;
            if payload.get("feedback").is_some_and(|v| !v.is_null())
                || payload.get("answers").is_some_and(|v| !v.is_null())
            {
                return Err(err("unsupported runtime-request.respond fields: feedback/answers"));
            }
            let decision = payload
                .get("decision")
                .and_then(Value::as_str)
                .ok_or_else(|| err("decision required"))?;
            let approved = match decision {
                "accept" | "acceptForSession" | "acceptAlways" => true,
                "decline" | "cancel" => false,
                other => return Err(format!("unsupported decision: {other}")),
            };
            let bare = payload
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let snapshot = view_snapshot(app, id, principal)
                .map_err(|e| e.message().to_string())?;
            let full = snapshot
                .approvals
                .iter()
                .map(|a| a.request_id.clone())
                .find(|rid| rid == &bare || rid.rsplit(':').next() == Some(bare.as_str()))
                .ok_or_else(|| "The request is no longer pending".to_string())?;
            app.decide(
                id,
                crate::provider::ApprovalDecision {
                    request_id: full,
                    approved,
                },
            )
            .map_err(|e| e.message().to_string())?;
            Ok(json!({ "sequence": sequence_for(app, principal, id).await }))
        }
        other => Err(format!("unsupported command: {other}")),
    }
}

fn provider_alias(instance: &str) -> String {
    match instance.trim().to_ascii_lowercase().as_str() {
        "claude-code" | "claudecode" => "claude".to_string(),
        other => other.to_string(),
    }
}

async fn launch_thread(
    app: &App,
    principal: Principal,
    payload: &Value,
) -> Result<Value, String> {
    // Resumed launch: an existing threadId wins, as upstream.
    if let Some(thread_id) = parse_id(payload.get("threadId"))
        && app.store.thread(thread_id).ok().flatten().is_some()
    {
        let snapshot = view_snapshot(app, thread_id, principal)
            .map_err(|error| error.message().to_string())?;
        let path = project_path(app, &snapshot);
        let range = 0..snapshot.messages.len();
        return Ok(json!({
            "threadId": thread_id.to_string(),
            "projection": projection(&snapshot, path.as_deref(), range),
            "resumed": true,
            "sequence": snapshot_sequence(&snapshot),
        }));
    }

    let project_id =
        parse_id(payload.get("projectId")).ok_or_else(|| "projectId required".to_string())?;
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .ok_or_else(|| "title required".to_string())?
        .to_string();
    let selection = payload.get("modelSelection").cloned().unwrap_or(Value::Null);
    let (provider, model) = selection_parts(&selection);
    if provider.is_empty() {
        return Err("modelSelection.instanceId required".to_string());
    }
    let model = model.unwrap_or_default();
    let writable = payload.get("runtimeMode").and_then(Value::as_str) != Some("approval-required");
    let settings = Settings {
        title,
        provider,
        model: (!model.is_empty()).then_some(model),
        effort: None,
        writable,
    };
    let strategy = payload.get("workspaceStrategy").cloned().unwrap_or(Value::Null);
    let strategy_type = strategy.get("type").and_then(Value::as_str).unwrap_or("");
    let thread = match strategy_type {
        "root" => {
            let branch = strategy
                .get("branch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_string);
            app.add_thread(NewThread {
                project_id,
                branch,
                settings,
            })
            .await
            .map_err(|error| error.message().to_string())?
        }
        "existing_worktree" => {
            let cwd = strategy
                .get("worktreePath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .ok_or_else(|| "worktreePath required".to_string())?
                .to_string();
            let validated = settings.validate().map_err(|e| e.message().to_string())?;
            app.store
                .add_thread(project_id, &cwd, &validated)
                .map_err(|error| error.to_string())?
        }
        "worktree" => {
            let branch = strategy
                .get("branch")
                .and_then(Value::as_str)
                .or_else(|| strategy.get("baseRef").and_then(Value::as_str))
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_string);
            app.add_thread(NewThread {
                project_id,
                branch,
                settings,
            })
            .await
            .map_err(|error| error.message().to_string())?
        }
        other => return Err(format!("unsupported workspaceStrategy: {other}")),
    };

    if let Some(text) = payload
        .get("initialMessage")
        .and_then(|message| message.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        app.send(thread.id, text.to_string())
            .await
            .map_err(|error| error.message().to_string())?;
    }

    let snapshot = view_snapshot(app, thread.id, principal)
        .map_err(|error| error.message().to_string())?;
    let path = project_path(app, &snapshot);
    let range = 0..snapshot.messages.len();
    Ok(json!({
        "threadId": thread.id.to_string(),
        "projection": projection(&snapshot, path.as_deref(), range),
        "resumed": false,
        "sequence": snapshot_sequence(&snapshot),
    }))
}

#[cfg(test)]
#[test]
fn peer_links_store_round_trips_and_removes() {
    let store = crate::store::Store::open(std::path::Path::new(":memory:")).unwrap();
    assert!(peer_links_records(&store).is_empty());
    let vps = json!({"environmentId":"peer-1","label":"VPS","host":"https://peer.example","paired":false,"linkedAt":1});
    save_peer_links_records(&store, std::slice::from_ref(&vps)).unwrap();
    assert_eq!(peer_links_records(&store), vec![vps.clone()]);
    let laptop = json!({"environmentId":"peer-2","label":"Laptop","host":"https://two.example","paired":false,"linkedAt":2});
    let mut both = peer_links_records(&store);
    both.push(laptop);
    save_peer_links_records(&store, &both).unwrap();
    assert_eq!(peer_links_records(&store).len(), 2);
    save_peer_links_records(&store, &[]).unwrap();
    assert!(peer_links_records(&store).is_empty());
}

#[cfg(test)]
#[test]
fn peer_pairing_request_names_the_link_access() {
    let body = peer_pairing_request("VPS", "read-write");
    assert_eq!(body["clientLabel"], json!("VPS"));
    assert_eq!(body["link"]["access"], json!("read-write"));
    assert_eq!(body["scopes"], json!([]));
}

#[cfg(test)]
#[test]
fn peer_pairing_credential_reads_answers_and_refusals() {
    let ok = peer_pairing_credential(200, r#"{"credential":"abc123","expiresAt":"2027-01-01T00:00:00Z"}"#);
    assert_eq!(ok, Ok(("abc123".to_string(), Some("2027-01-01T00:00:00Z".to_string()))));
    let refused = peer_pairing_credential(403, "{}");
    assert!(refused.unwrap_err().contains("refused the pairing code (403)"));
    let empty = peer_pairing_credential(200, r#"{"credential":"  "}"#);
    assert!(empty.unwrap_err().contains("no credential"));
    let not_json = peer_pairing_credential(200, "<html>");
    assert!(not_json.unwrap_err().contains("not JSON"));
}
