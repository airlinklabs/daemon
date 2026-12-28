//! Environment configuration.
//!
//! Mirrors `src/utils/config.ts` from the Node daemon. Variable names are kept
//! identical (including the lower-case `remote`, `key`, `port`) so existing
//! `.env` files keep working with no changes.

use std::env;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompatMode {
    /// Native implementation, portable behaviour everywhere.
    Auto,
    /// Force the portable code paths (no shell-outs, no unix-only hints).
    Force,
    /// Allow platform-optimised paths (e.g. O_NOFOLLOW leaf opens on unix).
    Off,
}

impl CompatMode {
    pub fn parse(raw: &str) -> CompatMode {
        match raw.trim().to_ascii_lowercase().as_str() {
            "force" | "on" | "true" | "1" => CompatMode::Force,
            "off" | "false" | "0" => CompatMode::Off,
            _ => CompatMode::Auto,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            CompatMode::Auto => "auto",
            CompatMode::Force => "force",
            CompatMode::Off => "off",
        }
    }

    /// True when portable (non platform-specific) code paths should be used.
    pub fn portable(&self) -> bool {
        !matches!(self, CompatMode::Off)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub remote: String,
    pub key: String,
    pub port: u16,
    pub debug: bool,
    pub environment: String,
    pub version: String,
    pub stats_interval_ms: u64,
    pub require_hmac: bool,
    pub allowed_ips: Vec<IpAddr>,
    pub data_dir: PathBuf,
    pub docker_host: Option<String>,
    pub compat: CompatMode,
    pub max_body_bytes: usize,
    pub max_requests_per_minute: u32,
    pub skip_docker_check: bool,
    /// Experimental QEMU support (disk pool + virtual machines).
    pub qemu: bool,
}

/// CLI overrides (`--port`, `--compat`, …) take precedence over everything.
static OVERRIDES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
    std::sync::OnceLock::new();

pub fn set_override(name: &str, value: &str) {
    let store = OVERRIDES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(mut map) = store.lock() {
        map.insert(name.to_string(), value.to_string());
    }
}

fn override_value(name: &str) -> Option<String> {
    OVERRIDES
        .get()
        .and_then(|store| store.lock().ok())
        .and_then(|map| map.get(name).cloned())
}

/// Parse `.env` without mutating the process environment.
///
/// On Windows environment variables are case-insensitive, so a host-provided
/// `PORT` would otherwise shadow the daemon's lower-case `port` through
/// `env::var`. Reading the file directly and matching process variables by
/// exact case keeps Linux/macOS behaviour identical on every platform.
fn read_dotenv() -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    if let Ok(iter) = dotenvy::from_filename_iter(".env") {
        for item in iter.flatten() {
            map.insert(item.0, item.1);
        }
    }
    map
}

fn exact_env(name: &str) -> Option<String> {
    env::vars_os()
        .find(|(key, _)| key.to_str() == Some(name))
        .and_then(|(_, value)| value.into_string().ok())
}

struct Env {
    file: std::collections::HashMap<String, String>,
}

impl Env {
    fn new() -> Env {
        Env {
            file: read_dotenv(),
        }
    }

    fn get(&self, name: &str, default: &str) -> String {
        if let Some(value) = override_value(name) {
            if !value.is_empty() {
                return value;
            }
        }
        if let Some(value) = exact_env(name) {
            if !value.is_empty() {
                return value;
            }
        }
        if let Some(value) = self.file.get(name) {
            if !value.is_empty() {
                return value.clone();
            }
        }
        default.to_string()
    }

    fn bool(&self, name: &str, default: bool) -> bool {
        if let Some(value) = override_value(name) {
            return matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        if let Some(value) = exact_env(name) {
            return matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        match self.file.get(name) {
            Some(value) => matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ),
            None => default,
        }
    }
}

/// Reads `qemu` from `<data_dir>/config.json` or `<data_dir>/storage/config.json`.
fn config_file_qemu(data_dir: &PathBuf) -> bool {
    for path in [data_dir.join("config.json"), data_dir.join("storage").join("config.json")] {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if let Some(flag) = value.get("qemu") {
            let enabled = match flag {
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::String(s) => matches!(
                    s.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                ),
                serde_json::Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
                _ => false,
            };
            return enabled;
        }
    }
    false
}

pub const DEFAULT_KEY: &str = "00000000000000000000000000000000";

impl Config {
    pub fn load() -> Result<Config, String> {
        let env = Env::new();

        let port_raw = env.get("port", "3002");
        let port: u16 = port_raw
            .parse()
            .map_err(|_| format!("invalid port: {port_raw}"))?;

        let key = env.get("key", DEFAULT_KEY);

        let stats_interval_ms = env
            .get("STATS_INTERVAL", "10000")
            .parse::<u64>()
            .unwrap_or(10_000)
            .max(1_000);

        let allowed_ips = env
            .get("ALLOWED_IPS", "")
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|s| IpAddr::from_str(s).ok())
            .collect::<Vec<_>>();

        let data_dir = {
            let raw = env.get("DATA_DIR", "");
            if raw.is_empty() {
                env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
            } else {
                PathBuf::from(raw)
            }
        };

        let compat = CompatMode::parse(&env.get("COMPAT_MODE", "auto"));

        let max_body_bytes = env
            .get("MAX_BODY_MB", "100")
            .parse::<usize>()
            .unwrap_or(100)
            .saturating_mul(1024 * 1024);

        let max_requests_per_minute = env
            .get("RATE_LIMIT_PER_MINUTE", "300")
            .parse::<u32>()
            .unwrap_or(300);

        let docker_host = {
            let raw = env.get("DOCKER_HOST", "");
            if raw.is_empty() {
                None
            } else {
                Some(raw)
            }
        };

        let skip_docker_check = env.bool("SKIP_DOCKER_CHECK", false);

        // `qemu=true` can come from the environment/.env or from config.json.
        // It is only enabled when explicitly set to a truthy value.
        let qemu = env.bool("QEMU", false) || config_file_qemu(&data_dir);

        Ok(Config {
            qemu,
            skip_docker_check,
            remote: env.get("remote", "localhost"),
            key,
            port,
            debug: env.bool("DEBUG", false),
            environment: env.get("environment", "development"),
            version: env.get("version", env!("CARGO_PKG_VERSION")),
            stats_interval_ms,
            require_hmac: env.bool("REQUIRE_HMAC", false),
            allowed_ips,
            data_dir,
            docker_host,
            compat,
            max_body_bytes,
            max_requests_per_minute,
        })
    }

    pub fn volumes_dir(&self) -> PathBuf {
        self.data_dir.join("volumes")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn storage_dir(&self) -> PathBuf {
        self.data_dir.join("storage")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn volume_path(&self, id: &str) -> PathBuf {
        self.volumes_dir().join(id)
    }

    /// Redacted view used by `dev config` and startup logging.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "remote": self.remote,
            "port": self.port,
            "environment": self.environment,
            "version": self.version,
            "debug": self.debug,
            "requireHmac": self.require_hmac,
            "allowedIps": self.allowed_ips.iter().map(|ip| ip.to_string()).collect::<Vec<_>>(),
            "dataDir": self.data_dir.display().to_string(),
            "dockerHost": self.docker_host,
            "compatMode": self.compat.as_str(),
            "statsIntervalMs": self.stats_interval_ms,
            "qemu": self.qemu,
            "key": if self.key == DEFAULT_KEY { "[default-key]" } else { "[redacted]" },
        })
    }
}
