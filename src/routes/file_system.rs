//! File manager endpoints - port of `src/routes/fileSystem.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use base64::Engine;
use serde_json::{json, Value};

use crate::archive;
use crate::error::{ApiError, ApiResult};
use crate::fsops::{self, Entry, MAX_LIST_ENTRIES};
use crate::state::SharedState;
use crate::{log_debug, log_error};

const LIST_CACHE_TTL: Duration = Duration::from_millis(1000);

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/fs/list", get(list))
        .route("/fs/size", get(size))
        .route("/fs/info", get(info))
        .route("/fs/file/content", get(read_content).post(write_content))
        .route("/fs/download", get(download))
        .route("/fs/rm", delete(remove))
        .route("/fs/zip", post(zip))
        .route("/fs/unzip", post(unzip))
        .route("/fs/rename", post(rename))
        .route("/fs/upload", post(upload))
        .route("/fs/create-empty-file", post(create_empty))
        .route("/fs/append-file", post(append_file))
        .route("/fs/mkdir", post(mkdir))
}

fn body_string(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn require_id(body: &Value) -> ApiResult<String> {
    let id = body_string(body, "id")
        .ok_or_else(|| ApiError::bad("Container ID is required and must be a string."))?;
    fsops::require_container_id(&id)?;
    Ok(id)
}

fn require_query_id(query: &HashMap<String, String>) -> ApiResult<String> {
    let id = query
        .get("id")
        .cloned()
        .ok_or_else(|| ApiError::bad("Container ID is required and must be a string."))?;
    fsops::require_container_id(&id)?;
    Ok(id)
}

async fn list(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = require_query_id(&query)?;
    let relative = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let filter = query.get("filter").cloned().filter(|f| !f.is_empty());

    let cache_key = format!(
        "list|{id}|{relative}|{}",
        filter.clone().unwrap_or_default()
    );
    if let Some(cached) = state.cached_listing(&cache_key, LIST_CACHE_TTL) {
        return Ok(Json(cached));
    }

    let payload = tokio::task::spawn_blocking({
        let state = state.clone();
        let id = id.clone();
        let relative = relative.clone();
        let filter = filter.clone();
        move || build_listing(&state, &id, &relative, filter.as_deref())
    })
    .await
    .map_err(|e| ApiError::internal(format!("listing task failed: {e}")))??;

    state.store_listing(cache_key, payload.clone());
    Ok(Json(payload))
}

fn build_listing(
    state: &SharedState,
    id: &str,
    relative: &str,
    filter: Option<&str>,
) -> ApiResult<Value> {
    let target = fsops::resolve_in_volume(&state.cfg.data_dir, id, relative, true)?;
    let read_dir = std::fs::read_dir(&target)
        .map_err(|e| ApiError::internal(format!("Error listing directory: {e}")))?;

    let mut entries: Vec<Entry> = Vec::new();
    for item in read_dir.flatten() {
        if entries.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let name = item.file_name().to_string_lossy().to_string();
        if let Some(filter) = filter {
            if !name.contains(filter) {
                continue;
            }
        }
        let path = item.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = meta.is_dir();
        let size = if is_dir {
            fsops::directory_size(&path, 20)
        } else {
            meta.len()
        };
        let extension = if is_dir {
            None
        } else {
            Path::new(&name)
                .extension()
                .map(|e| e.to_string_lossy().to_string())
        };
        let category = extension.as_deref().and_then(|ext| state.category_for(ext));
        entries.push(Entry {
            name,
            kind: if is_dir { "directory" } else { "file" }.to_string(),
            extension,
            category,
            size,
        });
    }

    serde_json::to_value(entries).map_err(|e| ApiError::internal(e.to_string()))
}

async fn size(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = require_query_id(&query)?;
    let relative = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let value = tokio::task::spawn_blocking({
        let state = state.clone();
        move || -> ApiResult<u64> {
            let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, true)?;
            Ok(fsops::directory_size(&path, 20))
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("size task failed: {e}")))??;
    Ok(Json(json!({ "size": value })))
}

async fn info(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = require_query_id(&query)?;
    let target = fsops::resolve_in_volume(&state.cfg.data_dir, &id, "/", true)?;

    let mut total: u64 = 0;
    let mut files: u64 = 0;
    let mut dirs: u64 = 0;
    if let Ok(read_dir) = std::fs::read_dir(&target) {
        for item in read_dir.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(item.path()) else {
                continue;
            };
            if meta.is_dir() {
                dirs += 1;
                total += fsops::directory_size(&item.path(), 1);
            } else {
                files += 1;
                total += meta.len();
            }
        }
    }

    Ok(Json(json!({
        "id": id,
        "totalSize": total,
        "fileCount": files,
        "dirCount": dirs,
    })))
}

async fn read_content(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<axum::response::Response> {
    let id = require_query_id(&query)?;
    let relative = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, true)?;

    let bytes = tokio::task::spawn_blocking({
        let path = path.clone();
        let portable = state.cfg.compat.portable();
        move || -> std::io::Result<Vec<u8>> {
            use std::io::Read;
            let mut file = fsops::open_read(&path, portable)?;
            let mut buffer = Vec::new();
            file.read_to_end(&mut buffer)?;
            Ok(buffer)
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("read task failed: {e}")))?
    .map_err(|_| ApiError::not_found("File content could not be read or is not a text file."))?;

    use axum::response::IntoResponse;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        String::from_utf8_lossy(&bytes).to_string(),
    )
        .into_response())
}

async fn write_content(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let content = body_string(&body, "content").unwrap_or_default();
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, false)?;
    archive::write_bytes(&path, content.as_bytes())?;
    Ok(Json(
        json!({ "message": "File content successfully saved." }),
    ))
}

async fn download(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<axum::response::Response> {
    let id = require_query_id(&query)?;
    let relative = query
        .get("path")
        .cloned()
        .unwrap_or_else(|| "/".to_string());
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, true)?;
    if path.is_dir() {
        return Err(ApiError::bad("Path is a directory."));
    }
    crate::routes::instances::file_response(&path, "application/octet-stream").await
}

async fn remove(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let components = fsops::safe_components(&relative)?;
    if components.is_empty() {
        return Err(ApiError::bad("Root directory cannot be deleted."));
    }
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, true)?;
    let meta = std::fs::symlink_metadata(&path)?;
    if meta.is_dir() {
        std::fs::remove_dir_all(&path)?;
    } else {
        std::fs::remove_file(&path)?;
    }
    Ok(Json(
        json!({ "message": "File/Folder successfully removed." }),
    ))
}

async fn zip(State(state): State<SharedState>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let zipname = body_string(&body, "zipname").unwrap_or_default();
    let raw_paths: Vec<String> = match body.get("path") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect(),
        Some(Value::String(single)) => single
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => vec!["/".to_string()],
    };

    let volume = state.docker.volume_path(&id);
    let mut sources: Vec<(PathBuf, String)> = Vec::new();
    for raw in &raw_paths {
        let clean = raw.trim_matches(['[', ']', '"', '\'']).trim();
        if clean.is_empty() {
            continue;
        }
        let full = match fsops::resolve_in_base(&volume, clean, true) {
            Ok(path) => path,
            Err(err) => {
                log_error!("Skipping {clean}: {err}");
                continue;
            }
        };
        sources.push((full, clean.trim_start_matches(['/', '\\']).to_string()));
    }

    if sources.is_empty() {
        return Err(ApiError::bad("No files selected."));
    }

    let first_dir = sources[0]
        .0
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| volume.clone());
    let zip_path = first_dir.join(format!("{zipname}.zip"));

    let size = tokio::task::spawn_blocking({
        let zip_path = zip_path.clone();
        move || archive::create_zip(&zip_path, &sources)
    })
    .await
    .map_err(|e| ApiError::internal(format!("zip task failed: {e}")))??;

    log_debug!("Created {} ({size} bytes)", zip_path.display());
    Ok(Json(json!({ "zipPath": zip_path.to_string_lossy() })))
}

async fn unzip(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let zipname =
        body_string(&body, "zipname").ok_or_else(|| ApiError::bad("Archive name is required."))?;

    let volume = state.docker.volume_path(&id);
    let archive_path = fsops::resolve_in_base(&volume, &format!("{relative}/{zipname}"), true)?;
    let extract_to = archive_path
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| ApiError::bad("Invalid archive path."))?;

    tokio::task::spawn_blocking({
        let archive_path = archive_path.clone();
        let extract_to = extract_to.clone();
        move || archive::extract_any(&archive_path, &extract_to)
    })
    .await
    .map_err(|e| ApiError::internal(format!("unzip task failed: {e}")))??;

    Ok(Json(json!({ "message": "File successfully unzipped." })))
}

async fn rename(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let old_relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let new_relative = body_string(&body, "newPath")
        .or_else(|| body_string(&body, "newName"))
        .ok_or_else(|| ApiError::bad("New path is required."))?;

    let volume = state.docker.volume_path(&id);
    let old_path = fsops::resolve_in_base(&volume, &old_relative, true)?;
    let new_path = fsops::resolve_in_base(&volume, &new_relative, false)?;

    if new_path.exists() {
        let message = if new_path.is_dir() {
            "Folder already exists"
        } else {
            "File already exists"
        };
        return Err(ApiError::bad(message));
    }
    if let Some(parent) = new_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(&old_path, &new_path)?;
    Ok(Json(json!({ "message": "File successfully renamed." })))
}

fn decode_content(value: &Value) -> ApiResult<Vec<u8>> {
    match value {
        Value::String(text) => {
            if text.contains("base64") {
                let Some(idx) = text.find(";base64,") else {
                    return Err(ApiError::bad("Invalid base64 format"));
                };
                let payload = &text[idx + 8..];
                base64::engine::general_purpose::STANDARD
                    .decode(payload)
                    .map_err(|_| ApiError::bad("Failed to decode base64 content."))
            } else {
                Ok(text.as_bytes().to_vec())
            }
        }
        Value::Array(items) => Ok(items
            .iter()
            .filter_map(|v| v.as_u64().map(|b| b as u8))
            .collect()),
        Value::Null => Err(ApiError::bad("File content is required.")),
        other => Ok(other.to_string().into_bytes()),
    }
}

async fn upload(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let file_name = body_string(&body, "fileName").unwrap_or_default();
    if file_name.is_empty() {
        return Err(ApiError::bad("File name is required."));
    }
    if !fsops::validate_file_name(&file_name) {
        return Err(ApiError::bad("Invalid file name."));
    }
    let Some(content) = body.get("fileContent") else {
        return Err(ApiError::bad("File content is required."));
    };
    let bytes = decode_content(content)?;

    let target_relative = if relative == "/" || relative.is_empty() {
        file_name.clone()
    } else {
        format!("{relative}/{file_name}")
    };
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &target_relative, false)?;
    archive::write_bytes(&path, &bytes)?;

    Ok(Json(json!({
        "message": "File successfully uploaded.",
        "fileName": file_name,
        "path": target_relative,
    })))
}

async fn create_empty(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let file_name =
        body_string(&body, "fileName").ok_or_else(|| ApiError::bad("File name is required."))?;
    if !fsops::validate_file_name(&file_name) {
        return Err(ApiError::bad("Invalid file name."));
    }
    let target_relative = if relative == "/" || relative.is_empty() {
        file_name.clone()
    } else {
        format!("{relative}/{file_name}")
    };
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &target_relative, false)?;
    archive::write_bytes(&path, b"")?;
    Ok(Json(json!({
        "message": "Empty file successfully created.",
        "fileName": file_name,
        "path": target_relative,
    })))
}

async fn append_file(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let file_name =
        body_string(&body, "fileName").ok_or_else(|| ApiError::bad("File name is required."))?;
    if !fsops::validate_file_name(&file_name) {
        return Err(ApiError::bad("Invalid file name."));
    }
    let Some(content) = body.get("fileContent") else {
        return Err(ApiError::bad("File content is required."));
    };
    let bytes = decode_content(content)?;

    let target_relative = if relative == "/" || relative.is_empty() {
        file_name.clone()
    } else {
        format!("{relative}/{file_name}")
    };
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &target_relative, false)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(&bytes)?;

    let chunk = body.get("chunkIndex").and_then(|v| v.as_u64()).unwrap_or(0);
    let total = body
        .get("totalChunks")
        .and_then(|v| v.as_u64())
        .unwrap_or(1);
    Ok(Json(json!({
        "message": "Chunk appended successfully.",
        "chunkIndex": chunk,
        "totalChunks": total,
        "fileName": file_name,
        "path": target_relative,
    })))
}

async fn mkdir(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = require_id(&body)?;
    let relative = body_string(&body, "path").unwrap_or_else(|| "/".to_string());
    let path = fsops::resolve_in_volume(&state.cfg.data_dir, &id, &relative, false)?;
    std::fs::create_dir_all(&path)?;
    Ok(Json(
        json!({ "message": "Directory created.", "path": relative }),
    ))
}
