//! One server: its state, container, console and crash handling.

use crate::app::{App, now};
use crate::console::{Console, Event, Line, plain};
use crate::runtime::{Create, Input, Net, Status};
use airlink_conf as conf;
use airlink_fs::Root;
use airlink_proto::{ConsoleMatch, ServerEvent, ServerSpec, envelope::Body};
use futures_util::StreamExt;
use regex::Regex;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub struct Server {
    pub id: String,
    pub dir: PathBuf,
    pub files: Root,
    pub trash: Root,
    pub versions: Root,
    pub uploads: Root,
    pub uid: u32,
    pub slot: u32,
    pub net: Net,
    spec: RwLock<Arc<ServerSpec>>,
    patterns: RwLock<Arc<Patterns>>,
    state: Mutex<&'static str>,
    pub console: Console,
    stdin: tokio::sync::Mutex<Option<Input>>,
    /// Serializes starting and stopping.
    op: tokio::sync::Mutex<()>,
    abort: AtomicBool,
    restart: AtomicBool,
    /// Set while a job needs the server to stay off.
    busy: Mutex<Option<&'static str>>,
    crashes: Mutex<Vec<i64>>,
    pub pid: AtomicI64,
    pub started_at: AtomicI64,
    pub disk: AtomicU64,
    pub players: Mutex<Players>,
    exited: tokio::sync::Notify,
    pub sample: Mutex<crate::stats::Sample>,
}
#[derive(Default)]
pub struct Players {
    pub count: Option<u32>,
    pub max: u32,
    pub names: Vec<String>,
    pub empty_since: Option<i64>,
    /// When someone joined or left according to the console.
    pub changed: Option<std::time::Instant>,
    pub asking: bool,
    /// Who left last. The console says it twice.
    left: String,
}
impl Players {
    fn moved(&mut self, name: &str, joined: bool, sure: bool) -> bool {
        let known = self.names.iter().any(|n| n == name);
        let new = if joined { !known } else { known || (sure && self.left != name) };
        if !new {
            return false;
        }
        self.names.retain(|n| n != name);
        let before = self.count.unwrap_or(0);
        if joined {
            self.names.push(name.to_owned());
            self.left.clear();
            self.count = Some((before + 1).max(self.names.len() as u32));
        } else {
            self.left = name.to_owned();
            self.count = Some(before.saturating_sub(1).max(self.names.len() as u32));
        }
        self.empty_since = (self.count == Some(0)).then(now);
        self.changed = Some(std::time::Instant::now());
        true
    }
    /// Takes over what the game answered. True when the number is another one.
    pub fn answered(&mut self, i: crate::mc::Info) -> bool {
        // Minecraft builds its answer every few seconds, so right after a join it is still the old one.
        if self.changed.is_some_and(|t| t.elapsed().as_secs() < 8) {
            return false;
        }
        let before = self.count.replace(i.online);
        self.max = i.max;
        let real = i.names.iter().all(|n| !n.contains(' '));
        if i.online == 0 {
            self.names.clear();
            self.empty_since.get_or_insert_with(now);
        } else {
            self.empty_since = None;
            if real && i.names.len() == i.online as usize {
                self.names = i.names;
            } else if real {
                for n in i.names {
                    if !self.names.contains(&n) {
                        self.names.push(n);
                    }
                }
            }
        }
        before != self.count
    }
}
#[derive(Default)]
struct Patterns {
    done: Vec<Match>,
    watch: Vec<(String, Match)>,
    deny: Option<globset::GlobSet>,
}
enum Match {
    Text(String),
    Regex(Regex),
}
impl Match {
    fn new(s: &str) -> Option<Self> {
        match s.strip_prefix("regex:") {
            Some(r) => regex::RegexBuilder::new(r).size_limit(1 << 20).build().ok().map(Self::Regex),
            None => (!s.is_empty()).then(|| Self::Text(s.into())),
        }
    }
    fn hits(&self, l: &str) -> bool {
        match self {
            Self::Text(t) => l.contains(t),
            Self::Regex(r) => r.is_match(l),
        }
    }
}
static JOINED: LazyLock<Regex> = LazyLock::new(|| {
    // The first two are written by the game itself, also when a plugin changes or hides the messages.
    Regex::new(r"\]: (\.?\w{1,17})(?:\[[^\]]*\] (logged in) with entity id .*| (lost connection): .*| (joined|left) the game)$")
            .expect("valid pattern")
});

/// Does what game images do: fills in {{VARIABLES}}, shows the command and replaces the shell with it, so signals arrive.
const STARTUP: &str = r##"cd /home/container || exit 1
c=$(printf '%s' "$STARTUP" | sed -e 's/{{/${/g' -e 's/}}/}/g')
eval "printf '%s\n' \"~ \$ $(printf '%s' "$c" | sed 's/[\\"`]/\\&/g; s/\$(/\\$(/g')\""
case "$c" in *[\;\&\|\<\>\(]*) eval "$c" ;; *) eval "exec env $c" ;; esac"##;
impl Server {
    pub fn open(
        app: &Arc<App>,
        spec: ServerSpec,
        slot: u32,
        state: &str,
        _desired: bool,
    ) -> anyhow::Result<Arc<Self>> {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::storage::server_dir(app, &spec.storage, &spec.id)?;
        let uid = app.cfg.docker.uid_base + slot;
        std::fs::create_dir_all(dir.join("files"))?;
        for d in ["trash", "versions", "uploads"] {
            std::fs::create_dir_all(dir.join(d))?;
        }
        // Other users of the host have no business in here; the container sees the folder through its mount.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let own = rustix::process::getuid().is_root();
        let (u, g) = if own {
            (uid, uid)
        } else {
            (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw())
        };
        if own {
            std::os::unix::fs::chown(dir.join("files"), Some(u), Some(g))?;
        }
        let s = Arc::new(Self {
            net: app.rt.net(&spec.id, slot),
            files: Root::open(&dir.join("files"), u, g)?,
            trash: Root::open(&dir.join("trash"), u, g)?,
            versions: Root::open(&dir.join("versions"), u, g)?,
            uploads: Root::open(&dir.join("uploads"), u, g)?,
            id: spec.id.clone(),
            dir,
            uid,
            slot,
            spec: RwLock::default(),
            patterns: RwLock::default(),
            state: Mutex::new(known(state)),
            console: Console::new(),
            stdin: Default::default(),
            op: Default::default(),
            abort: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            busy: Mutex::default(),
            crashes: Mutex::default(),
            pid: AtomicI64::new(0),
            started_at: AtomicI64::new(0),
            disk: AtomicU64::new(0),
            players: Mutex::default(),
            exited: Default::default(),
            sample: Mutex::default(),
        });
        s.set_spec(app, spec);
        Ok(s)
    }
    pub fn container(&self) -> String {
        format!("airlink-{}", self.id)
    }
    pub fn spec(&self) -> Arc<ServerSpec> {
        self.spec.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn state(&self) -> &'static str {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn is_active(&self) -> bool {
        matches!(self.state(), "starting" | "running" | "stopping")
    }
    fn set_spec(&self, app: &App, spec: ServerSpec) {
        let mut b = globset::GlobSetBuilder::new();
        for d in spec.file_denylist.iter().filter(|d| !d.is_empty()) {
            let d = d.trim_start_matches("./").trim_start_matches('/');
            for p in [d.to_owned(), format!("{d}/**")] {
                if let Ok(g) = globset::GlobBuilder::new(&p).literal_separator(true).build() {
                    b.add(g);
                }
            }
            if !d.contains('/')
                && let Ok(g) = globset::GlobBuilder::new(&format!("**/{d}")).literal_separator(true).build()
            {
                b.add(g);
            }
        }
        *self.patterns.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(Patterns {
            done: spec.done_patterns.iter().filter_map(|p| Match::new(p)).collect(),
            watch: spec.console_patterns.iter().filter_map(|p| Some((p.clone(), Match::new(p)?))).collect(),
            deny: b.build().ok().filter(|g| !g.is_empty()),
        });
        if let Some(l) = &spec.limits
            && let Err(e) =
                crate::storage::quota(app, &spec.storage, &self.dir).set(&self.dir, self.slot, l.disk_bytes)
        {
            app.warn("quota", format!("Disk quota could not be set: {e}"));
        }
        *self.spec.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(spec);
    }
    pub fn update(self: &Arc<Self>, app: &Arc<App>, spec: ServerSpec) {
        let old = self.spec();
        let suspend = spec.suspended && !old.suspended;
        let bps = spec.limits.as_ref().map_or(0, |l| l.network_bps);
        self.set_spec(app, spec);
        let (s, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            if suspend {
                app.revoke(String::new(), s.id.clone());
                s.console.system("suspended", "This server was suspended.");
                let _ = s.stop(&app).await;
            } else if s.is_active() && old.limits.as_ref().map_or(0, |l| l.network_bps) != bps {
                s.bandwidth(&app).await;
            }
        });
    }
    /// Files the egg protects from changes through the panel or SFTP.
    pub fn denied(&self, path: &str) -> bool {
        self.patterns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .deny
            .as_ref()
            .is_some_and(|g| g.is_match(path.trim_matches('/')))
    }
    pub fn disk_left(&self) -> u64 {
        match self.spec().limits.as_ref().map_or(0, |l| l.disk_bytes) {
            0 => u64::MAX,
            max => max.saturating_sub(self.disk.load(Ordering::Relaxed)),
        }
    }

    fn transition(&self, app: &App, to: &'static str, kind: &str, detail: serde_json::Value) {
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if *s == to {
                return;
            }
            *s = to;
        }
        let _ = app.store.set_state(
            &self.id,
            to,
            matches!(to, "starting" | "running" | "sleeping")
                || (to == "stopping" && self.restart.load(Ordering::Relaxed)),
        );
        let _ = self.console.tx.send(Event::State(to));
        app.link.queue(
            app,
            Body::ServerEvent(ServerEvent {
                server_id: self.id.clone(),
                kind: kind.into(),
                state: to.into(),
                detail_json: detail.to_string(),
                at_ms: crate::console::now_ms(),
            }),
        );
    }
    /// Reserves the server for a job. Starting is refused until the guard is dropped.
    pub fn reserve(self: &Arc<Self>, what: &'static str) -> anyhow::Result<Busy> {
        let mut b = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if b.is_some() {
            anyhow::bail!("server_busy: another operation is in progress");
        }
        *b = Some(what);
        drop(b);
        Ok(Busy(self.clone()))
    }

    pub async fn start(self: &Arc<Self>, app: &Arc<App>) -> anyhow::Result<()> {
        let Ok(_op) = self.op.try_lock() else { anyhow::bail!("already_running") };
        if self.is_active() {
            anyhow::bail!("already_running");
        }
        if self.busy.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            anyhow::bail!("server_busy: another operation is in progress");
        }
        let spec = self.spec();
        if spec.suspended {
            anyhow::bail!("server_suspended");
        }
        self.abort.store(false, Ordering::Relaxed);
        self.restart.store(false, Ordering::Relaxed);
        self.transition(app, "starting", "state", json!({}));
        match self.boot(app, &spec).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = app.rt.remove(&self.container()).await;
                match busy_port(&format!("{e:#}")) {
                    Some(p) => self.console.system("port_in_use", format!("The server could not be started: port {p} is already used by another program on this machine.")),
                    None => self.console.system("start_failed", format!("The server could not be started: {e:#}")),
                }
                self.transition(app, "offline", "state", json!({ "error": format!("{e:#}") }));
                Err(e)
            }
        }
    }
    fn check_abort(&self) -> anyhow::Result<()> {
        if self.abort.load(Ordering::Relaxed) {
            anyhow::bail!("cancelled")
        }
        Ok(())
    }
    async fn boot(self: &Arc<Self>, app: &Arc<App>, spec: &Arc<ServerSpec>) -> anyhow::Result<()> {
        // Without its disk the folder would be empty, and the server would begin from scratch.
        crate::storage::server_dir(app, &spec.storage, &self.id)?;
        let name = self.container();
        let _slot = app.starts.acquire().await?;
        let limits = spec.limits.clone().unwrap_or_default();
        self.measure(app).await;
        if self.disk_left() == 0 {
            anyhow::bail!(
                "disk_full: The disk limit of this server is reached. Delete files or raise the limit."
            );
        }
        self.write_configs(spec).await;
        tokio::select! { r = self.image(app, &spec.image) => r?, _ = async { while !self.abort.load(Ordering::Relaxed) { tokio::time::sleep(Duration::from_millis(200)).await; } } => {} }
        self.check_abort()?;
        app.rt.remove(&name).await?;
        app.rt.ensure_network(&self.net, &self.id).await?;
        crate::traffic::count(app, &self.id, &self.net.bridge);
        self.bandwidth(app).await;
        let passwd = self.dir.join("passwd");
        std::fs::write(
            &passwd,
            format!(
                "root:x:0:0:root:/root:/bin/sh\ncontainer:x:{0}:{0}::/home/container:/bin/sh\n",
                self.uid
            ),
        )?;
        std::fs::write(self.dir.join("group"), format!("root:x:0:\ncontainer:x:{}:\n", self.uid))?;
        let d = self.dir.display();
        let mut binds = vec![
            format!("{d}/files:/home/container:rw"),
            format!("{d}/passwd:/etc/passwd:ro"),
            format!("{d}/group:/etc/group:ro"),
        ];
        binds.extend(app.cfg.docker.files.iter().map(|(h, c)| format!("{h}:{c}:ro")));
        for m in &spec.mounts {
            // The panel approves mounts too, but a node only ever exposes what its own configuration lists.
            let src =
                std::fs::canonicalize(&m.source).map_err(|e| anyhow::anyhow!("mount {}: {e}", m.source))?;
            anyhow::ensure!(
                app.cfg.allowed_mounts.iter().any(|a| src.starts_with(a)),
                "mount_not_allowed: {} is not listed under allowed_mounts in this node's daemon.toml",
                m.source
            );
            anyhow::ensure!(
                m.target.starts_with('/') && !m.target.contains([':', '\0']),
                "invalid mount target"
            );
            binds.push(format!("{}:{}:{}", src.display(), m.target, if m.read_only { "ro" } else { "rw" }));
        }
        let mut env: Vec<String> = app.cfg.docker.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
        env.extend(spec.env.iter().map(|(k, v)| format!("{k}={v}")));
        env.extend(["HOME=/home/container".into(), "USER=container".into(), "TERM=xterm-256color".into()]);
        let ports = spec.ports.iter().map(|p| (p.ip.clone(), p.port as u16, p.protocol.clone())).collect();
        // Game images run STARTUP themselves. A plain image such as debian or node would only open its default shell.
        let sh = || vec!["/bin/sh".to_string(), "-c".into(), STARTUP.into()];
        let cmd = (!spec.shell
            && spec.env.get("STARTUP").is_some_and(|s| !s.trim().is_empty())
            && !app.rt.has_entrypoint(&spec.image).await)
            .then(sh);
        app.rt
            .create(Create {
                name: name.clone(),
                server: &self.id,
                image: &spec.image,
                user: Some(format!("{0}:{0}", self.uid)),
                env,
                entrypoint: spec.shell.then(sh),
                cmd,
                binds,
                ports,
                net: &self.net,
                ip: self.net.ip,
                limits,
                tmpfs_mb: app.cfg.docker.tmpfs_mb,
                working_dir: "/home/container",
                install: false,
            })
            .await?;
        self.check_abort()?;
        let (out, stdin) = app.rt.attach(&name).await?;
        *self.stdin.lock().await = Some(stdin);
        app.rt.start(&name).await?;
        let st = app.rt.status(&name).await?.unwrap_or_default();
        self.follow(app, out, st);
        if spec.done_patterns.is_empty() && self.state() == "starting" {
            self.transition(app, "running", "state", json!({}));
        }
        crate::sleep::release(self);
        Ok(())
    }
    /// Pulls an image unless it was refreshed recently. A local copy is good enough when the registry is down.
    pub async fn image(&self, app: &Arc<App>, image: &str) -> anyhow::Result<()> {
        let key = format!("pulled:{image}");
        let fresh = app
            .store
            .get(&key)?
            .and_then(|b| String::from_utf8(b).ok()?.parse::<i64>().ok())
            .is_some_and(|t| now() - t < 6 * 3600);
        let have = app.rt.has_image(image).await;
        if have && fresh {
            return Ok(());
        }
        if !have {
            self.console.system("pulling", format!("Downloading image {image}"));
        }
        let mut last = 0;
        let r = app
            .rt
            .pull(image, |a, b| {
                let p = if b > 0 { a * 100 / b } else { 0 };
                if !have && b > 0 && p >= last + 10 {
                    last = p;
                    self.console.system("pull_progress", format!("Downloading image: {p}%"));
                }
            })
            .await;
        match r {
            Ok(()) => {
                app.store.set(&key, now().to_string().as_bytes())?;
                Ok(())
            }
            Err(e) if have => {
                tracing::warn!("using local copy of {image}: {e}");
                Ok(())
            }
            Err(e) => Err(anyhow::anyhow!("image_unavailable: {e}")),
        }
    }
    async fn bandwidth(&self, app: &App) {
        let b = self.spec().limits.as_ref().map_or(0, |l| l.network_bps);
        if let Err(e) = crate::net::bandwidth(&self.net.bridge, b).await {
            app.warn("bandwidth", format!("Bandwidth limits are not active: {e}"));
        }
    }
    async fn write_configs(self: &Arc<Self>, spec: &Arc<ServerSpec>) {
        let (s, spec) = (self.clone(), spec.clone());
        let _ = tokio::task::spawn_blocking(move || {
            for f in &spec.config_files {
                let Some(fmt) = conf::Format::parse(&f.parser) else { continue };
                let gw = s.net.gateway.to_string();
                let edits: Vec<_> = f
                    .edits
                    .iter()
                    .filter_map(|e| {
                        Some(conf::Edit {
                            key: e.r#match.clone(),
                            value: serde_json::from_str(&e.value_json.replace("{{node.gateway}}", &gw))
                                .ok()?,
                            only_if: (!e.only_if.is_empty()).then(|| e.only_if.clone()),
                            regex: e.regex,
                        })
                    })
                    .collect();
                let old = match s.files.read_limited(&f.path, 8 << 20) {
                    Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if fmt == conf::Format::File {
                            continue;
                        }
                        String::new()
                    }
                    Err(e) => {
                        s.console.system("config_failed", format!("{}: {e}", f.path));
                        continue;
                    }
                };
                match conf::apply(fmt, &old, &edits) {
                    Ok(new) if new == old => {}
                    Ok(new) => {
                        if let Some((d, _)) = f.path.rsplit_once('/') {
                            let _ = s.files.mkdirs(d);
                        }
                        if let Err(e) = s.files.write(&f.path, new.as_bytes()) {
                            s.console.system("config_failed", format!("{}: {e}", f.path));
                        }
                    }
                    Err(e) => s.console.system(
                        "config_failed",
                        format!("{} was left unchanged because it could not be read: {e}", f.path),
                    ),
                }
            }
        })
        .await;
    }
    pub fn follow(self: &Arc<Self>, app: &Arc<App>, mut out: crate::runtime::Output, st: Status) {
        self.pid.store(st.pid, Ordering::Relaxed);
        self.started_at.store(st.started_at.unwrap_or_else(now), Ordering::Relaxed);
        *self.players.lock().unwrap_or_else(|e| e.into_inner()) =
            Players { empty_since: Some(now()), ..Default::default() };
        let (s, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            let mut idle = false;
            loop {
                let next = if idle {
                    out.next().await
                } else {
                    match tokio::time::timeout(Duration::from_millis(80), out.next()).await {
                        Ok(n) => n,
                        Err(_) => {
                            s.console.flush_partial();
                            idle = true;
                            continue;
                        }
                    }
                };
                let Some(data) = next else { break };
                idle = false;
                for l in s.console.feed(&data).iter().filter(|l| !l.q) {
                    s.inspect(&app, l);
                }
            }
            app.rt.wait(&s.container()).await;
            s.exit(&app).await;
        });
    }
    fn inspect(self: &Arc<Self>, app: &Arc<App>, l: &Line) {
        let text = plain(&l.x);
        let p = self.patterns.read().unwrap_or_else(|e| e.into_inner()).clone();
        if self.state() == "starting" && p.done.iter().any(|d| d.hits(&text)) {
            self.transition(app, "running", "state", json!({}));
        } else if self.state() == "stopping" && p.done.iter().any(|d| d.hits(&text)) {
            // Many games ignore the stop command while they start. Now they listen.
            let s = self.clone();
            tokio::spawn(async move {
                let c = s.spec().stop_command.clone();
                if !c.is_empty() {
                    let _ = s.send(&c).await;
                }
            });
        }
        for (raw, m) in &p.watch {
            if m.hits(&text) {
                app.link.send(Body::ConsoleMatch(ConsoleMatch {
                    server_id: self.id.clone(),
                    pattern: raw.clone(),
                    line: text.chars().take(1000).collect(),
                }));
            }
        }
        if self.spec().player_query == "minecraft"
            && let Some(c) = JOINED.captures(&text)
        {
            let name = c[1].to_owned();
            let word = c.get(4).map(|m| m.as_str());
            let joined = c.get(2).is_some() || word == Some("joined");
            if !self.players.lock().unwrap_or_else(|e| e.into_inner()).moved(&name, joined, word.is_some()) {
                return;
            }
            crate::stats::report(app, self);
            app.link.queue(
                app,
                Body::ServerEvent(ServerEvent {
                    server_id: self.id.clone(),
                    kind: if joined { "player_join" } else { "player_leave" }.into(),
                    state: String::new(),
                    detail_json: json!({ "player": name }).to_string(),
                    at_ms: l.t,
                }),
            );
        }
    }
    async fn exit(self: &Arc<Self>, app: &Arc<App>) {
        let st = app.rt.status(&self.container()).await.ok().flatten().unwrap_or_default();
        if st.running {
            // The engine restarted and dropped the stream, not the server.
            if let Ok((out, stdin)) = app.rt.attach(&self.container()).await {
                *self.stdin.lock().await = Some(stdin);
                self.follow(app, out, st);
                return;
            }
        }
        *self.stdin.lock().await = None;
        self.pid.store(0, Ordering::Relaxed);
        *self.players.lock().unwrap_or_else(|e| e.into_inner()) = Players::default();
        let ran = now() - self.started_at.load(Ordering::Relaxed);
        let _ = app.rt.remove(&self.container()).await;
        let state = self.state();
        let policy = self.spec().crash.unwrap_or_default();
        self.exited.notify_waiters();
        if state == "stopping" || (st.exit_code == 0 && !policy.clean_exit_is_crash) || state == "offline" {
            self.console.system("stopped", "Server stopped.");
            self.transition(app, "offline", "state", json!({ "exitCode": st.exit_code }));
            if self.restart.swap(false, Ordering::Relaxed) {
                let _ = self.start(app).await;
            }
            return;
        }
        let tail: Vec<String> = self
            .console
            .tail(60, false)
            .iter()
            .filter(|l| l.c.is_none())
            .map(|l| plain(&l.x).into_owned())
            .collect();
        let reason = if st.oom { "out_of_memory" } else { explain(&tail) };
        self.console.system(
            "crashed",
            format!(
                "The server stopped unexpectedly with exit code {}{}.",
                st.exit_code,
                if st.oom { " because it ran out of memory" } else { "" }
            ),
        );
        self.transition(
            app,
            "crashed",
            "crash",
            json!({ "exitCode": st.exit_code, "oom": st.oom, "reason": reason, "seconds": ran, "log": tail }),
        );
        if !policy.restart || self.spec().suspended {
            return;
        }
        let again = {
            let mut c = self.crashes.lock().unwrap_or_else(|e| e.into_inner());
            let from = now() - policy.window_seconds.max(1) as i64;
            c.retain(|t| *t > from);
            c.push(now());
            c.len() <= policy.max_restarts as usize
        };
        if !again {
            self.console.system(
                "restart_limit",
                "The server crashed too often and will not be restarted automatically.",
            );
            return;
        }
        self.console.system("restarting", "Restarting after the crash.");
        tokio::time::sleep(Duration::from_secs(3)).await;
        if self.state() == "crashed" {
            let _ = self.start(app).await;
        }
    }
    /// Sends a command whose answer only the panel wants to see.
    pub async fn ask(&self, line: &str, hide: &str) -> anyhow::Result<()> {
        // The terminal repeats what was typed.
        self.console.quiet(&format!(r"^>?\s*{}\s*$|{hide}", regex::escape(line)))?;
        self.write(line).await
    }
    pub async fn send(&self, line: &str) -> anyhow::Result<()> {
        self.console.loud();
        self.write(line).await
    }
    async fn write(&self, line: &str) -> anyhow::Result<()> {
        let mut i = self.stdin.lock().await;
        let w = i.as_mut().ok_or_else(|| anyhow::anyhow!("server_offline"))?;
        let r = tokio::time::timeout(Duration::from_secs(5), async {
            w.write_all(format!("{line}\n").as_bytes()).await?;
            w.flush().await
        })
        .await;
        match r {
            Ok(r) => Ok(r?),
            Err(_) => anyhow::bail!("server_not_reading: the server does not accept input right now"),
        }
    }
    /// Asks the server to stop and returns at once.
    async fn ask_stop(self: &Arc<Self>, app: &Arc<App>) -> anyhow::Result<()> {
        self.abort.store(true, Ordering::Relaxed);
        self.transition(app, "stopping", "state", json!({}));
        let spec = self.spec();
        if !spec.stop_command.is_empty() && self.send(&spec.stop_command).await.is_ok() {
            return Ok(());
        }
        app.rt
            .signal(
                &self.container(),
                if spec.stop_signal.is_empty() { "SIGTERM" } else { &spec.stop_signal },
            )
            .await
    }
    /// Stops the server and waits. After the configured time it is killed.
    pub async fn stop(self: &Arc<Self>, app: &Arc<App>) -> anyhow::Result<()> {
        if self.state() == "sleeping" || self.state() == "crashed" {
            crate::sleep::release(self);
            self.transition(app, "offline", "state", json!({}));
        }
        if !self.is_active() {
            return Ok(());
        }
        let wait = self.exited.notified();
        tokio::pin!(wait);
        wait.as_mut().enable();
        self.ask_stop(app).await?;
        if !self.is_active() || self.pid.load(Ordering::Relaxed) == 0 {
            return self.settle(app).await;
        }
        if tokio::time::timeout(Duration::from_secs(app.cfg.limits.stop_timeout_secs), wait).await.is_err() {
            self.console.system("stop_timeout", "The server did not stop in time and is being killed.");
            self.kill(app).await?;
        }
        self.settle(app).await
    }
    pub async fn kill(self: &Arc<Self>, app: &Arc<App>) -> anyhow::Result<()> {
        self.restart.store(false, Ordering::Relaxed);
        if self.state() == "sleeping" || self.state() == "crashed" {
            crate::sleep::release(self);
            self.transition(app, "offline", "state", json!({}));
        }
        if !self.is_active() {
            return Ok(());
        }
        self.abort.store(true, Ordering::Relaxed);
        self.transition(app, "stopping", "state", json!({}));
        app.rt.signal(&self.container(), "SIGKILL").await?;
        self.settle(app).await
    }
    async fn settle(self: &Arc<Self>, _app: &Arc<App>) -> anyhow::Result<()> {
        for _ in 0..150 {
            // A restart can be up again between two looks, so everything but "stopping" counts.
            if self.state() != "stopping" {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        anyhow::bail!("stop_failed: the container engine did not stop the server")
    }
    pub async fn request_restart(self: &Arc<Self>, app: &Arc<App>) -> anyhow::Result<()> {
        if !self.is_active() {
            return self.start(app).await;
        }
        self.restart.store(true, Ordering::Relaxed);
        let (s, app) = (self.clone(), app.clone());
        tokio::spawn(async move {
            if let Err(e) = s.stop(&app).await {
                s.console.system("stop_failed", format!("{e:#}"));
            }
        });
        Ok(())
    }
    /// Puts the server to sleep: off, but its port answers and wakes it.
    pub async fn sleep(self: &Arc<Self>, app: &Arc<App>) {
        if self.stop(app).await.is_ok() && self.state() == "offline" {
            self.console.system(
                "sleeping",
                "Nobody is online, so the server is sleeping. It wakes when someone joins.",
            );
            self.transition(app, "sleeping", "state", json!({}));
            crate::sleep::listen(self, app);
        }
    }
    /// After a restart of the daemon: continue with a running container, or bring back what should run.
    pub async fn resume(self: &Arc<Self>, app: &Arc<App>, desired: bool) {
        let name = self.container();
        let saved = self.state();
        let st = loop {
            match app.rt.status(&name).await {
                Ok(s) => {
                    app.clear_warning("engine");
                    break s;
                }
                Err(e) => {
                    app.warn("engine", format!("The container engine is not reachable: {e:#}"));
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            }
        };
        if let Some(st) = st.filter(|s| s.running) {
            let Ok((out, stdin)) = app.rt.attach(&name).await else { return };
            *self.stdin.lock().await = Some(stdin);
            for l in self.console.feed(&app.rt.logs(&name, 1000).await).iter() {
                if saved == "starting" {
                    self.inspect(app, l);
                }
            }
            self.console.system("reattached", "The daemon was restarted. The server kept running.");
            if !self.is_active() {
                self.transition(app, "running", "state", json!({}));
            }
            self.follow(app, out, st);
            if saved == "stopping" {
                // The one who waited for it is gone with the last run of this program.
                let (s, app) = (self.clone(), app.clone());
                tokio::spawn(async move { s.stop(&app).await });
            }
            self.measure(app).await;
            return;
        }
        let _ = app.rt.remove(&name).await;
        if saved == "sleeping" {
            crate::sleep::listen(self, app);
            return;
        }
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) =
            if saved == "crashed" { "crashed" } else { "offline" };
        if desired && !self.spec().suspended {
            let _ = self.start(app).await;
        } else {
            let _ = app.store.set_state(&self.id, self.state(), false);
            self.measure(app).await;
        }
    }
    /// Updates disk usage and returns how long that took.
    pub async fn measure(self: &Arc<Self>, app: &Arc<App>) -> Duration {
        let t = std::time::Instant::now();
        let s = self.clone();
        let _ = app;
        if let Ok(Ok((bytes, _))) = tokio::task::spawn_blocking(move || {
            Ok::<_, std::io::Error>((
                s.files.usage("/", &())?.0 + s.trash.usage("/", &())?.0 + s.versions.usage("/", &())?.0,
                0,
            ))
        })
        .await
        {
            self.disk.store(bytes, Ordering::Relaxed);
        }
        t.elapsed()
    }
}
pub struct Busy(Arc<Server>);
impl Drop for Busy {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}
fn known(s: &str) -> &'static str {
    ["starting", "running", "stopping", "crashed", "sleeping"]
        .into_iter()
        .find(|k| *k == s)
        .unwrap_or("offline")
}

/// Turns common error output into a code the interface can explain.
fn explain(tail: &[String]) -> &'static str {
    let t = tail.join("\n").to_lowercase();
    let has = |s: &str| t.contains(s);
    if has("you need to agree to the eula") {
        "eula"
    } else if has("java.lang.outofmemoryerror")
        || has("could not reserve enough space")
        || has("insufficient memory for the java")
    {
        "out_of_memory"
    } else if has("unsupportedclassversionerror")
        || has("requires running the server with java")
        || has("unsupported java detected")
    {
        "wrong_java"
    } else if has("failed to bind to port") || has("address already in use") {
        "port_in_use"
    } else if has("unable to access jarfile") {
        "missing_jar"
    } else if has("invalid or corrupt jarfile") {
        "corrupt_jar"
    } else if has("no space left on device") || has("disk quota exceeded") {
        "disk_full"
    } else if has("session.lock") {
        "world_locked"
    } else if has("missing or unsupported mandatory dependencies")
        || has("incompatible mods found")
        || has("modresolutionexception")
    {
        "mod_conflict"
    } else if has("exec format error") {
        "wrong_architecture"
    } else if has("no such file or directory") || has("not found") {
        "missing_file"
    } else if has("permission denied") {
        "permission_denied"
    } else {
        "unknown"
    }
}
pub async fn power(app: &Arc<App>, id: &str, action: &str) -> anyhow::Result<()> {
    let s = app.server(id).ok_or_else(|| crate::storage::absent(app, id))?;
    match action {
        "start" | "restart" => {
            if action == "start" && s.is_active() {
                anyhow::bail!("already_running");
            }
            if s.spec().suspended {
                anyhow::bail!("server_suspended");
            }
            if s.busy.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
                anyhow::bail!("server_busy");
            }
            let app = app.clone();
            // Pulling an image can take minutes; progress is visible in the console.
            tokio::spawn(async move {
                if action_is_start(&s) {
                    let _ = s.start(&app).await;
                } else {
                    let _ = s.request_restart(&app).await;
                }
            });
            Ok(())
        }
        "stop" => {
            let app = app.clone();
            tokio::spawn(async move {
                if let Err(e) = s.stop(&app).await {
                    s.console.system("stop_failed", format!("{e:#}"));
                }
            });
            Ok(())
        }
        "kill" => s.kill(app).await,
        _ => anyhow::bail!("unknown_action"),
    }
}
fn action_is_start(s: &Server) -> bool {
    !s.is_active()
}

/// Finds the port in Docker's messages about ports that are taken.
fn busy_port(e: &str) -> Option<u16> {
    if !e.contains("port is already allocated") && !e.contains("address already in use") {
        return None;
    }
    e.split([' ', '/'])
        .filter_map(|w| w.trim_end_matches([':', ',', ')']).rsplit_once(':'))
        .find_map(|(_, p)| p.parse().ok().filter(|p| *p != 0))
}

#[cfg(test)]
mod tests {
    #[test]
    fn busy_ports() {
        assert_eq!(
            super::busy_port(
                "driver failed programming external connectivity on endpoint x (15f): Bind for 0.0.0.0:25565 failed: port is already allocated"
            ),
            Some(25565)
        );
        assert_eq!(
            super::busy_port(
                "failed to bind host port for 0.0.0.0:25570:10.213.0.2:25570/tcp: address already in use"
            ),
            Some(25570)
        );
        assert_eq!(
            super::busy_port("failed to bind host port 0.0.0.0:2456/udp: address already in use"),
            Some(2456)
        );
        assert_eq!(super::busy_port("no such image: x:25565"), None);
    }
}

#[cfg(test)]
mod count {
    use super::*;
    fn line(p: &mut Players, l: &str) -> bool {
        let c = JOINED.captures(l).expect("a join or leave");
        let word = c.get(4).map(|m| m.as_str());
        p.moved(&c[1], c.get(2).is_some() || word == Some("joined"), word.is_some())
    }
    #[test]
    fn counts_players() {
        let info =
            |online, name: &str, n| crate::mc::Info { online, max: 20, names: vec![name.to_owned(); n] };
        let mut p = Players::default();
        assert!(line(
            &mut p,
            "[12:00:00 INFO]: Bob[/1.2.3.4:5] logged in with entity id 7 at ([world]1.0, 2.0, 3.0)"
        ));
        assert!(!line(&mut p, "[12:00:00 INFO]: Bob joined the game"));
        assert_eq!((p.count, p.empty_since), (Some(1), None));
        // An answer from before the join changes nothing.
        assert!(!p.answered(info(0, "", 0)));
        assert_eq!(p.count, Some(1));
        assert!(line(&mut p, "[12:00:00] [Server thread/INFO]: Bob lost connection: Disconnected"));
        assert!(!line(&mut p, "[12:00:00] [Server thread/INFO]: Bob left the game"));
        assert_eq!(p.count, Some(0));
        assert!(p.empty_since.is_some());
        p.changed = None;
        assert!(p.answered(info(2, "Anonymous Player", 2)));
        assert_eq!((p.count, p.empty_since), (Some(2), None));
        assert!(line(&mut p, "[12:00:00 INFO]: Amy left the game"));
        assert_eq!(p.count, Some(1));
        assert!(JOINED.captures("[12:00:00 INFO]: <Bob> Amy joined the game").is_none());
        assert!(JOINED.captures("[12:00:00 INFO]: /1.2.3.4:5 lost connection: Timed out").is_none());
    }
}
