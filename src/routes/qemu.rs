//! Experimental QEMU node endpoints: disk pool and virtual machines.

use axum::extract::{Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::Value;

use crate::error::ApiResult;
use crate::qemu;
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/qemu/info", get(info))
        .route("/qemu/pool", get(pool))
        .route("/qemu/pool/create", post(pool_create))
        .route("/qemu/pool/resize", post(pool_resize))
        .route("/qemu/pool/disk", delete(pool_delete))
        .route("/qemu/vms", get(vms))
        .route("/qemu/vms/create", post(vm_create))
        .route("/qemu/vms/action", post(vm_action))
        .route("/qemu/vms", delete(vm_delete))
        .route("/qemu/vms/logs", get(vm_logs))
}

async fn info(State(state): State<SharedState>) -> Json<Value> {
    Json(qemu::info(&state.cfg))
}

async fn pool(State(state): State<SharedState>) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::pool(&state.cfg)?))
}

async fn pool_create(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::pool_create(&state.cfg, &body)?))
}

async fn pool_resize(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::pool_resize(&state.cfg, &body)?))
}

async fn pool_delete(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::pool_delete(&state.cfg, &body)?))
}

async fn vms(State(state): State<SharedState>) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::vms(&state.cfg)?))
}

async fn vm_create(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::vm_create(&state.cfg, &body)?))
}

async fn vm_action(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::vm_action(&state.cfg, &body)?))
}

async fn vm_delete(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    Ok(Json(qemu::vm_delete(&state.cfg, &body)?))
}

async fn vm_logs(
    State(state): State<SharedState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query.get("id").map(String::as_str).unwrap_or("");
    Ok(Json(qemu::vm_logs(&state.cfg, id)?))
}

