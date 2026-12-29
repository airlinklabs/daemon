//! Virtual machines (experimental, off until the panel enables them on this node). Every machine is one QEMU
//! process with its own user id, its own network device and no access to anything else. The panel sends the
//! whole wanted state; this module makes it real.

pub mod host;
pub mod jobs;
pub mod net;
pub mod peer;
pub mod qemu;
pub mod tty;

use crate::app::App;
use airlink_proto::{Message, SyncVms, VmHost, VmPoolStat, VmReport, VmSpec, VmStat, envelope::Body};
use anyhow::{Context, ensure};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Vms {
    want: RwLock<SyncVms>,
    run: Mutex<HashMap<String, Run>>,
    /// Network changes and starts happen one after another.
    net: tokio::sync::Mutex<()>,
    /// One control connection per machine.
    qmp: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Machines whose disks are being written by a job. They must not start.
    busy: Mutex<HashSet<String>>,
    problems: Mutex<Vec<String>>,
    ttys: Mutex<HashMap<String, Arc<tty::Tty>>>,
    pub listener: Mutex<Option<(String, tokio::task::AbortHandle)>>,
}
#[derive(Default, Clone)]
struct Run {
    /// Empty means off.
    state: &'static str,
    pid: i32,
    error: String,
    cpu: Option<(f64, Instant)>,
    percent: f64,
    /// Sums of the traffic at the last look, and how much that was per second.
    traffic: Option<(u64, u64)>,
    rate: (u64, u64),
}
/// Ids end up in file names, so nothing but the canonical form is accepted.
pub fn uuid(id: &str) -> anyhow::Result<&str> {
    ensure!(
        id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }),
        "invalid_id: this is not an id"
    );
    Ok(id)
}
pub fn dev(s: &VmSpec) -> String {
    format!("alv{}", s.number)
}
pub fn uid(s: &VmSpec) -> u32 {
    900_000 + s.number
}
/// Sockets and the cloud-init disk. The folder belongs to root, only `s` inside it to the machine.
pub fn run_dir(id: &str) -> PathBuf {
    Path::new("/run/airlink-vm").join(id)
}

pub struct Busy(Arc<App>, String);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.vms.busy.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.1);
    }
}

impl Vms {
    pub fn host(&self) -> VmHost {
        self.want.read().unwrap_or_else(|e| e.into_inner()).host.clone().unwrap_or_default()
    }
    pub fn list(&self) -> Vec<VmSpec> {
        self.want.read().unwrap_or_else(|e| e.into_inner()).vms.clone()
    }
    pub fn get(&self, id: &str) -> Option<VmSpec> {
        self.want.read().unwrap_or_else(|e| e.into_inner()).vms.iter().find(|v| v.id == id).cloned()
    }
    fn state(&self, id: &str) -> Run {
        self.run.lock().unwrap_or_else(|e| e.into_inner()).get(id).cloned().unwrap_or_default()
    }
    fn edit(&self, id: &str, f: impl FnOnce(&mut Run)) {
        f(self.run.lock().unwrap_or_else(|e| e.into_inner()).entry(id.into()).or_default());
    }
    pub fn lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.qmp.lock().unwrap_or_else(|e| e.into_inner()).entry(id.into()).or_default().clone()
    }
    pub fn problem(&self, text: Option<String>, key: &str) {
        let mut p = self.problems.lock().unwrap_or_else(|e| e.into_inner());
        p.retain(|x| !x.starts_with(key));
        if let Some(t) = text {
            tracing::warn!("virtual machines: {key}: {t}");
            p.push(format!("{key}: {t}"));
        }
    }
}
/// Folder of a pool. The panel can only pick from the mounted disks this machine reports, never a free path.
pub fn pool(app: &App, id: &str) -> anyhow::Result<PathBuf> {
    let p = app
        .vms
        .host()
        .pools
        .into_iter()
        .find(|p| p.id == uuid(id).unwrap_or_default())
        .context("pool_missing: this node does not have the storage")?;
    if p.mount.is_empty() {
        return Ok(app.cfg.data_dir.join("vm").join(&p.id));
    }
    ensure!(host::mounts().iter().any(|m| m.path == p.mount), "pool_unavailable: {} is not mounted", p.mount);
    Ok(Path::new(&p.mount).join("airlink-vm").join(&p.id))
}
pub fn file(app: &App, pool_id: &str, kind: &str, name: &str) -> anyhow::Result<PathBuf> {
    ensure!(matches!(kind, "images" | "disks" | "backups"), "invalid_kind: unknown kind of file");
    // Backups have one file per disk: <backup>.<disk>
    for part in name.splitn(2, '.') {
        uuid(part)?;
    }
    let dir = pool(app, pool_id)?.join(kind);
    if !dir.is_dir() {
        std::fs::create_dir_all(&dir)?;
        use std::os::unix::fs::PermissionsExt;
        // Machines may pass through to their own files, but never list or create any.
        for d in dir.ancestors().take(3) {
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o711))?;
        }
    }
    Ok(dir.join(name))
}

pub fn load(app: &Arc<App>) {
    if let Some(w) = app
        .store
        .get("vms")
        .ok()
        .flatten()
        .and_then(|b| SyncVms::decode(&*b).ok())
        .filter(|w| w.host.is_some())
    {
        *app.vms.want.write().unwrap_or_else(|e| e.into_inner()) = w;
    }
    let app = app.clone();
    tokio::spawn(async move {
        if app.vms.host().enabled {
            reconcile(&app).await;
            for v in app.vms.list() {
                if app.vms.state(&v.id).state.is_empty()
                    && wanted(&app, &v.id)
                    && !v.suspended
                    && let Err(e) = start(&app, &v).await
                {
                    tracing::error!(vm = v.id, "could not start: {e:#}");
                }
            }
        }
        let mut n = 0u32;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            n += 1;
            if !app.vms.host().enabled {
                // Servers and backups use the storages as well.
                if n.is_multiple_of(12) && !app.vms.host().pools.is_empty() {
                    report(&app).await;
                }
                continue;
            }
            if n.is_multiple_of(12) {
                // Docker and other tools sometimes rebuild the firewall of the machine.
                let _l = app.vms.net.lock().await;
                net::keep(&app).await;
            }
            for v in app.vms.list() {
                look(&app, &v).await;
            }
            report(&app).await;
        }
    });
}
fn wanted(app: &App, id: &str) -> bool {
    app.store.get(&format!("vm:{id}")).ok().flatten().is_some_and(|b| b == b"on")
}
fn want(app: &App, id: &str, on: bool) {
    let _ = app.store.set(&format!("vm:{id}"), if on { b"on" } else { b"off" });
}

/// Takes over the wanted state. `settle` makes it real; the caller waits for that without holding up other messages.
pub fn accept(app: &App, s: SyncVms) -> anyhow::Result<Vec<VmSpec>> {
    let mut seen = HashSet::new();
    for v in &s.vms {
        uuid(&v.id)?;
        ensure!(v.number > 0 && v.number < 1_000_000 && seen.insert(v.number), "invalid_id: bad number");
    }
    let old = app.vms.list();
    app.store.set("vms", &s.encode_to_vec())?;
    *app.vms.want.write().unwrap_or_else(|e| e.into_inner()) = s;
    Ok(old)
}
pub async fn settle(app: &Arc<App>, old: Vec<VmSpec>) {
    for v in &old {
        let now = app.vms.get(&v.id);
        if now.as_ref().is_none_or(|n| n.suspended) && !app.vms.state(&v.id).state.is_empty() {
            app.revoke(String::new(), v.id.clone());
            kill(app, v).await;
        }
        if now.is_none() {
            app.vms.run.lock().unwrap_or_else(|e| e.into_inner()).remove(&v.id);
            app.vms.qmp.lock().unwrap_or_else(|e| e.into_inner()).remove(&v.id);
            app.vms.ttys.lock().unwrap_or_else(|e| e.into_inner()).remove(&v.id);
            crate::traffic::forget(app, &v.id);
        }
    }
    // The answer comes when everything is active, so a saved firewall is really in place.
    reconcile(app).await;
    let app = app.clone();
    tokio::spawn(async move { report(&app).await });
}
async fn reconcile(app: &Arc<App>) {
    // Machines keep running while the daemon restarts. They must be known before unused devices are removed.
    for v in app.vms.list() {
        if !is_on(app, &v.id) {
            look(app, &v).await;
        }
    }
    let _l = app.vms.net.lock().await;
    net::apply(app).await;
    peer::listen(app);
}
/// Machines whose network must exist right now.
pub fn running(app: &App) -> Vec<VmSpec> {
    app.vms.list().into_iter().filter(|v| !app.vms.state(&v.id).state.is_empty()).collect()
}
pub fn is_on(app: &App, id: &str) -> bool {
    !app.vms.state(id).state.is_empty()
}
/// Keeps a machine off while its disks change.
pub fn reserve(app: &Arc<App>, id: &str) -> anyhow::Result<Busy> {
    ensure!(
        app.vms.busy.lock().unwrap_or_else(|e| e.into_inner()).insert(id.into()),
        "vm_busy: another task works on this machine"
    );
    Ok(Busy(app.clone(), id.into()))
}

fn alive(pid: i32, id: &str) -> bool {
    pid > 0
        && std::fs::read(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|c| c.windows(id.len()).any(|w| w == id.as_bytes()))
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit_once(')').is_some_and(|(_, r)| r.trim_start().starts_with('Z')))
}
/// Compares what we believe with what really runs.
async fn look(app: &Arc<App>, v: &VmSpec) {
    let r = app.vms.state(&v.id);
    if r.state == "starting" {
        return;
    }
    if alive(r.pid, &v.id) {
        let cpu = qemu::cpu_seconds(r.pid);
        let sum = crate::traffic::count(app, &v.id, &dev(v));
        app.vms.edit(&v.id, |r| {
            if let (Some(old), Some((_, at))) = (r.traffic, r.cpu) {
                let d = at.elapsed().as_secs_f64().max(0.1);
                let per = |a: u64, b: u64| (a.saturating_sub(b) as f64 / d) as u64;
                r.rate = (per(sum.0, old.0), per(sum.1, old.1));
            }
            r.traffic = Some(sum);
            if let (Some((old, at)), Some(now)) = (r.cpu, cpu) {
                r.percent = ((now - old) / at.elapsed().as_secs_f64().max(0.1) * 100.0).max(0.0);
            }
            r.cpu = cpu.map(|c| (c, Instant::now()));
        });
        tty::attach(app, v, r.pid).await;
        return;
    }
    // After a restart of the daemon the process is found again through its control socket.
    if let Ok(pid) = qemu::pid(app, v).await {
        app.vms.edit(&v.id, |r| *r = Run { state: "running", pid, ..Default::default() });
        tty::attach(app, v, pid).await;
        return;
    }
    if !r.state.is_empty() {
        tracing::info!(vm = v.id, "is off");
        // Switched off from the inside or by us: it stays off until somebody starts it again.
        want(app, &v.id, false);
        app.vms.edit(&v.id, |r| *r = Run { error: std::mem::take(&mut r.error), ..Default::default() });
        let _l = app.vms.net.lock().await;
        net::down(app, v).await;
        net::rules(app).await;
    }
}

async fn start(app: &Arc<App>, v: &VmSpec) -> anyhow::Result<()> {
    ensure!(app.vms.host().enabled, "vm_disabled: virtual machines are off on this node");
    ensure!(!v.suspended, "vm_suspended: this machine is suspended");
    ensure!(
        !app.vms.busy.lock().unwrap_or_else(|e| e.into_inner()).contains(&v.id),
        "vm_busy: another task works on this machine"
    );
    {
        let mut m = app.vms.run.lock().unwrap_or_else(|e| e.into_inner());
        let r = m.entry(v.id.clone()).or_default();
        ensure!(r.state.is_empty(), "vm_running: this machine is already on");
        *r = Run { state: "starting", ..Default::default() };
    }
    let made = async {
        {
            let _l = app.vms.net.lock().await;
            net::up(app, v).await?;
            net::rules(app).await;
        }
        qemu::launch(app, v).await
    }
    .await;
    match made {
        Ok(pid) => {
            want(app, &v.id, true);
            app.vms.edit(&v.id, |r| *r = Run { state: "running", pid, ..Default::default() });
            tty::attach(app, v, pid).await;
            tracing::info!(vm = v.id, "started");
            Ok(())
        }
        Err(e) => {
            app.vms.edit(&v.id, |r| *r = Run { error: format!("{e:#}"), ..Default::default() });
            let _l = app.vms.net.lock().await;
            net::down(app, v).await;
            net::rules(app).await;
            Err(e)
        }
    }
}
async fn kill(app: &Arc<App>, v: &VmSpec) {
    let _ =
        tokio::time::timeout(Duration::from_secs(5), qemu::qmp(app, v, "quit", serde_json::json!({}))).await;
    let pid = app.vms.state(&v.id).pid;
    for i in 0..50 {
        if !alive(pid, &v.id) {
            break;
        }
        if i == 20
            && let Some(p) = rustix::process::Pid::from_raw(pid)
        {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    look(app, v).await;
}
/// Asks the system inside to shut down. Returns whether it did in time.
async fn shutdown(app: &Arc<App>, v: &VmSpec, secs: u64) -> bool {
    app.vms.edit(&v.id, |r| r.state = "stopping");
    report(app).await;
    let pid = app.vms.state(&v.id).pid;
    for i in 0..secs * 2 {
        // Some systems ignore the button while they start, so it is pressed again now and then.
        if i % 20 == 0 {
            let _ = qemu::qmp(app, v, "system_powerdown", serde_json::json!({})).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        if !alive(pid, &v.id) {
            look(app, v).await;
            return true;
        }
        if app.vms.state(&v.id).state != "stopping" {
            return false;
        }
    }
    app.vms.edit(&v.id, |r| r.state = "running");
    false
}
pub async fn power(app: &Arc<App>, id: &str, action: &str) -> anyhow::Result<()> {
    let v = app.vms.get(id).context("vm_missing: this node does not have the machine")?;
    look(app, &v).await;
    let on = is_on(app, id);
    match action {
        "start" => start(app, &v).await?,
        "kill" => kill(app, &v).await,
        "reset" => {
            ensure!(on, "vm_off: this machine is off");
            qemu::qmp(app, &v, "system_reset", serde_json::json!({})).await?;
        }
        "stop" | "restart" => {
            ensure!(on, "vm_off: this machine is off");
            let (app, again) = (app.clone(), action == "restart");
            tokio::spawn(async move {
                let off = shutdown(&app, &v, if again { 60 } else { 120 }).await;
                if again && is_on(&app, &v.id) {
                    kill(&app, &v).await;
                }
                if again
                    && (off || !is_on(&app, &v.id))
                    && let Some(v) = app.vms.get(&v.id)
                    && let Err(e) = start(&app, &v).await
                {
                    tracing::warn!(vm = v.id, "restart: {e:#}");
                }
                report(&app).await;
            });
        }
        _ => anyhow::bail!("invalid_action: unknown action"),
    }
    report(app).await;
    Ok(())
}

pub fn log(app: &App, id: &str) -> anyhow::Result<String> {
    ensure!(app.vms.get(id).is_some(), "vm_missing: this node does not have the machine");
    Ok(serde_json::json!({ "log": tty::log(app, id) }).to_string())
}

fn space(p: &Path) -> (u64, u64) {
    rustix::fs::statvfs(p).map_or((0, 0), |f| {
        let total = f.f_blocks * f.f_frsize;
        (total, total.saturating_sub(f.f_bavail * f.f_frsize))
    })
}
pub async fn report(app: &Arc<App>) {
    let mut vms = vec![];
    for v in app.vms.list() {
        let r = app.vms.state(&v.id);
        let mut s = VmStat {
            id: v.id.clone(),
            state: if r.state.is_empty() { "offline" } else { r.state }.into(),
            error: r.error,
            cpu_percent: r.percent,
            disk: v
                .disks
                .iter()
                .filter_map(|d| std::fs::metadata(file(app, &d.pool_id, "disks", &d.id).ok()?).ok())
                .map(|m| std::os::unix::fs::MetadataExt::blocks(&m) * 512)
                .sum(),
            ..Default::default()
        };
        if r.pid > 0 {
            (s.memory, s.uptime_seconds) = qemu::memory_and_age(r.pid);
            (s.net_rx, s.net_tx) = r.rate;
        }
        (s.total_rx, s.total_tx) = crate::traffic::count(app, &v.id, &dev(&v));
        vms.push(s);
    }
    let pools = app
        .vms
        .host()
        .pools
        .iter()
        .map(|p| {
            let mut s = VmPoolStat { id: p.id.clone(), ..Default::default() };
            match pool(app, &p.id) {
                Ok(_) if !app.vms.host().enabled => {
                    let at = if p.mount.is_empty() { &*app.cfg.data_dir } else { Path::new(&p.mount) };
                    (s.total, s.used) = space(at);
                }
                Ok(d) => {
                    let _ = std::fs::create_dir_all(&d);
                    // Machines run as their own users. A private folder on the way would lock them out.
                    use std::os::unix::fs::PermissionsExt;
                    let shut = |a: &Path| {
                        std::fs::metadata(a).is_ok_and(|m| m.is_dir() && m.permissions().mode() & 1 == 0)
                    };
                    if let Some(a) = d.ancestors().skip(1).find(|a| shut(a)) {
                        s.error = format!(
                            "folder_closed: machines cannot reach {}. Allow it with: chmod o+x {0}",
                            a.display()
                        );
                    }
                    (s.total, s.used) = space(&d);
                }
                Err(e) => s.error = e.to_string(),
            }
            s
        })
        .collect();
    let problems = app.vms.problems.lock().unwrap_or_else(|e| e.into_inner()).clone();
    app.link.send(Body::VmReport(VmReport { vms, pools, problems }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_real_ids_become_file_names() {
        assert!(super::uuid("0199c1de-7a00-7000-8000-00000000000a").is_ok());
        for bad in ["", "..", "0199c1de-7a00-7000-8000-0000000000/a", "0199C1DE-7A00-7000-8000-00000000000A"]
        {
            assert!(super::uuid(bad).is_err(), "{bad}");
        }
    }
}
