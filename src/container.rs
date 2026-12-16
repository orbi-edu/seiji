//! The control node in a container: `seiji cluster run-control`, the command of the image in
//! `compose.yaml` and `deploy/k8s/`. The container is the service: this process starts `rqlited`
//! and `seiji serve` as its children, stops both on `SIGTERM` (the daemon first, so it still
//! reaches the store to release its leases), and exits when either one ends, for the runtime to
//! start the container again.
//!
//! The first start (a config without a `cluster` section) runs [`host::init`] with
//! [`ContainerOps`]: the cluster CA from secret files (no root CA key), the node id and the
//! addresses from flags or the environment, no services and no accounts, and the first admin's
//! token not shown, since container logs are kept: `seiji user rotate-token` in the container
//! gives one. A later start runs the node its config describes, with the state on the volume.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::process::{Child, Command};

use crate::ca;
use crate::config::{Config, Role, StoreKind, address_host};
use crate::host::{self, ClusterFiles, GivenCa, HostOps, InitArgs, Layout, Network, RqlitePlan, Service};

/// How long the daemon gets to release its leases when the container stops (`TimeoutStopSec` of
/// `deploy/seiji.service`); a stop grace period of the runtime must be longer.
const DAEMON_STOP: Duration = Duration::from_secs(120);
const RQLITED_STOP: Duration = Duration::from_secs(20);
/// How long the first start waits for the node's own name to resolve (a Kubernetes pod's DNS
/// record comes a moment after the pod).
const RESOLVE_WAIT: Duration = Duration::from_secs(60);

/// What `seiji cluster run-control` starts with.
#[derive(Debug, Clone)]
pub struct RunArgs {
    /// From the host name (a pod's name) when `None`.
    pub node_id: Option<String>,
    /// `host:port` of the node API; the first host is rqlite's too and must resolve in the
    /// container.
    pub advertise: Vec<String>,
    /// The cluster CA's files, by their names of `seiji cluster ca init`.
    pub ca_dir: PathBuf,
    /// The config to start from on the first start, instead of the built-in one.
    pub base_config: Option<PathBuf>,
    pub admin: String,
}

/// The layout of a control node whose config is `config_file` (`/data/etc/seiji.json` in the
/// image): its TLS files in `cluster/` beside it, its data in `state/` beside that directory.
pub fn layout(config_file: &Path) -> Layout {
    let mut layout = Layout::for_config(config_file);
    let etc = config_file.parent().unwrap_or(Path::new("/"));
    layout.data_dir = etc.parent().unwrap_or(Path::new("/")).join("state");
    layout
}

/// The container: `rqlited` and the daemon are this process's children, files belong to the
/// account it runs as, and there are no services or accounts to install.
pub struct ContainerOps {
    /// The `seiji` binary of the children.
    pub seiji: PathBuf,
    pub rqlited: PathBuf,
    children: Mutex<Vec<(Service, Child)>>,
}

impl ContainerOps {
    pub fn new(seiji: PathBuf, rqlited: PathBuf) -> Self {
        ContainerOps { seiji, rqlited, children: Mutex::default() }
    }

    fn take(&self, service: Service) -> Option<Child> {
        let mut children = self.children.lock().unwrap();
        let i = children.iter().position(|(s, _)| *s == service)?;
        Some(children.remove(i).1)
    }

    /// A child in a process group of its own, so a terminal's Ctrl-C reaches only this process,
    /// which stops the children in order; killed when dropped (a failed first start).
    fn spawn(&self, service: Service, program: &Path, args: &[String]) -> Result<()> {
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", program.display()))?;
        self.children.lock().unwrap().push((service, child));
        Ok(())
    }

    /// Runs until `shutdown` or until a child ends. On `shutdown` it stops the daemon, then
    /// `rqlited`; when a child ends, it stops the other and fails.
    async fn supervise(&self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let mut daemon = self.take(Service::Daemon).context("seiji serve is not running")?;
        let mut rqlited = self.take(Service::Rqlited).context("rqlited is not running")?;
        tokio::select! {
            _ = shutdown => {
                println!("stopping: seiji serve releases its leases, then rqlited stops");
                end(&mut daemon, DAEMON_STOP).await;
                end(&mut rqlited, RQLITED_STOP).await;
                Ok(())
            }
            status = daemon.wait() => {
                end(&mut rqlited, RQLITED_STOP).await;
                bail!("seiji serve ended ({})", exit(status))
            }
            status = rqlited.wait() => {
                end(&mut daemon, DAEMON_STOP).await;
                bail!("rqlited ended ({})", exit(status))
            }
        }
    }
}

fn exit(status: std::io::Result<ExitStatus>) -> String {
    status.map_or_else(|e| e.to_string(), |s| s.to_string())
}

/// Sends `SIGTERM` and waits up to `grace`, then kills.
async fn end(child: &mut Child, grace: Duration) {
    if let Some(pid) = child.id() {
        // SAFETY: kill only sends a signal to the child's pid, which `wait` has not reaped yet.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    if tokio::time::timeout(grace, child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
}

#[async_trait]
impl HostOps for ContainerOps {
    fn say(&self, line: &str) {
        println!("{line}");
    }

    async fn discover(&self, _network: Network) -> Result<Vec<String>> {
        bail!("a container finds no address of its own: give --advertise or SEIJI_ADVERTISE")
    }

    fn daemon_owner(&self) -> Result<Option<(u32, u32)>> {
        Ok(None)
    }

    async fn start_rqlited(&self, plan: &RqlitePlan) -> Result<bool> {
        self.spawn(Service::Rqlited, &self.rqlited, &plan.args())?;
        let addr = host::host_port(&plan.host, plan.http_port);
        let deadline = Instant::now() + Duration::from_secs(60);
        while tokio::net::TcpStream::connect(&addr).await.is_err() {
            let ended = {
                let mut children = self.children.lock().unwrap();
                let rqlited = children.iter_mut().find(|(s, _)| *s == Service::Rqlited);
                rqlited.and_then(|(_, c)| c.try_wait().ok().flatten())
            };
            if let Some(status) = ended {
                bail!("rqlited ended ({status}) before it listened on {addr}");
            }
            if Instant::now() > deadline {
                bail!("rqlited does not listen on {addr} after 60 s");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(true)
    }

    async fn start_daemon(&self, config: &Path, _writable: &[PathBuf]) -> Result<()> {
        let args = ["serve".into(), "--config".into(), config.to_string_lossy().into_owned()];
        self.spawn(Service::Daemon, &self.seiji, &args)
    }

    async fn stop(&self, service: Service) -> Result<()> {
        if let Some(mut child) = self.take(service) {
            end(&mut child, if service == Service::Daemon { DAEMON_STOP } else { RQLITED_STOP }).await;
        }
        Ok(())
    }

    fn provision(&self, _os_user: &str) -> Result<()> {
        bail!("a container makes no tenant accounts: a control node runs with isolation shared")
    }

    async fn as_daemon(&self, args: &[String]) -> Result<String> {
        let out = Command::new(&self.seiji)
            .args(args)
            .env("RUST_LOG", "seiji=warn")
            .stdin(Stdio::null())
            .output()
            .await
            .with_context(|| format!("running seiji {}", args.join(" ")))?;
        if !out.status.success() {
            bail!("seiji {}: {}", args.first().map_or("", String::as_str), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// Starts the control node, the first time through [`host::init`], and runs it until
/// `shutdown`.
pub async fn run(
    ops: &ContainerOps,
    layout: &Layout,
    args: &RunArgs,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let etc = layout.config_file.parent().context("the config path names no directory")?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(etc)
        .with_context(|| format!("creating {}", etc.display()))?;
    let existing = match std::fs::read_to_string(&layout.config_file) {
        Ok(text) => Some(serde_json::from_str::<serde_json::Value>(&text).context("parsing the config")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", layout.config_file.display())),
    };
    if existing.as_ref().is_some_and(|c| c.get("cluster").is_some_and(|v| !v.is_null())) {
        let config = Config::load(&layout.config_file)?;
        let plan = plan_of(&config, layout, args)?;
        ops.say(&format!("node {}: the state in {} is this node's; starting it", plan.node_id, etc.display()));
        ops.start_rqlited(&plan).await?;
        ops.start_daemon(&layout.config_file, &[]).await?;
    } else {
        if existing.is_none() {
            host::write_config(&layout.config_file, &base_config(layout, args.base_config.as_deref())?)?;
        }
        clear_unfinished(ops, layout, &Config::load(&layout.config_file)?.data_dir)?;
        let first = args.advertise.first().context("the first start needs --advertise or SEIJI_ADVERTISE")?;
        wait_resolves(first).await?;
        let given = GivenCa::in_dir(&args.ca_dir);
        if args.ca_dir.join(ca::ROOT_KEY).exists() {
            ops.say(&format!(
                "warning: {} holds the root CA's key, which the control node does not need: keep it offline",
                args.ca_dir.display()
            ));
        }
        ops.say(&format!("first start: a new cluster with node {}", args.node_id.as_deref().unwrap_or("<host name>")));
        let init = InitArgs {
            role: Role::Control,
            node_id: args.node_id.clone(),
            network: Network::Auto,
            advertise: args.advertise.clone(),
            labels: Default::default(),
            admin: args.admin.clone(),
            ca: Some(given),
            show_token: false,
        };
        host::init(ops, layout, &init).await?;
    }
    ops.supervise(shutdown).await
}

/// rqlite's Raft log in its data directory: there once `rqlited` ever started on it.
const RAFT_LOG: &str = "raft.db";

/// The volume: the directory of the config's directory (`/data` for `/data/etc/seiji.json`).
fn volume(layout: &Layout) -> &Path {
    let etc = layout.config_file.parent().unwrap_or(Path::new("/"));
    etc.parent().unwrap_or(Path::new("/"))
}

/// The config of the first start: `base`, or a control node's that listens on every interface
/// (the port is published or behind a Service). Without `cluster` and `store`, which init writes,
/// and with its `dataDir` on the volume: elsewhere, the store would not outlive the container.
fn base_config(layout: &Layout, base: Option<&Path>) -> Result<serde_json::Value> {
    let Some(path) = base else {
        let mut config = host::new_control_config(layout);
        config["listen"]["host"] = "0.0.0.0".into();
        return Ok(config);
    };
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let config: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if !config.is_object() {
        bail!("{} is not a JSON object", path.display());
    }
    if ["cluster", "store"].iter().any(|k| config.get(*k).is_some()) {
        bail!("{}: the first start writes cluster and store; leave them out", path.display());
    }
    let etc = layout.config_file.parent().unwrap_or(Path::new("/"));
    let parsed = Config::parse(&text, etc).with_context(|| format!("checking {}", path.display()))?;
    let volume = volume(layout);
    if !parsed.data_dir.starts_with(volume) || parsed.data_dir == volume || parsed.data_dir == etc {
        bail!(
            "{}: dataDir {} must be a directory under {}, the volume, or the store is lost with the container",
            path.display(),
            parsed.data_dir.display(),
            volume.display()
        );
    }
    Ok(config)
}

/// Clears what a first start that stopped before it wrote the config's `cluster` section left:
/// `cluster/` and `<dataDir>/rqlite`. They hold nothing yet (the store's first write comes
/// after the config), and `init` refuses to start over them. Only directories of this
/// container's account go; anything else stops the start.
fn clear_unfinished(ops: &ContainerOps, layout: &Layout, data_dir: &Path) -> Result<()> {
    let me = unsafe { libc::geteuid() };
    for dir in [layout.cluster_dir.clone(), data_dir.join("rqlite")] {
        let Ok(meta) = dir.symlink_metadata() else { continue };
        if !meta.is_dir() || meta.uid() != me {
            bail!(
                "{} is left from an earlier start and is not a directory of this container's user: give the container an empty volume",
                dir.display()
            );
        }
        ops.say(&format!(
            "an earlier first start stopped before it wrote the config: removing {}, which holds nothing yet",
            dir.display()
        ));
        std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
    }
    Ok(())
}

/// The `rqlited` of a node that started before: the only voter it was made, or whatever Raft
/// made of it since, as its data directory says. The given node id and addresses must be the
/// config's: a volume keeps one Raft identity.
fn plan_of(config: &Config, layout: &Layout, args: &RunArgs) -> Result<RqlitePlan> {
    let node = config.node();
    if args.node_id.as_ref().is_some_and(|id| *id != node.node_id) {
        bail!(
            "this volume is node {}, not {}: a volume keeps its node id",
            node.node_id,
            args.node_id.as_deref().unwrap_or_default()
        );
    }
    if !args.advertise.is_empty() && args.advertise != node.advertise {
        bail!(
            "node {} advertises {}, not {}: a volume keeps its addresses",
            node.node_id,
            node.advertise.join(","),
            args.advertise.join(",")
        );
    }
    if config.store.kind != StoreKind::Rqlite {
        bail!("{} has no rqlite store: not a control node's config", layout.config_file.display());
    }
    let data_dir = config.data_dir.join("rqlite");
    if !data_dir.join(RAFT_LOG).exists() {
        bail!(
            "node {}: {} has no Raft state ({RAFT_LOG}), but the config says the node started before; rqlited would \
             start a new, empty cluster. Restore the volume (or {}) from a backup; to make a new cluster instead, give \
             the container an empty volume",
            node.node_id,
            data_dir.display(),
            data_dir.display()
        );
    }
    let host = node.advertise.first().and_then(|a| address_host(a)).context("the config advertises no address")?;
    Ok(RqlitePlan {
        node_id: node.node_id.clone(),
        bind: layout.bind.clone(),
        host: host.to_string(),
        http_port: layout.rqlite_port,
        raft_port: layout.raft_port,
        join: None,
        voter: true,
        data_dir,
        files: ClusterFiles::new(&layout.cluster_dir),
    })
}

/// Waits until `addr` resolves.
async fn wait_resolves(addr: &str) -> Result<()> {
    let deadline = Instant::now() + RESOLVE_WAIT;
    loop {
        if tokio::net::lookup_host(addr).await.is_ok_and(|mut found| found.next().is_some()) {
            return Ok(());
        }
        if Instant::now() > deadline {
            bail!("{addr} does not resolve after {}s", RESOLVE_WAIT.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn volume_layout(dir: &Path) -> Layout {
        let etc = dir.join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        layout(&etc.join("seiji.json"))
    }

    fn base(data_dir: &str) -> serde_json::Value {
        json!({
            "dataDir": data_dir,
            "seats": 3,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": { "monthlyMinutes": 1, "maxConcurrent": 1, "maxLeaseMinutes": 1, "idleMinutes": 1 },
            "isolation": { "mode": "shared" }
        })
    }

    fn args() -> RunArgs {
        RunArgs {
            node_id: Some("control-1".into()),
            advertise: vec!["control-1.example.com:4781".into()],
            ca_dir: PathBuf::from("/run/secrets/seiji-ca"),
            base_config: None,
            admin: "admin".into(),
        }
    }

    #[test]
    fn the_base_config_keeps_the_data_on_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let file = dir.path().join("base.json");
        let check = |data_dir: &Path| {
            std::fs::write(&file, base(&data_dir.to_string_lossy()).to_string()).unwrap();
            base_config(&layout, Some(&file))
        };
        check(&dir.path().join("state")).unwrap();
        for outside in [PathBuf::from("/var/lib/seiji"), dir.path().to_path_buf(), dir.path().join("etc")] {
            let err = check(&outside).unwrap_err().to_string();
            assert!(err.contains("must be a directory under"), "{outside:?}: {err}");
        }
        let mut with_store = base(&dir.path().join("state").to_string_lossy());
        with_store["store"] = json!({ "kind": "sqlite" });
        std::fs::write(&file, with_store.to_string()).unwrap();
        assert!(base_config(&layout, Some(&file)).unwrap_err().to_string().contains("leave them out"));
        // The built-in one listens everywhere, with its data in state/.
        let builtin = base_config(&layout, None).unwrap();
        assert_eq!(builtin["listen"]["host"], "0.0.0.0");
        assert_eq!(builtin["dataDir"], json!(dir.path().join("state")));
    }

    #[test]
    fn an_unfinished_first_start_is_cleared_but_only_its_own_directories() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let ops = ContainerOps::new(PathBuf::new(), PathBuf::new());
        let data = dir.path().join("state");
        std::fs::create_dir_all(layout.cluster_dir.join("x")).unwrap();
        std::fs::create_dir_all(data.join("rqlite")).unwrap();
        std::fs::write(data.join("rqlite").join(RAFT_LOG), "").unwrap();
        clear_unfinished(&ops, &layout, &data).unwrap();
        assert!(!layout.cluster_dir.exists() && !data.join("rqlite").exists());
        clear_unfinished(&ops, &layout, &data).unwrap();
        // A symlink is not followed or removed.
        std::os::unix::fs::symlink(dir.path(), &layout.cluster_dir).unwrap();
        let err = clear_unfinished(&ops, &layout, &data).unwrap_err().to_string();
        assert!(err.contains("empty volume"), "{err}");
        assert!(layout.cluster_dir.symlink_metadata().is_ok() && dir.path().join("etc").exists());
    }

    #[test]
    fn a_later_start_needs_its_identity_and_its_raft_state() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let data = dir.path().join("state");
        let mut config = base(&data.to_string_lossy());
        config["cluster"] =
            json!({ "nodeId": "control-1", "role": "control", "advertise": ["control-1.example.com:4781"] });
        config["store"] = json!({ "kind": "rqlite", "url": "https://control-1.example.com:4001" });
        let config = Config::parse(&config.to_string(), dir.path()).unwrap();
        let err = plan_of(&config, &layout, &args()).unwrap_err().to_string();
        assert!(err.contains("has no Raft state") && err.contains("new, empty cluster"), "{err}");
        std::fs::create_dir_all(data.join("rqlite")).unwrap();
        std::fs::write(data.join("rqlite").join(RAFT_LOG), "").unwrap();
        let plan = plan_of(&config, &layout, &args()).unwrap();
        assert_eq!(
            (plan.node_id.as_str(), plan.host.as_str(), plan.join),
            ("control-1", "control-1.example.com", None)
        );
        let mut other = args();
        other.node_id = Some("control-2".into());
        assert!(plan_of(&config, &layout, &other).unwrap_err().to_string().contains("this volume is node control-1"));
        let mut moved = args();
        moved.advertise = vec!["control-1.example.net:4781".into()];
        assert!(plan_of(&config, &layout, &moved).unwrap_err().to_string().contains("keeps its addresses"));
        // Without flags, the config's identity is taken as it is.
        let none = RunArgs { node_id: None, advertise: vec![], ..args() };
        plan_of(&config, &layout, &none).unwrap();
    }
}
