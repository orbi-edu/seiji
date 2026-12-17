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
//! gives one. With `--import`, the first start loads a single host's `seiji.db` from the volume
//! instead of adding the first admin, and gives its leases and builds to the node id that host
//! joins with; a start killed during the import leaves a marker, and the next start undoes it and
//! imports again. A later start runs the node its config describes, with the state on the volume.
//! With `--restore`, a later start on a volume whose `<dataDir>/rqlite` is empty or missing
//! starts `rqlited` alone as a new single voter, loads the backup into it ([`backup::restore`]),
//! then runs as usual.

use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::process::{Child, Command};

use crate::backup;
use crate::ca;
use crate::config::{Config, Role, StoreKind, address_host};
use crate::host::{self, ClusterFiles, GivenCa, HostOps, Import, InitArgs, Layout, Network, RqlitePlan, Service};
use crate::storage::Storage;
use crate::store;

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
    /// The first admin user, added to `adminUsers`; none with `import`.
    pub admin: String,
    /// A backup to load into a new rqlite on a later start whose `<dataDir>/rqlite` is empty or
    /// missing: a key in the bucket of `storage`, or a file in the container.
    pub restore: Option<String>,
    /// The backup's SHA-256; by default the one in the `.sha256` file beside it.
    pub sha256: Option<String>,
    /// A single host's database on the volume, for the first start to load into the new store.
    pub import: Option<Import>,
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
    let mut existing = match std::fs::read_to_string(&layout.config_file) {
        Ok(text) => Some(serde_json::from_str::<serde_json::Value>(&text).context("parsing the config")?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", layout.config_file.display())),
    };
    let marker = import_marker(layout);
    if marker.exists() {
        if args.import.is_none() {
            bail!(
                "{} is there: an earlier first start with --import (SEIJI_IMPORT) stopped before it finished. Start \
                 again with --import and --import-node to undo it and import again, or give the container an empty \
                 volume",
                marker.display()
            );
        }
        if existing.is_some() {
            ops.say(
                "an earlier first start with --import stopped before it finished: undoing it, then importing again",
            );
            existing = Some(strip_first_start(layout)?);
        }
    }
    if existing.as_ref().is_some_and(|c| c.get("cluster").is_some_and(|v| !v.is_null())) {
        let config = Config::load(&layout.config_file)?;
        let (plan, later) = plan_of(&config, layout, args)?;
        match later {
            Later::Run => {
                ops.say(&format!("node {}: the state in {} is this node's; starting it", plan.node_id, etc.display()))
            }
            Later::Restore => ops.say(&format!(
                "node {}: {} is empty; restoring {} into a new rqlite with this node as its only voter",
                plan.node_id,
                plan.data_dir.display(),
                args.restore.as_deref().unwrap_or_default()
            )),
        }
        ops.start_rqlited(&plan).await?;
        if later == Later::Restore {
            restore(ops, &config, &plan, args).await?;
        }
        ops.start_daemon(&layout.config_file, &[]).await?;
    } else {
        if args.restore.is_some() {
            bail!(
                "--restore (SEIJI_RESTORE) needs a volume whose config has a cluster section: on {}, a first start would \
                 make a new cluster. Remove it, or give the container the node's volume",
                volume(layout).display()
            );
        }
        // Checked before the config is written: a refused import leaves the volume as it was.
        let base = match existing {
            None => Some(base_config(layout, args.base_config.as_deref())?),
            Some(_) => None,
        };
        let data_dir = match &base {
            Some(base) => Config::parse(&base.to_string(), etc).context("checking the first start's config")?.data_dir,
            None => Config::load(&layout.config_file)?.data_dir,
        };
        let init = InitArgs {
            role: Role::Control,
            node_id: args.node_id.clone(),
            network: Network::Auto,
            advertise: args.advertise.clone(),
            labels: Default::default(),
            admin: args.admin.clone(),
            ca: Some(GivenCa::in_dir(&args.ca_dir)),
            import: args.import.as_ref().map(|i| import_file(layout, &data_dir, i)).transpose()?,
            show_token: false,
        };
        let node = host::check_init(&init)?;
        if let Some(base) = &base {
            host::write_config(&layout.config_file, base)?;
        }
        clear_unfinished(ops, layout, &data_dir)?;
        let first = args.advertise.first().context("the first start needs --advertise or SEIJI_ADVERTISE")?;
        wait_resolves(first).await?;
        if args.ca_dir.join(ca::ROOT_KEY).exists() {
            ops.say(&format!(
                "warning: {} holds the root CA's key, which the control node does not need: keep it offline",
                args.ca_dir.display()
            ));
        }
        match &init.import {
            Some(import) => ops.say(&format!(
                "first start: a new cluster with node {node}, from the single host's {}; its leases and builds go to \
                 node {}",
                import.file.display(),
                import.node_id
            )),
            None => ops.say(&format!("first start: a new cluster with node {node}")),
        }
        if let Some(import) = &init.import {
            // A start killed during the import (a runtime's stop timeout) leaves it; the next
            // start then undoes the import and runs it again.
            std::fs::write(&marker, format!("{}\n", import.file.display()))
                .with_context(|| format!("writing {}", marker.display()))?;
        }
        match (&init.import, host::init(ops, layout, &init).await) {
            (Some(_), Err(e)) => return Err(undo_import(ops, layout, &data_dir, e).await),
            (None, Err(e)) => return Err(e),
            (Some(import), Ok(())) => {
                std::fs::remove_file(&marker).with_context(|| format!("deleting {}", marker.display()))?;
                ops.say(&format!(
                    "imported {}. Remove --import and --import-node (SEIJI_IMPORT, SEIJI_IMPORT_NODE) now: a later \
                     start with them is refused. Then join the single host with `seiji node join --node-id {}`",
                    import.file.display(),
                    import.node_id
                ))
            }
            (None, Ok(())) => {}
        }
    }
    ops.supervise(shutdown).await
}

/// rqlite's Raft log in its data directory: there once `rqlited` ever started on it.
const RAFT_LOG: &str = "raft.db";

/// What a later start does with `rqlited` before `seiji serve`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Later {
    /// Runs it on the node's Raft state.
    Run,
    /// Starts it as a new single voter on an empty `<dataDir>/rqlite`, then loads the backup of
    /// `--restore` into it.
    Restore,
}

/// Loads the backup of `--restore` into the new, empty rqlite of `plan`, which this start just
/// made. On a failure it stops `rqlited` and deletes `<dataDir>/rqlite` again, so that the next
/// start tries again from nothing.
async fn restore(ops: &ContainerOps, config: &Config, plan: &RqlitePlan, args: &RunArgs) -> Result<()> {
    let source = args.restore.as_deref().context("no backup to restore")?;
    let loaded = async {
        let storage = config.storage.as_ref().map(Storage::new).transpose()?;
        let target = backup::Target::Rqlite(config.store.clone());
        // On the volume: the container's /tmp is small.
        let scratch = config.data_dir.join("run");
        backup::restore(storage.as_ref(), source, args.sha256.as_deref(), &target, &scratch).await
    };
    match loaded.await {
        Ok(restored) => {
            ops.say(&format!(
                "restored {source} (sha256 {}): the store is as it was at the backup. Remove --restore \
                 (SEIJI_RESTORE) now: a later start with it is refused. docs/install.md, \"Restore the store \
                 from a backup\", has what is left to do",
                restored.sha256
            ));
            Ok(())
        }
        Err(e) => {
            ops.stop(Service::Rqlited).await?;
            std::fs::remove_dir_all(&plan.data_dir).with_context(|| format!("deleting {}", plan.data_dir.display()))?;
            Err(e.context(format!("restoring {source}; {} is empty again", plan.data_dir.display())))
        }
    }
}

/// The single host's database of `--import`: a Seiji database in a file on the volume, so that
/// it is still there when a failed first start goes again, and not in a directory that the first
/// start deletes or makes (`cluster/`, `<dataDir>/rqlite`).
fn import_file(layout: &Layout, data_dir: &Path, import: &Import) -> Result<Import> {
    let what = || format!("--import (SEIJI_IMPORT) {}", import.file.display());
    let file = import.file.canonicalize().with_context(what)?;
    let volume = volume(layout).canonicalize().with_context(|| format!("reading {}", volume(layout).display()))?;
    if !file.starts_with(&volume) || !file.is_file() {
        bail!("{}: it must be a file on the volume, under {}", what(), volume.display());
    }
    for dir in [layout.cluster_dir.clone(), data_dir.join("rqlite")] {
        if dir.canonicalize().is_ok_and(|d| file.starts_with(d)) {
            bail!("{}: the first start deletes {}; put the file elsewhere on the volume", what(), dir.display());
        }
    }
    store::require_seiji_database(&file).with_context(what)?;
    Ok(Import { file, node_id: import.node_id.clone() })
}

/// The marker of a first start whose import has not finished, beside the config: written before
/// [`host::init`] runs the import, deleted once the import, the move of the single host's rows
/// and the start after it went through. While it is there, the volume is no node's yet.
fn import_marker(layout: &Layout) -> PathBuf {
    layout.config_file.with_file_name("import-unfinished")
}

/// Takes the `cluster` and `store` sections out of the config, which makes the next steps a first
/// start again; [`clear_unfinished`] then deletes `cluster/` and `<dataDir>/rqlite`.
fn strip_first_start(layout: &Layout) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(&layout.config_file)
        .with_context(|| format!("reading {}", layout.config_file.display()))?;
    let mut config: serde_json::Value = serde_json::from_str(&text).context("parsing the config")?;
    if let Some(map) = config.as_object_mut() {
        map.remove("cluster");
        map.remove("store");
    }
    host::write_config(&layout.config_file, &config)?;
    Ok(config)
}

/// Puts the volume back as it was before a first start with `--import` that failed with
/// `error`: the children stop, the config loses its `cluster` and `store` sections, and the
/// node's files and `<dataDir>/rqlite`, which hold no store yet, go, then the import's marker.
/// The next start imports again from nothing. When the undo fails, the marker stays, and the
/// next start undoes it.
async fn undo_import(ops: &ContainerOps, layout: &Layout, data_dir: &Path, error: anyhow::Error) -> anyhow::Error {
    let undone = async {
        ops.stop(Service::Daemon).await?;
        ops.stop(Service::Rqlited).await?;
        strip_first_start(layout)?;
        clear_unfinished(ops, layout, data_dir)?;
        let marker = import_marker(layout);
        std::fs::remove_file(&marker).with_context(|| format!("deleting {}", marker.display()))
    };
    match undone.await {
        Ok(()) => error.context(
            "the first start with --import failed; the volume is as before it, and the next start imports again",
        ),
        Err(undo) => {
            error.context(format!("the first start with --import failed, and undoing it failed too: {undo:#}"))
        }
    }
}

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
/// made of it since, as its data directory says; or, with `--restore` and an empty or missing
/// data directory, a new single voter with the same node id and addresses, for the backup. The
/// given node id and addresses must be the config's: a volume keeps one Raft identity. An
/// `--import` is refused: only the first start imports.
fn plan_of(config: &Config, layout: &Layout, args: &RunArgs) -> Result<(RqlitePlan, Later)> {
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
    if args.import.is_some() {
        bail!(
            "node {}: --import (SEIJI_IMPORT) loads a single host's database only at the first start, and this node \
             started before. Remove --import and --import-node (SEIJI_IMPORT, SEIJI_IMPORT_NODE)",
            node.node_id
        );
    }
    if config.store.kind != StoreKind::Rqlite {
        bail!("{} has no rqlite store: not a control node's config", layout.config_file.display());
    }
    let data_dir = config.data_dir.join("rqlite");
    let later = match (data_dir.join(RAFT_LOG).exists(), args.restore.is_some()) {
        (true, false) => Later::Run,
        (true, true) => bail!(
            "node {}: {} has Raft state ({RAFT_LOG}): --restore (SEIJI_RESTORE) loads a backup only into a node \
             whose rqlite is empty. Remove it to start the node on its state; to restore over that state, move {} \
             aside first",
            node.node_id,
            data_dir.display(),
            data_dir.display()
        ),
        (false, true) if !empty_or_missing(&data_dir)? => bail!(
            "node {}: {} holds files but no Raft state ({RAFT_LOG}): --restore loads a backup only into an empty \
             or missing directory; move it aside first",
            node.node_id,
            data_dir.display()
        ),
        (false, true) => Later::Restore,
        (false, false) => bail!(
            "node {}: {} has no Raft state ({RAFT_LOG}), but the config says the node started before; rqlited would \
             start a new, empty cluster. Start once with --restore <backup> (SEIJI_RESTORE) to load a backup into a \
             new rqlite, or restore the volume; to make a new cluster instead, give the container an empty volume",
            node.node_id,
            data_dir.display()
        ),
    };
    let host = node.advertise.first().and_then(|a| address_host(a)).context("the config advertises no address")?;
    let plan = RqlitePlan {
        node_id: node.node_id.clone(),
        bind: layout.bind.clone(),
        host: host.to_string(),
        http_port: layout.rqlite_port,
        raft_port: layout.raft_port,
        join: None,
        voter: true,
        data_dir,
        files: ClusterFiles::new(&layout.cluster_dir),
    };
    Ok((plan, later))
}

/// Whether the directory `dir` is empty or missing.
fn empty_or_missing(dir: &Path) -> Result<bool> {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => Ok(entries.next().is_none()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("reading {}", dir.display())),
    }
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
            restore: None,
            sha256: None,
            import: None,
        }
    }

    /// The config of a control node that started before, with its data in `data`.
    fn later_config(dir: &Path, data: &Path) -> Config {
        let mut config = base(&data.to_string_lossy());
        config["cluster"] =
            json!({ "nodeId": "control-1", "role": "control", "advertise": ["control-1.example.com:4781"] });
        config["store"] = json!({ "kind": "rqlite", "url": "https://control-1.example.com:4001" });
        Config::parse(&config.to_string(), dir).unwrap()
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
        let config = later_config(dir.path(), &data);
        let err = plan_of(&config, &layout, &args()).unwrap_err().to_string();
        assert!(err.contains("has no Raft state") && err.contains("new, empty cluster"), "{err}");
        assert!(err.contains("--restore <backup> (SEIJI_RESTORE)"), "{err}");
        std::fs::create_dir_all(data.join("rqlite")).unwrap();
        std::fs::write(data.join("rqlite").join(RAFT_LOG), "").unwrap();
        let (plan, later) = plan_of(&config, &layout, &args()).unwrap();
        assert_eq!(later, Later::Run);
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

    #[test]
    fn a_restore_goes_only_into_an_empty_rqlite() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let data = dir.path().join("state");
        let config = later_config(dir.path(), &data);
        let asked = RunArgs { restore: Some("seiji/backups/2026/12/15/09-control-1.sqlite.gz".into()), ..args() };
        // No rqlite directory, or an empty one: a new single voter with the node's identity.
        let (plan, later) = plan_of(&config, &layout, &asked).unwrap();
        assert_eq!(later, Later::Restore);
        assert_eq!(
            (plan.node_id.as_str(), plan.host.as_str(), plan.join, plan.voter),
            ("control-1", "control-1.example.com", None, true)
        );
        assert_eq!(plan.data_dir, data.join("rqlite"));
        std::fs::create_dir_all(data.join("rqlite")).unwrap();
        assert_eq!(plan_of(&config, &layout, &asked).unwrap().1, Later::Restore);
        // Something else in it: refused, it is not empty.
        std::fs::write(data.join("rqlite").join("stray"), "").unwrap();
        let err = plan_of(&config, &layout, &asked).unwrap_err().to_string();
        assert!(err.contains("holds files but no Raft state"), "{err}");
        // Raft state: refused, the node runs on its state once --restore is gone.
        std::fs::write(data.join("rqlite").join(RAFT_LOG), "").unwrap();
        let err = plan_of(&config, &layout, &asked).unwrap_err().to_string();
        assert!(err.contains("has Raft state") && err.contains("loads a backup only into a node"), "{err}");
        assert_eq!(plan_of(&config, &layout, &args()).unwrap().1, Later::Run);
        // The identity checks come first.
        let other = RunArgs { node_id: Some("control-2".into()), ..asked };
        assert!(plan_of(&config, &layout, &other).unwrap_err().to_string().contains("this volume is node control-1"));
    }

    #[test]
    fn an_import_is_a_seiji_database_on_the_volume() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let data = dir.path().join("state");
        let import =
            |file: &Path| import_file(&layout, &data, &Import { file: file.to_path_buf(), node_id: "mac-1".into() });
        let sqlite = |file: &Path, table: &str| {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let conn = rusqlite::Connection::open(file).unwrap();
            conn.execute(&format!("CREATE TABLE {table} (id INTEGER)"), []).unwrap();
        };
        let good = dir.path().join("import/seiji.db");
        sqlite(&good, "users");
        let taken = import(&good).unwrap();
        assert_eq!((taken.file, taken.node_id.as_str()), (good.canonicalize().unwrap(), "mac-1"));
        // Off the volume, also through a link on it, a directory, or no file: refused.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("seiji.db");
        sqlite(&outside, "users");
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        for file in [&outside, &link, &dir.path().join("import")] {
            let err = import(file).unwrap_err().to_string();
            assert!(err.contains("must be a file on the volume"), "{file:?}: {err}");
        }
        assert!(import(&dir.path().join("missing.db")).is_err());
        // Not a Seiji database.
        let other = dir.path().join("other.db");
        sqlite(&other, "things");
        let err = format!("{:#}", import(&other).unwrap_err());
        assert!(err.contains("is not a Seiji database"), "{err}");
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "not a database").unwrap();
        assert!(import(&text).is_err());
        // In a directory that the first start deletes.
        let doomed = data.join("rqlite/seiji.db");
        sqlite(&doomed, "users");
        let err = import(&doomed).unwrap_err().to_string();
        assert!(err.contains("the first start deletes"), "{err}");
    }

    #[test]
    fn a_later_start_refuses_an_import() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let data = dir.path().join("state");
        let config = later_config(dir.path(), &data);
        std::fs::create_dir_all(data.join("rqlite")).unwrap();
        std::fs::write(data.join("rqlite").join(RAFT_LOG), "").unwrap();
        let import = Import { file: dir.path().join("import/seiji.db"), node_id: "mac-1".into() };
        let asked = RunArgs { import: Some(import), ..args() };
        let err = plan_of(&config, &layout, &asked).unwrap_err().to_string();
        assert!(err.contains("only at the first start") && err.contains("SEIJI_IMPORT"), "{err}");
        assert_eq!(plan_of(&config, &layout, &args()).unwrap().1, Later::Run);
    }

    /// A refused import writes no config; a start without `--import` on a volume whose import
    /// did not finish is refused and changes nothing.
    #[tokio::test]
    async fn a_refused_import_leaves_the_volume_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let layout = volume_layout(dir.path());
        let ops = ContainerOps::new(PathBuf::new(), PathBuf::new());
        let import = Import { file: dir.path().join("import/seiji.db"), node_id: "mac-1".into() };
        let asked = RunArgs { import: Some(import), ..args() };
        let err = format!("{:#}", run(&ops, &layout, &asked, std::future::pending()).await.unwrap_err());
        assert!(err.contains("--import (SEIJI_IMPORT)"), "{err}");
        assert!(!layout.config_file.exists(), "no config");
        // A Seiji database, but the rows would go to the control node itself.
        let file = dir.path().join("import/seiji.db");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        rusqlite::Connection::open(&file).unwrap().execute("CREATE TABLE users (id INTEGER)", []).unwrap();
        let own = RunArgs { import: Some(Import { file, node_id: "control-1".into() }), ..args() };
        let err = run(&ops, &layout, &own, std::future::pending()).await.unwrap_err().to_string();
        assert!(err.contains("give the node id it joins with"), "{err}");
        assert!(!layout.config_file.exists(), "no config");
        std::fs::write(import_marker(&layout), "").unwrap();
        let err = run(&ops, &layout, &args(), std::future::pending()).await.unwrap_err().to_string();
        assert!(err.contains("stopped before it finished"), "{err}");
        assert!(!layout.config_file.exists() && import_marker(&layout).exists());
    }
}
