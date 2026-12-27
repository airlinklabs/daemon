//! Docker Engine control.
//!
//! Ported from `src/handlers/instances/*`. Every call goes through one pooled
//! bollard client (hyper connection pool), so the fast paths avoid process
//! spawning, temp files and extra syscalls compared to the Node version.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bollard::container::{
    AttachContainerOptions, Config as ContainerConfig, CreateContainerOptions, LogsOptions,
    RemoveContainerOptions, StartContainerOptions, StatsOptions, StopContainerOptions,
    WaitContainerOptions,
};
use bollard::image::CreateImageOptions;
use bollard::models::{
    ContainerStateStatusEnum, HostConfig, PortBinding, RestartPolicy, RestartPolicyNameEnum,
};
use bollard::Docker;
use futures_util::{Stream, StreamExt};
use serde::Serialize;

use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::events::EventBus;
use crate::fsops;
use crate::log_warn;

pub const SFTP_IMAGE: &str = "atmoz/sftp";

pub fn connect(cfg: &Config) -> Result<Docker, String> {
    let client = match cfg.docker_host.as_deref() {
        Some(host)
            if host.starts_with("tcp://")
                || host.starts_with("http://")
                || host.starts_with("https://") =>
        {
            Docker::connect_with_http(host, 120, bollard::API_DEFAULT_VERSION)
        }
        // Auto-detects /var/run/docker.sock (unix) or //./pipe/docker_engine
        // (windows), which is what makes Windows nodes work out of the box.
        _ => Docker::connect_with_local_defaults(),
    };
    client.map_err(|err| format!("failed to create docker client: {err}"))
}

#[derive(Clone, Debug, Default)]
pub struct ContainerStateInfo {
    pub running: bool,
    pub paused: bool,
    pub created: bool,
    pub removed: bool,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MemoryView {
    pub usage: u64,
    pub limit: u64,
    pub percentage: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CpuView {
    pub percentage: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct StorageView {
    pub usage: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ContainerStatsView {
    pub running: bool,
    pub starting: bool,
    pub stopping: bool,
    pub memory: MemoryView,
    pub cpu: CpuView,
    pub storage: StorageView,
}

#[derive(Clone)]
pub struct DockerApi {
    pub client: Docker,
    pub cfg: Arc<Config>,
}

/// Parameters for creating and starting a game server container.
pub struct StartRequest<'a> {
    pub id: &'a str,
    pub image: &'a str,
    pub env: HashMap<String, String>,
    pub ports: &'a str,
    pub memory_mb: i64,
    pub cpu_percent: i64,
}

impl DockerApi {
    pub fn new(client: Docker, cfg: Arc<Config>) -> Self {
        DockerApi { client, cfg }
    }

    pub async fn ping(&self) -> Result<String, String> {
        self.client.ping().await.map_err(|e| e.to_string())
    }

    pub fn volume_path(&self, id: &str) -> PathBuf {
        self.cfg.volume_path(id)
    }

    pub fn ensure_volume(&self, id: &str) -> ApiResult<PathBuf> {
        fsops::require_container_id(id)?;
        let path = self.volume_path(id);
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    pub async fn inspect_state(&self, id: &str) -> Option<ContainerStateInfo> {
        let info = self.client.inspect_container(id, None).await.ok()?;
        let state = info.state?;
        let status = state.status;
        Some(ContainerStateInfo {
            running: state.running.unwrap_or(false),
            paused: state.paused.unwrap_or(false),
            created: matches!(status, Some(ContainerStateStatusEnum::CREATED)),
            removed: matches!(status, Some(ContainerStateStatusEnum::REMOVING)),
            started_at: state.started_at,
            finished_at: state.finished_at,
        })
    }

    pub async fn is_running(&self, id: &str) -> bool {
        self.inspect_state(id)
            .await
            .map(|s| s.running)
            .unwrap_or(false)
    }

    async fn image_present(&self, image: &str) -> bool {
        self.client.inspect_image(image).await.is_ok()
    }

    pub async fn ensure_image(
        &self,
        image: &str,
        container_id: &str,
        bus: &EventBus,
    ) -> ApiResult<()> {
        if self.image_present(image).await {
            return Ok(());
        }
        bus.emit(container_id, "pulling", format!("Pulling {image}"));
        let (repository, tag) = split_image_reference(image);
        let mut stream = self.client.create_image(
            Some(CreateImageOptions {
                from_image: repository,
                tag,
                ..Default::default()
            }),
            None,
            None,
        );
        while let Some(item) = stream.next().await {
            match item {
                Ok(info) => {
                    if let Some(status) = info.status {
                        if status.starts_with("Digest") || status.starts_with("Status") {
                            bus.emit(container_id, "pulling", status);
                        }
                    }
                }
                Err(err) => {
                    return Err(ApiError::internal(format!("Failed to pull image: {err}")));
                }
            }
        }
        bus.emit(
            container_id,
            "pulling",
            format!("Image {image} pulled successfully"),
        );
        Ok(())
    }

    fn volume_bind(&self, host: &Path, container_path: &str) -> String {
        // Normalise away Windows' `\\?\` verbatim prefix: Docker Desktop
        // rejects verbatim host paths in bind specifications.
        let host =
            fsops::normalize_path(&host.canonicalize().unwrap_or_else(|_| host.to_path_buf()));
        format!("{}:{container_path}", host.display())
    }

    /// Create and start a game server container (port of `startContainer`).
    pub async fn start_server(&self, request: StartRequest<'_>, bus: &EventBus) -> ApiResult<()> {
        let StartRequest {
            id,
            image,
            env,
            ports,
            memory_mb,
            cpu_percent,
        } = request;
        bus.emit(id, "pulling", "Preparing environment");

        // Force-remove any stale container with this name.
        let _ = self
            .client
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let volume = self.ensure_volume(id)?;
        let port_bindings = parse_port_bindings(ports);
        let mut env = env;

        let summary = port_bindings
            .iter()
            .filter_map(|(container, bindings)| {
                let host = bindings
                    .as_ref()
                    .and_then(|b| b.first())
                    .and_then(|b| b.host_port.clone());
                host.map(|h| format!("{h} -> {container}"))
            })
            .collect::<Vec<_>>()
            .join(", ");
        if !summary.is_empty() {
            bus.emit(id, "pulling", format!("Port bindings: {summary}"));
        }

        self.ensure_image(image, id, bus).await?;

        bus.emit(id, "creating", "Creating container");

        // Pre-write eula=true so Minecraft servers don't exit on first boot.
        let eula = volume.join("eula.txt");
        let needs_eula = match std::fs::read_to_string(&eula) {
            Ok(contents) => !contents.contains("eula=true"),
            Err(_) => true,
        };
        if needs_eula {
            let _ = std::fs::write(
                &eula,
                "#By installing Minecraft you agree to the EULA\neula=true\n",
            );
        }

        let entrypoint = self.wrapper_script(image, &volume).await;

        env.insert("PS1".into(), "airlinkd~ ".into());
        env.insert("PROMPT".into(), "airlinkd~ ".into());
        env.insert("prompt".into(), "airlinkd~ ".into());

        let exposed_ports = port_bindings
            .keys()
            .map(|key| (key.clone(), HashMap::<(), ()>::new()))
            .collect::<HashMap<String, HashMap<(), ()>>>();

        let memory_bytes = memory_mb.saturating_mul(1024 * 1024);
        let nano_cpus = (((cpu_percent as f64) / 100.0).max(0.5) * 1_000_000_000f64) as i64;

        let config = ContainerConfig {
            image: Some(image.to_string()),
            hostname: Some("airlinkd".to_string()),
            env: Some(
                env.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>(),
            ),
            entrypoint: Some(entrypoint),
            working_dir: Some("/home/container".to_string()),
            tty: Some(true),
            open_stdin: Some(true),
            attach_stdin: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            exposed_ports: Some(exposed_ports),
            host_config: Some(HostConfig {
                binds: Some(vec![self.volume_bind(&volume, "/home/container")]),
                port_bindings: Some(port_bindings),
                memory: Some(memory_bytes),
                nano_cpus: Some(nano_cpus),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::NO),
                    maximum_retry_count: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let created = self
            .client
            .create_container(
                Some(CreateContainerOptions {
                    name: id,
                    platform: None,
                }),
                config,
            )
            .await;
        if let Err(err) = created {
            return Err(ApiError::internal(format!("create_container: {err}")));
        }

        bus.emit(id, "starting", "Starting container");
        self.client
            .start_container(id, None::<StartContainerOptions<String>>)
            .await
            .map_err(|err| ApiError::internal(format!("start_container: {err}")))?;
        bus.emit(id, "started", "Server started");
        Ok(())
    }

    /// Generate the `/home/container/.airlinkd/init.sh` wrapper that normalises
    /// the in-container hostname/username before the image entrypoint runs.
    async fn wrapper_script(&self, image: &str, volume: &Path) -> Vec<String> {
        let inspect = self.client.inspect_image(image).await.ok();
        let mut original_entrypoint: Vec<String> = Vec::new();
        let mut original_cmd: Vec<String> = Vec::new();
        if let Some(info) = inspect {
            if let Some(config) = info.config {
                if let Some(ep) = config.entrypoint {
                    original_entrypoint = ep;
                }
                if let Some(cmd) = config.cmd {
                    original_cmd = cmd;
                }
            }
        }

        let quote = |args: &[String]| -> String {
            args.iter()
                .map(|a| format!("'{}'", a.replace('\'', "'\\''")))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let fallback = if !original_entrypoint.is_empty() {
            let mut line = format!("exec {}", quote(&original_entrypoint));
            if !original_cmd.is_empty() {
                line.push(' ');
                line.push_str(&quote(&original_cmd));
            }
            line
        } else if !original_cmd.is_empty() {
            format!("exec {}", quote(&original_cmd))
        } else {
            "exec /bin/sh".to_string()
        };
        let exec_line = format!("if [ -n \"$START\" ]; then exec sh -c \"$START\"; else {fallback}; fi");

        let airlinkd_dir = volume.join(".airlinkd");
        let _ = std::fs::create_dir_all(&airlinkd_dir);
        let script = [
            "#!/bin/sh",
            "",
            "echo 'airlinkd' > /etc/hostname 2>/dev/null || true",
            "hostname airlinkd 2>/dev/null || true",
            "",
            "if [ -f /etc/passwd ]; then",
            "  sed -i 's|^container:|airlinkd:|' /etc/passwd 2>/dev/null || true",
            "  sed -i 's|^user:|airlinkd:|'      /etc/passwd 2>/dev/null || true",
            "  sed -i 's|^app:|airlinkd:|'       /etc/passwd 2>/dev/null || true",
            "fi",
            "",
            &exec_line,
        ]
        .join("\n")
            + "\n";

        let wrapper = airlinkd_dir.join("init.sh");
        let _ = std::fs::write(&wrapper, script);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755));
        }

        vec![
            "/bin/sh".to_string(),
            "/home/container/.airlinkd/init.sh".to_string(),
        ]
    }

    /// Run an install script container to completion, streaming output as events.
    pub async fn run_installer(
        &self,
        id: &str,
        image: &str,
        script: &str,
        env: HashMap<String, String>,
        entrypoint: &str,
        bus: &EventBus,
    ) -> ApiResult<()> {
        let name = format!("installer_{id}");
        let _ = self
            .client
            .remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let volume = self.ensure_volume(id)?;
        bus.emit(id, "installing", "Preparing installer");
        self.ensure_image(image, id, bus).await?;
        bus.emit(id, "installing", "Running install script");

        let normalised = script.replace("\r\n", "\n").replace('\r', "\n");
        let config = ContainerConfig {
            image: Some(image.to_string()),
            entrypoint: Some(vec![entrypoint.to_string(), "-c".to_string(), normalised]),
            env: Some(
                env.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>(),
            ),
            tty: Some(true),
            attach_stdout: Some(true),
            attach_stderr: Some(true),
            host_config: Some(HostConfig {
                binds: Some(vec![self.volume_bind(&volume, "/mnt/server")]),
                auto_remove: Some(false),
                network_mode: Some("host".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        self.client
            .create_container(
                Some(CreateContainerOptions {
                    name: name.as_str(),
                    platform: None,
                }),
                config,
            )
            .await?;

        // Attach before start so nothing from a fast-exiting container is lost.
        let attach = self
            .client
            .attach_container(
                &name,
                Some(AttachContainerOptions::<String> {
                    stream: Some(true),
                    stdin: Some(false),
                    stdout: Some(true),
                    stderr: Some(true),
                    logs: Some(false),
                    detach_keys: None,
                }),
            )
            .await?;

        let mut output = attach.output;
        let bus_clone = bus.clone();
        let id_owned = id.to_string();
        let reader = tokio::spawn(async move {
            let mut buffer = Vec::<u8>::new();
            let mut tail: Vec<String> = Vec::new();
            while let Some(chunk) = output.next().await {
                let Ok(log) = chunk else { break };
                buffer.extend_from_slice(log.as_ref());
                while let Some(pos) = buffer.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buffer.drain(..=pos).collect();
                    let text = String::from_utf8_lossy(&line);
                    let clean: String = text
                        .chars()
                        .filter(|c| !c.is_control() || *c == '\t')
                        .collect();
                    let clean = clean.trim().to_string();
                    if !clean.is_empty() {
                        tail.push(clean.clone());
                        if tail.len() > 40 {
                            tail.remove(0);
                        }
                        bus_clone.emit(&id_owned, "installing", clean);
                    }
                }
            }
            tail
        });

        self.client
            .start_container(&name, None::<StartContainerOptions<String>>)
            .await?;

        let mut wait = self.client.wait_container(
            &name,
            Some(WaitContainerOptions {
                condition: "not-running",
            }),
        );
        let status_code = match wait.next().await {
            Some(Ok(response)) => response.status_code,
            Some(Err(err)) => {
                reader.abort();
                let _ = self
                    .client
                    .remove_container(
                        &name,
                        Some(RemoveContainerOptions {
                            force: true,
                            ..Default::default()
                        }),
                    )
                    .await;
                return Err(ApiError::internal(format!("Installer failed: {err}")));
            }
            None => 1,
        };

        // Give the reader a moment to drain the last output.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let tail = reader.await.unwrap_or_default();

        let _ = self
            .client
            .remove_container(
                &name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        if status_code != 0 {
            for line in tail.iter().rev().take(20).rev() {
                log_warn!("  {line}");
            }
            return Err(ApiError::internal(format!(
                "Install script failed with exit code {status_code}"
            )));
        }

        bus.emit(id, "installed", "Installation complete");
        Ok(())
    }

    pub async fn send_command(&self, id: &str, command: &str) {
        let Some(state) = self.inspect_state(id).await else {
            log_warn!("Container {id} is not running - cannot send command.");
            return;
        };
        if !state.running {
            log_warn!("Container {id} is not running - cannot send command.");
            return;
        }

        let attach = match self
            .client
            .attach_container(
                id,
                Some(AttachContainerOptions::<String> {
                    stream: Some(true),
                    stdin: Some(true),
                    stdout: Some(false),
                    stderr: Some(false),
                    logs: Some(false),
                    detach_keys: None,
                }),
            )
            .await
        {
            Ok(attach) => attach,
            Err(err) => {
                log_warn!("Failed to attach stdin to {id}: {err}");
                return;
            }
        };

        let mut input = attach.input;
        use tokio::io::AsyncWriteExt;
        let payload = format!("{command}\n");
        if let Err(err) = input.write_all(payload.as_bytes()).await {
            log_warn!("Failed to write command to {id}: {err}");
            return;
        }
        let _ = input.flush().await;
        let _ = input.shutdown().await;
    }

    /// Stream live console output (raw bytes, container runs with a TTY).
    pub async fn open_console_stream(
        &self,
        id: &str,
    ) -> ApiResult<impl Stream<Item = bytes::Bytes> + Send + 'static> {
        let attach = self
            .client
            .attach_container(
                id,
                Some(AttachContainerOptions::<String> {
                    stream: Some(true),
                    stdin: Some(false),
                    stdout: Some(true),
                    stderr: Some(true),
                    logs: Some(false),
                    detach_keys: None,
                }),
            )
            .await
            .map_err(|e| ApiError::internal(format!("attach failed: {e}")))?;

        Ok(attach
            .output
            .filter_map(|chunk| async move { chunk.ok().map(|log| log.into_bytes()) }))
    }

    /// Last N log lines, used to seed a freshly attached console.
    pub async fn tail_logs(&self, id: &str, lines: usize) -> String {
        let mut stream = self.client.logs(
            id,
            Some(LogsOptions::<String> {
                follow: false,
                stdout: true,
                stderr: true,
                tail: lines.to_string(),
                ..Default::default()
            }),
        );

        let mut out = String::new();
        while let Some(item) = stream.next().await {
            match item {
                Ok(log) => match log {
                    bollard::container::LogOutput::StdIn { .. } => continue,
                    other => {
                        let bytes = other.into_bytes();
                        out.push_str(&String::from_utf8_lossy(&bytes));
                    }
                },
                Err(_) => break,
            }
        }
        out
    }

    /// Graceful stop: send the game stop command, wait, then SIGTERM + remove.
    pub async fn stop(&self, id: &str, stop_cmd: Option<&str>) -> ApiResult<()> {
        let Some(state) = self.inspect_state(id).await else {
            return Ok(());
        };
        if !state.running {
            return Ok(());
        }

        if let Some(cmd) = stop_cmd {
            if !cmd.is_empty() && cmd != "kill" {
                self.send_command(id, cmd).await;
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
                while std::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    if !self.is_running(id).await {
                        return Ok(());
                    }
                }
            }
        }

        let _ = self
            .client
            .stop_container(id, Some(StopContainerOptions { t: 5 }))
            .await;
        let _ = self
            .client
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        Ok(())
    }

    pub async fn kill(&self, id: &str) -> ApiResult<()> {
        let _ = self
            .client
            .remove_container(
                id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        Ok(())
    }

    pub async fn delete_with_volume(&self, id: &str) -> ApiResult<()> {
        self.kill(id).await?;
        let volume = self.volume_path(id);
        if volume.exists() {
            std::fs::remove_dir_all(&volume)?;
        }
        Ok(())
    }

    pub async fn stats(&self, id: &str) -> ApiResult<Option<ContainerStatsView>> {
        let Some(state) = self.inspect_state(id).await else {
            return Ok(None);
        };

        let starting = state.created;
        let stopping = state.removed || state.paused;

        if !state.running {
            return Ok(Some(ContainerStatsView {
                running: false,
                starting: false,
                stopping,
                memory: MemoryView {
                    usage: 0,
                    limit: 0,
                    percentage: "NaN".to_string(),
                },
                cpu: CpuView {
                    percentage: "NaN".to_string(),
                },
                storage: StorageView {
                    usage: "0".to_string(),
                },
            }));
        }

        let mut stream = self.client.stats(
            id,
            Some(StatsOptions {
                stream: false,
                one_shot: true,
            }),
        );

        let Some(Ok(stats)) = stream.next().await else {
            return Ok(None);
        };

        let usage = stats.memory_stats.usage.unwrap_or(0);
        let limit = stats.memory_stats.limit.unwrap_or(0);
        let percentage = if limit > 0 {
            format!("{:.2}", (usage as f64 / limit as f64) * 100.0)
        } else {
            "NaN".to_string()
        };

        let cpu_percentage = {
            let cpu_total = stats.cpu_stats.cpu_usage.total_usage;
            let pre_total = stats.precpu_stats.cpu_usage.total_usage;
            let system_total = stats.cpu_stats.system_cpu_usage.unwrap_or(0);
            let pre_system = stats.precpu_stats.system_cpu_usage.unwrap_or(0);
            let online_cpus = stats.cpu_stats.online_cpus.unwrap_or(1).max(1);
            let cpu_delta = cpu_total.saturating_sub(pre_total) as f64;
            let system_delta = system_total.saturating_sub(pre_system) as f64;
            if system_delta > 0.0 {
                format!(
                    "{:.2}",
                    (cpu_delta / system_delta) * online_cpus as f64 * 100.0
                )
            } else {
                "NaN".to_string()
            }
        };

        let storage = fsops::directory_size(&self.volume_path(id), 20) as f64 / (1024.0 * 1000.0);

        Ok(Some(ContainerStatsView {
            running: true,
            starting,
            stopping: false,
            memory: MemoryView {
                usage,
                limit,
                percentage,
            },
            cpu: CpuView {
                percentage: cpu_percentage,
            },
            storage: StorageView {
                usage: format!("{storage:.2}"),
            },
        }))
    }

    pub async fn list_container_states(&self) -> Vec<(String, bool)> {
        let options = bollard::container::ListContainersOptions::<String> {
            all: true,
            ..Default::default()
        };
        match self.client.list_containers(Some(options)).await {
            Ok(list) => {
                let mut out = Vec::new();
                for item in list {
                    let state = item.state.clone().unwrap_or_default();
                    let running = state == "running";
                    if let Some(id) = item.id {
                        out.push((id, running));
                    }
                    if let Some(names) = item.names {
                        for name in names {
                            let clean = name.trim_start_matches('/').to_string();
                            if !clean.is_empty() {
                                out.push((clean, running));
                            }
                        }
                    }
                }
                out
            }
            Err(err) => {
                log_warn!("Failed to list containers: {err}");
                Vec::new()
            }
        }
    }

    pub async fn create_sftp_container(
        &self,
        name: &str,
        username: &str,
        password: &str,
        volume: &Path,
        port: u16,
    ) -> ApiResult<()> {
        let _ = self
            .client
            .remove_container(
                name,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        self.ensure_image(SFTP_IMAGE, name, &EventBus::new())
            .await?;

        #[cfg(unix)]
        {
            use std::ffi::CString;
            if let Ok(cpath) = CString::new(volume.to_string_lossy().as_bytes()) {
                unsafe {
                    libc::chown(cpath.as_ptr(), 1000, 1000);
                }
            }
        }

        let mut bindings = HashMap::new();
        bindings.insert(
            "22/tcp".to_string(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some(port.to_string()),
            }]),
        );

        let config = ContainerConfig {
            image: Some(SFTP_IMAGE.to_string()),
            cmd: Some(vec![format!("{username}:{password}:::upload")]),
            host_config: Some(HostConfig {
                binds: Some(vec![format!(
                    "{}:/home/{username}/upload",
                    fsops::normalize_path(
                        &volume
                            .canonicalize()
                            .unwrap_or_else(|_| volume.to_path_buf())
                    )
                    .display()
                )]),
                port_bindings: Some(bindings),
                auto_remove: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };

        self.client
            .create_container(
                Some(CreateContainerOptions {
                    name,
                    platform: None,
                }),
                config,
            )
            .await?;
        self.client
            .start_container(name, None::<StartContainerOptions<String>>)
            .await?;
        Ok(())
    }

    // ── Website hosting ────────────────────────────────────────────────────

    /// Folder that holds the files of one website (created when missing).
    pub fn website_dir(&self, id: &str) -> PathBuf {
        let dir = self.cfg.storage_dir().join("websites").join(id);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    /// Create (or recreate) and start the container that serves one website.
    pub async fn deploy_website(&self, request: WebsiteDeploy<'_>) -> ApiResult<()> {
        let WebsiteDeploy {
            id,
            kind,
            image,
            container_port,
            host_port,
            mut env,
            command,
        } = request;
        let name = website_container_name(id);

        // Replace the previous container; the website folder stays.
        let _ = self
            .client
            .remove_container(
                name.as_str(),
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;

        let dir = self.website_dir(id);
        // Where the site files go inside the container, by website type.
        let mount = match kind {
            "static" => "/usr/share/nginx/html",
            "php" => "/var/www/html",
            _ => "/app",
        };

        self.ensure_image(image, &name, &EventBus::new()).await?;

        let port_key = format!("{container_port}/tcp");
        let mut bindings = HashMap::new();
        bindings.insert(
            port_key.clone(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some(host_port.to_string()),
            }]),
        );
        let mut exposed = HashMap::new();
        exposed.insert(port_key, HashMap::<(), ()>::new());

        let cmd = command
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| vec!["sh".to_string(), "-c".to_string(), line.to_string()]);

        let config = ContainerConfig {
            image: Some(image.to_string()),
            cmd,
            env: Some(env.drain().map(|(k, v)| format!("{k}={v}")).collect()),
            working_dir: match kind {
                "static" | "php" => None,
                _ => Some("/app".to_string()),
            },
            exposed_ports: Some(exposed),
            host_config: Some(HostConfig {
                binds: Some(vec![self.volume_bind(&dir, mount)]),
                port_bindings: Some(bindings),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        self.client
            .create_container(
                Some(CreateContainerOptions {
                    name: name.as_str(),
                    platform: None,
                }),
                config,
            )
            .await
            .map_err(|err| ApiError::internal(format!("create_container: {err}")))?;
        self.client
            .start_container(name.as_str(), None::<StartContainerOptions<String>>)
            .await
            .map_err(|err| ApiError::internal(format!("start_container: {err}")))?;
        Ok(())
    }

    /// Start, stop or restart a website container.
    pub async fn website_action(&self, name: &str, action: &str) -> ApiResult<()> {
        match action {
            "start" => self
                .client
                .start_container(name, None::<StartContainerOptions<String>>)
                .await
                .map_err(|err| ApiError::internal(format!("start_container: {err}")))?,
            "stop" => self
                .client
                .stop_container(name, Some(StopContainerOptions { t: 10 }))
                .await
                .map_err(|err| ApiError::internal(format!("stop_container: {err}")))?,
            "restart" => {
                let _ = self
                    .client
                    .stop_container(name, Some(StopContainerOptions { t: 10 }))
                    .await;
                self.client
                    .start_container(name, None::<StartContainerOptions<String>>)
                    .await
                    .map_err(|err| ApiError::internal(format!("start_container: {err}")))?;
            }
            _ => return Err(ApiError::bad("Unknown website action.")),
        }
        Ok(())
    }

    /// Remove the website container and, when asked, its files.
    pub async fn remove_website(&self, id: &str, delete_files: bool) -> ApiResult<()> {
        let name = website_container_name(id);
        let _ = self
            .client
            .remove_container(
                name.as_str(),
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        if delete_files {
            let dir = self.cfg.storage_dir().join("websites").join(id);
            let _ = std::fs::remove_dir_all(dir);
        }
        Ok(())
    }

    /// Rewrite the Caddyfile for all website domains and reload the proxy.
    ///
    /// The proxy is one small `caddy:2-alpine` container. Caddy gets and
    /// renews HTTPS certificates (Let's Encrypt, or its own CA for
    /// `internal`) and forwards each domain to its site container.
    pub async fn sync_proxy(&self, email: Option<&str>, sites: &[ProxySite]) -> ApiResult<()> {
        let proxy_dir = self.cfg.storage_dir().join("websites").join("proxy");
        let data_dir = proxy_dir.join("data");
        let config_dir = proxy_dir.join("config");
        std::fs::create_dir_all(&data_dir)
            .map_err(|err| ApiError::internal(format!("proxy data dir: {err}")))?;
        std::fs::create_dir_all(&config_dir)
            .map_err(|err| ApiError::internal(format!("proxy config dir: {err}")))?;

        let caddyfile = proxy_dir.join("Caddyfile");
        let mut content = String::new();
        if let Some(mail) = email.map(str::trim).filter(|value| !value.is_empty()) {
            content.push_str(&format!("{{\n\temail {mail}\n}}\n\n"));
        }
        for site in sites {
            let prefix = if site.ssl == "none" { "http://" } else { "" };
            content.push_str(&format!("{prefix}{} {{\n", site.domain));
            if site.ssl == "internal" {
                content.push_str("\ttls internal\n");
            }
            content.push_str(&format!("\treverse_proxy {}\n}}\n\n", site.upstream));
        }
        if sites.is_empty() {
            content.push_str("# No website domains yet.\n:8080 {\n\trespond \"Airlink proxy ready\"\n}\n");
        }
        fsops::write_file_atomic(&caddyfile, content.as_bytes())
            .map_err(|err| ApiError::internal(format!("Caddyfile write failed: {err}")))?;

        // Recreate the proxy so it always loads the fresh Caddyfile.
        let _ = self
            .client
            .remove_container(
                PROXY_CONTAINER,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await;
        if sites.is_empty() {
            return Ok(());
        }

        self.ensure_image(PROXY_IMAGE, PROXY_CONTAINER, &EventBus::new())
            .await?;

        let mut bindings = HashMap::new();
        bindings.insert(
            "80/tcp".to_string(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some("80".to_string()),
            }]),
        );
        bindings.insert(
            "443/tcp".to_string(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some("443".to_string()),
            }]),
        );
        bindings.insert(
            "443/udp".to_string(),
            Some(vec![PortBinding {
                host_ip: None,
                host_port: Some("443".to_string()),
            }]),
        );

        let config = ContainerConfig {
            image: Some(PROXY_IMAGE.to_string()),
            exposed_ports: Some(
                ["80/tcp", "443/tcp", "443/udp"]
                    .iter()
                    .map(|port| (port.to_string(), HashMap::<(), ()>::new()))
                    .collect(),
            ),
            host_config: Some(HostConfig {
                binds: Some(vec![
                    self.volume_bind(&caddyfile, "/etc/caddy/Caddyfile"),
                    self.volume_bind(&data_dir, "/data"),
                    self.volume_bind(&config_dir, "/config"),
                ]),
                port_bindings: Some(bindings),
                // Lets the proxy reach site containers through their host port.
                extra_hosts: Some(vec!["host.docker.internal:host-gateway".to_string()]),
                restart_policy: Some(RestartPolicy {
                    name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                    maximum_retry_count: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        self.client
            .create_container(
                Some(CreateContainerOptions {
                    name: PROXY_CONTAINER,
                    platform: None,
                }),
                config,
            )
            .await
            .map_err(|err| ApiError::internal(format!("proxy create_container: {err}")))?;
        self.client
            .start_container(PROXY_CONTAINER, None::<StartContainerOptions<String>>)
            .await
            .map_err(|err| ApiError::internal(format!("proxy start_container: {err}")))?;
        Ok(())
    }
}

/// Container name used for a website (also its folder name on the node).
pub fn website_container_name(id: &str) -> String {
    format!("airlink-web-{id}")
}

/// Name of the reverse proxy container that serves website domains.
pub const PROXY_CONTAINER: &str = "airlink-proxy";
const PROXY_IMAGE: &str = "caddy:2-alpine";

/// Parameters for creating or recreating a website container.
pub struct WebsiteDeploy<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub image: &'a str,
    pub container_port: u16,
    pub host_port: u16,
    pub env: HashMap<String, String>,
    pub command: Option<&'a str>,
}

/// One domain route for the Caddy proxy.
pub struct ProxySite {
    pub domain: String,
    pub upstream: String,
    pub ssl: String,
}

/// Split `registry:5000/name:tag` into (`registry:5000/name`, `tag`).
/// Docker's API wants the tag in its own query parameter; passing `alpine:3.19`
/// as `fromImage` with an empty `tag` makes the engine reject the pull.
pub fn split_image_reference(image: &str) -> (String, String) {
    let without_digest = image.split('@').next().unwrap_or(image);
    let last_segment = without_digest.rsplit('/').next().unwrap_or("");
    if let Some((name, tag)) = last_segment.rsplit_once(':') {
        if !name.is_empty() && !tag.is_empty() {
            let cut = without_digest.len() - tag.len() - 1;
            return (without_digest[..cut].to_string(), tag.to_string());
        }
    }
    (without_digest.to_string(), "latest".to_string())
}

pub fn parse_port_bindings(ports: &str) -> HashMap<String, Option<Vec<PortBinding>>> {
    let mut result: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    for mapping in ports.split(',') {
        let mapping = mapping.trim();
        if mapping.is_empty() {
            continue;
        }
        let mut parts = mapping.split(':');
        let host = parts.next().unwrap_or("").trim();
        let container_raw = parts.next().unwrap_or("").trim();
        // Ports may carry an explicit protocol (`25565:25565/udp`); the panel
        // normally sends plain TCP allocations.
        let (container, protocol) = match container_raw.rsplit_once('/') {
            Some((number, protocol)) => {
                let protocol = protocol.trim().to_ascii_lowercase();
                let protocol = match protocol.as_str() {
                    "udp" | "sctp" => protocol,
                    _ => "tcp".to_string(),
                };
                (number.trim(), protocol)
            }
            None => (container_raw, "tcp".to_string()),
        };
        match (host.parse::<u16>(), container.parse::<u16>()) {
            (Ok(host_port), Ok(container_port)) => {
                result.insert(
                    format!("{container_port}/{protocol}"),
                    Some(vec![PortBinding {
                        host_ip: None,
                        host_port: Some(host_port.to_string()),
                    }]),
                );
            }
            _ => log_warn!("Invalid port mapping: {mapping}"),
        }
    }
    result
}

/// Resolve `{{VAR}}` and `$ALVKT(VAR)` placeholders in a start command.
pub fn resolve_start_command(command: &str, env: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(command.len());
    let mut rest = command;

    while !rest.is_empty() {
        if let Some(idx) = rest.find("{{") {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + 2..];
            if let Some(end) = after.find("}}") {
                let name = &after[..end];
                if let Some(value) = env.get(name) {
                    out.push_str(value);
                } else {
                    log_warn!("Variable \"{name}\" not found in environment ({{{{}}}} style).");
                }
                rest = &after[end + 2..];
                continue;
            }
            out.push_str("{{");
            rest = after;
            continue;
        }

        // Bash-style ${VAR} replacement.
        if let Some(idx) = rest.find("${") {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + 2..];
            if let Some(end) = after.find('}') {
                let name = &after[..end];
                if let Some(value) = env.get(name) {
                    out.push_str(value);
                } else {
                    log_warn!("Variable \"{name}\" not found in environment (${{}} style).");
                }
                rest = &after[end + 1..];
                continue;
            }
            out.push_str("${");
            rest = after;
            continue;
        }

        if let Some(idx) = rest.find("$ALVKT(") {
            out.push_str(&rest[..idx]);
            let after = &rest[idx + 7..];
            if let Some(end) = after.find(')') {
                let name = &after[..end];
                if let Some(value) = env.get(name) {
                    out.push_str(value);
                } else {
                    log_warn!("Variable \"{name}\" not found in environment ($ALVKT style).");
                }
                rest = &after[end + 1..];
                continue;
            }
            out.push_str("$ALVKT(");
            rest = after;
            continue;
        }

        out.push_str(rest);
        break;
    }

    out
}
