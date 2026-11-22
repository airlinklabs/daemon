//! WebSocket endpoints: console attach, live status, lifecycle events.
//!
//! Matches the Node daemon's protocol exactly:
//!   client -> {"event":"auth","args":["<key>"]}
//!   client -> {"event":"CMD","command":"list"}
//!   server -> raw console bytes (binary frames), or
//!             {"event":"state"|"stats"|"lifecycle", "data": ...}

use std::time::Duration;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};

use crate::fsops;
use crate::state::SharedState;
use crate::{log_debug, log_warn};

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/container/:id", get(console))
        .route("/containerstatus/:id", get(status))
        .route("/containerevents/:id", get(events))
}

pub async fn console(
    ws: WebSocketUpgrade,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Response {
    if !fsops::validate_container_id(&id) {
        return (StatusCode::BAD_REQUEST, "Invalid container ID").into_response();
    }
    ws.on_upgrade(move |socket| async move {
        if let Err(err) = console_loop(socket, state, id.clone()).await {
            log_debug!("Console socket for {id} closed: {err}");
        }
    })
}

pub async fn status(
    ws: WebSocketUpgrade,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Response {
    if !fsops::validate_container_id(&id) {
        return (StatusCode::BAD_REQUEST, "Invalid container ID").into_response();
    }
    ws.on_upgrade(move |socket| async move {
        let _ = status_loop(socket, state, id).await;
    })
}

pub async fn events(
    ws: WebSocketUpgrade,
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Response {
    if !fsops::validate_container_id(&id) {
        return (StatusCode::BAD_REQUEST, "Invalid container ID").into_response();
    }
    ws.on_upgrade(move |socket| async move {
        let _ = events_loop(socket, state, id).await;
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_message(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text).ok()
}

/// Wait for the `auth` frame before doing any work, with a 30s deadline.
async fn authenticate(socket: &mut WebSocket, key: &str, container_id: &str) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                let _ = socket
                    .send(Message::Text(json!({"error": "Authentication timeout"}).to_string()))
                    .await;
                let _ = socket.close().await;
                return false;
            }
            message = socket.recv() => {
                let Some(Ok(message)) = message else { return false };
                let text = match message {
                    Message::Text(text) => text,
                    Message::Binary(bytes) => String::from_utf8_lossy(&bytes).to_string(),
                    Message::Close(_) => return false,
                    _ => continue,
                };
                let Some(value) = parse_message(&text) else {
                    let _ = socket
                        .send(Message::Text(json!({"error": "Invalid JSON format"}).to_string()))
                        .await;
                    continue;
                };
                if value.get("event").and_then(|v| v.as_str()) == Some("auth") {
                    let provided = value
                        .get("args")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if constant_time_eq(provided.as_bytes(), key.as_bytes()) {
                        log_debug!("Client authenticated for container {container_id}");
                        return true;
                    }
                    let _ = socket
                        .send(Message::Text(json!({"error": "Authentication required"}).to_string()))
                        .await;
                    let _ = socket.close().await;
                    return false;
                }
            }
        }
    }
}

async fn handle_client_command(state: &SharedState, id: &str, text: &str) {
    let Some(value) = parse_message(text) else {
        return;
    };
    if value.get("event").and_then(|v| v.as_str()) != Some("CMD") {
        return;
    }
    if let Some(command) = value.get("command").and_then(|v| v.as_str()) {
        log_debug!("Command received for container {id}: {command}");
        state.docker.send_command(id, command).await;
    }
}

async fn console_loop(mut socket: WebSocket, state: SharedState, id: String) -> Result<(), String> {
    if !authenticate(&mut socket, &state.cfg.key, &id).await {
        return Ok(());
    }

    // Seed with the last 100 lines, then stream live output.
    let tail = state.docker.tail_logs(&id, 100).await;
    if !tail.is_empty()
        && socket
            .send(Message::Binary(tail.into_bytes()))
            .await
            .is_err()
    {
        return Ok(());
    }

    let stream = match state.docker.open_console_stream(&id).await {
        Ok(stream) => stream,
        Err(err) => {
            log_debug!("Attach skipped for container {id}: {err}");
            let _ = socket.close().await;
            return Ok(());
        }
    };
    tokio::pin!(stream);

    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => handle_client_command(&state, &id, &text).await,
                    Some(Ok(Message::Binary(bytes))) => {
                        let text = String::from_utf8_lossy(&bytes).to_string();
                        handle_client_command(&state, &id, &text).await;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
            chunk = stream.next() => {
                match chunk {
                    Some(bytes) => {
                        if socket.send(Message::Binary(bytes.to_vec())).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }
    Ok(())
}

async fn status_loop(mut socket: WebSocket, state: SharedState, id: String) -> Result<(), String> {
    if !authenticate(&mut socket, &state.cfg.key, &id).await {
        return Ok(());
    }

    let mut tick: u64 = 0;
    loop {
        // Immediate state, cached when the event stream has seen this container.
        let running = state
            .resolve_running(&id)
            .await
            .map(|(running, _)| running)
            .unwrap_or(false);
        let state_payload = json!({"event": "state", "data": {"running": running}});
        if socket
            .send(Message::Text(state_payload.to_string()))
            .await
            .is_err()
        {
            return Ok(());
        }

        if tick % 2 == 0 {
            if let Ok(Some(stats)) = state.docker.stats(&id).await {
                let payload = json!({"event": "stats", "data": stats});
                if socket
                    .send(Message::Text(payload.to_string()))
                    .await
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
        tick += 1;

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                    _ => {}
                }
            }
        }
    }
}

async fn events_loop(mut socket: WebSocket, state: SharedState, id: String) -> Result<(), String> {
    if !authenticate(&mut socket, &state.cfg.key, &id).await {
        return Ok(());
    }

    let mut rx = state.events.subscribe();
    loop {
        tokio::select! {
            event = rx.recv() => {
                match event {
                    Ok((container_id, event)) if container_id == id => {
                        let payload = json!({"event": "lifecycle", "data": event});
                        if socket
                            .send(Message::Text(payload.to_string()))
                            .await
                            .is_err()
                        {
                            return Ok(());
                        }
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        log_warn!("Event stream lagged {skipped} messages for {id}");
                    }
                    Err(_) => return Ok(()),
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return Ok(()),
                    _ => {}
                }
            }
        }
    }
}
