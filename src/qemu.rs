//! Experimental QEMU node support.
//!
//! Enabled with `qemu=true` in the daemon config (environment, `.env`, or
//! `config.json`). Gives the node a disk pool (qcow2 images) and a small VM
//! manager with Cloud-Init (NoCloud seed ISO) support. This is experimental:
//! it expects `qemu-system-x86_64` and `qemu-img` on the node PATH, and
//! `cloud-localds`, `genisoimage` or `mkisofs` for Cloud-Init seed images.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::error::{ApiError, ApiResult};

const MAX_DISK_GB: u64 = 4096;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmCloudInit {
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, rename = "sshKeys")]
    pub ssh_keys: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VmRecord {
    pub id: String,
    pub name: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub disk: String,
    #[serde(default)]
    pub iso: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub cloud_init: bool,
    #[serde(default)]
    pub seed_iso: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub warnings: Vec<String>,
}

fn ensure_enabled(cfg: &Config) -> ApiResult<()> {
    if cfg.qemu {
        Ok(())
    } else {
        Err(ApiError::bad(
            "Experimental QEMU support is disabled on this node. Set qemu=true in the daemon config and restart it.",
        ))
    }
}

fn qemu_dir(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("qemu")
}

fn pool_dir(cfg: &Config) -> PathBuf {
    qemu_dir(cfg).join("pool")
}

fn vms_dir(cfg: &Config) -> PathBuf {
    qemu_dir(cfg).join("vms")
}

fn seed_dir(cfg: &Config) -> PathBuf {
    qemu_dir(cfg).join("seed")
}

fn logs_dir(cfg: &Config) -> PathBuf {
    qemu_dir(cfg).join("logs")
}

fn ensure_dirs(cfg: &Config) -> ApiResult<()> {
    for dir in [pool_dir(cfg), vms_dir(cfg), seed_dir(cfg), logs_dir(cfg)] {
        fs::create_dir_all(&dir).map_err(|e| ApiError::internal(format!("qemu dir: {e}")))?;
    }
    Ok(())
}

fn find_bin(names: &[&str], env_name: &str) -> Option<String> {
    if let Ok(custom) = std::env::var(env_name) {
        let custom = custom.trim();
        if !custom.is_empty() && Path::new(custom).exists() {
            return Some(custom.to_string());
        }
    }
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    for name in names {
        let candidate = format!("{name}{suffix}");
        if let Ok(path) = which(&candidate) {
            return Some(path);
        }
    }
    None
}

fn which(name: &str) -> Result<String, ()> {
    let path = std::env::var_os("PATH").ok_or(())?;
    for dir in std::env::split_paths(&path) {
        let full = dir.join(name);
        if full.is_file() {
            return Ok(full.display().to_string());
        }
    }
    Err(())
}

fn qemu_system() -> Option<String> {
    find_bin(
        &["qemu-system-x86_64", "qemu-system-x86_64.exe"],
        "QEMU_SYSTEM",
    )
}

fn qemu_img() -> Option<String> {
    find_bin(&["qemu-img", "qemu-img.exe"], "QEMU_IMG")
}

fn seed_tool() -> Option<(String, &'static str)> {
    if let Some(bin) = find_bin(&["cloud-localds"], "CLOUD_LOCALDS") {
        return Some((bin, "cloud-localds"));
    }
    if let Some(bin) = find_bin(&["genisoimage"], "GENISOIMAGE") {
        return Some((bin, "genisoimage"));
    }
    if let Some(bin) = find_bin(&["mkisofs"], "MKISOFS") {
        return Some((bin, "mkisofs"));
    }
    if let Some(bin) = find_bin(&["hdiutil"], "HDIUTIL") {
        return Some((bin, "hdiutil"));
    }
    None
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Valid file stem: letters, digits, dot, dash, underscore. No slashes.
fn safe_name(raw: &str) -> ApiResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(ApiError::bad("Name must be 1-64 characters."));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || name.starts_with('.')
        || name.contains("..")
    {
        return Err(ApiError::bad(
            "Name may only contain letters, digits, dot, dash and underscore.",
        ));
    }
    Ok(name.to_string())
}

/// Resolves a pool file. Allows .qcow2, .img and .iso.
fn pool_path(cfg: &Config, name: &str) -> ApiResult<PathBuf> {
    let name = safe_name(name)?;
    let lower = name.to_ascii_lowercase();
    if !(lower.ends_with(".qcow2") || lower.ends_with(".img") || lower.ends_with(".iso")) {
        return Err(ApiError::bad(
            "Pool files must end with .qcow2, .img or .iso.",
        ));
    }
    Ok(pool_dir(cfg).join(name))
}

fn list_json(dir: &Path) -> Vec<Value> {
    let mut rows = Vec::new();
    let Ok(read) = fs::read_dir(dir) else {
        return rows;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        let kind = if lower.ends_with(".iso") {
            "iso"
        } else if lower.ends_with(".qcow2") || lower.ends_with(".img") {
            "disk"
        } else {
            continue;
        };
        let meta = entry.metadata().ok();
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let on_disk = size;
        rows.push(json!({
            "name": name,
            "kind": kind,
            "sizeBytes": size,
            "usedBytes": on_disk,
            "createdAt": 0,
        }));
    }
    rows.sort_by(|a, b| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    });
    rows
}

fn load_vms(cfg: &Config) -> Vec<VmRecord> {
    let mut rows = Vec::new();
    let Ok(read) = fs::read_dir(vms_dir(cfg)) else {
        return rows;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Ok(text) = fs::read_to_string(&path) {
            if let Ok(record) = serde_json::from_str::<VmRecord>(&text) {
                rows.push(record);
            }
        }
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    rows
}

fn save_vm(cfg: &Config, record: &VmRecord) -> ApiResult<()> {
    ensure_dirs(cfg)?;
    let path = vms_dir(cfg).join(format!("{}.json", record.id));
    let text = serde_json::to_string_pretty(record)
        .map_err(|e| ApiError::internal(format!("vm encode: {e}")))?;
    fs::write(path, text).map_err(|e| ApiError::internal(format!("vm save: {e}")))
}

fn find_vm(cfg: &Config, id: &str) -> ApiResult<VmRecord> {
    let id = safe_name(id)?;
    load_vms(cfg)
        .into_iter()
        .find(|vm| vm.id == id)
        .ok_or_else(|| ApiError::not_found("Virtual machine not found."))
}

fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let ok = unsafe { libc::kill(pid as i32, 0) } == 0;
        ok
    }
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        match output {
            Ok(out) => String::from_utf8_lossy(&out.stdout).contains(&pid.to_string()),
            Err(_) => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

fn vm_json(vm: &VmRecord) -> Value {
    let running = vm.pid.map(pid_alive).unwrap_or(false);
    json!({
        "id": vm.id,
        "name": vm.name,
        "cpus": vm.cpus,
        "memoryMb": vm.memory_mb,
        "disk": vm.disk,
        "iso": vm.iso,
        "sshPort": vm.ssh_port,
        "cloudInit": vm.cloud_init,
        "seedIso": vm.seed_iso,
        "pid": if running { vm.pid } else { None },
        "running": running,
        "createdAt": vm.created_at,
        "warnings": vm.warnings,
    })
}

pub fn info(cfg: &Config) -> Value {
    let q = qemu_system();
    let img = qemu_img();
    let seed = seed_tool();
    let disks = if cfg.qemu { list_json(&pool_dir(cfg)) } else { Vec::new() };
    let vms = if cfg.qemu { load_vms(cfg) } else { Vec::new() };
    let running = vms
        .iter()
        .filter(|vm| vm.pid.map(pid_alive).unwrap_or(false))
        .count();
    let total: u64 = disks
        .iter()
        .filter_map(|d| d["sizeBytes"].as_u64())
        .sum::<u64>();
    json!({
        "enabled": cfg.qemu,
        "experimental": true,
        "qemuSystem": q.is_some(),
        "qemuImg": img.is_some(),
        "seedTool": seed.as_ref().map(|(_, kind)| *kind),
        "poolDir": pool_dir(cfg).display().to_string(),
        "diskCount": disks.len(),
        "totalBytes": total,
        "vmCount": vms.len(),
        "runningVms": running,
        "message": if cfg.qemu {
            if q.is_none() || img.is_none() {
                "QEMU binaries were not found on PATH. Install QEMU or set QEMU_SYSTEM and QEMU_IMG."
            } else if seed.is_none() {
                "QEMU is ready. Install cloud-localds, genisoimage or mkisofs to use Cloud-Init."
            } else {
                "QEMU support is enabled."
            }
        } else {
            "Set qemu=true in the daemon config and restart the daemon."
        },
    })
}

pub fn pool(cfg: &Config) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    ensure_dirs(cfg)?;
    let files = list_json(&pool_dir(cfg));
    let total: u64 = files.iter().filter_map(|d| d["sizeBytes"].as_u64()).sum();
    let used: u64 = files.iter().filter_map(|d| d["usedBytes"].as_u64()).sum();
    Ok(json!({ "files": files, "totalBytes": total, "usedBytes": used, "poolDir": pool_dir(cfg).display().to_string() }))
}

pub fn pool_create(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    ensure_dirs(cfg)?;
    let raw_name = body
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Disk name is required."))?;
    let mut name = safe_name(raw_name)?;
    if !name.contains('.') {
        name.push_str(".qcow2");
    }
    let path = pool_path(cfg, &name)?;
    if path.exists() {
        return Err(ApiError::bad(format!("Disk {name} already exists in the pool.")));
    }
    let size_gb = body
        .get("sizeGb")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| ApiError::bad("sizeGb is required."))?;
    if size_gb == 0 || size_gb > MAX_DISK_GB {
        return Err(ApiError::bad(format!("Size must be 1-{MAX_DISK_GB} GB.")));
    }
    let format = if name.to_ascii_lowercase().ends_with(".iso") {
        "raw"
    } else {
        "qcow2"
    };
    let img = qemu_img().ok_or_else(|| {
        ApiError::bad("qemu-img was not found on this node. Install QEMU first.")
    })?;
    let output = Command::new(&img)
        .args(["create", "-f", format, &path.display().to_string(), &format!("{size_gb}G")])
        .output()
        .map_err(|e| ApiError::internal(format!("qemu-img: {e}")))?;
    if !output.status.success() {
        return Err(ApiError::internal(format!(
            "qemu-img create failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(json!({ "message": format!("Disk {name} created."), "name": name }))
}

pub fn pool_resize(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Disk name is required."))?;
    let path = pool_path(cfg, name)?;
    if !path.is_file() {
        return Err(ApiError::not_found("Disk not found in the pool."));
    }
    if name.to_ascii_lowercase().ends_with(".iso") {
        return Err(ApiError::bad("ISO files cannot be resized."));
    }
    let size_gb = body
        .get("sizeGb")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| ApiError::bad("sizeGb is required."))?;
    if size_gb == 0 || size_gb > MAX_DISK_GB {
        return Err(ApiError::bad(format!("Size must be 1-{MAX_DISK_GB} GB.")));
    }
    let img = qemu_img().ok_or_else(|| {
        ApiError::bad("qemu-img was not found on this node. Install QEMU first.")
    })?;
    let output = Command::new(&img)
        .args(["resize", &path.display().to_string(), &format!("{size_gb}G")])
        .output()
        .map_err(|e| ApiError::internal(format!("qemu-img: {e}")))?;
    if !output.status.success() {
        return Err(ApiError::internal(format!(
            "qemu-img resize failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(json!({ "message": format!("Disk {name} resized to {size_gb} GB.") }))
}

pub fn pool_delete(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    let name = body
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Disk name is required."))?;
    let path = pool_path(cfg, name)?;
    if !path.is_file() {
        return Err(ApiError::not_found("Disk not found in the pool."));
    }
    if let Some(vm) = load_vms(cfg).into_iter().find(|vm| vm.disk == name) {
        return Err(ApiError::bad(format!(
            "Disk {name} is attached to VM {}. Delete the VM first.",
            vm.name
        )));
    }
    fs::remove_file(&path).map_err(|e| ApiError::internal(format!("delete disk: {e}")))?;
    Ok(json!({ "message": format!("Disk {name} deleted.") }))
}

fn yaml_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn vms(cfg: &Config) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    ensure_dirs(cfg)?;
    let list: Vec<Value> = load_vms(cfg).iter().map(vm_json).collect();
    Ok(json!({ "vms": list }))
}

pub fn vm_logs(cfg: &Config, id: &str) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    let vm = find_vm(cfg, id)?;
    let path = logs_dir(cfg).join(format!("{}.log", vm.id));
    let text = fs::read_to_string(&path).unwrap_or_default();
    let tail: Vec<&str> = text.lines().rev().take(200).collect();
    let mut lines = tail;
    lines.reverse();
    Ok(json!({ "logs": lines.join("\n") }))
}

fn write_cloud_init(cfg: &Config, vm: &VmRecord, seed: &VmCloudInit) -> ApiResult<Option<PathBuf>> {
    let Some((tool, kind)) = seed_tool() else {
        return Ok(None);
    };
    let dir = seed_dir(cfg).join(&vm.id);
    fs::create_dir_all(&dir).map_err(|e| ApiError::internal(format!("seed dir: {e}")))?;
    let user = if seed.user.trim().is_empty() {
        "airlink".to_string()
    } else {
        safe_name(&seed.user)?
    };
    let hostname = vm.name.to_ascii_lowercase().replace('_', "-");
    let mut user_data = String::from("#cloud-config\n");
    user_data.push_str(&format!("hostname: {hostname}\n"));
    user_data.push_str("users:\n");
    user_data.push_str(&format!("  - name: {user}\n"));
    user_data.push_str("    sudo: ALL=(ALL) NOPASSWD:ALL\n");
    user_data.push_str("    shell: /bin/bash\n");
    user_data.push_str("    lock_passwd: false\n");
    let keys: Vec<String> = seed
        .ssh_keys
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    if !keys.is_empty() {
        user_data.push_str("    ssh_authorized_keys:\n");
        for key in &keys {
            user_data.push_str(&format!("      - {}\n", yaml_quote(key)));
        }
    }
    if !seed.password.is_empty() {
        user_data.push_str("chpasswd:\n  expire: false\n  list: |\n");
        user_data.push_str(&format!("    {user}:{}\n", seed.password));
        user_data.push_str("ssh_pwauth: true\n");
    }
    user_data.push_str("package_update: false\n");
    let meta_data = format!("instance-id: {}\nlocal-hostname: {}\n", vm.id, hostname);

    let user_path = dir.join("user-data");
    let meta_path = dir.join("meta-data");
    fs::write(&user_path, user_data).map_err(|e| ApiError::internal(format!("seed write: {e}")))?;
    fs::write(&meta_path, meta_data).map_err(|e| ApiError::internal(format!("seed write: {e}")))?;
    let iso_path = dir.join("seed.iso");
    let _ = fs::remove_file(&iso_path);
    let output = match kind {
        "cloud-localds" => Command::new(&tool)
            .arg(&iso_path)
            .arg(&user_path)
            .arg(&meta_path)
            .output(),
        "genisoimage" | "mkisofs" => Command::new(&tool)
            .args(["-output"])
            .arg(&iso_path)
            .args(["-volid", "cidata", "-joliet", "-rock"])
            .arg(&user_path)
            .arg(&meta_path)
            .output(),
        "hdiutil" => Command::new(&tool)
            .arg("makehybrid")
            .args(["-iso", "-joliet", "-default-volume-name", "cidata", "-o"])
            .arg(&iso_path)
            .arg(&dir)
            .output(),
        _ => return Ok(None),
    }
    .map_err(|e| ApiError::internal(format!("seed iso: {e}")))?;
    if output.status.success() && iso_path.is_file() {
        Ok(Some(iso_path))
    } else {
        Ok(None)
    }
}

pub fn vm_create(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    ensure_dirs(cfg)?;
    if qemu_system().is_none() {
        return Err(ApiError::bad(
            "qemu-system-x86_64 was not found on this node. Install QEMU first.",
        ));
    }
    let name = safe_name(
        body.get("name")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::bad("VM name is required."))?,
    )?;
    if load_vms(cfg).iter().any(|vm| vm.name.eq_ignore_ascii_case(&name)) {
        return Err(ApiError::bad(format!("A virtual machine named {name} already exists.")));
    }
    let cpus = body.get("cpus").and_then(|v| v.as_u64()).unwrap_or(2).clamp(1, 128) as u32;
    let memory_mb = body
        .get("memoryMb")
        .and_then(|v| v.as_u64())
        .unwrap_or(1024)
        .clamp(128, 1_048_576);
    let disk_size = body.get("diskGb").and_then(|v| v.as_u64()).unwrap_or(10);
    if disk_size == 0 || disk_size > MAX_DISK_GB {
        return Err(ApiError::bad(format!("Disk size must be 1-{MAX_DISK_GB} GB.")));
    }
    let requested_disk = body.get("disk").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty());
    let mut disk_name = match requested_disk {
        Some(raw) => {
            let mut parsed = safe_name(raw)?;
            if !parsed.contains('.') {
                parsed.push_str(".qcow2");
            }
            parsed
        }
        None => format!("{name}.qcow2"),
    };
    let disk_path = pool_path(cfg, &disk_name)?;
    let mut warnings: Vec<String> = Vec::new();
    if disk_path.is_file() {
        if requested_disk.is_some() {
            warnings.push(format!("Using existing pool disk {disk_name}."));
        } else {
            return Err(ApiError::bad(format!(
                "Disk {disk_name} already exists in the pool. Choose another name or attach the existing disk."
            )));
        }
    } else {
        let img = qemu_img().ok_or_else(|| {
            ApiError::bad("qemu-img was not found on this node. Install QEMU first.")
        })?;
        let output = Command::new(&img)
            .args([
                "create",
                "-f",
                "qcow2",
                &disk_path.display().to_string(),
                &format!("{disk_size}G"),
            ])
            .output()
            .map_err(|e| ApiError::internal(format!("qemu-img: {e}")))?;
        if !output.status.success() {
            return Err(ApiError::internal(format!(
                "qemu-img create failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    let iso = match body.get("iso").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let iso_name = safe_name(raw)?;
            let path = pool_path(cfg, &iso_name)?;
            if !iso_name.to_ascii_lowercase().ends_with(".iso") || !path.is_file() {
                return Err(ApiError::bad(format!("ISO {iso_name} was not found in the pool.")));
            }
            Some(iso_name)
        }
        None => None,
    };
    let ssh_port = body
        .get("sshPort")
        .and_then(|v| v.as_u64())
        .filter(|p| *p >= 1 && *p <= 65535)
        .map(|p| p as u16);
    if let Some(port) = ssh_port {
        if load_vms(cfg).iter().any(|vm| vm.ssh_port == Some(port)) {
            disk_name.clear();
            let _ = fs::remove_file(&disk_path);
            return Err(ApiError::bad(format!("SSH port {port} is already used by another VM.")));
        }
    }
    let mut record = VmRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.clone(),
        cpus,
        memory_mb,
        disk: disk_name.clone(),
        iso,
        ssh_port,
        cloud_init: false,
        seed_iso: None,
        pid: None,
        created_at: now_secs(),
        warnings: warnings.clone(),
    };
    let cloud = VmCloudInit {
        user: body
            .get("user")
            .and_then(|v| v.as_str())
            .unwrap_or("airlink")
            .to_string(),
        password: body
            .get("password")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        ssh_keys: body
            .get("sshKeys")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    let wants_cloud = body
        .get("cloudInit")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
        || !cloud.password.is_empty()
        || !cloud.ssh_keys.trim().is_empty();
    if wants_cloud {
        match write_cloud_init(cfg, &record, &cloud)? {
            Some(path) => {
                record.cloud_init = true;
                record.seed_iso = Some(path.display().to_string());
            }
            None => {
                warnings.push(
                    "Cloud-Init seed ISO was not created: install cloud-localds, genisoimage or mkisofs on the node."
                        .to_string(),
                );
                record.warnings = warnings;
            }
        }
    }
    save_vm(cfg, &record)?;
    Ok(json!({ "message": format!("Virtual machine {name} created."), "vm": vm_json(&record) }))
}

fn start_vm(cfg: &Config, vm: &mut VmRecord) -> ApiResult<()> {
    if vm.pid.map(pid_alive).unwrap_or(false) {
        return Err(ApiError::bad("Virtual machine is already running."));
    }
    let bin = qemu_system().ok_or_else(|| {
        ApiError::bad("qemu-system-x86_64 was not found on this node. Install QEMU first.")
    })?;
    let disk = pool_path(cfg, &vm.disk)?;
    if !disk.is_file() {
        return Err(ApiError::bad(format!("Disk {} is missing from the pool.", vm.disk)));
    }
    let log_path = logs_dir(cfg).join(format!("{}.log", vm.id));
    let serial_path = qemu_dir(cfg).join(format!("{}-serial.log", vm.id));
    let mut cmd = Command::new(&bin);
    cmd.arg("-name").arg(&vm.name);
    cmd.arg("-m").arg(vm.memory_mb.to_string());
    cmd.arg("-smp").arg(vm.cpus.to_string());
    cmd.arg("-drive")
        .arg(format!("file={},if=virtio,format=qcow2", disk.display()));
    let mut boot = "c";
    if let Some(iso) = &vm.iso {
        let iso_path = pool_path(cfg, iso)?;
        if iso_path.is_file() {
            cmd.arg("-drive")
                .arg(format!("file={},media=cdrom,readonly=on", iso_path.display()));
            boot = "d";
        }
    }
    if let Some(seed) = &vm.seed_iso {
        let seed_path = PathBuf::from(seed);
        if seed_path.is_file() {
            cmd.arg("-drive")
                .arg(format!("file={},media=cdrom,readonly=on", seed_path.display()));
            if boot == "c" {
                boot = "d";
            }
        }
    }
    cmd.arg("-boot").arg(boot);
    if let Some(port) = vm.ssh_port {
        cmd.arg("-netdev")
            .arg(format!("user,id=net0,hostfwd=tcp:0.0.0.0:{port}-:22"))
            .args(["-device", "virtio-net-pci,netdev=net0"]);
    } else {
        cmd.args(["-nic", "user,model=virtio-net-pci"]);
    }
    cmd.args(["-display", "none"]);
    cmd.arg("-serial").arg(format!("file:{}", serial_path.display()));
    let pidfile = qemu_dir(cfg).join(format!("{}-qemu.pid", vm.id));
    let _ = fs::remove_file(&pidfile);

    #[cfg(unix)]
    let pid: u32 = {
        cmd.arg("-daemonize");
        cmd.arg("-pidfile").arg(&pidfile);
        let output = cmd
            .output()
            .map_err(|e| ApiError::internal(format!("qemu start: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let _ = fs::write(&log_path, format!("[{}] start failed: {stderr}\n", timestamp()));
            return Err(ApiError::internal(if stderr.is_empty() {
                "QEMU exited right after start.".to_string()
            } else {
                format!("QEMU failed to start: {stderr}")
            }));
        }
        fs::read_to_string(&pidfile)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
            .ok_or_else(|| ApiError::internal("QEMU started but wrote no PID file."))?
    };

    #[cfg(windows)]
    let pid: u32 = {
        cmd.stdin(std::process::Stdio::null());
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        let child = cmd
            .spawn()
            .map_err(|e| ApiError::internal(format!("qemu start: {e}")))?;
        child.id()
    };

    std::thread::sleep(std::time::Duration::from_millis(350));
    if !pid_alive(pid) {
        let detail = fs::read_to_string(&serial_path).unwrap_or_default();
        let tail: String = detail.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
        let _ = fs::write(
            &log_path,
            format!("[{}] QEMU exited right after start.\n{tail}\n", timestamp()),
        );
        return Err(ApiError::internal(if tail.is_empty() {
            "QEMU exited right after start. Check the VM disk and ISO.".to_string()
        } else {
            format!("QEMU exited right after start: {tail}")
        }));
    }
    vm.pid = Some(pid);
    Ok(())
}

pub fn vm_action(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("VM id is required."))?;
    let action = body
        .get("action")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("Action is required."))?;
    let mut vm = find_vm(cfg, id)?;
    let running = vm.pid.map(pid_alive).unwrap_or(false);
    match action {
        "start" => {
            start_vm(cfg, &mut vm)?;
            save_vm(cfg, &vm)?;
            Ok(json!({ "message": format!("Virtual machine {} started.", vm.name), "vm": vm_json(&vm) }))
        }
        "stop" | "kill" => {
            if !running {
                vm.pid = None;
                save_vm(cfg, &vm)?;
                return Ok(json!({ "message": "Virtual machine is not running.", "vm": vm_json(&vm) }));
            }
            if let Some(pid) = vm.pid {
                #[cfg(unix)]
                unsafe {
                    libc::kill(pid as i32, libc::SIGTERM);
                }
                #[cfg(windows)]
                {
                    let _ = Command::new("taskkill")
                        .args(["/PID", &pid.to_string(), "/T", "/F"])
                        .output();
                }
            }
            vm.pid = None;
            save_vm(cfg, &vm)?;
            Ok(json!({ "message": format!("Virtual machine {} stopped.", vm.name), "vm": vm_json(&vm) }))
        }
        _ => Err(ApiError::bad("Unknown VM action. Use start or stop.")),
    }
}

pub fn vm_delete(cfg: &Config, body: &Value) -> ApiResult<Value> {
    ensure_enabled(cfg)?;
    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ApiError::bad("VM id is required."))?;
    let vm = find_vm(cfg, id)?;
    if vm.pid.map(pid_alive).unwrap_or(false) {
        if let Some(pid) = vm.pid {
            #[cfg(unix)]
            unsafe {
                libc::kill(pid as i32, libc::SIGTERM);
            }
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .output();
            }
        }
    }
    let _ = fs::remove_file(vms_dir(cfg).join(format!("{}.json", vm.id)));
    let _ = fs::remove_dir_all(seed_dir(cfg).join(&vm.id));
    let _ = fs::remove_file(logs_dir(cfg).join(format!("{}.log", vm.id)));
    let _ = fs::remove_file(qemu_dir(cfg).join(format!("{}-serial.log", vm.id)));
    if body.get("deleteDisk").and_then(|v| v.as_bool()).unwrap_or(false) {
        if let Ok(path) = pool_path(cfg, &vm.disk) {
            let _ = fs::remove_file(path);
        }
    }
    Ok(json!({ "message": format!("Virtual machine {} deleted.", vm.name) }))
}
