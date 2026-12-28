//! Command line interface.
//!
//! `airlinkd` runs the daemon. `airlinkd dev ...` is the developer CLI:
//! scaffold a config, run with rebuild-on-change, probe latency, benchmark
//! throughput, mint signed requests, and inspect the local Docker setup.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::security;
use crate::{docker, fsops, log_warn};

const USAGE: &str = r#"Airlinkd - Airlink node daemon (Rust)

USAGE
  airlinkd [serve] [--port N] [--data-dir PATH] [--compat] [--debug]
  airlinkd dev <init|run|watch|probe|bench|sign|config|doctor|token|fmt|lint|test|build>
  airlinkd doctor
  airlinkd bench [--requests N] [--concurrency C] [--path /stats]
  airlinkd configure
  airlinkd version

SERVE FLAGS
  --port N          listen port (overrides .env `port`)
  --data-dir PATH   volumes/backups/storage/logs root (default: cwd)
  --compat          force portable compatibility mode
  --debug           verbose logging
  --skip-docker     start even if the Docker daemon is unreachable

EXAMPLES
  airlinkd dev init                 # generate .env with a random key
  airlinkd dev watch                # rebuild + restart on source changes
  airlinkd dev probe --requests 200 # measure latency of / and /stats
  airlinkd dev sign POST /container/stop '{"id":"abc"}'
  airlinkd dev bench --requests 2000 --concurrency 32
"#;

pub async fn dispatch(args: Vec<String>) -> i32 {
    let command = args.first().map(|s| s.as_str()).unwrap_or("serve");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();

    match command {
        "" | "serve" | "run" => serve(rest).await,
        "dev" => dev(rest).await,
        "doctor" => doctor().await,
        "bench" => bench(rest).await,
        "configure" => configure(),
        "version" | "--version" | "-V" => {
            println!(
                "airlinkd {} ({}-{})",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            );
            0
        }
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            0
        }
        other => {
            eprintln!("unknown command: {other}\n\n{USAGE}");
            2
        }
    }
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|index| args.get(index + 1))
        .cloned()
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn apply_serve_flags(args: &[String]) {
    if let Some(port) = flag_value(args, "--port") {
        crate::config::set_override("port", &port);
    }
    if let Some(dir) = flag_value(args, "--data-dir") {
        crate::config::set_override("DATA_DIR", &dir);
    }
    if has_flag(args, "--compat") {
        crate::config::set_override("COMPAT_MODE", "force");
    }
    if has_flag(args, "--debug") {
        crate::config::set_override("DEBUG", "true");
    }
    if has_flag(args, "--skip-docker") {
        crate::config::set_override("SKIP_DOCKER_CHECK", "true");
    }
}

async fn serve(args: Vec<String>) -> i32 {
    apply_serve_flags(&args);

    let cfg = match Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            return 1;
        }
    };

    match crate::app::serve(cfg).await {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("fatal: {err}");
            1
        }
    }
}

async fn dev(args: Vec<String>) -> i32 {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("help");
    let rest: Vec<String> = args.iter().skip(1).cloned().collect();

    match sub {
        "init" => dev_init(),
        "run" => {
            crate::config::set_override("DEBUG", "true");
            serve(rest).await
        }
        "watch" => dev_watch().await,
        "probe" => probe(rest).await,
        "bench" => bench(rest).await,
        "sign" => dev_sign(&rest),
        "config" => dev_config(),
        "doctor" => doctor().await,
        "token" => {
            let cfg = Config::load().unwrap_or_else(|_| Config {
                key: crate::config::DEFAULT_KEY.to_string(),
                ..fallback_config()
            });
            println!("{}", security::basic_auth_header(&cfg.key));
            0
        }
        "fmt" => run_cargo(&["fmt", "--all"]),
        "lint" => run_cargo(&["clippy", "--all-targets", "--", "-D", "warnings"]),
        "test" => run_cargo(&["test"]),
        "build" => run_cargo(&["build", "--release"]),
        "help" | "--help" => {
            println!("{USAGE}");
            0
        }
        other => {
            eprintln!("unknown dev command: {other}\n\n{USAGE}");
            2
        }
    }
}

fn fallback_config() -> Config {
    Config {
        remote: "localhost".into(),
        key: crate::config::DEFAULT_KEY.into(),
        port: 3002,
        debug: true,
        environment: "development".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        stats_interval_ms: 10_000,
        require_hmac: false,
        allowed_ips: Vec::new(),
        data_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        docker_host: None,
        compat: crate::config::CompatMode::Auto,
        max_body_bytes: 100 * 1024 * 1024,
        max_requests_per_minute: 300,
        skip_docker_check: true,
        qemu: false,
    }
}

fn random_key() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..40)
        .map(|_| {
            let index: usize = rng.gen_range(0..62);
            let charset = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
            charset[index] as char
        })
        .collect()
}

fn dev_init() -> i32 {
    let env_path = PathBuf::from(".env");
    if env_path.exists() {
        println!(".env already exists - leaving it untouched");
    } else {
        let content = format!(
            "remote=\"127.0.0.1\"\nkey={}\nport=3002\nDEBUG=true\nversion={}\nenvironment=development\nSTATS_INTERVAL=10000\nREQUIRE_HMAC=false\nCOMPAT_MODE=auto\nALLOWED_IPS=\n",
            random_key(),
            env!("CARGO_PKG_VERSION")
        );
        if let Err(err) = std::fs::write(&env_path, content) {
            eprintln!("failed to write .env: {err}");
            return 1;
        }
        println!("wrote .env with a freshly generated key");
    }

    match Config::load() {
        Ok(cfg) => match fsops::ensure_dirs(&cfg) {
            Ok(()) => {
                println!("data directory ready: {}", cfg.data_dir.display());
                println!("volumes/ backups/ storage/ logs/ created");
                0
            }
            Err(err) => {
                eprintln!("failed to prepare data directory: {err}");
                1
            }
        },
        Err(err) => {
            eprintln!("configuration error: {err}");
            1
        }
    }
}

fn snapshot_sources(dir: &Path) -> Vec<(PathBuf, u128)> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok());
    for entry in walker {
        if entry.file_type().is_file() {
            let modified = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            out.push((entry.path().to_path_buf(), modified));
        }
    }
    out.sort();
    out
}

fn spawn_daemon() -> Option<Child> {
    let binary = PathBuf::from("target")
        .join("debug")
        .join(format!("airlinkd{}", std::env::consts::EXE_SUFFIX));
    match Command::new(&binary)
        .arg("serve")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => Some(child),
        Err(err) => {
            eprintln!("failed to start {}: {err}", binary.display());
            None
        }
    }
}

async fn dev_watch() -> i32 {
    crate::config::set_override("DEBUG", "true");
    println!("dev watch: building initial binary...");
    if Command::new("cargo")
        .args(["build"])
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!("initial build failed");
        return 1;
    }

    let mut child = spawn_daemon();
    let mut snapshot = snapshot_sources(Path::new("src"));
    println!("dev watch: watching src/ (ctrl-c to stop)");

    loop {
        tokio::time::sleep(Duration::from_millis(700)).await;
        let current = snapshot_sources(Path::new("src"));

        if current != snapshot {
            snapshot = current;
            println!("\nchange detected - rebuilding...");
            let ok = Command::new("cargo")
                .args(["build"])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !ok {
                eprintln!("build failed - keeping previous process");
                continue;
            }
            if let Some(mut running) = child.take() {
                let _ = running.kill();
                let _ = running.wait();
            }
            child = spawn_daemon();
            println!("dev watch: daemon restarted");
        }

        if let Some(running) = child.as_mut() {
            if let Ok(Some(status)) = running.try_wait() {
                log_warn!("daemon exited with {status} - waiting for a change");
                child = None;
            }
        }
    }
}

fn dev_sign(args: &[String]) -> i32 {
    let method = args.first().cloned().unwrap_or_else(|| "GET".to_string());
    let path = args.get(1).cloned().unwrap_or_else(|| "/".to_string());
    let body = args.get(2).cloned().unwrap_or_default();

    let cfg = match Config::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration error: {err}");
            return 1;
        }
    };

    let (timestamp, signature) = security::signature_headers(&cfg.key, &method, &path, &body);

    let auth = security::basic_auth_header(&cfg.key);

    println!("Authorization: {auth}");
    println!("X-Airlink-Timestamp: {timestamp}");
    println!("X-Airlink-Signature: {signature}");
    println!(
        "Signed payload: {timestamp}:{}:{path}:{body}",
        method.to_uppercase()
    );
    println!();
    println!(
        "curl -s -X {method} \"http://127.0.0.1:{port}{path}\" \\\n  -H \"Authorization: {auth}\" \\\n  -H \"X-Airlink-Timestamp: {timestamp}\" \\\n  -H \"X-Airlink-Signature: {signature}\" \\\n  -H \"Content-Type: application/json\"{data}",
        port = cfg.port,
        data = if body.is_empty() {
            String::new()
        } else {
            format!(" \\\n  -d '{}'", body.replace('\'', "'\\''"))
        }
    );
    0
}

fn dev_config() -> i32 {
    match Config::load() {
        Ok(cfg) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&cfg.describe()).unwrap_or_default()
            );
            0
        }
        Err(err) => {
            eprintln!("configuration error: {err}");
            1
        }
    }
}

fn configure() -> i32 {
    let env_path = PathBuf::from(".env");
    if env_path.exists() {
        println!(".env already exists - edit it directly or delete it and rerun");
        return 0;
    }
    if Path::new("example.env").exists() {
        match std::fs::copy("example.env", ".env") {
            Ok(_) => {
                println!("copied example.env to .env - set a unique `key` before starting");
                0
            }
            Err(err) => {
                eprintln!("failed to copy example.env: {err}");
                1
            }
        }
    } else {
        dev_init()
    }
}

fn run_cargo(args: &[&str]) -> i32 {
    println!("cargo {}", args.join(" "));
    match Command::new("cargo").args(args).status() {
        Ok(status) if status.success() => 0,
        Ok(_) => 1,
        Err(err) => {
            eprintln!("failed to run cargo: {err}");
            1
        }
    }
}

async fn doctor() -> i32 {
    println!("airlinkd doctor\n");
    let mut healthy = true;

    println!(
        "platform      : {}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("docker socket : {}", crate::app::docker_socket_hint());

    let cfg = match Config::load() {
        Ok(cfg) => {
            println!(
                "config        : ok (port {}, compat {})",
                cfg.port,
                cfg.compat.as_str()
            );
            Some(cfg)
        }
        Err(err) => {
            println!("config        : FAILED ({err})");
            healthy = false;
            None
        }
    };

    if let Some(cfg) = &cfg {
        let probe = cfg.data_dir.join(".airlinkd-write-test");
        let writable = std::fs::write(&probe, b"ok")
            .and_then(|_| std::fs::remove_file(&probe))
            .is_ok();
        println!(
            "data dir      : {} ({})",
            cfg.data_dir.display(),
            if writable { "writable" } else { "NOT writable" }
        );
        if !writable {
            healthy = false;
        }

        let free = crate::app::port_is_free(cfg.port);
        println!(
            "port {}       : {}",
            cfg.port,
            if free { "free" } else { "in use" }
        );
        if !free {
            healthy = false;
        }

        if cfg.key == crate::config::DEFAULT_KEY {
            println!("key           : default key in use - change it");
            healthy = false;
        }
    }

    match docker::connect(&cfg.clone().unwrap_or_else(fallback_config)) {
        Ok(client) => match client.ping().await {
            Ok(version) => println!("docker        : reachable (API {version})"),
            Err(err) => {
                println!("docker        : NOT reachable ({err})");
                healthy = false;
            }
        },
        Err(err) => {
            println!("docker        : NOT configured ({err})");
            healthy = false;
        }
    }

    println!(
        "\nresult        : {}",
        if healthy {
            "all checks passed"
        } else {
            "issues found"
        }
    );
    if healthy {
        0
    } else {
        1
    }
}

struct LatencyReport {
    count: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    max_ms: f64,
    mean_ms: f64,
    errors: usize,
}

fn report(mut samples: Vec<f64>, errors: usize) -> LatencyReport {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let count = samples.len();
    if count == 0 {
        return LatencyReport {
            count: 0,
            min_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            max_ms: 0.0,
            mean_ms: 0.0,
            errors,
        };
    }
    let percentile = |p: f64| -> f64 {
        let index = ((p / 100.0) * count as f64).ceil() as usize;
        samples[index.saturating_sub(1).min(count - 1)]
    };
    let sum: f64 = samples.iter().sum();
    LatencyReport {
        count,
        min_ms: samples[0],
        p50_ms: percentile(50.0),
        p95_ms: percentile(95.0),
        max_ms: samples[count - 1],
        mean_ms: sum / count as f64,
        errors,
    }
}

async fn load_target(args: &[String]) -> (Config, String, u16) {
    let cfg = Config::load().unwrap_or_else(|_| fallback_config());
    let port = flag_value(args, "--port")
        .and_then(|p| p.parse().ok())
        .unwrap_or(cfg.port);
    let path = flag_value(args, "--path").unwrap_or_else(|| "/stats".to_string());
    (cfg, path, port)
}

async fn probe(args: Vec<String>) -> i32 {
    let (cfg, path, port) = load_target(&args).await;
    let requests: usize = flag_value(&args, "--requests")
        .and_then(|v| v.parse().ok())
        .unwrap_or(50);

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("http client error: {err}");
            return 1;
        }
    };

    let auth = security::basic_auth_header(&cfg.key);
    let mut samples = Vec::with_capacity(requests);
    let mut errors = 0usize;
    let mut last_status = String::new();

    for _ in 0..requests {
        let url = format!("http://127.0.0.1:{port}{path}");
        let started = Instant::now();
        match client.get(&url).header("Authorization", &auth).send().await {
            Ok(response) => {
                last_status = response.status().to_string();
                if !response.status().is_success() {
                    errors += 1;
                }
                samples.push(started.elapsed().as_secs_f64() * 1000.0);
            }
            Err(err) => {
                errors += 1;
                last_status = err.to_string();
            }
        }
    }

    let report = report(samples, errors);
    println!("probe            : GET {path} on 127.0.0.1:{port}");
    println!("requests         : {}", report.count);
    println!("errors           : {} ({})", report.errors, last_status);
    println!("latency min      : {:.3} ms", report.min_ms);
    println!("latency p50      : {:.3} ms", report.p50_ms);
    println!("latency p95      : {:.3} ms", report.p95_ms);
    println!("latency max      : {:.3} ms", report.max_ms);
    if report.count == 0 {
        println!("throughput       : n/a (no successful requests)");
    } else {
        println!(
            "throughput       : {:.0} req/s",
            1000.0 / report.mean_ms.max(0.001)
        );
    }
    if report.errors == report.count && report.count > 0 {
        1
    } else {
        0
    }
}

async fn bench(args: Vec<String>) -> i32 {
    let (cfg, path, port) = load_target(&args).await;
    let total: usize = flag_value(&args, "--requests")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    let concurrency: usize = flag_value(&args, "--concurrency")
        .and_then(|v| v.parse().ok())
        .unwrap_or(16)
        .max(1);

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(concurrency)
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            eprintln!("http client error: {err}");
            return 1;
        }
    };

    let auth = Arc::new(security::basic_auth_header(&cfg.key));
    let url = Arc::new(format!("http://127.0.0.1:{port}{path}"));
    let issued = Arc::new(AtomicUsize::new(0));
    let samples = Arc::new(Mutex::new(Vec::<f64>::with_capacity(total)));
    let errors = Arc::new(AtomicUsize::new(0));

    println!("benchmark        : {concurrency} workers, {total} requests -> {path}");
    let started = Instant::now();

    let mut workers = Vec::new();
    for _ in 0..concurrency {
        let client = client.clone();
        let auth = auth.clone();
        let url = url.clone();
        let issued = issued.clone();
        let samples = samples.clone();
        let errors = errors.clone();

        workers.push(tokio::spawn(async move {
            loop {
                if issued.fetch_add(1, Ordering::Relaxed) >= total {
                    break;
                }
                let begin = Instant::now();
                match client
                    .get(url.as_str())
                    .header("Authorization", auth.as_str())
                    .send()
                    .await
                {
                    Ok(response) => {
                        if !response.status().is_success() {
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                        let elapsed = begin.elapsed().as_secs_f64() * 1000.0;
                        if let Ok(mut guard) = samples.lock() {
                            guard.push(elapsed);
                        }
                    }
                    Err(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    for worker in workers {
        let _ = worker.await;
    }

    let elapsed = started.elapsed().as_secs_f64();
    let collected = samples.lock().map(|g| g.clone()).unwrap_or_default();
    let error_count = errors.load(Ordering::Relaxed);
    let report = report(collected, error_count);
    let completed = report.count;

    println!("completed        : {completed} requests in {elapsed:.2}s");
    println!(
        "throughput       : {:.0} req/s",
        (completed as f64) / elapsed.max(0.0001)
    );
    println!("errors           : {error_count}");
    println!("latency min      : {:.3} ms", report.min_ms);
    println!("latency p50      : {:.3} ms", report.p50_ms);
    println!("latency p95      : {:.3} ms", report.p95_ms);
    println!("latency max      : {:.3} ms", report.max_ms);
    println!("mean             : {:.3} ms", report.mean_ms);

    if completed == 0 {
        1
    } else {
        0
    }
}
