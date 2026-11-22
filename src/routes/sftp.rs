//! SFTP credential endpoints - port of `src/routes/sftp.ts`.

use axum::extract::State;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::log_error;
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/sftp/credentials", post(create))
        .route("/sftp/credentials", delete(revoke))
        .route("/sftp/status", get(status))
}

fn id_from(body: &Value) -> ApiResult<String> {
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(id)?;
    Ok(id.to_string())
}

async fn create(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = id_from(&body)?;
    match state.sftp.generate(&id).await {
        Ok(credential) => Ok(Json(
            serde_json::to_value(credential).unwrap_or(Value::Null),
        )),
        Err(err) => {
            log_error!("SFTP credential generation failed for {id}: {err}");
            Err(ApiError::internal(err.message().to_string()))
        }
    }
}

async fn revoke(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = id_from(&body)?;
    state.sftp.revoke_for_container(&id).await;
    Ok(Json(json!({ "message": "SFTP credentials revoked." })))
}

async fn status(State(state): State<SharedState>) -> Json<Value> {
    Json(json!({ "activeSessions": state.sftp.active_count() }))
}
