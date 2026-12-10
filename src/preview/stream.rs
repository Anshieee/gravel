use std::{sync::atomic::Ordering::Relaxed, time::Instant};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Extension,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{FRAME_INTERVAL, Page, Tab, dimensions, normalize_url, page_zoom};
use crate::{auth::Principal, server::App};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StreamQuery {
    thread_id: i64,
    tab_id: String,
    interactive: Option<bool>,
    paused: Option<bool>,
}

pub(super) async fn upgrade(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<StreamQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    ws.max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |mut socket| async move {
            let Ok(tab) = app.previews.get(query.thread_id, &query.tab_id) else {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 4404,
                        reason: "tab closed".into(),
                    })))
                    .await;
                return;
            };
            if tab.page.lock().await.browser.is_none() {
                let _ = socket
                    .send(Message::Text(
                        json!({
                            "type":"unavailable", "message":"This tab runs in the desktop client"
                        })
                        .to_string()
                        .into(),
                    ))
                    .await;
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 4500,
                        reason: "desktop tab".into(),
                    })))
                    .await;
                return;
            }
            let can_operate = principal.operates() && query.interactive.unwrap_or(true);
            let id = tab.next_viewer.fetch_add(1, Relaxed);
            if can_operate {
                let _ = tab.control.compare_exchange(0, id, Relaxed, Relaxed);
            }
            let viewer = Viewer { tab: &tab, id };
            let _ = run(
                &app,
                viewer,
                socket,
                principal,
                can_operate,
                query.paused.unwrap_or(false),
            )
            .await;
        })
        .into_response()
}

struct Viewer<'a> {
    tab: &'a Tab,
    id: u64,
}

impl Drop for Viewer<'_> {
    fn drop(&mut self) {
        let _ = self
            .tab
            .control
            .compare_exchange(self.id, 0, Relaxed, Relaxed);
    }
}

async fn send_json(socket: &mut WebSocket, value: Value) -> Result<()> {
    socket.send(Message::Text(value.to_string().into())).await?;
    Ok(())
}

async fn run(
    app: &App,
    viewer: Viewer<'_>,
    mut socket: WebSocket,
    principal: Principal,
    can_operate: bool,
    mut paused: bool,
) -> Result<()> {
    let tab = viewer.tab;
    let mut tick = tokio::time::interval(FRAME_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut sent_frame = false;
    let mut old_owner = None;
    let mut generation = 0;
    let mut last_size = (0, 0);
    let mut last_state = Value::Null;
    let session_ended = app.auth.session_ended(principal);
    tokio::pin!(session_ended);
    loop {
        tokio::select! {
            _ = app.shutdown.cancelled() => return Ok(()),
            _ = &mut session_ended => return Ok(()),
            _ = tab.closed.cancelled() => {
                socket.send(Message::Close(Some(CloseFrame {
                    code:4404, reason:"tab closed".into(),
                }))).await?;
                return Ok(());
            }
            message = socket.recv() => {
                let Some(Ok(Message::Text(message))) = message else {
                    if matches!(message, Some(Ok(Message::Ping(_) | Message::Pong(_)))) {
                        continue;
                    }
                    return Ok(());
                };
                let Ok(message) = serde_json::from_str::<Value>(&message) else { continue };
                match message["type"].as_str() {
                    Some("ack") => sent_frame = false,
                    Some("pause") => paused = true,
                    Some("resume") => paused = false,
                    _ if !can_operate => {}
                    Some("takeControl") => {
                        tab.control.store(viewer.id, Relaxed);
                    }
                    Some("releaseControl") => {
                        let _ = tab.control.compare_exchange(viewer.id, 0, Relaxed, Relaxed);
                    }
                    _ if tab.control.load(Relaxed) == viewer.id => {
                        match apply_input(app, &viewer, &message).await {
                            Ok(Some(reply)) => send_json(&mut socket, reply).await?,
                            Ok(None) => {}
                            Err(error) => {
                                send_json(&mut socket, json!({"type":"inputError", "message":error.to_string()})).await?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                let owner = tab.control.load(Relaxed);
                if old_owner != Some(owner) {
                    generation += 1;
                    old_owner = Some(owner);
                    let controller = if owner == 0 { "unclaimed" }
                        else if viewer.id == owner { "you" } else { "another-viewer" };
                    send_json(&mut socket, json!({
                        "type":"control", "canOperate":can_operate, "controller":controller,
                        "generation":generation, "dialog":null
                    })).await?;
                }
                let (size, snapshot, frame) = {
                    let mut page = tab.page.lock().await;
                    let frame = if !paused && !sent_frame {
                        if page.last_frame.as_ref().is_none_or(|(captured, _)| captured.elapsed() >= FRAME_INTERVAL) {
                            if page.refresh_navigation().await? {
                                app.previews.update(tab, &mut page, "navigated", None);
                            }
                            let browser = page.browser.as_mut().context("tab closed")?;
                            let frame = browser.frame().await?;
                            page.last_frame = Some((Instant::now(), frame));
                        }
                        page.last_frame.as_ref().map(|(_, bytes)| bytes.clone())
                    } else {
                        None
                    };
                    let zoom = page_zoom(&page);
                    let size = ((f64::from(page.size.0) / zoom).round() as u32,
                        (f64::from(page.size.1) / zoom).round() as u32);
                    (size, page.snapshot.clone(), frame)
                };
                if last_size != size {
                    last_size = size;
                    send_json(&mut socket, json!({"type":"viewport", "width":size.0, "height":size.1})).await?;
                }
                if last_state != snapshot {
                    last_state = snapshot;
                    send_json(&mut socket, json!({"type":"state", "snapshot":last_state})).await?;
                }
                if let Some(frame) = frame {
                    socket.send(Message::Binary(frame)).await?;
                    sent_frame = true;
                }
            }
        }
    }
}

async fn apply_input(
    app: &App,
    viewer: &Viewer<'_>,
    input: &Value,
) -> Result<Option<Value>> {
    let tab = viewer.tab;
    let mut page = tab.page.lock().await;
    if tab.closed.is_cancelled() || tab.control.load(Relaxed) != viewer.id {
        return Ok(None);
    }
    match input["type"].as_str() {
        Some("navigate") => {
            let url = normalize_url(input["url"].as_str().context("url required")?)?;
            page.navigate(&url).await?;
            app.previews.update(tab, &mut page, "navigated", None);
        }
        Some("viewport" | "resize") => {
            let changed_setting = input["type"] == "viewport";
            let size = if changed_setting {
                super::viewport(&input["setting"])?
            } else {
                ensure!(
                    page.snapshot["viewport"]["_tag"] == "fill",
                    "Set the viewport to Fill to resize it automatically"
                );
                dimensions(input)?
            };
            let zoom = page_zoom(&page);
            page.viewer_size = Some(size);
            page.resize(size, zoom).await?;
            if changed_setting {
                page.snapshot["viewport"] = input["setting"].clone();
                app.previews.update(tab, &mut page, "resized", None);
            }
        }
        Some("history") => {
            let delta = input["delta"]
                .as_i64()
                .filter(|delta| matches!(delta, -1 | 1))
                .context("history delta must be -1 or 1")?;
            let browser = page.browser.as_mut().context("tab closed")?;
            let history = browser.call("Page.getNavigationHistory", json!({})).await?;
            let index = history["currentIndex"].as_i64().unwrap_or(0) + delta;
            if let Ok(index) = usize::try_from(index)
                && let Some(entry) = history["entries"].get(index)
            {
                browser
                    .call(
                        "Page.navigateToHistoryEntry",
                        json!({"entryId":entry["id"]}),
                    )
                    .await?;
                page.snapshot["navStatus"] =
                    json!({"_tag":"Loading", "url":entry["url"], "title":""});
                app.previews.update(tab, &mut page, "navigated", None);
            }
        }
        Some("reload" | "stopLoading") => {
            let browser = page.browser.as_mut().context("tab closed")?;
            if input["type"] == "reload" {
                browser
                    .call(
                        "Page.reload",
                        json!({"ignoreCache":input["ignoreCache"].as_bool().unwrap_or(false)}),
                    )
                    .await?;
                if page.snapshot["navStatus"]["_tag"] == "LoadFailed" {
                    page.snapshot["navStatus"]["_tag"] = json!("Loading");
                    app.previews.update(tab, &mut page, "navigated", None);
                }
            } else {
                browser.call("Page.stopLoading", json!({})).await?;
            }
        }
        Some("mouse" | "wheel" | "key" | "text") => dispatch(&mut page, input).await?,
        Some("clipboardRead") => {
            // Copy the browser's current selection through the server-side
            // Chromium clipboard to the controlling client.
            let browser = page.browser.as_mut().context("tab closed")?;
            let result = browser
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": "navigator.clipboard.readText()",
                        "awaitPromise": true,
                        "returnByValue": true,
                        "userGesture": true,
                    }),
                )
                .await?;
            let text = result
                .pointer("/result/value")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            return Ok(Some(json!({"type":"clipboard", "text":text})));
        }
        Some("clipboardWrite") => {
            let text = input["text"].as_str().context("text required")?;
            let encoded = serde_json::to_string(text)?;
            let browser = page.browser.as_mut().context("tab closed")?;
            browser
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": format!("navigator.clipboard.writeText({encoded})"),
                        "awaitPromise": true,
                        "returnByValue": true,
                        "userGesture": true,
                    }),
                )
                .await?;
        }
        _ => return Ok(None),
    }
    page.last_frame = None;
    Ok(None)
}

async fn dispatch(page: &mut Page, input: &Value) -> Result<()> {
    let modifier = input["modifiers"].as_u64().unwrap_or(0).min(15);
    let number = |key: &str| {
        input[key]
            .as_f64()
            .filter(|value| value.is_finite() && value.abs() <= 50_000.0)
            .with_context(|| format!("Invalid {key}"))
    };
    let (method, params) = match input["type"].as_str() {
        Some("mouse") => {
            let action = match input["action"].as_str() {
                Some("down") => "mousePressed",
                Some("move") => "mouseMoved",
                Some("up") => "mouseReleased",
                _ => bail!("Unknown mouse action"),
            };
            let button = input["button"]
                .as_str()
                .filter(|button| matches!(*button, "none" | "left" | "middle" | "right"))
                .context("Unknown mouse button")?;
            (
                "Input.dispatchMouseEvent",
                json!({
                    "type":action, "x":number("x")?, "y":number("y")?, "button":button,
                    "buttons":input["buttons"].as_u64().unwrap_or(0).min(7),
                    "clickCount":input["clickCount"].as_u64().unwrap_or(0).min(3), "modifiers":modifier
                }),
            )
        }
        Some("wheel") => (
            "Input.dispatchMouseEvent",
            json!({
                "type":"mouseWheel", "x":number("x")?, "y":number("y")?,
                "deltaX":number("deltaX")?, "deltaY":number("deltaY")?, "modifiers":modifier
            }),
        ),
        Some("key") => {
            let text = input["text"].as_str().unwrap_or("");
            let action = match input["action"].as_str() {
                Some("down") if text.is_empty() => "rawKeyDown",
                Some("down") => "keyDown",
                Some("up") => "keyUp",
                _ => bail!("Unknown key action"),
            };
            let key = input["key"].as_str().unwrap_or("");
            let code = input["code"].as_str().unwrap_or("");
            ensure!(
                key.len() <= 64 && code.len() <= 64 && text.len() <= 64,
                "Key event is too long"
            );
            (
                "Input.dispatchKeyEvent",
                json!({
                    "type":action, "key":key, "code":code, "modifiers":modifier, "text":text,
                    "windowsVirtualKeyCode":input["keyCode"].as_u64().unwrap_or(0).min(255)
                }),
            )
        }
        Some("text") => (
            "Input.insertText",
            json!({"text": input["text"].as_str().context("text required")?}),
        ),
        _ => bail!("Unrecognized browser input"),
    };
    page.browser
        .as_mut()
        .context("tab closed")?
        .call(method, params)
        .await?;
    Ok(())
}
