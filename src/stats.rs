//! Host statistics sampled on a timer, so HTTP requests never pay for a
//! `/proc` read or a sysinfo refresh.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sysinfo::System;

use crate::config::Config;
use crate::log_error;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SystemStat {
    pub timestamp: String,
    #[serde(rename = "RamMax")]
    pub ram_max: String,
    #[serde(rename = "Ram")]
    pub ram: String,
    #[serde(rename = "CoresMax")]
    pub cores_max: usize,
    #[serde(rename = "Cores")]
    pub cores: String,
}

const MAX_AGE_MS: i64 = 30 * 60 * 1000;

static HISTORY: OnceLock<Mutex<Vec<SystemStat>>> = OnceLock::new();
static LATEST: OnceLock<Mutex<Option<SystemStat>>> = OnceLock::new();

fn history() -> &'static Mutex<Vec<SystemStat>> {
    HISTORY.get_or_init(|| Mutex::new(Vec::new()))
}

fn latest() -> &'static Mutex<Option<SystemStat>> {
    LATEST.get_or_init(|| Mutex::new(None))
}

fn sample(sys: &mut System) -> SystemStat {
    sys.refresh_cpu_usage();
    sys.refresh_memory();

    let total = sys.total_memory();
    let used = sys.used_memory();
    let usage = sys.global_cpu_usage();
    let cores = sys.cpus().len().max(1);

    SystemStat {
        timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        ram_max: format!("{:.2} MB", total as f64 / 1024.0 / 1024.0),
        ram: format!("{:.2} MB", used as f64 / 1024.0 / 1024.0),
        cores_max: cores,
        cores: format!("{usage:.2}%"),
    }
}

fn persist(cfg: &Config, entries: &[SystemStat]) {
    let path = cfg.storage_dir().join("systemStats.json");
    if let Ok(data) = serde_json::to_vec_pretty(entries) {
        if let Err(err) = crate::fsops::write_file_atomic(&path, &data) {
            log_error!("Failed to persist system stats: {err}");
        }
    }
}

pub fn history_snapshot() -> Vec<SystemStat> {
    history()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Load persisted history and start the sampler loop.
pub fn start(cfg: Config) {
    let path = cfg.storage_dir().join("systemStats.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(parsed) = serde_json::from_str::<Vec<SystemStat>>(&raw) {
            if let Ok(mut guard) = history().lock() {
                *guard = prune(parsed);
            }
        }
    }

    let interval = Duration::from_millis(cfg.stats_interval_ms);
    tokio::spawn(async move {
        let mut sys = System::new();
        // Prime the CPU counters so the first sample is meaningful.
        sys.refresh_cpu_usage();
        tokio::time::sleep(Duration::from_millis(250)).await;

        loop {
            let stat = sample(&mut sys);
            if let Ok(mut guard) = latest().lock() {
                *guard = Some(stat.clone());
            }
            let snapshot = {
                let mut guard = match history().lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.push(stat);
                prune_in_place(&mut guard);
                guard.clone()
            };
            persist(&cfg, &snapshot);
            tokio::time::sleep(interval).await;
        }
    });
}

fn prune(entries: Vec<SystemStat>) -> Vec<SystemStat> {
    let mut entries = entries;
    prune_in_place(&mut entries);
    entries
}

fn prune_in_place(entries: &mut Vec<SystemStat>) {
    let cutoff = chrono::Utc::now().timestamp_millis() - MAX_AGE_MS;
    entries.retain(|entry| {
        chrono::DateTime::parse_from_rfc3339(&entry.timestamp)
            .map(|ts| ts.timestamp_millis() >= cutoff)
            .unwrap_or(true)
    });
}

pub fn format_uptime(seconds: u64) -> String {
    let minutes = (seconds / 60) % 60;
    let hours = (seconds / 3600) % 24;
    let days = seconds / 86400;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || parts.is_empty() {
        parts.push(format!("{minutes}m"));
    }
    parts.join(" ")
}
