//! Health check and host statistics.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::state::SharedState;
use crate::stats;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/", get(index))
        .route("/stats", get(stats_handler))
        .route("/health", get(health))
}

async fn index(State(state): State<SharedState>) -> Json<serde_json::Value> {
    Json(json!({
        "versionFamily": 1,
        "versionRelease": format!("Airlinkd {}", state.cfg.version),
        "status": "Online",
        "remote": state.cfg.remote,
    }))
}

async fn stats_handler(State(state): State<SharedState>) -> Json<serde_json::Value> {
    let total = stats::history_snapshot();
    let uptime = stats::format_uptime(state.started_at.elapsed().as_secs());
    Json(json!({ "totalStats": total, "uptime": uptime }))
}

/// Lightweight readiness probe (auth required like every other route).
async fn health(State(state): State<SharedState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "uptimeSeconds": state.started_at.elapsed().as_secs(),
        "requests": state.requests(),
        "compatMode": state.cfg.compat.as_str(),
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
    }))
}
