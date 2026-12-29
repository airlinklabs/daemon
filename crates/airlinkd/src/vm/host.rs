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
/// The folder that is always there, and the disk it is on. That disk is not offered a second time.
fn data_folder(app: &App) -> Value {
    let dir = app.cfg.data_dir.canonicalize().unwrap_or_else(|_| app.cfg.data_dir.clone());
    let mount = std::fs::read_to_string("/proc/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split(' ').nth(1))
        .filter(|m| dir.starts_with(m))
        .max_by_key(|m| m.len())
        .unwrap_or("/")
        .to_owned();
    let f = rustix::fs::statvfs(&dir).ok();
    json!({
        "path": app.cfg.data_dir,
        "mount": mount,
        "total": f.as_ref().map_or(0, |f| f.f_blocks * f.f_frsize),
        "free": f.as_ref().map_or(0, |f| f.f_bavail * f.f_frsize),
    })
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
async fn lsblk() -> Value {
    let t =
        exec("lsblk", &["-J", "-b", "-o", "NAME,PATH,SIZE,TYPE,FSTYPE,PTTYPE,MOUNTPOINT,MODEL,RO"], None, 10)
            .await
            .unwrap_or_default();
    serde_json::from_str(&t).unwrap_or_default()
}
/// Every disk of this machine and what it is used for, so the panel can say why one cannot be chosen.
fn parse_drives(v: &Value, lvm: &Lvm) -> Vec<Value> {
    fn walk<'a>(d: &'a Value, out: &mut Vec<&'a Value>) {
        out.push(d);
        for c in d["children"].as_array().into_iter().flatten() {
            walk(c, out);
        }
    }
    v["blockdevices"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| {
            d["type"] == "disk"
                && d["size"].as_u64().unwrap_or(0) >= 1 << 30
                && !d["path"].as_str().unwrap_or_default().starts_with("/dev/zram")
        })
        .map(|d| {
            let mut all = vec![];
            walk(d, &mut all);
            let mounts: Vec<_> =
                all.iter().filter_map(|x| x["mountpoint"].as_str()).filter(|m| !m.is_empty()).collect();
            let groups: std::collections::BTreeSet<_> = lvm
                .members
                .iter()
                .filter(|(p, _)| all.iter().any(|x| x["path"] == p.as_str()))
                .map(|(_, g)| g)
                .collect();
            let used = if mounts.contains(&"/") {
                "system"
            } else if all.iter().any(|x| x["fstype"] == "LVM2_member") {
                "lvm"
            } else if !mounts.is_empty() {
                "mounted"
            } else if parse_blank(&json!({ "blockdevices": [d] })).is_empty() {
                "data"
            } else {
                "empty"
            };
            json!({
                "path": d["path"], "size": d["size"], "model": d["model"].as_str().map(str::trim),
                "use": used, "groups": groups,
            })
        })
        .collect()
}

/// Free space managed by LVM. A new volume in it touches nothing that is already there.
#[derive(Default)]
struct Lvm {
    spaces: Vec<Space>,
    /// Device and its volume group.
    members: Vec<(String, String)>,
    volumes: Vec<(String, String)>,
}
#[derive(Serialize, Clone, Debug, PartialEq)]
struct Space {
    /// `lvm:<group>` or `lvm:<group>/<thin pool>`
    path: String,
    size: u64,
    free: u64,
    thin: bool,
}
async fn lvm() -> Lvm {
    if !found("lvs") {
        return Lvm::default();
    }
    let ask = async |cmd: &str, columns: &str| {
        let r =
            outside(cmd, &["--reportformat", "json", "--units", "b", "--nosuffix", "-o", columns], 20).await;
        r.inspect_err(|e| tracing::warn!("could not read LVM: {e}"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    };
    parse_lvm(
        &ask("vgs", "vg_name,vg_attr,vg_size,vg_free").await,
        &ask("lvs", "vg_name,lv_name,lv_attr,lv_size,data_percent,pool_lv").await,
        &ask("pvs", "pv_name,vg_name").await,
    )
}
fn parse_lvm(vgs: &Value, lvs: &Value, pvs: &Value) -> Lvm {
    fn rows<'a>(v: &'a Value, key: &str) -> Vec<&'a Value> {
        v["report"][0][key].as_array().into_iter().flatten().collect()
    }
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().trim().to_owned();
    let size = |v: &Value, k: &str| text(v, k).parse::<u64>().unwrap_or(0);
    // Something stays free. A thin pool that runs full damages every volume in it.
    let usable = |free: u64| (free / 100 * 95) >> 22 << 22;
    let lvs = rows(lvs, "lv");
    let mut spaces = vec![];
    for g in rows(vgs, "vg") {
        let (name, attr) = (text(g, "vg_name"), text(g, "vg_attr"));
        let flag = |i: usize| attr.as_bytes().get(i).copied().unwrap_or(b'?');
        // Writable, not exported, no disk missing, and not shared with other machines.
        if flag(0) != b'w' || flag(2) == b'x' || flag(3) == b'p' || matches!(flag(5), b'c' | b's') {
            continue;
        }
        spaces.push(Space {
            path: format!("lvm:{name}"),
            size: size(g, "vg_size"),
            free: usable(size(g, "vg_free")),
            thin: false,
        });
        for l in lvs.iter().filter(|l| text(l, "vg_name") == name && text(l, "lv_attr").starts_with('t')) {
            let Ok(percent) = text(l, "data_percent").parse::<f64>() else { continue };
            let (pool, total) = (text(l, "lv_name"), size(l, "lv_size"));
            // Volumes count with their whole size, even if they are still empty.
            let promised: u64 = lvs
                .iter()
                .filter(|x| text(x, "vg_name") == name && text(x, "pool_lv") == pool)
                .map(|x| size(x, "lv_size"))
                .sum();
            let used = ((total as f64 * percent / 100.0) as u64).max(promised);
            spaces.push(Space {
                path: format!("lvm:{name}/{pool}"),
                size: total,
                free: usable(total.saturating_sub(used)),
                thin: true,
            });
        }
    }
    spaces.retain(|s| s.free >= 1 << 30);
    Lvm {
        spaces,
        members: rows(pvs, "pv")
            .into_iter()
            .map(|p| (text(p, "pv_name"), text(p, "vg_name")))
            .filter(|p| !p.1.is_empty())
            .collect(),
        volumes: lvs.iter().map(|l| (text(l, "vg_name"), text(l, "lv_name"))).collect(),
    }
}
/// Creates a volume in free LVM space, formats it and mounts it for good.
async fn prepare_volume(space: &str) -> anyhow::Result<Value> {
    let l = lvm().await;
    let s =
        l.spaces.iter().find(|s| s.path == space).ok_or_else(|| {
            anyhow::anyhow!("disk_not_empty: there is no free space in this storage any more")
        })?;
    let target = &space["lvm:".len()..];
    let group = target.split('/').next().unwrap_or_default();
    let name = (1..)
        .map(|n| if n == 1 { "airlink-vm".to_owned() } else { format!("airlink-vm-{n}") })
        .find(|n| !l.volumes.iter().any(|v| v.0 == group && v.1 == *n))
        .unwrap_or_default();
    let size = format!("{}b", s.free);
    let mut a = vec!["--yes", "--name", &name];
    if s.thin {
        a.extend(["--virtualsize", &size, "--thin", target])
    } else {
        a.extend(["--size", &size, target])
    }
    outside("lvcreate", &a, 120).await?;
    let r = format_and_mount(&format!("/dev/{group}/{name}")).await;
    if r.is_err() {
        // Only the volume from above, and never while it is mounted: lvremove refuses that.
        let _ = outside("lvremove", &["--yes", &format!("{group}/{name}")], 60).await;
    }
    r
}
/// Disks without partitions, filesystem or use. Only these may ever be formatted.
pub async fn blank() -> Vec<Value> {
    parse_blank(&lsblk().await)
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
    if device.starts_with("lvm:") {
        return prepare_volume(device).await;
    }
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
    format_and_mount(device).await
}
async fn format_and_mount(device: &str) -> anyhow::Result<Value> {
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
    let (blocks, lvm) = (lsblk().await, lvm().await);
    json!({
        "arch": std::env::consts::ARCH,
        "hardware": hardware,
        "kvm": kvm,
        "virtualization": inside.filter(|v| v != "none"),
        "missing": missing,
        "installable": found("apt-get"),
        "packages": PACKAGES.join(" "),
        "qemu": version,
        // It is installed as soon as the first tunnel needs it.
        "wireguard": found("wg") || found("apt-get"),
        "firewall": app.cfg.network.firewall,
        "compatible": x86 && kvm && app.cfg.network.firewall,
        "emulation": x86 && app.cfg.network.firewall,
        "ready": x86 && missing.is_empty(),
        "mounts": mounts(),
        "disks": parse_blank(&blocks),
        "spaces": lvm.spaces,
        "drives": parse_drives(&blocks, &lvm),
        "data": data_folder(app),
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
    install(PACKAGES).await
}
/// Installs what WireGuard still needs. Kernels without the module get the program that does the same.
pub async fn wireguard() -> anyhow::Result<()> {
    let mut want = vec![];
    if !found("wg") {
        want.push("wireguard-tools");
    }
    if !found("wireguard-go") && !wireguard_kernel().await {
        want.push("wireguard-go");
    }
    if want.is_empty() {
        return Ok(());
    }
    anyhow::ensure!(
        found("apt-get"),
        "wireguard_missing: only Debian and Ubuntu are set up automatically. Install {} yourself.",
        want.join(" and ")
    );
    tracing::info!("installing {}", want.join(" and "));
    install(&want).await
}
async fn wireguard_kernel() -> bool {
    let probe = "wgalprobe";
    let ok = exec("ip", &["link", "add", probe, "type", "wireguard"], None, 20).await.is_ok();
    if ok {
        let _ = exec("ip", &["link", "del", probe], None, 20).await;
    }
    ok
}
async fn install(packages: &[&str]) -> anyhow::Result<()> {
    outside("apt-get", &["update", "-q"], 300).await?;
    let mut a = vec!["install", "-y", "-q", "--no-install-recommends", "-o", "DPkg::Lock::Timeout=120"];
    a.extend(packages);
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
    #[test]
    fn free_space_of_lvm_is_offered() {
        let g = |n: &str, attr: &str, free: u64| json!({ "vg_name": n, "vg_attr": attr, "vg_size": "248000000000", "vg_free": free.to_string() });
        let v = |g: &str, n: &str, attr: &str, size: u64, percent: &str, pool: &str| json!({ "vg_name": g, "lv_name": n, "lv_attr": attr, "lv_size": size.to_string(), "data_percent": percent, "pool_lv": pool });
        let l = parse_lvm(
            &json!({ "report": [{ "vg": [g("hdd", "wz--n-", 0), g("gone", "wz-pn-", 9 << 30), g("free", "wz--n-", 100 << 30)] }] }),
            &json!({ "report": [{ "lv": [
                v("hdd", "hdd", "twi-aotz--", 100 << 30, "0.00", ""),
                v("hdd", "vm-1", "Vwi-a-tz--", 60 << 30, "0.00", "hdd"),
                v("hdd", "off", "twi---tz--", 100 << 30, "", ""),
                v("free", "root", "-wi-ao----", 9 << 30, "", ""),
            ] }] }),
            &json!({ "report": [{ "pv": [{ "pv_name": "/dev/sdb3", "vg_name": "hdd" }, { "pv_name": "/dev/sdc", "vg_name": "" }] }] }),
        );
        let s: Vec<_> = l.spaces.iter().map(|s| (s.path.as_str(), s.free >> 30, s.thin)).collect();
        // An empty volume of somebody else keeps its place, and 5 % stay free.
        assert_eq!(s, [("lvm:hdd/hdd", 37, true), ("lvm:free", 95, false)]);

        let disk = |p: &str, children: Value| json!({ "path": p, "type": "disk", "size": 64u64 << 30, "pttype": "gpt", "children": children });
        let d = parse_drives(
            &json!({ "blockdevices": [
                disk("/dev/sda", json!([{ "path": "/dev/sda3", "fstype": "LVM2_member", "children": [{ "path": "/dev/mapper/pve-root", "mountpoint": "/" }] }])),
                disk("/dev/sdb", json!([{ "path": "/dev/sdb3", "fstype": "LVM2_member" }])),
                disk("/dev/sdd", json!([{ "path": "/dev/sdd1", "fstype": "ntfs" }])),
                { "path": "/dev/sde", "type": "disk", "size": 64u64 << 30 },
            ] }),
            &l,
        );
        let u: Vec<_> = d.iter().map(|x| x["use"].as_str().unwrap()).collect();
        assert_eq!(u, ["system", "lvm", "data", "empty"]);
        assert_eq!(d[1]["groups"], json!(["hdd"]));
    }
}
