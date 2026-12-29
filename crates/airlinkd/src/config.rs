use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `/etc/airlink/daemon.toml`. Everything except the panel section has a working default.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub panel: Panel,
    #[serde(default = "data_dir")]
    pub data_dir: PathBuf,
    /// Local backups. Point it to another disk to survive the loss of the first one.
    #[serde(default)]
    pub backup_dir: Option<PathBuf>,
    #[serde(default)]
    pub direct: Direct,
    #[serde(default)]
    pub sftp: Sftp,
    #[serde(default)]
    pub docker: DockerCfg,
    #[serde(default)]
    pub network: Network,
    #[serde(default)]
    pub limits: Limits,
    /// Host folders that the panel may mount into servers.
    #[serde(default)]
    pub allowed_mounts: Vec<PathBuf>,
    /// Folder that the updater service watches. Without it the panel cannot update this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_dir: Option<PathBuf>,
    /// Folders of another panel that migrations may copy from. They are only read.
    #[serde(default)]
    pub allowed_imports: Vec<PathBuf>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    pub url: String,
    pub node_id: String,
    pub panel_id: String,
    /// Extra certificate authority, for panels without a public certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<PathBuf>,
}
/// Address where browsers reach this node directly. Without it all traffic is relayed by the panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Direct {
    pub listen: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cert_file: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_file: Option<PathBuf>,
}
impl Default for Direct {
    fn default() -> Self {
        Self { listen: "127.0.0.1:8443".into(), cert_file: None, key_file: None }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sftp {
    pub enabled: bool,
    pub listen: String,
}
impl Default for Sftp {
    fn default() -> Self {
        Self { enabled: true, listen: "0.0.0.0:2022".into() }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DockerCfg {
    pub socket: String,
    /// First user id for servers. Each server gets its own.
    pub uid_base: u32,
    pub tmpfs_mb: u32,
    /// Added to every container, for example a proxy that installs need.
    pub env: BTreeMap<String, String>,
    /// Read-only host files for every container, host path to container path.
    pub files: BTreeMap<String, String>,
    pub dns: Vec<String>,
}
impl Default for DockerCfg {
    fn default() -> Self {
        Self {
            socket: "/var/run/docker.sock".into(),
            uid_base: 700_000,
            tmpfs_mb: 256,
            env: BTreeMap::new(),
            files: BTreeMap::new(),
            dns: vec![],
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Network {
    /// Each server gets a /29 from this range.
    pub subnet: String,
    pub ipv6: bool,
    /// Private networks that servers may reach. Everything private is blocked otherwise.
    pub allow_networks: Vec<String>,
    /// Ports on this host that servers may reach, for example a database.
    pub allow_host_ports: Vec<u16>,
    pub firewall: bool,
}
impl Default for Network {
    fn default() -> Self {
        Self {
            subnet: "10.213.0.0/16".into(),
            ipv6: Path::new("/proc/net/if_inet6").exists(),
            allow_networks: vec![],
            allow_host_ports: vec![],
            firewall: true,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// `auto` uses project quotas where the filesystem has them, `scan` always measures.
    pub quota: String,
    pub stop_timeout_secs: u64,
    pub parallel_starts: usize,
    /// Proxy for downloads by URL, for networks without direct access.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetch_proxy: Option<String>,
    pub metrics_secs: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            quota: "auto".into(),
            stop_timeout_secs: 600,
            parallel_starts: 4,
            fetch_proxy: None,
            metrics_secs: 10,
        }
    }
}
fn data_dir() -> PathBuf {
    "/var/lib/airlink".into()
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            anyhow::anyhow!(
                "Cannot read {}: {e}. Connect this node first: airlinkd enroll --panel <url> --token <token>",
                path.display()
            )
        })?;
        let c: Self = toml::from_str(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let net: ipnet::Ipv4Net = c
            .network
            .subnet
            .parse()
            .map_err(|_| anyhow::anyhow!("network.subnet must look like 10.213.0.0/16"))?;
        anyhow::ensure!(net.prefix_len() <= 28, "network.subnet is too small");
        for n in &c.network.allow_networks {
            n.parse::<ipnet::IpNet>()
                .map_err(|_| anyhow::anyhow!("network.allow_networks: {n} is not a network"))?;
        }
        Ok(c)
    }
    pub fn backup_dir(&self) -> PathBuf {
        self.backup_dir.clone().unwrap_or_else(|| self.data_dir.join("backups"))
    }
    pub fn origin(&self) -> String {
        let u = self.panel.url.trim_end_matches('/');
        let after = u.find("://").map_or(0, |i| i + 3);
        u[after..].find('/').map_or(u, |i| &u[..after + i]).to_owned()
    }
}
