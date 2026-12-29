//! Resource usage, read directly from the kernel, and information about the node.

use crate::app::{App, now};
use crate::server::Server;
use airlink_proto::{MetricsBatch, NodeInfo, ServerEvent, ServerMetrics, Traffic, envelope::Body};
use serde_json::json;
use std::fs::read_to_string;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
pub struct Sample {
    at: Option<Instant>,
    cpu_ns: u64,
    rx: u64,
    tx: u64,
    pub cpu: f64,
    pub memory: u64,
    pub rx_rate: u64,
    pub tx_rate: u64,
}

fn number(p: &str) -> Option<u64> {
    read_to_string(p).ok()?.trim().parse().ok()
}
fn field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        l.strip_prefix(key)?.trim_start_matches([':', ' ', '\t']).split_whitespace().next()?.parse().ok()
    })
}
/// CPU time in nanoseconds and memory without reclaimable file cache, for cgroup v2 and v1.
fn cgroup(pid: i64) -> Option<(u64, u64)> {
    let list = read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let path = |ctl: &str| {
        list.lines().find_map(|l| {
            let mut f = l.splitn(3, ':');
            let (_, c, p) = (f.next()?, f.next()?, f.next()?);
            c.split(',').any(|c| c == ctl).then(|| p.to_owned())
        })
    };
    if let Some(p) = path("memory") {
        let m = format!("/sys/fs/cgroup/memory{p}");
        let stat = read_to_string(format!("{m}/memory.stat")).ok()?;
        let cpu = path("cpuacct").and_then(|p| {
            ["cpu,cpuacct", "cpuacct"]
                .iter()
                .find_map(|d| number(&format!("/sys/fs/cgroup/{d}{p}/cpuacct.usage")))
        })?;
        return Some((
            cpu,
            number(&format!("{m}/memory.usage_in_bytes"))?
                .saturating_sub(field(&stat, "total_inactive_file").unwrap_or(0)),
        ));
    }
    let base = format!("/sys/fs/cgroup{}", path("")?);
    let cpu = field(&read_to_string(format!("{base}/cpu.stat")).ok()?, "usage_usec")? * 1000;
    let mem = number(&format!("{base}/memory.current"))?.saturating_sub(
        field(&read_to_string(format!("{base}/memory.stat")).ok()?, "inactive_file").unwrap_or(0),
    );
    Some((cpu, mem))
}
fn traffic(pid: i64) -> Option<(u64, u64)> {
    Some(
        read_to_string(format!("/proc/{pid}/net/dev"))
            .ok()?
            .lines()
            .skip(2)
            .filter_map(|l| {
                let (n, r) = l.split_once(':')?;
                if n.trim() == "lo" {
                    return None;
                }
                let f: Vec<u64> = r.split_whitespace().filter_map(|x| x.parse().ok()).collect();
                Some((*f.first()?, *f.get(8)?))
            })
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1)),
    )
}
/// The programs running in a server, seen from the node, so nothing inside the container can hide one by changing `ps`.
/// `exe` is the path inside the container. `cpu_ms` is the time used since the program started.
pub fn processes(s: &Server) -> serde_json::Value {
    let pid = s.pid.load(Ordering::Relaxed);
    let list = read_to_string(format!("/proc/{pid}/cgroup")).unwrap_or_default();
    let dir = list.lines().find_map(|l| {
        let mut f = l.splitn(3, ':');
        let (_, c, p) = (f.next()?, f.next()?, f.next()?);
        if c.is_empty() && Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
            Some(format!("/sys/fs/cgroup{p}"))
        } else {
            (c == "pids").then(|| format!("/sys/fs/cgroup/pids{p}"))
        }
    });
    let (Some(dir), true) = (dir, pid != 0) else { return json!([]) };
    let ticks = 100;
    let all: Vec<_> = read_to_string(format!("{dir}/cgroup.procs"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse::<i64>().ok())
        .take(1000)
        .filter_map(|p| {
            let stat = read_to_string(format!("/proc/{p}/stat")).ok()?;
            // The name may contain spaces and brackets, so the numbers start after the last one.
            let (head, rest) = stat.rsplit_once(')')?;
            let f: Vec<&str> = rest.split_whitespace().collect();
            let n = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            let args = std::fs::read(format!("/proc/{p}/cmdline")).unwrap_or_default();
            Some(json!({
                "pid": p,
                "parent": n(1),
                "name": head.split_once('(').map_or("", |x| x.1),
                "exe": std::fs::read_link(format!("/proc/{p}/exe")).ok().map(|e| e.to_string_lossy().into_owned()),
                "args": String::from_utf8_lossy(&args).split('\0').filter(|a| !a.is_empty()).take(50).map(|a| a.chars().take(300).collect::<String>()).collect::<Vec<_>>(),
                "cpuMs": (n(11) + n(12)) * 1000 / ticks,
                "memory": n(21) * 4096,
            }))
        })
        .collect();
    json!(all)
}
pub fn take(s: &Server) -> Option<Sample> {
    let pid = s.pid.load(Ordering::Relaxed);
    if pid == 0 {
        return None;
    }
    let (cpu_ns, memory) = cgroup(pid)?;
    // Seen from inside the container, received traffic is the server's download.
    let (rx, tx) = traffic(pid).unwrap_or_default();
    let mut p = s.sample.lock().unwrap_or_else(|e| e.into_inner());
    let at = Instant::now();
    let mut n = Sample { at: Some(at), cpu_ns, rx, tx, cpu: 0.0, memory, rx_rate: 0, tx_rate: 0 };
    if let Some(t) = p.at.filter(|_| cpu_ns >= p.cpu_ns) {
        let d = at.duration_since(t).as_secs_f64().max(0.001);
        n.cpu = (cpu_ns - p.cpu_ns) as f64 / 1e7 / d;
        n.rx_rate = (rx.saturating_sub(p.rx) as f64 / d) as u64;
        n.tx_rate = (tx.saturating_sub(p.tx) as f64 / d) as u64;
    }
    *p = n.clone();
    Some(n)
}
pub fn view(s: &Server) -> serde_json::Value {
    let p = s.sample.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let on = s.pid.load(Ordering::Relaxed) != 0;
    let l = s.players.lock().unwrap_or_else(|e| e.into_inner());
    json!({ "state": s.state(), "cpu": if on { p.cpu } else { 0.0 }, "memory": if on { p.memory } else { 0 }, "disk": s.disk.load(Ordering::Relaxed), "netRx": if on { p.rx_rate } else { 0 }, "netTx": if on { p.tx_rate } else { 0 }, "players": l.count, "maxPlayers": l.max, "startedAt": on.then(|| s.started_at.load(Ordering::Relaxed)) })
}
fn metrics(s: &Server, p: &Sample) -> ServerMetrics {
    ServerMetrics {
        server_id: s.id.clone(),
        cpu_percent: p.cpu,
        memory: p.memory,
        disk: s.disk.load(Ordering::Relaxed),
        net_rx: p.rx_rate,
        net_tx: p.tx_rate,
        players: s.players.lock().unwrap_or_else(|e| e.into_inner()).count.map_or(-1, |c| c as i32),
        uptime_seconds: (now() - s.started_at.load(Ordering::Relaxed)).max(0) as u64,
    }
}
/// Tells the panel and open consoles at once that the number of players changed.
pub fn report(app: &App, s: &Server) {
    let _ = s.console.tx.send(crate::console::Event::Stats(Arc::new(view(s))));
    if app.link.online.load(Ordering::Relaxed) {
        let p = s.sample.lock().unwrap_or_else(|e| e.into_inner()).clone();
        app.link.send(Body::Metrics(MetricsBatch {
            servers: vec![metrics(s, &p)],
            at_ms: crate::console::now_ms(),
            ..Default::default()
        }));
    }
}
/// Asks every running game who is on. Each one on its own, so a slow game does not hold up the others.
pub async fn players(app: Arc<App>) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        for s in app.servers() {
            let spec = s.spec();
            if s.state() != "running" || spec.player_query.is_empty() {
                continue;
            }
            let Some(port) = spec.ports.iter().find(|p| p.primary).map(|p| p.port as u16) else { continue };
            if std::mem::replace(&mut s.players.lock().unwrap_or_else(|e| e.into_inner()).asking, true) {
                continue;
            }
            let app = app.clone();
            tokio::spawn(async move {
                let addr = (s.net.ip, port).into();
                let minecraft = spec.player_query == "minecraft";
                let info =
                    if minecraft { crate::mc::minecraft(addr).await } else { crate::mc::source(addr).await };
                let (changed, empty) = {
                    let mut l = s.players.lock().unwrap_or_else(|e| e.into_inner());
                    l.asking = false;
                    (info.is_some_and(|i| l.answered(i)), l.empty_since)
                };
                if changed {
                    report(&app, &s);
                }
                if spec.sleep_when_empty
                    && minecraft
                    && empty.is_some_and(|t| now() - t > spec.sleep_after_minutes.max(1) as i64 * 60)
                {
                    s.sleep(&app).await;
                }
            });
        }
    }
}
pub async fn run(app: Arc<App>) {
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let every = (app.cfg.limits.metrics_secs / 2).max(1);
    let mut n = 0u64;
    loop {
        tick.tick().await;
        n += 1;
        let full = n.is_multiple_of(every);
        let mut batch = Vec::new();
        for s in app.servers() {
            let watched = s.console.viewers() > 0;
            if s.pid.load(Ordering::Relaxed) == 0 {
                if full && watched {
                    let _ = s.console.tx.send(crate::console::Event::Stats(Arc::new(view(&s))));
                }
                continue;
            }
            if !full && !watched {
                continue;
            }
            let Some(p) = take(&s) else { continue };
            if watched {
                let _ = s.console.tx.send(crate::console::Event::Stats(Arc::new(view(&s))));
            }
            if full {
                batch.push(metrics(&s, &p));
            }
        }
        if full && app.link.online.load(Ordering::Relaxed) {
            let node = node_info(&app).await;
            // The network stays when a server stops, so nothing between two reports is lost.
            let traffic = app
                .servers()
                .iter()
                .map(|s| (s, crate::traffic::count(&app, &s.id, &s.net.bridge)))
                .map(|(s, (rx, tx))| Traffic { server_id: s.id.clone(), rx, tx })
                .collect();
            app.link.send(Body::Metrics(MetricsBatch {
                servers: batch,
                node: Some(node),
                at_ms: crate::console::now_ms(),
                traffic,
            }));
        }
    }
}
/// Slower checks: disk usage and expired trash.
pub async fn upkeep(app: Arc<App>) {
    let mut over: std::collections::HashMap<String, u32> = Default::default();
    let mut next: std::collections::HashMap<String, Instant> = Default::default();
    let mut round = 0u64;
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        round += 1;
        for s in app.servers() {
            if !s.is_active() {
                continue;
            }
            if next.get(&s.id).is_none_or(|t| *t <= Instant::now()) {
                let took = s.measure(&app).await;
                // Large servers are measured less often, so scanning never uses more than a few percent of a core.
                next.insert(s.id.clone(), Instant::now() + (took * 30).max(Duration::from_secs(60)));
                let n = if s.disk_left() == 0 { over.get(&s.id).copied().unwrap_or(0) + 1 } else { 0 };
                over.insert(s.id.clone(), n);
                if n == 1 {
                    s.console.system(
                        "disk_full",
                        "The disk limit is reached. Free up space, or the server will be stopped.",
                    );
                    app.link.queue(
                        &app,
                        Body::ServerEvent(ServerEvent {
                            server_id: s.id.clone(),
                            kind: "disk_full".into(),
                            state: String::new(),
                            detail_json: "{}".into(),
                            at_ms: crate::console::now_ms(),
                        }),
                    );
                }
                if n >= 3 {
                    over.remove(&s.id);
                    let (s, app) = (s.clone(), app.clone());
                    tokio::spawn(async move {
                        s.console.system(
                            "disk_full_stop",
                            "The server was stopped because it stayed above its disk limit.",
                        );
                        let _ = s.stop(&app).await;
                    });
                }
            }
        }
        if round % 30 == 1 {
            let app = app.clone();
            let _ = tokio::task::spawn_blocking(move || crate::files::sweep(&app)).await;
        }
    }
}

pub async fn node_info(app: &Arc<App>) -> NodeInfo {
    let u = rustix::system::uname();
    let mem = read_to_string("/proc/meminfo").unwrap_or_default();
    let kb = |k| field(&mem, k).unwrap_or(0) * 1024;
    let disk = rustix::fs::statvfs(&app.cfg.data_dir).ok();
    let cpu: Vec<u64> = read_to_string("/proc/stat")
        .unwrap_or_default()
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|x| x.parse().ok())
        .collect();
    let (total, idle) = (cpu.iter().sum::<u64>(), cpu.get(3).unwrap_or(&0) + cpu.get(4).unwrap_or(&0));
    let last = app
        .store
        .get("cpu")
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice::<(u64, u64)>(&b).ok())
        .unwrap_or((0, 0));
    let _ = app.store.set("cpu", &serde_json::to_vec(&(total, idle)).unwrap_or_default());
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u32;
    let mut warnings = app.warnings();
    let prev = app.node.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let engine = match tokio::time::timeout(Duration::from_secs(10), app.rt.info()).await {
        Ok(Ok(i)) => Some(i),
        _ => {
            warnings.push("The container engine is not reachable.".into());
            None
        }
    };
    let cgroup = engine
        .as_ref()
        .and_then(|e| e.cgroup_version.as_ref())
        .map_or("unknown".into(), |v| format!("v{}", v.to_string().trim_matches('"')));
    if cgroup == "v1" {
        warnings.push(
            "This host uses cgroup v1, which Docker will stop supporting. Use a newer distribution.".into(),
        );
    }
    if engine.as_ref().is_some_and(|e| {
        !e.security_options.as_ref().is_some_and(|o| o.iter().any(|o| o.contains("seccomp")))
    }) {
        warnings
            .push("The container engine runs without seccomp, so servers are isolated less strictly.".into());
    }
    let n = NodeInfo {
        os: read_to_string("/etc/os-release")
            .ok()
            .and_then(|t| {
                t.lines().find_map(|l| Some(l.strip_prefix("PRETTY_NAME=")?.trim_matches('"').to_owned()))
            })
            .unwrap_or_else(|| "Linux".into()),
        kernel: u.release().to_string_lossy().into_owned(),
        arch: u.machine().to_string_lossy().into_owned(),
        cpu_threads: threads,
        memory_total: kb("MemTotal"),
        memory_used: kb("MemTotal").saturating_sub(kb("MemAvailable")),
        disk_total: disk.as_ref().map_or(0, |d| d.f_blocks * d.f_frsize),
        disk_used: disk.as_ref().map_or(0, |d| (d.f_blocks - d.f_bfree) * d.f_frsize),
        load1: read_to_string("/proc/loadavg")
            .ok()
            .and_then(|l| l.split(' ').next()?.parse().ok())
            .unwrap_or(0.0),
        runtime: "docker".into(),
        runtime_version: engine.and_then(|e| e.server_version).unwrap_or_default(),
        cgroup,
        quota_mode: app.quota.name().into(),
        direct_port: app.cfg.direct.listen.rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or(0),
        sftp_port: if app.cfg.sftp.enabled {
            app.cfg.sftp.listen.rsplit(':').next().and_then(|p| p.parse().ok()).unwrap_or(0)
        } else {
            0
        },
        uptime_seconds: read_to_string("/proc/uptime")
            .ok()
            .and_then(|l| l.split('.').next()?.parse().ok())
            .unwrap_or(0),
        warnings,
        cpu_percent: if total > last.0 && last.0 > 0 {
            100.0 * (1.0 - (idle.saturating_sub(last.1)) as f64 / (total - last.0) as f64)
        } else {
            prev.cpu_percent
        },
    };
    *app.node.lock().unwrap_or_else(|e| e.into_inner()) = n.clone();
    n
}
pub async fn diagnose(app: &Arc<App>) -> String {
    let n = node_info(app).await;
    let mut out = vec![
        json!({ "check": "engine", "ok": !n.runtime_version.is_empty(), "detail": format!("Docker {} · cgroup {}", n.runtime_version, n.cgroup) }),
    ];
    let gb = |b: u64| format!("{:.1} GB", b as f64 / 1e9);
    out.push(json!({ "check": "disk", "ok": n.disk_total == 0 || n.disk_used < n.disk_total / 100 * 95, "detail": format!("{} of {} used", gb(n.disk_used), gb(n.disk_total)) }));
    out.push(json!({ "check": "memory", "ok": n.memory_used < n.memory_total / 100 * 95, "detail": format!("{} of {} used", gb(n.memory_used), gb(n.memory_total)) }));
    out.push(json!({ "check": "quota", "ok": true, "detail": if n.quota_mode == "project" { "Enforced by the filesystem" } else { "Measured by the daemon" } }));
    let fw = if app.cfg.network.firewall {
        crate::net::run("nft", &["list", "table", "inet", "airlink"], None).await.map(|_| "Active".to_owned())
    } else {
        Err("Turned off in daemon.toml".into())
    };
    out.push(json!({ "check": "firewall", "ok": fw.is_ok(), "detail": fw.unwrap_or_else(|e| e) }));
    let tc = crate::net::run("tc", &["-V"], None).await;
    out.push(json!({ "check": "bandwidth", "ok": tc.is_ok(), "detail": tc.map_or_else(|e| format!("{e}. Install iproute2."), |t| t.trim().to_owned()) }));
    if let Some(u) = app
        .cfg
        .update_dir
        .as_ref()
        .and_then(|d| std::fs::read(d.join("status.json")).ok())
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
    {
        out.push(json!({ "check": "update", "ok": u["state"] != "failed" && u["state"] != "rolled_back", "detail": format!("{} {}: {}", u["to"].as_str().unwrap_or(""), u["state"].as_str().unwrap_or(""), u["message"].as_str().unwrap_or("")) }));
    }
    for w in &n.warnings {
        out.push(json!({ "check": "warning", "ok": false, "detail": w }));
    }
    serde_json::Value::Array(out).to_string()
}
