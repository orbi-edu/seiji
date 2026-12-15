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

use std::os::unix::fs::DirBuilderExt;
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

/// The config of the first start: `base`, or a control node's that listens on every interface
/// (the port is published or behind a Service). Without `cluster` and `store`, which init writes.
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
    Ok(config)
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
    let host = node.advertise.first().and_then(|a| address_host(a)).context("the config advertises no address")?;
    Ok(RqlitePlan {
        node_id: node.node_id.clone(),
        bind: layout.bind.clone(),
        host: host.to_string(),
        http_port: layout.rqlite_port,
        raft_port: layout.raft_port,
        join: None,
        voter: true,
        data_dir: config.data_dir.join("rqlite"),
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
