mod api;
mod app;
mod backup;
mod config;
mod console;
mod ext;
mod fetch;
mod files;
mod git;
mod identity;
mod import;
mod jobs;
mod link;
mod mc;
mod net;
mod quota;
mod runtime;
mod scan;
mod server;
mod sftp;
mod sleep;
mod stats;
mod storage;
mod store;
mod traffic;
mod transfer;
mod tunnel;
mod vm;

use anyhow::{Context, bail};
use serde_json::json;
use std::path::{Path, PathBuf};

const HELP: &str = "airlinkd – runs servers for an Airlink panel

  airlinkd run                                    Start the daemon
  airlinkd enroll --panel <url> --token <token>   Connect this machine to a panel
           [--ca <file>] [--data <dir>] [--direct <ip:port>] [--sftp <ip:port>] [--update-dir <dir>]
  airlinkd check                                  Test configuration and container engine
  airlinkd version

  --config <file>   Defaults to /etc/airlink/daemon.toml";

/// Releases put a file with their version next to the binary.
pub fn version() -> &'static str {
    static V: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::read_to_string(p.with_file_name("version")).ok())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty() && v.len() < 64)
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
    });
    &V
}
fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opt = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let path = PathBuf::from(opt("--config").unwrap_or_else(|| "/etc/airlink/daemon.toml".into()));
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let filter = tracing_subscriber::EnvFilter::try_from_env("AIRLINK_LOG")
        .unwrap_or_else(|_| "info,russh=warn,rustic_core=warn".into());
    let log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()));
    if std::env::var("AIRLINK_LOG_FORMAT").is_ok_and(|f| f == "json") {
        log.json().init();
    } else {
        log.without_time().init();
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8)))
        .build()?;
    match args.first().map(String::as_str) {
        Some("run") => rt.block_on(run(&path)),
        Some("enroll") => rt.block_on(enroll(&path, opt("--panel").context("--panel is missing")?, opt("--token").context("--token is missing")?, opt("--ca"), opt("--data"), opt("--direct"), opt("--sftp"), opt("--update-dir"))),
        Some("check") => rt.block_on(async { let cfg = config::Config::load(&path)?; let i = runtime::Runtime::connect(&cfg)?.info().await.context("The container engine is not reachable")?; println!("Configuration is valid. Docker {}.", i.server_version.unwrap_or_default());
            let missing: Vec<_> = [(i.memory_limit, "memory"), (i.cpu_cfs_quota, "CPU"), (i.pids_limit, "process")].into_iter().filter(|(ok, _)| *ok == Some(false)).map(|(_, n)| n).collect();
            if !missing.is_empty() { println!("Warning: this machine cannot enforce {} limits. Servers with such a limit will not start.", missing.join(", ")); }
            Ok(()) }),
        Some("version") => { println!("airlinkd {} (protocol {}.{})", crate::version(), airlink_proto::MAJOR, airlink_proto::MINOR); Ok(()) }
        _ => { println!("{HELP}"); Ok(()) }
    }
}
async fn run(path: &Path) -> anyhow::Result<()> {
    let cfg = config::Config::load(path)?;
    let key = identity::load_or_create(&cfg.data_dir.join("node.key"))?;
    let lock = std::fs::File::create(cfg.data_dir.join("lock"))?;
    if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
        bail!("Another airlinkd already uses {}.", cfg.data_dir.display());
    }
    let app = app::App::new(cfg, key)?;
    let desired: std::collections::HashMap<_, _> =
        app.store.servers()?.into_iter().map(|s| (s.spec.id, s.desired)).collect();
    app.load()?;
    jobs::recover(&app);
    tracing::info!(version = crate::version(), servers = app.servers().len(), "airlinkd is starting");
    net::apply(&app).await;
    // Before any server starts, so none of them ever uses the wrong way out.
    tunnel::load(&app).await;
    for s in app.servers() {
        let app = app.clone();
        let d = desired.get(&s.id).copied().unwrap_or(false);
        tokio::spawn(async move {
            s.resume(&app, d).await;
        });
    }
    tokio::spawn(stats::run(app.clone()));
    tokio::spawn(stats::upkeep(app.clone()));
    tokio::spawn(stats::players(app.clone()));
    tokio::spawn(storage::watch(app.clone()));
    vm::load(&app);
    tokio::spawn(link::run(app.clone()));
    let a = app.clone();
    tokio::spawn(async move {
        if let Err(e) = api::listen(a.clone()).await {
            a.warn("direct", format!("Direct connections are off: {e:#}"));
        }
    });
    if app.cfg.sftp.enabled {
        let a = app.clone();
        tokio::spawn(async move {
            if let Err(e) = sftp::listen(a.clone()).await {
                a.warn("sftp", format!("SFTP is off: {e:#}"));
            }
        });
    }
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! { _ = term.recv() => {} _ = tokio::signal::ctrl_c() => {} }
    tracing::info!("stopping; servers keep running");
    Ok(())
}
/// Trades a one-time token for a permanent identity. The private key never leaves this machine.
#[allow(clippy::too_many_arguments)]
async fn enroll(
    path: &Path,
    panel: String,
    token: String,
    ca: Option<String>,
    data: Option<String>,
    direct: Option<String>,
    sftp: Option<String>,
    update_dir: Option<String>,
) -> anyhow::Result<()> {
    if path.exists() {
        bail!(
            "{} already exists. This machine is connected to a panel. Remove the file to connect it to another one.",
            path.display()
        );
    }
    let mut cfg: config::Config = toml::from_str(&toml::to_string(
        &json!({ "panel": { "url": panel.trim_end_matches('/'), "node_id": "", "panel_id": "" } }),
    )?)?;
    cfg.panel.ca_file = ca.map(Into::into);
    if let Some(d) = data {
        cfg.data_dir = d.into();
    }
    if let Some(d) = direct {
        cfg.direct.listen = d;
    }
    if let Some(d) = sftp {
        cfg.sftp.listen = d;
    }
    cfg.update_dir = update_dir.map(Into::into);
    if let Ok(routes) = std::fs::read_to_string("/proc/net/route")
        && let Some(s) = net::free_subnet(&routes)
    {
        cfg.network.subnet = s;
    }
    std::fs::create_dir_all(&cfg.data_dir)?;
    let key = identity::load_or_create(&cfg.data_dir.join("node.key"))?;
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| Some(l.strip_prefix("PRETTY_NAME=")?.trim_matches('"').to_owned()))
        })
        .unwrap_or_default();
    let r = link::http_client(&cfg)?.post(format!("{}/api/node/v1/enroll", cfg.panel.url)).json(&json!({ "token": token, "publicKey": identity::public(&key), "version": crate::version(), "os": os })).send().await.context("The panel is not reachable")?;
    let ok = r.status().is_success();
    let v: serde_json::Value = r.json().await.context("The panel sent an unexpected answer")?;
    if !ok {
        bail!(
            "{}",
            if v["code"] == "invalid_enroll_token" {
                "This token is not valid any more. Create a new command in the panel."
            } else {
                "The panel refused the connection."
            }
        );
    }
    cfg.panel.node_id = v["nodeId"].as_str().context("missing node id")?.into();
    cfg.panel.panel_id = v["panelId"].as_str().context("missing panel id")?.into();
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    std::fs::write(path, toml::to_string_pretty(&cfg)?)?;
    println!("Connected as node {}. Configuration: {}", cfg.panel.node_id, path.display());
    Ok(())
}
