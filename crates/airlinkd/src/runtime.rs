//! The only module that talks to the container engine. Podman offers the same API on its own socket.

use crate::config::Config;
use bollard::Docker;
use bollard::models::*;
use bollard::query_parameters::*;
use futures_util::{Stream, StreamExt};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::AsyncWrite;

pub type Output = Pin<Box<dyn Stream<Item = Vec<u8>> + Send>>;
pub type Input = Pin<Box<dyn AsyncWrite + Send>>;

/// Docker cannot bind an address that this machine does not own. A tunneled node gets its public address from
/// another machine, so its ports bind on every local address and the tunnel forwards them.
/// On any other node a missing address stays an error, so a server meant for a private one is never open to everybody.
fn bind_ip(ip: &str, tunneled: bool) -> String {
    match ip.parse::<std::net::IpAddr>() {
        Ok(a)
            if tunneled
                && !a.is_unspecified()
                && std::net::TcpListener::bind(std::net::SocketAddr::new(a, 0)).is_err() =>
        {
            if a.is_ipv6() {
                "::".into()
            } else {
                "0.0.0.0".into()
            }
        }
        _ => ip.to_string(),
    }
}

pub struct Runtime {
    docker: Docker,
    node: String,
    base: u32,
    slots: u32,
    ipv6: bool,
    dns: Vec<String>,
    /// The servers use the tunnel of the node.
    pub tunneled: AtomicBool,
}
#[derive(Debug, Clone)]
pub struct Net {
    pub name: String,
    pub bridge: String,
    pub gateway: Ipv4Addr,
    pub ip: Ipv4Addr,
    pub ip6: Option<String>,
}
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub running: bool,
    pub exit_code: i64,
    pub oom: bool,
    pub pid: i64,
    pub started_at: Option<i64>,
}
pub struct Create<'a> {
    pub name: String,
    pub server: &'a str,
    pub image: &'a str,
    pub user: Option<String>,
    pub env: Vec<String>,
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub binds: Vec<String>,
    pub ports: Vec<(String, u16, String)>,
    pub net: &'a Net,
    pub ip: Ipv4Addr,
    pub limits: airlink_proto::Limits,
    pub tmpfs_mb: u32,
    pub working_dir: &'a str,
    /// Install scripts need root inside their short-lived container and a writable system.
    pub install: bool,
}

/// Memory a server may use beyond its nominal limit, so a Java heap of the full size does not end in an OOM kill.
pub fn memory_with_overhead(limit: u64) -> u64 {
    limit + (limit / 10).clamp(128 << 20, 2 << 30)
}

/// The oldest version Airlink supports (Docker 25). Newer engines understand it, older ones refuse anything newer.
const API: &bollard::ClientVersion = &bollard::ClientVersion { major_version: 1, minor_version: 44 };

impl Runtime {
    pub fn connect(cfg: &Config) -> anyhow::Result<Self> {
        let net: ipnet::Ipv4Net = cfg.network.subnet.parse()?;
        let sock = cfg.docker.socket.trim_start_matches("unix://");
        Ok(Self {
            docker: Docker::connect_with_unix(sock, 120, API)?,
            node: cfg.panel.node_id.clone(),
            base: net.network().into(),
            slots: 1 << (29 - net.prefix_len() as u32),
            ipv6: cfg.network.ipv6,
            dns: cfg.docker.dns.clone(),
            tunneled: AtomicBool::new(false),
        })
    }
    /// Docker asks the name servers of the node itself, over the line of the node. It asks named ones from inside
    /// the network of the container, so those questions take the tunnel as well.
    fn dns(&self) -> Option<Vec<String>> {
        if !self.dns.is_empty() {
            return Some(self.dns.clone());
        }
        self.tunneled.load(Ordering::Relaxed).then(|| vec!["1.1.1.1".into(), "9.9.9.9".into()])
    }
    pub fn slots(&self) -> u32 {
        self.slots
    }
    pub async fn info(&self) -> anyhow::Result<SystemInfo> {
        Ok(self.docker.info().await?)
    }
    pub fn net(&self, server: &str, slot: u32) -> Net {
        let sub = self.base + slot * 8;
        let short: String = server
            .chars()
            .filter(|c| *c != '-')
            .rev()
            .take(12)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        Net {
            name: format!("airlink-{server}"),
            bridge: format!("al{short}"),
            gateway: (sub + 1).into(),
            ip: (sub + 2).into(),
            // Follows the IPv4 range, so two nodes on one machine with different ranges never overlap.
            ip6: self.ipv6.then(|| format!("fd61:6972:{:x}:{slot:x}::", self.base >> 16)),
        }
    }
    pub async fn ensure_network(&self, n: &Net, server: &str) -> anyhow::Result<()> {
        match self.docker.inspect_network(&n.name, None::<InspectNetworkOptions>).await {
            Ok(_) => return Ok(()),
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }) => {}
            Err(e) => return Err(e.into()),
        }
        let sub = Ipv4Addr::from(u32::from(n.gateway) - 1);
        let mut ipam = vec![IpamConfig {
            subnet: Some(format!("{sub}/29")),
            gateway: Some(n.gateway.to_string()),
            ..Default::default()
        }];
        if let Some(p) = &n.ip6 {
            ipam.push(IpamConfig {
                subnet: Some(format!("{p}/64")),
                gateway: Some(format!("{p}1")),
                ..Default::default()
            });
        }
        self.docker
            .create_network(NetworkCreateRequest {
                name: n.name.clone(),
                driver: Some("bridge".into()),
                enable_ipv6: Some(n.ip6.is_some()),
                ipam: Some(Ipam { config: Some(ipam), ..Default::default() }),
                options: Some(HashMap::from([("com.docker.network.bridge.name".into(), n.bridge.clone())])),
                labels: Some(self.labels(server)),
                ..Default::default()
            })
            .await?;
        Ok(())
    }
    pub async fn remove_network(&self, n: &Net) {
        if let Err(e) = self.docker.remove_network(&n.name).await
            && !not_found(&e)
        {
            tracing::warn!(network = n.name, "could not remove network: {e}");
        }
    }
    fn labels(&self, server: &str) -> HashMap<String, String> {
        HashMap::from([("airlink.node".into(), self.node.clone()), ("airlink.server".into(), server.into())])
    }

    pub async fn has_entrypoint(&self, image: &str) -> bool {
        self.docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .ok()
            .and_then(|i| i.config)
            .and_then(|c| c.entrypoint)
            .is_some_and(|e| !e.is_empty())
    }
    pub async fn has_image(&self, image: &str) -> bool {
        self.docker.inspect_image(image, None::<InspectImageOptions>).await.is_ok()
    }
    /// Pulls an image and reports downloaded and total bytes.
    pub async fn pull(&self, image: &str, mut on: impl FnMut(u64, u64)) -> anyhow::Result<()> {
        let tagged = if image.rsplit('/').next().is_some_and(|n| n.contains([':', '@'])) {
            image.to_owned()
        } else {
            format!("{image}:latest")
        };
        let mut s = self.docker.create_image(
            Some(CreateImageOptionsBuilder::default().from_image(&tagged).build()),
            None,
            None,
        );
        let mut layers: HashMap<String, (i64, i64)> = HashMap::new();
        while let Some(m) = s.next().await {
            let m = m?;
            if let Some(e) = m.error_detail.and_then(|e| e.message) {
                anyhow::bail!(e);
            }
            if let (Some(id), Some(p)) = (m.id, m.progress_detail)
                && m.status.as_deref() == Some("Downloading")
            {
                let l = layers.entry(id).or_default();
                *l = (p.current.unwrap_or(0), p.total.unwrap_or(l.1));
                on(layers.values().map(|l| l.0 as u64).sum(), layers.values().map(|l| l.1 as u64).sum());
            }
        }
        Ok(())
    }
    pub async fn create(&self, c: Create<'_>) -> anyhow::Result<()> {
        let l = &c.limits;
        let mem = if l.memory_bytes == 0 { None } else { Some(memory_with_overhead(l.memory_bytes) as i64) };
        let tunneled = self.tunneled.load(Ordering::Relaxed);
        let mut ports: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
        for (ip, port, proto) in &c.ports {
            ports.entry(format!("{port}/{proto}")).or_default().get_or_insert_default().push(PortBinding {
                host_ip: Some(bind_ip(ip, tunneled)),
                host_port: Some(port.to_string()),
            });
        }
        let caps = if c.install {
            ["AUDIT_WRITE", "MKNOD", "NET_RAW", "NET_BIND_SERVICE", "SETFCAP", "SYS_CHROOT"]
                .map(String::from)
                .to_vec()
        } else {
            vec!["ALL".into()]
        };
        let body = ContainerCreateBody {
            hostname: Some(c.server.chars().take(8).collect()),
            user: c.user,
            env: Some(c.env),
            image: Some(c.image.into()),
            entrypoint: c.entrypoint,
            cmd: c.cmd,
            working_dir: Some(c.working_dir.into()),
            labels: Some(self.labels(c.server)),
            tty: Some(true),
            open_stdin: Some(true),
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            exposed_ports: Some(ports.keys().cloned().collect()),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    c.net.name.clone(),
                    EndpointSettings {
                        ipam_config: Some(EndpointIpamConfig {
                            ipv4_address: Some(c.ip.to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                )])),
            }),
            host_config: Some(HostConfig {
                binds: Some(c.binds),
                network_mode: Some(c.net.name.clone()),
                port_bindings: Some(ports),
                cap_drop: Some(caps),
                security_opt: Some(vec!["no-new-privileges".into()]),
                readonly_rootfs: Some(!c.install),
                tmpfs: Some(HashMap::from([("/tmp".into(), format!("rw,exec,nosuid,size={}m", c.tmpfs_mb))])),
                privileged: Some(false),
                ipc_mode: Some("private".into()),
                memory: mem,
                memory_swap: mem.map(|m| if l.swap_bytes < 0 { -1 } else { m + l.swap_bytes }),
                memory_reservation: (l.memory_bytes > 0).then_some(l.memory_bytes as i64),
                nano_cpus: (l.cpu_percent > 0).then_some(l.cpu_percent as i64 * 10_000_000),
                cpuset_cpus: (!l.cpuset.is_empty()).then(|| l.cpuset.clone()),
                pids_limit: Some(if l.pids == 0 { 512 } else { l.pids as i64 }),
                blkio_weight: (l.io_weight >= 10).then_some(l.io_weight as u16),
                oom_kill_disable: l.oom_kill_disabled.then_some(true),
                oom_score_adj: Some(300),
                log_config: Some(HostConfigLogConfig {
                    typ: Some("json-file".into()),
                    config: Some(HashMap::from([
                        ("max-size".into(), "5m".into()),
                        ("max-file".into(), "1".into()),
                    ])),
                }),
                dns: self.dns(),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::NO),
                    maximum_retry_count: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let opts = || Some(CreateContainerOptionsBuilder::default().name(&c.name).build());
        match self.docker.create_container(opts(), body.clone()).await {
            // Some kernels lack the weight controller; the limit is then skipped instead of blocking the server.
            Err(e) if e.to_string().to_lowercase().contains("weight") => {
                let mut b = body;
                if let Some(h) = &mut b.host_config {
                    h.blkio_weight = None;
                }
                self.docker.create_container(opts(), b).await?;
            }
            r => {
                r?;
            }
        }
        Ok(())
    }
    pub async fn start(&self, name: &str) -> anyhow::Result<()> {
        self.docker.start_container(name, None::<StartContainerOptions>).await?;
        Ok(())
    }
    pub async fn status(&self, name: &str) -> anyhow::Result<Option<Status>> {
        let i = match self.docker.inspect_container(name, None::<InspectContainerOptions>).await {
            Ok(i) => i,
            Err(e) if not_found(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let s = i.state.unwrap_or_default();
        let running = s.running.unwrap_or(false);
        // The engine reports times as text; the process start in /proc gives the same without parsing dates.
        let started = running
            .then(|| {
                std::fs::metadata(format!("/proc/{}", s.pid.unwrap_or(0)))
                    .ok()?
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs() as i64)
            })
            .flatten();
        Ok(Some(Status {
            running,
            exit_code: s.exit_code.unwrap_or(0),
            oom: s.oom_killed.unwrap_or(false),
            pid: s.pid.unwrap_or(0),
            started_at: started,
        }))
    }
    pub async fn attach(&self, name: &str) -> anyhow::Result<(Output, Input)> {
        let a = self
            .docker
            .attach_container(
                name,
                Some(
                    AttachContainerOptionsBuilder::default()
                        .stdin(true)
                        .stdout(true)
                        .stderr(true)
                        .stream(true)
                        .build(),
                ),
            )
            .await?;
        Ok((
            Box::pin(
                a.output
                    .take_while(|r| std::future::ready(r.is_ok()))
                    .filter_map(async |r| r.ok().map(|o| o.into_bytes().to_vec())),
            ),
            a.input,
        ))
    }
    pub async fn logs(&self, name: &str, tail: usize) -> Vec<u8> {
        let mut s = self.docker.logs(
            name,
            Some(LogsOptionsBuilder::default().stdout(true).stderr(true).tail(&tail.to_string()).build()),
        );
        let mut out = Vec::new();
        while let Some(Ok(l)) = s.next().await {
            out.extend_from_slice(&l.into_bytes());
        }
        out
    }
    pub async fn wait(&self, name: &str) {
        let mut s = self.docker.wait_container(name, None::<WaitContainerOptions>);
        while s.next().await.is_some() {}
    }
    pub async fn signal(&self, name: &str, sig: &str) -> anyhow::Result<()> {
        match self
            .docker
            .kill_container(name, Some(KillContainerOptionsBuilder::default().signal(sig).build()))
            .await
        {
            Err(bollard::errors::Error::DockerResponseServerError { status_code: 404 | 409, .. }) => Ok(()),
            r => Ok(r?),
        }
    }
    pub async fn remove(&self, name: &str) -> anyhow::Result<()> {
        match self
            .docker
            .remove_container(
                name,
                Some(RemoveContainerOptionsBuilder::default().force(true).v(true).build()),
            )
            .await
        {
            Err(e) if !not_found(&e) => Err(e.into()),
            _ => Ok(()),
        }
    }
}
fn not_found(e: &bollard::errors::Error) -> bool {
    matches!(e, bollard::errors::Error::DockerResponseServerError { status_code: 404, .. })
}

#[cfg(test)]
mod tests {
    use super::bind_ip;

    #[test]
    fn only_a_tunneled_node_listens_everywhere_for_an_address_it_lacks() {
        // Reserved for documentation, so no machine has it.
        assert_eq!(bind_ip("203.0.113.9", true), "0.0.0.0");
        assert_eq!(bind_ip("203.0.113.9", false), "203.0.113.9");
        for own in ["127.0.0.1", "0.0.0.0"] {
            assert_eq!(bind_ip(own, true), own);
        }
    }
}
