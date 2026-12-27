//! Container lifecycle endpoints - a direct port of `src/routes/instances.ts`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::archive;
use crate::docker::resolve_start_command;
use crate::error::{ApiError, ApiResult};
use crate::fsops;
use crate::log_debug;
use crate::state::SharedState;
use crate::{log_error, log_warn};
use uuid::Uuid;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/container/installer", post(installer))
        .route("/container/install", post(install))
        .route("/container/status/:id", get(install_status))
        .route("/container/start", post(start))
        .route("/container/stop", post(stop))
        .route("/container/kill", delete(kill))
        .route("/container/command", post(command))
        .route("/container", delete(delete_container))
        .route("/container/status", get(status))
        .route("/container/stats", get(stats))
        .route("/container/backup", post(backup))
        .route("/container/backup", delete(delete_backup))
        .route("/container/restore", post(restore))
        .route("/container/backup/download", get(download_backup))
}

fn string_field(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn env_from_value(value: Option<&Value>) -> HashMap<String, String> {
    let mut env = HashMap::new();
    if let Some(Value::Object(map)) = value {
        for (key, value) in map {
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                Value::Bool(b) => b.to_string(),
                Value::Number(n) => n.to_string(),
                other => other.to_string(),
            };
            env.insert(key.clone(), text);
        }
    }
    env
}

fn number_field(body: &Value, key: &str, default: i64) -> i64 {
    body.get(key)
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse::<f64>().ok()))
        .map(|v| v as i64)
        .unwrap_or(default)
}

async fn installer(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(&id)?;
    let script = string_field(&body, "script")
        .ok_or_else(|| ApiError::bad("Script and Container are required."))?;
    let container = string_field(&body, "container")
        .ok_or_else(|| ApiError::bad("Script and Container are required."))?;
    let env = env_from_value(body.get("env"));
    let entrypoint = string_field(&body, "entrypoint").unwrap_or_else(|| "bash".to_string());

    state.set_install_state(&id, "installing");
    state.docker.ensure_volume(&id)?;

    let result = state
        .docker
        .run_installer(&id, &container, &script, env, &entrypoint, &state.events)
        .await;

    match result {
        Ok(()) => {
            state.set_install_state(&id, "installed");
            Ok(Json(
                json!({ "message": format!("Container {id} installed successfully.") }),
            ))
        }
        Err(err) => {
            log_error!("Error installing container {id}: {err}");
            state.set_install_state(&id, "failed");
            Err(ApiError::internal(format!(
                "Failed to install container {id}."
            )))
        }
    }
}

async fn install(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(&id)?;
    let image = string_field(&body, "image");
    let env = env_from_value(body.get("env"));

    state.set_install_state(&id, "installing");
    state.docker.ensure_volume(&id)?;

    let outcome: ApiResult<()> = async {
        if let Some(image) = image.as_deref() {
            state.docker.ensure_image(image, &id, &state.events).await?;
        }

        if let Some(Value::Array(scripts)) = body.get("scripts") {
            for script in scripts {
                let Some(url) = script.get("url").and_then(|v| v.as_str()) else {
                    log_warn!("Invalid script entry: {script}");
                    continue;
                };
                let Some(file_name) = script.get("fileName").and_then(|v| v.as_str()) else {
                    log_warn!("Invalid script entry: {script}");
                    continue;
                };
                let resolved_url = resolve_start_command(url, &env);
                if resolved_url.is_empty() {
                    log_warn!("Failed to resolve URL for script: {file_name}");
                    continue;
                }
                let resolved_file_name = resolve_start_command(file_name, &env);
                if resolved_file_name.is_empty() {
                    log_warn!("Failed to resolve file name for script: {file_name}");
                    continue;
                }
                let apply_vars = script
                    .get("ALVKT")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                download_script(&state, &id, &resolved_url, &resolved_file_name, &env, apply_vars).await?;
            }
        }
        Ok(())
    }
    .await;

    match outcome {
        Ok(()) => {
            state.set_install_state(&id, "installed");
            Ok(Json(
                json!({ "message": format!("Container {id} installed successfully.") }),
            ))
        }
        Err(err) => {
            log_error!("Error installing container {id}: {err}");
            state.set_install_state(&id, "failed");
            Err(ApiError::internal(format!(
                "Failed to install container {id}."
            )))
        }
    }
}

async fn download_script(
    state: &SharedState,
    id: &str,
    url: &str,
    file_name: &str,
    env: &HashMap<String, String>,
    apply_vars: bool,
) -> ApiResult<()> {
    // Content-addressed download cache: identical installer URLs are fetched
    // once and copied from disk on every later install.
    let cache_key = {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(file_name.as_bytes());
        hasher.update(b"|");
        hasher.update(url.as_bytes());
        hex::encode(hasher.finalize())[..32].to_string()
    };
    let cache_dir = state.cfg.storage_dir().join("alc").join("files");
    let cache_file = cache_dir.join(&cache_key);

    let target = fsops::resolve_in_base(&state.docker.volume_path(id), file_name, false)?;

    if cache_file.exists() {
        std::fs::create_dir_all(target.parent().unwrap_or(Path::new(".")))?;
        std::fs::copy(&cache_file, &target)?;
        log_debug!("Installer file {file_name} served from cache");
        return Ok(());
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| ApiError::internal(format!("http client error: {e}")))?;

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to download {file_name}: {e}")))?;

    if !response.status().is_success() {
        return Err(ApiError::internal(format!(
            "Failed to download file from {url}: {}",
            response.status()
        )));
    }

    let mut bytes = response
        .bytes()
        .await
        .map_err(|e| ApiError::internal(format!("Failed to read {file_name}: {e}")))?
        .to_vec();

    if apply_vars && !env.is_empty() {
        let text = String::from_utf8_lossy(&bytes).to_string();
        let replaced = resolve_start_command(&text, env);
        bytes = replaced.into_bytes();
    }

    archive::write_bytes(&target, &bytes)?;
    if let Err(err) = std::fs::create_dir_all(&cache_dir) {
        log_warn!("Could not create installer cache dir: {err}");
    } else if let Err(err) = std::fs::write(&cache_file, &bytes) {
        log_warn!("Could not cache installer file: {err}");
    }
    Ok(())
}

async fn install_status(
    State(state): State<SharedState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    match state.install_state(&id) {
        Some(value) => Ok(Json(json!({ "containerId": id, "state": value }))),
        None => Err(ApiError::not_found(format!(
            "No install state found for container {id}."
        ))),
    }
}

async fn start(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id")
        .ok_or_else(|| ApiError::bad("Container ID and Image are required."))?;
    fsops::require_container_id(&id)?;
    let image = string_field(&body, "image")
        .ok_or_else(|| ApiError::bad("Container ID and Image are required."))?;
    let ports = string_field(&body, "ports").unwrap_or_default();
    let mut env = env_from_value(body.get("env"));
    let memory = number_field(&body, "Memory", 1024);
    let cpu = number_field(&body, "Cpu", 100);

    let start_command = string_field(&body, "StartCommand").unwrap_or_default();
    let resolved = resolve_start_command(&start_command, &env);
    if !resolved.is_empty() {
        env.insert("START".to_string(), resolved.clone());
        env.insert("STARTUP".to_string(), resolved.clone());
    }

    log_warn!(
        "Starting {id}: image={image} START={}",
        env.get("START")
            .map(|s| s.chars().take(120).collect::<String>())
            .unwrap_or_default()
    );

    state
        .docker
        .start_server(
            crate::docker::StartRequest {
                id: &id,
                image: &image,
                env,
                ports: &ports,
                memory_mb: memory,
                cpu_percent: cpu,
            },
            &state.events,
        )
        .await
        .map_err(|err| {
            log_error!("Error starting container {id}: {err}");
            ApiError::internal(format!("Failed to start container {id}."))
        })?;

    state.set_container_running(&id, true);
    Ok(Json(
        json!({ "message": format!("Container {id} started successfully.") }),
    ))
}

async fn stop(State(state): State<SharedState>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    let stop_cmd = string_field(&body, "stopCmd");
    state.events.emit(&id, "stopping", "Stopping server");
    state
        .docker
        .stop(&id, stop_cmd.as_deref())
        .await
        .map_err(|err| {
            log_error!("Error stopping container {id}: {err}");
            ApiError::internal(format!("Failed to stop container {id}."))
        })?;
    state.set_container_running(&id, false);
    state.events.emit(&id, "stopped", "Server stopped");
    Ok(Json(
        json!({ "message": format!("Container {id} stopped successfully.") }),
    ))
}

async fn kill(State(state): State<SharedState>, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    state.docker.kill(&id).await.map_err(|err| {
        log_error!("Error killing container {id}: {err}");
        ApiError::internal(format!("Failed to kill container {id}."))
    })?;
    state.forget_container(&id);
    state
        .events
        .emit(&id, "killed", "Container forcibly removed");
    Ok(Json(
        json!({ "message": format!("Container {id} killed successfully.") }),
    ))
}

async fn command(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id")
        .ok_or_else(|| ApiError::bad("Container ID and Command are required."))?;
    let command = string_field(&body, "command")
        .ok_or_else(|| ApiError::bad("Container ID and Command are required."))?;
    state.docker.send_command(&id, &command).await;
    Ok(Json(
        json!({ "message": format!("Command sent to container {id}: {command}") }),
    ))
}

async fn delete_container(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    state.docker.delete_with_volume(&id).await.map_err(|err| {
        log_error!("Error deleting container {id}: {err}");
        ApiError::internal(format!("Failed to delete container {id}."))
    })?;
    state.forget_container(&id);
    state.sftp.revoke_for_container(&id).await;
    Ok(Json(
        json!({ "message": format!("Container {id} deleted successfully.") }),
    ))
}

async fn status(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query
        .get("id")
        .ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(id)?;

    // Fast path: the in-memory map keeps up with Docker's event stream.
    if let Some(known) = state.is_container_running(id) {
        return Ok(Json(json!({
            "running": known,
            "exists": true,
            "source": "cache",
        })));
    }

    match state.docker.inspect_state(id).await {
        Some(info) => {
            state.set_container_running(id, info.running);
            Ok(Json(json!({
                "running": info.running,
                "exists": true,
                "paused": info.paused,
                "startedAt": info.started_at,
                "finishedAt": info.finished_at,
                "source": "inspect",
            })))
        }
        None => Ok(Json(json!({ "running": false, "exists": false }))),
    }
}

async fn stats(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Json<Value>> {
    let id = query
        .get("id")
        .ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(id)?;

    match state.docker.stats(id).await {
        Ok(Some(stats)) => Ok(Json(serde_json::to_value(stats).unwrap_or(Value::Null))),
        Ok(None) => Ok(Json(json!({ "running": false, "exists": false }))),
        Err(err) => {
            log_error!("Error getting container stats for {id}: {err}");
            Err(ApiError::internal(format!(
                "Failed to get stats for container {id}."
            )))
        }
    }
}

fn absolute(data_dir: &Path, path: &str) -> PathBuf {
    let candidate = PathBuf::from(path);
    if candidate.is_absolute() {
        candidate
    } else {
        data_dir.join(candidate)
    }
}

fn ensure_within(root: &Path, candidate: &Path) -> ApiResult<()> {
    let root = fsops::normalize_path(&root.canonicalize().unwrap_or_else(|_| root.to_path_buf()));
    let resolved = if candidate.exists() {
        fsops::normalize_path(
            &candidate
                .canonicalize()
                .unwrap_or_else(|_| candidate.to_path_buf()),
        )
    } else {
        let parent = candidate
            .parent()
            .map(|p| fsops::normalize_path(&p.canonicalize().unwrap_or_else(|_| p.to_path_buf())))
            .unwrap_or_else(|| root.clone());
        parent.join(
            candidate
                .file_name()
                .map(|n| n.to_owned())
                .unwrap_or_default(),
        )
    };
    if !resolved.starts_with(&root) {
        return Err(ApiError::bad("Invalid backup path."));
    }
    Ok(())
}

async fn backup(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(&id)?;
    let name =
        string_field(&body, "name").ok_or_else(|| ApiError::bad("Backup name is required."))?;

    let volume = state.docker.volume_path(&id);
    if !volume.exists() {
        return Err(ApiError::not_found("Container volume not found."));
    }

    let backup_uuid = Uuid::new_v4().to_string();
    let file_name = format!("{backup_uuid}.tar.gz");
    let backup_dir = state.cfg.backups_dir().join(&id);
    let path = backup_dir.join(&file_name);

    let size = tokio::task::spawn_blocking({
        let volume = volume.clone();
        let path = path.clone();
        move || archive::create_tar_gz(&volume, &path)
    })
    .await
    .map_err(|e| ApiError::internal(format!("backup task failed: {e}")))??;

    log_debug!("Backup created: {} ({size} bytes)", path.display());

    Ok(Json(json!({
        "success": true,
        "message": "Backup created successfully",
        "backup": {
            "uuid": backup_uuid,
            "name": name,
            "filePath": format!("backups/{id}/{file_name}"),
            "size": size,
            "createdAt": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        }
    })))
}

async fn restore(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let id = string_field(&body, "id").ok_or_else(|| ApiError::bad("Container ID is required."))?;
    fsops::require_container_id(&id)?;
    let backup_path = string_field(&body, "backupPath")
        .ok_or_else(|| ApiError::bad("Backup path is required."))?;

    let allowed = state.cfg.backups_dir().join(&id);
    let full = absolute(&state.cfg.data_dir, &backup_path);
    ensure_within(&allowed, &full)?;
    if !full.exists() {
        return Err(ApiError::not_found("Backup file not found."));
    }

    if state.docker.is_running(&id).await {
        log_debug!("Stopping container {id} for restore");
        let _ = state.docker.stop(&id, None).await;
    }

    let volume = state.docker.volume_path(&id);
    if volume.exists() {
        std::fs::remove_dir_all(&volume)?;
    }
    std::fs::create_dir_all(&volume)?;

    tokio::task::spawn_blocking({
        let volume = volume.clone();
        let full = full.clone();
        move || archive::extract_any(&full, &volume)
    })
    .await
    .map_err(|e| ApiError::internal(format!("restore task failed: {e}")))??;

    Ok(Json(json!({
        "success": true,
        "message": "Backup restored successfully",
    })))
}

async fn delete_backup(
    State(state): State<SharedState>,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let backup_path = string_field(&body, "backupPath")
        .ok_or_else(|| ApiError::bad("Backup path is required."))?;
    let root = state.cfg.backups_dir();
    let full = absolute(&state.cfg.data_dir, &backup_path);
    ensure_within(&root, &full)?;
    if !full.exists() {
        return Err(ApiError::not_found("Backup file not found."));
    }
    std::fs::remove_file(&full)?;
    log_debug!("Backup file deleted: {}", full.display());
    Ok(Json(json!({
        "success": true,
        "message": "Backup deleted successfully",
    })))
}

async fn download_backup(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> ApiResult<Response> {
    let backup_path = query
        .get("backupPath")
        .ok_or_else(|| ApiError::bad("Backup path is required."))?;
    let root = state.cfg.backups_dir();
    let full = absolute(&state.cfg.data_dir, backup_path);
    ensure_within(&root, &full)?;
    if !full.exists() {
        return Err(ApiError::not_found("Backup file not found."));
    }
    file_response(&full, "application/gzip").await
}

pub async fn file_response(path: &Path, content_type: &str) -> ApiResult<Response> {
    let file = tokio::fs::File::open(path).await?;
    let size = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let stream = tokio_util::io::ReaderStream::new(file);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());

    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, size)
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
                .unwrap_or(HeaderValue::from_static("attachment")),
        )
        .body(Body::from_stream(stream))
        .map_err(|e| ApiError::internal(e.to_string()))?;
    response
        .headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-store"));
    Ok(response)
}
