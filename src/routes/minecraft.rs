//! Minecraft player list endpoint - port of `src/routes/minecraft.ts`.

use std::collections::HashMap;

use axum::extract::{Query, State};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::log_error;
use crate::minecraft::{self, PingResult};
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new().route("/minecraft/players", get(players))
}

async fn players(
    State(_state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let (Some(id), Some(host), Some(port)) =
        (query.get("id"), query.get("host"), query.get("port"))
    else {
        return Ok(Json(json!({
            "error": "Container ID, host, and port are required.",
            "players": [], "maxPlayers": 0, "onlinePlayers": 0,
            "description": "", "version": "", "online": false,
        })));
    };

    fsops::require_container_id(id)?;
    let port: u16 = port
        .parse()
        .map_err(|_| ApiError::bad("Port must be a valid number."))?;

    match minecraft::ping(host, port, 5000).await {
        Ok(result) => Ok(Json(serde_json::to_value(result).unwrap_or(Value::Null))),
        Err(failure) if failure.transient => {
            // Server starting, port not bound yet, no players - not an error.
            Ok(Json(
                serde_json::to_value(PingResult::offline()).unwrap_or(Value::Null),
            ))
        }
        Err(failure) => {
            log_error!(
                "Error fetching players for container {id}: {}",
                failure.message
            );
            Ok(Json(json!({
                "error": format!("Failed to fetch players: {}", failure.message),
                "players": [], "maxPlayers": 0, "onlinePlayers": 0,
                "description": "", "version": "", "online": false,
            })))
        }
    }
}
