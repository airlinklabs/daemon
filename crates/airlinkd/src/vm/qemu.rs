//! Starting QEMU and talking to it. The process runs without any rights and is treated as hostile: everything it
//! could have placed on disk or sends over a socket is checked.

use super::host::{exec, found, systemd};
use super::{dev, file, run_dir, uid};
use crate::app::App;
use airlink_proto::VmSpec;
use anyhow::{Context, ensure};
use serde_json::{Value, json};
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Connects to a socket of the machine. The machine owns that folder and could have put a link to a foreign
/// socket there, so the process on the other end must run as the machine.
pub async fn connect(v: &VmSpec, name: &str) -> anyhow::Result<UnixStream> {
    let s = UnixStream::connect(run_dir(&v.id).join("s").join(name)).await?;
    ensure!(s.peer_cred()?.uid() == uid(v), "vm_untrusted: unexpected process behind the socket");
    Ok(s)
}
pub async fn pid(app: &App, v: &VmSpec) -> anyhow::Result<i32> {
    let l = app.vms.lock(&v.id);
    let _l = l.lock().await;
    connect(v, "qmp").await?.peer_cred()?.pid().context("no process")
}
pub async fn qmp(app: &App, v: &VmSpec, cmd: &str, args: Value) -> anyhow::Result<Value> {
    let l = app.vms.lock(&v.id);
    let _l = l.lock().await;
    let talk = async {
        let mut s = BufReader::new(connect(v, "qmp").await?.take(8 << 20));
        let mut line = String::new();
        s.read_line(&mut line).await?;
        for (c, a) in [("qmp_capabilities", json!({})), (cmd, args)] {
            let m = format!("{}\n", json!({ "execute": c, "arguments": a }));
            s.get_mut().get_mut().write_all(m.as_bytes()).await?;
            loop {
                line.clear();
                ensure!(s.read_line(&mut line).await? > 0, "vm_off: the machine closed the connection");
                let mut r: Value = serde_json::from_str(&line)?;
                if let Some(e) = r["error"]["desc"].as_str() {
                    anyhow::bail!("vm_refused: {e}");
                }
                if !r["return"].is_null() {
                    line.clear();
                    if c == cmd {
                        return Ok(r["return"].take());
                    }
                    break;
                }
            }
        }
        unreachable!()
    };
    tokio::time::timeout(Duration::from_secs(10), talk)
        .await
        .map_err(|_| anyhow::anyhow!("vm_silent: the machine does not answer"))?
}

fn firmware() -> Option<(PathBuf, PathBuf)> {
    [("OVMF_CODE_4M.fd", "OVMF_VARS_4M.fd"), ("OVMF_CODE.fd", "OVMF_VARS.fd")]
        .iter()
        .map(|(c, v)| (Path::new("/usr/share/OVMF").join(c), Path::new("/usr/share/OVMF").join(v)))
        .find(|(c, v)| c.exists() && v.exists())
}
fn group(name: &str) -> Option<u32> {
    std::fs::read_to_string("/etc/group").ok()?.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == name).then(|| f.nth(1)?.parse().ok())?
    })
}
/// Commas separate options in QEMU, so they are doubled inside of values.
fn esc(p: &Path) -> String {
    p.display().to_string().replace(',', ",,")
}
pub struct Files {
    pub disks: Vec<PathBuf>,
    pub seed: Option<PathBuf>,
    pub iso: Option<PathBuf>,
    pub firmware: Option<(PathBuf, PathBuf)>,
    pub sockets: PathBuf,
}
pub fn arguments(v: &VmSpec, f: &Files, kvm: bool) -> Vec<String> {
    let mut a: Vec<String> = vec![];
    let mut add = |k: &str, x: String| a.extend([k.to_owned(), x]);
    add("-name", format!("guest=airlink,debug-threads=off,process=airlink-vm-{}", v.id));
    if kvm {
        add("-machine", "q35,accel=kvm,vmport=off".into());
    } else {
        add("-machine", "q35,vmport=off".into());
        // Otherwise translated code alone takes a gigabyte of memory.
        add("-accel", "tcg,tb-size=96".into());
    }
    add("-cpu", if kvm { "host" } else { "max" }.into());
    add("-smp", format!("{0},sockets=1,cores={0},threads=1", v.vcpus.max(1)));
    add("-m", format!("{}M", v.memory >> 20));
    add("-sandbox", "on,obsolete=deny,elevateprivileges=deny,spawn=deny,resourcecontrol=deny".into());
    if let Some((code, vars)) = &f.firmware {
        add("-drive", format!("if=pflash,format=raw,unit=0,readonly=on,file={}", esc(code)));
        add("-drive", format!("if=pflash,format=raw,unit=1,file={}", esc(vars)));
    }
    let s = &f.sockets;
    add("-chardev", format!("socket,id=qmp,path={},server=on,wait=off", esc(&s.join("qmp"))));
    add("-mon", "chardev=qmp,mode=control".into());
    add("-chardev", format!("socket,id=tty,path={},server=on,wait=off", esc(&s.join("tty"))));
    add("-serial", "chardev:tty".into());
    add("-display", "none".into());
    add("-vnc", format!("unix:{}", esc(&s.join("vnc"))));
    // The usual 1280x800 makes text tiny in a browser.
    add("-device", "VGA,xres=1024,yres=768".into());
    add("-device", "qemu-xhci,id=usb".into());
    add("-device", "usb-tablet,bus=usb.0".into());
    add("-device", "virtio-rng-pci".into());
    add("-device", "virtio-balloon-pci,free-page-reporting=on".into());
    add("-rtc", "base=utc".into());
    for (i, d) in f.disks.iter().enumerate() {
        // The format is always given. A machine could otherwise write a header that points to files of the node.
        add(
            "-drive",
            format!(
                "if=none,id=d{i},format=qcow2,cache=none,discard=unmap,detect-zeroes=unmap,file={}",
                esc(d)
            ),
        );
        let boot = if v.boot_iso && f.iso.is_some() { i + 2 } else { i + 1 };
        add("-device", format!("virtio-blk-pci,drive=d{i},id=disk{i},bootindex={boot}"));
    }
    if let Some(p) = &f.seed {
        // Kernels made for clouds often know virtio only, so this is a plain disk and no CD drive.
        add("-drive", format!("if=none,id=seed,format=raw,readonly=on,file={}", esc(p)));
        add("-device", "virtio-blk-pci,drive=seed".into());
    }
    if let Some(p) = &f.iso {
        add("-drive", format!("if=none,id=iso,media=cdrom,format=raw,readonly=on,file={}", esc(p)));
        add("-device", format!("ide-cd,drive=iso,bootindex={}", if v.boot_iso { 1 } else { 50 }));
    }
    let vhost = kvm && Path::new("/dev/vhost-net").exists();
    add(
        "-netdev",
        format!(
            "tap,id=n0,ifname={},script=no,downscript=no,vhost={}",
            dev(v),
            if vhost { "on" } else { "off" }
        ),
    );
    add("-device", format!("virtio-net-pci,netdev=n0,mac={},romfile=", v.mac));
    a.extend(["-nodefaults", "-no-user-config"].map(String::from));
    a
}

/// The small disk that cloud-init reads at the first start.
async fn seed(v: &VmSpec, dir: &Path) -> anyhow::Result<Option<PathBuf>> {
    if v.user_data.is_empty() && v.meta_data.is_empty() {
        return Ok(None);
    }
    let src = dir.join("seed");
    std::fs::create_dir_all(&src)?;
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o700))?;
    let mut names = vec![];
    for (n, t) in
        [("meta-data", &v.meta_data), ("user-data", &v.user_data), ("network-config", &v.network_config)]
    {
        if !t.is_empty() || n != "network-config" {
            std::fs::write(src.join(n), t)?;
            names.push(src.join(n).display().to_string());
        }
    }
    let out = dir.join("seed.iso");
    let o = out.display().to_string();
    let mut args = vec!["-quiet", "-output", &o, "-volid", "cidata", "-joliet", "-rock"];
    args.extend(names.iter().map(String::as_str));
    exec("genisoimage", &args, None, 30).await?;
    std::fs::remove_dir_all(&src)?;
    chown(&out, Some(0), Some(uid(v)))?;
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o640))?;
    Ok(Some(out))
}

pub async fn launch(app: &Arc<App>, v: &VmSpec) -> anyhow::Result<i32> {
    ensure!(found("qemu-system-x86_64"), "vm_not_ready: QEMU is not installed on this node");
    let kvm = Path::new("/dev/kvm").exists();
    ensure!(kvm || app.vms.host().allow_emulation, "no_kvm: this node has no hardware virtualization");
    ensure!(
        v.mac.len() == 17 && v.mac.bytes().all(|b| b.is_ascii_hexdigit() || b == b':'),
        "invalid_mac: bad network address"
    );
    let id = uid(v);
    let own = |p: &Path, mode: u32| -> anyhow::Result<()> {
        chown(p, Some(id), Some(id))?;
        Ok(std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode))?)
    };
    let dir = run_dir(&v.id);
    match std::fs::remove_dir_all(&dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let sockets = dir.join("s");
    std::fs::create_dir_all(&sockets)?;
    for d in [dir.parent().unwrap_or(&dir), &dir] {
        std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o711))?;
    }
    own(&sockets, 0o700)?;
    let mut disks = vec![];
    for d in &v.disks {
        let p = file(app, &d.pool_id, "disks", &d.id)?;
        ensure!(p.is_file(), "disk_missing: a disk of this machine does not exist");
        own(&p, 0o600)?;
        disks.push(p);
    }
    let iso = match &v.iso {
        Some(i) => {
            let p = file(app, &i.pool_id, "images", &i.id)?;
            ensure!(p.is_file(), "image_missing: the inserted image is not on this node");
            // Shared by all machines of this node, and never writable for them.
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644))?;
            Some(p)
        }
        None => None,
    };
    let firmware = if v.uefi {
        let (code, blank) =
            firmware().context("no_uefi: the UEFI firmware (ovmf) is not installed on this node")?;
        let first = v.disks.first().context("disk_missing: UEFI needs a disk")?;
        // One settings file per machine, next to its first disk. Its name is the id of the machine.
        let vars = file(app, &first.pool_id, "disks", &v.id)?;
        if !vars.exists() {
            std::fs::copy(blank, &vars)?;
        }
        own(&vars, 0o600)?;
        Some((code, vars))
    } else {
        None
    };
    let mut writable: Vec<String> =
        disks.iter().chain(firmware.iter().map(|f| &f.1)).map(|p| p.display().to_string()).collect();
    writable.push(sockets.display().to_string());
    let f = Files { disks, seed: seed(v, &dir).await?, iso, firmware, sockets };

    let user = id.to_string();
    let groups = group("kvm").map(|g| format!("--groups={g}"));
    let mut cmd: Vec<String> = ["setpriv", "--reuid", &user, "--regid", &user].map(String::from).into();
    cmd.push(groups.unwrap_or_else(|| "--clear-groups".into()));
    cmd.extend(
        ["--no-new-privs", "--inh-caps=-all", "--bounding-set=-all", "qemu-system-x86_64"].map(String::from),
    );
    cmd.extend(arguments(v, &f, kvm));
    if systemd() {
        let mut a: Vec<String> = [
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--slice=airlink-vm.slice",
            "--property=ProtectSystem=strict",
            "--property=ProtectHome=yes",
            "--property=PrivateTmp=yes",
            "--property=ProtectKernelModules=yes",
            "--property=ProtectKernelLogs=yes",
            "--property=ProtectControlGroups=yes",
            "--property=RestrictSUIDSGID=yes",
            "--property=DevicePolicy=closed",
            "--property=DeviceAllow=/dev/kvm rw",
            "--property=DeviceAllow=/dev/net/tun rw",
            "--property=DeviceAllow=/dev/vhost-net rw",
            "--property=LimitNOFILE=65536",
            "--property=OOMScoreAdjust=200",
            "--property=TimeoutStopSec=20",
        ]
        .map(String::from)
        .into();
        a.push(format!("--unit=airlink-vm-{}", v.number));
        a.push(format!("--description=Airlink virtual machine {}", v.id));
        a.push(format!("--property=MemoryMax={}", v.memory + v.memory / 8 + (1 << 30)));
        if v.cpu_percent > 0 {
            a.push(format!("--property=CPUQuota={}%", v.cpu_percent));
        }
        for w in &writable {
            a.push(format!("--property=ReadWritePaths={w}"));
        }
        a.push("--".into());
        a.extend(cmd);
        let _ = exec("systemctl", &["reset-failed", &format!("airlink-vm-{}", v.number)], None, 10).await;
        exec("systemd-run", &a.iter().map(String::as_str).collect::<Vec<_>>(), None, 30).await?;
    } else {
        // Without systemd nobody else keeps the process, so it gets a session of its own.
        let log = std::fs::File::create(dir.join("qemu.log"))?;
        tokio::process::Command::new("setsid")
            .arg("--fork")
            .args(&cmd)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log)
            .status()
            .await?;
    }
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(p) = pid(app, v).await {
            // It could still fail right after opening its sockets.
            tokio::time::sleep(Duration::from_millis(200)).await;
            if qmp(app, v, "query-status", json!({})).await.is_ok() {
                return Ok(p);
            }
        }
    }
    let why = if systemd() {
        exec(
            "journalctl",
            &["-u", &format!("airlink-vm-{}", v.number), "-n", "5", "-o", "cat", "--no-pager"],
            None,
            10,
        )
        .await
        .unwrap_or_default()
    } else {
        std::fs::read_to_string(dir.join("qemu.log")).unwrap_or_default()
    };
    let why: Vec<_> = why.lines().rev().take(4).collect();
    anyhow::bail!("vm_start_failed: {}", why.into_iter().rev().collect::<Vec<_>>().join(" / "))
}

pub fn cpu_seconds(pid: i32) -> Option<f64> {
    let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let f: Vec<_> = t.rsplit_once(')')?.1.split_whitespace().collect();
    // Linux reports these in hundredths of a second on every platform.
    Some((f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?) as f64 / 100.0)
}
pub fn memory_and_age(pid: i32) -> (u64, u64) {
    let t = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let kb = t
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0);
    let age = (|| {
        let up: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split(' ').next()?.parse().ok()?;
        let t = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let start: f64 = t.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()?;
        Some((up - start / 100.0).max(0.0) as u64)
    })();
    (kb * 1024, age.unwrap_or(0))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn values_cannot_add_options() {
        let f = Files {
            disks: vec!["/mnt/a,readonly=off/x".into()],
            seed: None,
            iso: None,
            firmware: None,
            sockets: "/run/x/s".into(),
        };
        let v = VmSpec {
            id: "i".into(),
            number: 3,
            memory: 512 << 20,
            vcpus: 2,
            mac: "02:00:00:00:00:03".into(),
            ..Default::default()
        };
        let a = arguments(&v, &f, true);
        assert!(a.iter().any(|x| x.contains("file=/mnt/a,,readonly=off/x")));
        assert!(a.iter().any(|x| x == "512M") && a.iter().any(|x| x.starts_with("q35,accel=kvm")));
        assert!(a.iter().filter(|x| x.starts_with("if=none,id=d")).all(|x| x.contains("format=qcow2")));
    }
}
