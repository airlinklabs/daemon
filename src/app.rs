//! HTTP/WebSocket server assembly and startup sequence.

use std::net::SocketAddr;
use std::time::Duration;

use axum::extract::DefaultBodyLimit;
use axum::Router;
use tower_http::compression::CompressionLayer;

use crate::config::Config;
use crate::security;
use crate::state::{AppState, SharedState};
use crate::{log_error, log_info, log_success, log_warn, logging, routes, stats, ws};

pub fn build_router(state: SharedState) -> Router {
    // WebSocket routes authenticate inside the socket (the panel's proxy does
    // not forward basic auth on upgrades), everything else runs the full
    // security pipeline.
    let api = routes::api_router().layer(axum::middleware::from_fn_with_state(
        state.clone(),
        security::guard,
    ));

    let body_limit = state.cfg.max_body_bytes;

    ws::router()
        .merge(api)
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(body_limit))
        .with_state(state)
}

pub async fn serve(cfg: Config) -> Result<(), String> {
    logging::init(cfg.debug, cfg.logs_dir());

    log_info!(
        "Airlinkd {} starting on {} ({}, compat={})",
        cfg.version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg.compat.as_str()
    );

    let port = cfg.port;
    let environment = cfg.environment.clone();
    let key_is_default = cfg.key == crate::config::DEFAULT_KEY;

    let state = AppState::new(cfg)?;

    if key_is_default {
        log_warn!("key is still the default value - set a unique KEY in .env");
    }
    if environment == "production" && !state.cfg.require_hmac {
        log_warn!("REQUIRE_HMAC is not enabled - signed requests are permissive");
    }

    stats::start(state.cfg.as_ref().clone());

    // Docker availability: warn and retry rather than refusing to boot, so a
    // node that comes up before the Docker service still works.
    if state.cfg.skip_docker_check {
        log_warn!("Docker check skipped (--skip-docker)");
    } else {
        let docker = state.docker.clone();
        let ping = docker.ping().await;
        match &ping {
            Ok(version) => log_success!("Docker engine reachable (API {version})"),
            Err(err) => {
                log_error!("Docker is not reachable yet: {err}");
                log_warn!("Continuing startup - container routes will retry the connection");
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        if docker.ping().await.is_ok() {
                            log_success!("Docker engine is now reachable");
                            break;
                        }
                    }
                });
            }
        }
    }

    state.clone().start_docker_state_map().await;

    let app = build_router(state.clone());
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|err| format!("failed to bind 0.0.0.0:{port}: {err}"))?;

    log_success!("Daemon is running on port {port}");

    let server_state = state.clone();
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .map_err(|err| format!("server error: {err}"))?;

    log_info!("Graceful shutdown completed");
    drop(server_state);
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut int = signal(SignalKind::interrupt()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async { match term.as_mut() { Some(sig) => { sig.recv().await; }, None => std::future::pending().await } } => {}
            _ = async { match int.as_mut() { Some(sig) => { sig.recv().await; }, None => std::future::pending().await } } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    log_warn!("Shutdown signal received - closing connections");
}

/// Bind a probe listener to check whether the configured port is free.
pub fn port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind(("0.0.0.0", port)).is_ok()
}

pub fn docker_socket_hint() -> String {
    #[cfg(unix)]
    {
        "/var/run/docker.sock".to_string()
    }
    #[cfg(windows)]
    {
        "//./pipe/docker_engine".to_string()
    }
    #[cfg(not(any(unix, windows)))]
    {
        "unavailable".to_string()
    }
}
