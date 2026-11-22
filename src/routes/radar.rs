//! Radar scan endpoints - port of `src/routes/radar.ts`.

use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::log_error;
use crate::radar::{self, RadarScript, ZipOptions};
use crate::state::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/radar/scan", post(scan))
        .route("/radar/zip", post(zip))
}

async fn scan(State(state): State<SharedState>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Container ID and script are required."))?;
    fsops::require_container_id(id)?;
    let script_value = body
        .get("script")
        .ok_or_else(|| ApiError::bad("Container ID and script are required."))?;
    let script: RadarScript = serde_json::from_value(script_value.clone())
        .map_err(|e| ApiError::bad(format!("Invalid radar script: {e}")))?;

    let data_dir = state.cfg.data_dir.clone();
    let id_owned = id.to_string();
    let results =
        tokio::task::spawn_blocking(move || radar::scan_volume(&data_dir, &id_owned, &script))
            .await
            .map_err(|e| ApiError::internal(format!("scan task failed: {e}")))?
            .map_err(|err| {
                log_error!("Error scanning container: {err}");
                ApiError::internal(format!("Failed to scan container: {err}"))
            })?;

    Ok(Json(json!({
        "success": true,
        "message": format!("Scan completed for container {id}"),
        "results": results,
    })))
}

const FOLDER_PATTERN: fn(&str) -> bool = |value: &str| {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
};

async fn zip(State(state): State<SharedState>, Json(body): Json<Value>) -> ApiResult<Response> {
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(id)?;

    let mut include: Vec<String> = Vec::new();
    if let Some(value) = body.get("include") {
        let Some(items) = value.as_array() else {
            return Err(ApiError::bad("Invalid include list."));
        };
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(ApiError::bad("Invalid include list."));
            };
            if !FOLDER_PATTERN(text) {
                return Err(ApiError::bad("Invalid include list."));
            }
            include.push(text.to_string());
        }
    }

    let mut exclude: Vec<String> = Vec::new();
    if let Some(value) = body.get("exclude") {
        let Some(items) = value.as_array() else {
            return Err(ApiError::bad("Invalid exclude list."));
        };
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(ApiError::bad("Invalid exclude list."));
            };
            if !FOLDER_PATTERN(text) {
                return Err(ApiError::bad("Invalid exclude list."));
            }
            exclude.push(text.to_string());
        }
    }

    let max_file_size_mb = match body.get("maxFileSizeMb") {
        Some(Value::Number(number)) => {
            let value = number.as_u64().unwrap_or(8);
            if !(1..=32).contains(&value) {
                return Err(ApiError::bad(
                    "maxFileSizeMb must be a number between 1 and 32.",
                ));
            }
            value
        }
        Some(_) => {
            return Err(ApiError::bad(
                "maxFileSizeMb must be a number between 1 and 32.",
            ))
        }
        None => 8,
    };

    let data_dir = state.cfg.data_dir.clone();
    let id_owned = id.to_string();
    let buffer = tokio::task::spawn_blocking(move || {
        radar::zip_scan_volume(
            &data_dir,
            &id_owned,
            ZipOptions {
                include,
                exclude,
                max_file_size_mb,
            },
        )
    })
    .await
    .map_err(|e| ApiError::internal(format!("zip task failed: {e}")))?
    .map_err(|err| {
        log_error!("Error zipping container: {err}");
        ApiError::internal(format!("Failed to zip container: {err}"))
    })?;

    let length = buffer.len();
    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/zip")],
        buffer,
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"scan-{id}.zip\""))
            .unwrap_or(HeaderValue::from_static("attachment")),
    );
    response.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string()).unwrap_or(HeaderValue::from_static("0")),
    );
    Ok(response)
}
