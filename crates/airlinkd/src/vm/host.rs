//! What this machine can do, and what has to be installed for it.

use crate::app::App;
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

pub const PACKAGES: &[&str] = &[
    "qemu-system-x86",
    "qemu-utils",
    "ovmf",
    "genisoimage",
    "wireguard-tools",
    "nftables",
    "iptables",
    "iproute2",
    "util-linux",
    "e2fsprogs",
];
const TOOLS: &[&str] = &["qemu-system-x86_64", "qemu-img", "genisoimage", "nft", "ip", "setpriv", "prlimit"];

pub fn systemd() -> bool {
    Path::new("/run/systemd/system").exists()
}
pub fn found(tool: &str) -> bool {
    ["/usr/bin", "/usr/sbin", "/usr/local/bin", "/usr/local/sbin", "/bin", "/sbin"]
        .iter()
        .any(|d| Path::new(d).join(tool).exists())
}
/// Runs a program and returns its output. The caller decides how long it may take.
pub async fn exec(cmd: &str, args: &[&str], input: Option<&[u8]>, secs: u64) -> anyhow::Result<String> {
    let mut c = Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("tool_missing: {cmd}: {e}"))?;
    if let (Some(t), Some(mut i)) = (input, c.stdin.take()) {
        let _ = tokio::io::AsyncWriteExt::write_all(&mut i, t).await;
    }
    let o = tokio::time::timeout(Duration::from_secs(secs), c.wait_with_output())
        .await
        .map_err(|_| anyhow::anyhow!("tool_failed: {cmd} took too long"))??;
    if o.status.success() {
        return Ok(String::from_utf8_lossy(&o.stdout).into_owned());
    }
    let e = String::from_utf8_lossy(&o.stderr);
    let tail: Vec<_> = e.trim().lines().rev().take(6).collect();
    anyhow::bail!("tool_failed: {cmd}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / "))
}
/// The service of the daemon has no access to most devices and its own view of the mounts. Work on the machine
/// itself is therefore handed to systemd.
pub async fn outside(cmd: &str, args: &[&str], secs: u64) -> anyhow::Result<String> {
    if !systemd() {
        return exec(cmd, args, None, secs).await;
    }
    let mut a = vec![
        "--quiet",
        "--pipe",
        "--wait",
        "--collect",
        "--setenv=LC_ALL=C",
        "--setenv=DEBIAN_FRONTEND=noninteractive",
        cmd,
    ];
    a.extend(args);
    exec("systemd-run", &a, None, secs).await
}

#[derive(Serialize)]
pub struct MountPoint {
    pub path: String,
    pub filesystem: String,
    pub device: String,
    pub total: u64,
    pub free: u64,
}
/// Real disks that are mounted somewhere sensible.
pub fn mounts() -> Vec<MountPoint> {
    parse_mounts(&std::fs::read_to_string("/proc/mounts").unwrap_or_default())
        .into_iter()
        .filter_map(|(device, path, filesystem)| {
            let f = rustix::fs::statvfs(&path).ok()?;
            Some(MountPoint {
                path,
                filesystem,
                device,
                total: f.f_blocks * f.f_frsize,
                free: f.f_bavail * f.f_frsize,
            })
        })
        .collect()
}
fn parse_mounts(text: &str) -> Vec<(String, String, String)> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (d, p, t, o) = (f.next()?, f.next()?, f.next()?, f.next()?);
            let ok = matches!(t, "ext4" | "xfs" | "btrfs" | "zfs" | "nfs" | "nfs4")
                && o.split(',').any(|x| x == "rw")
                // Escaped characters would need decoding. Such folders are simply not offered.
                && !p.contains('\\')
                && !["/boot", "/etc", "/run", "/proc", "/sys", "/usr", "/home", "/root", "/var/lib/docker"]
                    .iter()
                    .any(|x| p == *x || p.starts_with(&format!("{x}/")));
            (ok && seen.insert(d.to_owned())).then(|| (d.into(), p.into(), t.into()))
        })
        .collect()
}
/// Disks without partitions, filesystem or use. Only these may ever be formatted.
pub async fn blank() -> Vec<Value> {
    let t =
        exec("lsblk", &["-J", "-b", "-o", "NAME,PATH,SIZE,TYPE,FSTYPE,PTTYPE,MOUNTPOINT,MODEL,RO"], None, 10)
            .await
            .unwrap_or_default();
    parse_blank(&serde_json::from_str(&t).unwrap_or_default())
}
fn parse_blank(v: &Value) -> Vec<Value> {
    let none = |x: &Value| x.is_null() || x == "";
    v["blockdevices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| {
            matches!(d["type"].as_str(), Some("disk" | "loop"))
                && none(&d["fstype"])
                && none(&d["pttype"])
                && none(&d["mountpoint"])
                && d["children"].as_array().is_none_or(Vec::is_empty)
                && d["ro"] != true
                && d["size"].as_u64().unwrap_or(0) >= 1 << 30
        })
        .map(|d| json!({ "path": d["path"], "size": d["size"], "model": d["model"].as_str().map(str::trim) }))
        .collect()
}
/// Formats an empty disk and mounts it for good.
pub async fn prepare(device: &str) -> anyhow::Result<Value> {
    anyhow::ensure!(
        blank().await.iter().any(|d| d["path"] == device),
        "disk_not_empty: this disk is in use or has data on it"
    );
    // A second opinion: signatures that lsblk does not know from its cache.
    let sig = outside("wipefs", &["--no-act", "--parsable", device], 20).await?;
    anyhow::ensure!(
        sig.lines().all(|l| l.starts_with('#') || l.trim().is_empty()),
        "disk_not_empty: this disk has data on it"
    );
    outside("mkfs.ext4", &["-q", "-F", "-m", "0", "-L", "airlink-vm", device], 900).await?;
    let id = outside("blkid", &["-p", "-s", "UUID", "-o", "value", device], 20).await?;
    let id = super::uuid(id.trim())?.to_owned();
    let dir = format!("/mnt/airlink-{}", &id[..8]);
    std::fs::create_dir_all(&dir)?;
    let tab = std::fs::read_to_string("/etc/fstab").unwrap_or_default();
    let tab = format!(
        "{}{}UUID={id} {dir} ext4 defaults,nofail,discard 0 2\n",
        tab,
        if tab.is_empty() || tab.ends_with('\n') { "" } else { "\n" }
    );
    std::fs::write("/etc/fstab.airlink", tab)?;
    std::fs::rename("/etc/fstab.airlink", "/etc/fstab")?;
    if systemd() {
        exec("systemctl", &["daemon-reload"], None, 60).await?;
        let unit = exec("systemd-escape", &["-p", "--suffix=mount", &dir], None, 10).await?;
        exec("systemctl", &["start", unit.trim()], None, 60).await?;
    } else {
        exec("mount", &[&dir], None, 60).await?;
    }
    Ok(json!({ "mount": dir }))
}

pub async fn check(app: &Arc<App>) -> Value {
    let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let flags = cpu.lines().find(|l| l.starts_with("flags")).unwrap_or_default().to_owned();
    let hardware = flags.split_whitespace().any(|f| f == "vmx" || f == "svm");
    if hardware && !Path::new("/dev/kvm").exists() {
        let _ = outside("modprobe", &[if flags.contains("vmx") { "kvm_intel" } else { "kvm_amd" }], 20).await;
    }
    let kvm = Path::new("/dev/kvm").exists();
    let missing: Vec<_> = TOOLS.iter().filter(|t| !found(t)).collect();
    let version = exec("qemu-system-x86_64", &["--version"], None, 10)
        .await
        .ok()
        .and_then(|v| Some(v.lines().next()?.split_whitespace().nth(3)?.to_owned()));
    let inside = exec("systemd-detect-virt", &[], None, 10).await.ok().map(|v| v.trim().to_owned());
    let x86 = std::env::consts::ARCH == "x86_64";
    let ip = |v: Result<String, anyhow::Error>| {
        serde_json::from_str::<Value>(&v.unwrap_or_default()).unwrap_or_default()
    };
    let mut addresses = vec![];
    for i in ip(exec("ip", &["-j", "addr"], None, 10).await).as_array().into_iter().flatten() {
        let n = i["ifname"].as_str().unwrap_or_default();
        if n == "lo" || ["al", "br-", "docker", "veth", "wgal"].iter().any(|p| n.starts_with(p)) {
            continue;
        }
        for a in i["addr_info"].as_array().into_iter().flatten().filter(|a| a["scope"] != "link") {
            addresses.push(json!({ "device": n, "ip": a["local"], "prefix": a["prefixlen"] }));
        }
    }
    json!({
        "arch": std::env::consts::ARCH,
        "hardware": hardware,
        "kvm": kvm,
        "virtualization": inside.filter(|v| v != "none"),
        "missing": missing,
        "installable": found("apt-get"),
        "packages": PACKAGES.join(" "),
        "qemu": version,
        "wireguard": found("wg"),
        "firewall": app.cfg.network.firewall,
        "compatible": x86 && kvm && app.cfg.network.firewall,
        "emulation": x86 && app.cfg.network.firewall,
        "ready": x86 && missing.is_empty(),
        "mounts": mounts(),
        "disks": blank().await,
        "addresses": addresses,
        "fingerprint": super::peer::fingerprint(app).unwrap_or_default(),
    })
}
/// Installs QEMU and its helpers from the packages of the distribution.
pub async fn setup() -> anyhow::Result<()> {
    if TOOLS.iter().all(|t| found(t)) && found("wg") {
        return Ok(());
    }
    anyhow::ensure!(
        found("apt-get"),
        "setup_manual: only Debian and Ubuntu are set up automatically. Install QEMU, qemu-img, genisoimage and WireGuard yourself."
    );
    outside("apt-get", &["update", "-q"], 300).await?;
    let mut a = vec!["install", "-y", "-q", "--no-install-recommends", "-o", "DPkg::Lock::Timeout=120"];
    a.extend(PACKAGES);
    outside("apt-get", &a, 1200).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mounts_leave_out_system_folders() {
        let t = "/dev/sda1 / ext4 rw,relatime 0 0\n/dev/sda2 /boot ext4 rw 0 0\nproc /proc proc rw 0 0\n/dev/sdb /mnt/big xfs rw 0 0\n/dev/sdb /srv/again xfs rw 0 0\n/dev/sdc /mnt/ro ext4 ro 0 0\n/dev/sdd /mnt/a\\040b ext4 rw 0 0\n";
        let l: Vec<_> = parse_mounts(t).into_iter().map(|m| m.1).collect();
        assert_eq!(l, ["/", "/mnt/big"]);
    }
    #[test]
    fn only_empty_disks_can_be_formatted() {
        let d = |extra: Value| {
            let mut v = json!({ "path": "/dev/x", "type": "disk", "size": 4u64 << 30, "fstype": null, "pttype": null, "mountpoint": null, "ro": false });
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            parse_blank(&json!({ "blockdevices": [v] })).len()
        };
        assert_eq!(d(json!({})), 1);
        for bad in [
            json!({ "fstype": "ext4" }),
            json!({ "pttype": "gpt" }),
            json!({ "mountpoint": "/" }),
            json!({ "children": [{}] }),
            json!({ "ro": true }),
            json!({ "size": 1000 }),
            json!({ "type": "rom" }),
        ] {
            assert_eq!(d(bad.clone()), 0, "{bad}");
        }
    }
}
