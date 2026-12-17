//! This host as a node of a cluster, the root commands: `seiji cluster init` (start a cluster on
//! the first node), `seiji node join` (join one) and `seiji node leave` (undo the join); and
//! `seiji doctor --cluster`, which runs as the daemon account.
//!
//! Root writes the node's files and installs its services. It does nothing on the store itself:
//! what needs the store (the first admin user, an import, the removal of the node, the checks)
//! runs as the daemon account, as a `seiji` child process ([`HostOps::as_daemon`]), so root never
//! reads the node's key or the store. Everything that touches the host's services, accounts,
//! processes and networks goes through [`HostOps`], so a test runs the commands in one process
//! with fake ones ([`SystemOps`] is the real host).

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, TcpListener, UdpSocket};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::ca;
use crate::cluster::{HostFacts, LOST, REMOVED};
use crate::config::{Config, IsolationMode, LOCAL_NODE, NodeApi, Role, address_host, valid_address, valid_node_id};
use crate::join::{self, Admission, Enrollment};
use crate::node_api;
use crate::store::{Store, now};

/// The daemon account: `seiji serve` and `rqlited` run as it, and it owns the node's files.
pub const DAEMON_ACCOUNT: &str = "seiji";
/// A clock this far from the store's or a peer's is worth a warning (seconds).
const SKEW_WARN: i64 = 5;

/// Where a node's files go and what its listeners bind. [`Layout::for_config`] gives the paths
/// of the install docs; tests pick their own directories and free ports.
#[derive(Debug, Clone)]
pub struct Layout {
    /// `seiji.json`. Its directory must be root's alone.
    pub config_file: PathBuf,
    /// The node's TLS files: `<config dir>/cluster`. Root makes it, writes the files and then
    /// gives it to the daemon account, which renews the certificate there.
    pub cluster_dir: PathBuf,
    /// `cluster init`: the cluster CA as `seiji cluster ca init` makes it, root's alone
    /// (`<config dir>/ca`). The root CA's key stays there for the operator to take offline.
    pub ca_dir: PathBuf,
    /// The `dataDir` of a config that `cluster init` writes for a new control node.
    pub data_dir: PathBuf,
    /// The host the node API, the enrollment endpoint and `rqlited` listen on.
    pub bind: String,
    pub node_api_port: u16,
    pub enrollment_port: u16,
    /// rqlite's HTTP API and its Raft port.
    pub rqlite_port: u16,
    pub raft_port: u16,
    /// How often a pending node asks whether it is approved, and `node leave` whether the
    /// node's leases ended.
    pub poll: Duration,
    /// How long `cluster init` and `node join` wait for the node's first heartbeat.
    pub heartbeat_wait: Duration,
}

impl Layout {
    /// The layout of a node whose config is `config_file`: its TLS files in `cluster/` and the CA
    /// in `ca/` beside it, the data in `/usr/local/var/seiji`, the default ports.
    pub fn for_config(config_file: &Path) -> Self {
        let dir = config_file.parent().unwrap_or(Path::new("/"));
        Layout {
            config_file: config_file.to_path_buf(),
            cluster_dir: dir.join("cluster"),
            ca_dir: dir.join("ca"),
            data_dir: PathBuf::from("/usr/local/var/seiji"),
            bind: "0.0.0.0".into(),
            node_api_port: 4781,
            enrollment_port: 4782,
            rqlite_port: 4001,
            raft_port: 4002,
            poll: Duration::from_secs(5),
            heartbeat_wait: Duration::from_secs(120),
        }
    }

    fn config_arg(&self) -> String {
        self.config_file.to_string_lossy().into_owned()
    }
}

/// The node's TLS files in [`Layout::cluster_dir`].
#[derive(Debug, Clone)]
pub struct ClusterFiles {
    /// The cluster's root CA: `nodeApi.caFile`.
    pub root: PathBuf,
    /// The node's certificate, then the enrollment CA's: `nodeApi.certFile`.
    pub cert: PathBuf,
    /// The node's key (mode `600`): `nodeApi.keyFile`.
    pub key: PathBuf,
    /// The store CA: `store.caFile`, and the only issuer `rqlited` trusts.
    pub store_ca: PathBuf,
    /// The node's store certificate, then the store CA's: `store.certFile`, `rqlited`'s.
    pub store_cert: PathBuf,
    /// The key of the store certificates (mode `600`): `store.keyFile`.
    pub store_key: PathBuf,
    /// The nodes that sign store certificates ([`join::ENROLLERS`]).
    pub enrollers: PathBuf,
    /// The enrollment CA and the store CA's key, on the node that starts the cluster.
    pub enrollment_cert: PathBuf,
    pub enrollment_key: PathBuf,
    pub store_ca_key: PathBuf,
}

impl ClusterFiles {
    pub fn new(dir: &Path) -> Self {
        ClusterFiles {
            root: dir.join(ca::ROOT_CERT),
            cert: dir.join("node.pem"),
            key: dir.join("node-key.pem"),
            store_ca: dir.join(ca::STORE_CERT),
            store_cert: dir.join("store.pem"),
            store_key: dir.join("store-key.pem"),
            enrollers: dir.join(join::ENROLLERS),
            enrollment_cert: dir.join(ca::ENROLLMENT_CERT),
            enrollment_key: dir.join(ca::ENROLLMENT_KEY),
            store_ca_key: dir.join(ca::STORE_KEY),
        }
    }
}

/// Where `--network` looks for the node's addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// Tailscale, then Cloudflare Mesh, then the LAN: every address found, in that order.
    Auto,
    /// The tailnet address (`tailscale ip -4`) and the MagicDNS name.
    Tailscale,
    /// The Cloudflare One Client's device address (WARP, `100.96.0.0/12`).
    Mesh,
    /// The address of the default route.
    Lan,
}

impl Network {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "auto" => Network::Auto,
            "tailscale" => Network::Tailscale,
            "mesh" => Network::Mesh,
            "lan" => Network::Lan,
            other => bail!("--network {other:?}: auto, tailscale, mesh or lan"),
        })
    }
}

/// A service that the root commands install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// `seiji serve`.
    Daemon,
    /// The node's `rqlited`.
    Rqlited,
}

/// How the node's `rqlited` runs: its id is the node id (`seiji cluster remove` relies on it),
/// mutual TLS with the node's certificate both between nodes and on the HTTP API, foreign keys
/// on.
#[derive(Debug, Clone)]
pub struct RqlitePlan {
    pub node_id: String,
    /// The host it binds ([`Layout::bind`]).
    pub bind: String,
    /// The host other nodes reach it on, and the store URL's: the first host of `advertise`,
    /// which the node's certificate names.
    pub host: String,
    pub http_port: u16,
    pub raft_port: u16,
    /// `None`: a new cluster with this node as its only voter. Else the Raft addresses of the
    /// voters to join through.
    pub join: Option<Vec<String>>,
    /// Join as a voter, else as a read-only replica.
    pub voter: bool,
    /// `<dataDir>/rqlite`.
    pub data_dir: PathBuf,
    pub files: ClusterFiles,
}

impl RqlitePlan {
    /// `rqlited`'s arguments, the data directory last. It shows the store certificate and trusts
    /// only the store CA, on its HTTP API and between nodes, so no node certificate reaches it.
    pub fn args(&self) -> Vec<String> {
        let path = |p: &Path| p.to_string_lossy().into_owned();
        let f = &self.files;
        let (ca, cert, key) = (path(&f.store_ca), path(&f.store_cert), path(&f.store_key));
        let mut args: Vec<String> = vec!["-node-id".into(), self.node_id.clone(), "-fk".into()];
        let pairs = [
            ("-http-addr", host_port(&self.bind, self.http_port)),
            ("-http-adv-addr", host_port(&self.host, self.http_port)),
            ("-raft-addr", host_port(&self.bind, self.raft_port)),
            ("-raft-adv-addr", host_port(&self.host, self.raft_port)),
            ("-http-cert", cert.clone()),
            ("-http-key", key.clone()),
            ("-http-ca-cert", ca.clone()),
            ("-node-cert", cert),
            ("-node-key", key),
            ("-node-ca-cert", ca),
        ];
        for (flag, value) in pairs {
            args.push(flag.into());
            args.push(value);
        }
        args.extend(["-http-verify-client".into(), "-node-verify-client".into()]);
        if let Some(join) = &self.join {
            args.extend(["-join".into(), join.join(",")]);
        }
        if !self.voter {
            args.push("-raft-non-voter".into());
        }
        args.push(path(&self.data_dir));
        args
    }

    /// The `store` section of `seiji.json` for this `rqlited`.
    pub fn store_section(&self) -> Value {
        json!({
            "kind": "rqlite",
            "url": format!("https://{}", host_port(&self.host, self.http_port)),
            "caFile": self.files.store_ca,
            "certFile": self.files.store_cert,
            "keyFile": self.files.store_key,
        })
    }
}

/// `host:port`, with brackets around an IPv6 address.
pub(crate) fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// What the root commands do to the host.
#[async_trait]
pub trait HostOps: Send + Sync {
    /// Shows a line to the person who runs the command.
    fn say(&self, line: &str);
    /// This host's addresses on `network`, best first: IP addresses or DNS names, no port.
    async fn discover(&self, network: Network) -> Result<Vec<String>>;
    /// The uid and gid of the daemon account, which owns the node's files; `None` leaves the
    /// files to the account that runs the command (tests).
    fn daemon_owner(&self) -> Result<Option<(u32, u32)>>;
    /// Installs `rqlited` as a service as `plan` says, starts it and waits until it listens.
    /// Returns false when this host keeps the store in the SQLite file instead (tests).
    async fn start_rqlited(&self, plan: &RqlitePlan) -> Result<bool>;
    /// Installs the daemon (`seiji serve --config <config>`) as a service and (re)starts it. On
    /// Linux the unit may write only `writable` (the node's TLS directory and `dataDir`).
    async fn start_daemon(&self, config: &Path, writable: &[PathBuf]) -> Result<()>;
    /// Stops a service and removes it; nothing when it is not installed. Stopping the daemon
    /// releases its leases (`server_shutdown`).
    async fn stop(&self, service: Service) -> Result<()>;
    /// Creates or repairs a tenant account, as `seiji tenant provision` does.
    fn provision(&self, os_user: &str) -> Result<()>;
    /// Runs `seiji <args>` as the daemon account: its stdout, or its stderr as the error.
    async fn as_daemon(&self, args: &[String]) -> Result<String>;
}

/// Refuses to go on unless the effective uid is root.
pub fn require_root(what: &str) -> Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        bail!("{what} must run as root: sudo seiji {what}");
    }
    Ok(())
}

// ---- seiji cluster init ----

/// What `seiji cluster init` starts.
#[derive(Debug, Clone)]
pub struct InitArgs {
    pub role: Role,
    /// From the host name when `None`.
    pub node_id: Option<String>,
    pub network: Network,
    /// `host:port` of the node API; found on `network` when empty.
    pub advertise: Vec<String>,
    pub labels: BTreeMap<String, String>,
    /// The first admin user, made in a new store. Not with an import.
    pub admin: String,
    /// The cluster CA to start from (a container's secrets); `None` makes one in
    /// [`Layout::ca_dir`].
    pub ca: Option<GivenCa>,
    /// A single host's database to load into the new store of a control node, instead of the
    /// first admin (`run-control --import`). A device host imports its own
    /// `<dataDir>/seiji.db` without it.
    pub import: Option<Import>,
    /// Show the first admin's token. A container does not: its log is kept, and `seiji user
    /// rotate-token` gives one instead.
    pub show_token: bool,
}

/// A single host's `seiji.db` that `cluster init` loads into the new store with `seiji cluster
/// import`, and the node its leases and builds go to.
#[derive(Debug, Clone)]
pub struct Import {
    pub file: PathBuf,
    /// The node whose disk holds the single host's builds and devices: the node id that host
    /// runs or joins with.
    pub node_id: String,
}

/// The cluster CA's files that `cluster init` starts from instead of making them: the root CA's
/// certificate (not its key, which stays offline), the enrollment CA and the store CA. The
/// enrollment CA and both keys are read where they are, so a replaced enrollment CA takes effect
/// there; the root and the store CA's certificate are copied into [`Layout::cluster_dir`] (the
/// signer writes `admitted.json` beside the store CA's).
#[derive(Debug, Clone)]
pub struct GivenCa {
    pub root_cert: PathBuf,
    pub enrollment_cert: PathBuf,
    pub enrollment_key: PathBuf,
    pub store_cert: PathBuf,
    pub store_key: PathBuf,
}

impl GivenCa {
    /// The files of `seiji cluster ca init` in `dir`, by their names there, without the root key.
    pub fn in_dir(dir: &Path) -> Self {
        GivenCa {
            root_cert: dir.join(ca::ROOT_CERT),
            enrollment_cert: dir.join(ca::ENROLLMENT_CERT),
            enrollment_key: dir.join(ca::ENROLLMENT_KEY),
            store_cert: dir.join(ca::STORE_CERT),
            store_key: dir.join(ca::STORE_KEY),
        }
    }
}

/// The checks of [`init`]'s arguments, which touch nothing: the admin's name, the node id (from
/// the host name when none is given), which it returns, and the import's node. A container runs
/// them before it writes its first config.
pub fn check_init(args: &InitArgs) -> Result<String> {
    crate::admin::valid_name(&args.admin)?;
    let node_id = match &args.node_id {
        Some(id) if valid_node_id(id) => id.clone(),
        Some(id) => bail!("node id {id:?} must be 1-63 chars of [a-z0-9-], not starting with -"),
        None => {
            join::node_id_from(&join::hostname()?).context("the host name gives no valid node id; give --node-id")?
        }
    };
    if let Some(import) = &args.import {
        if args.role != Role::Control {
            bail!("an import file is for a control node: a device host imports its own <dataDir>/seiji.db");
        }
        if !valid_node_id(&import.node_id) {
            bail!("import node id {:?} must be 1-63 chars of [a-z0-9-], not starting with -", import.node_id);
        }
        if import.node_id == node_id || import.node_id == LOCAL_NODE {
            bail!(
                "the imported leases and builds are the single host's: give the node id it joins with, not {:?}",
                import.node_id
            );
        }
    }
    Ok(node_id)
}

/// Starts a cluster on this host, as its first node: the cluster CA in [`Layout::ca_dir`]
/// (root's alone; the root key stays there for the operator to take offline) or the one given in
/// [`InitArgs::ca`], the node's key and certificate, the enrollment CA in the daemon account's
/// [`Layout::cluster_dir`], `rqlited` as the only voter, `seiji.json` with `cluster` (with
/// `enrollment`: this node enrolls the next ones) and `store`, the services, and the first admin
/// user, whose token it shows once. On a device host that already has `<dataDir>/seiji.db`, it
/// loads that file into the new store instead (`seiji cluster import`), and its users keep their
/// tokens; its daemon stops first. A control node does the same with [`InitArgs::import`], whose
/// leases and builds go to the node that the single host joins as.
pub async fn init(ops: &dyn HostOps, layout: &Layout, args: &InitArgs) -> Result<()> {
    let node_id = check_init(args)?;
    let mut config = match (read_config(&layout.config_file)?, args.role) {
        (Some(config), _) => config,
        (None, Role::Control) => new_control_config(layout),
        (None, Role::Device) => bail!(
            "{} is missing: a device node needs its config with the ios or android section first (install.md)",
            layout.config_file.display()
        ),
    };
    refuse_in_cluster(&config)?;
    if args.role == Role::Control && ["ios", "android"].iter().any(|p| config.get(*p).is_some_and(|v| !v.is_null())) {
        bail!("a control node runs no devices: remove ios and android from seiji.json, or use --role device");
    }
    let base = Config::parse(&config.to_string(), config_dir(layout)).context("the current seiji.json")?;
    check_new_dirs(layout, args.ca.is_none())?;
    let advertise = addresses(ops, args.network, &args.advertise, layout.node_api_port).await?;
    let hosts: Vec<String> = advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();

    // The root key of a CA made here, which the operator takes offline; none for a given CA.
    let (given, root_key) = match &args.ca {
        Some(given) => (given.clone(), None),
        None => {
            let m = ca::init(&layout.ca_dir)?;
            let given = GivenCa {
                root_cert: m.root_cert,
                enrollment_cert: m.enrollment_cert,
                enrollment_key: m.enrollment_key,
                store_cert: m.store_cert,
                store_key: m.store_key,
            };
            (given, Some(m.root_key))
        }
    };
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    let (enrollment_cert, enrollment_key) = (read(&given.enrollment_cert)?, read(&given.enrollment_key)?);
    let (store_ca, store_ca_key) = (read(&given.store_cert)?, read(&given.store_key)?);
    let request = ca::node_request(&node_id)?;
    let cert = ca::sign_node(&enrollment_cert, &enrollment_key, &request.csr_pem, &node_id, &hosts)?;
    let store_request = ca::node_request(&node_id)?;
    let store_cert =
        ca::sign_store(&store_ca, &store_ca_key, &store_request.csr_pem, &node_id, &hosts, ca::STORE_DAYS)?;
    let owner = ops.daemon_owner()?;
    let mut files = ClusterFiles::new(&layout.cluster_dir);
    make_private_dir(&layout.cluster_dir)?;
    write_new(&files.root, &read(&given.root_cert)?, 0o644, owner)?;
    write_new(&files.cert, &cert.chain_pem, 0o644, owner)?;
    write_new(&files.key, &request.key_pem, 0o600, owner)?;
    write_new(&files.store_ca, &store_ca, 0o644, owner)?;
    write_new(&files.store_cert, &store_cert.chain_pem, 0o644, owner)?;
    write_new(&files.store_key, &store_request.key_pem, 0o600, owner)?;
    if root_key.is_some() {
        write_new(&files.enrollment_cert, &enrollment_cert, 0o644, owner)?;
        write_new(&files.enrollment_key, &enrollment_key, 0o600, owner)?;
        write_new(&files.store_ca_key, &store_ca_key, 0o600, owner)?;
        // The daemon's copies are the only ones: these keys sign node and store certificates there.
        for key in [&given.enrollment_key, &given.store_key] {
            std::fs::remove_file(key).with_context(|| format!("deleting {}", key.display()))?;
        }
    } else {
        // The given enrollment CA and keys stay where they are (a secret), never copied.
        files.enrollment_cert = given.enrollment_cert.clone();
        files.enrollment_key = given.enrollment_key.clone();
        files.store_ca_key = given.store_key.clone();
    }
    give_dir(&layout.cluster_dir, owner)?;
    if root_key.is_some() {
        ops.say(&format!("cluster CA in {} (root only)", layout.ca_dir.display()));
    } else {
        ops.say(&format!(
            "cluster CA from {} and {}: its keys are read there",
            given.enrollment_key.display(),
            given.store_key.display()
        ));
    }
    ops.say(&format!("node {node_id}: certificate for {}, in {}", hosts.join(", "), layout.cluster_dir.display()));

    let existing = base.db_path();
    let import = match &args.import {
        Some(import) => Some(import.clone()),
        None if args.role == Role::Device && existing.exists() => {
            ops.say(&format!("stopping the daemon to import {}: its leases end", existing.display()));
            ops.stop(Service::Daemon).await?;
            Some(Import { file: existing, node_id: node_id.clone() })
        }
        None => None,
    };
    let plan = RqlitePlan {
        node_id: node_id.clone(),
        bind: layout.bind.clone(),
        host: hosts[0].clone(),
        http_port: layout.rqlite_port,
        raft_port: layout.raft_port,
        join: None,
        voter: true,
        data_dir: base.data_dir.join("rqlite"),
        files: files.clone(),
    };
    let rqlite = ops.start_rqlited(&plan).await?;
    config["cluster"] = cluster_section(&node_id, args.role, &advertise, &args.labels, layout, &files, true);
    if rqlite {
        config["store"] = plan.store_section();
    }
    if import.is_none() {
        let admins = config["adminUsers"].as_array_mut();
        match admins {
            Some(list) if list.iter().any(|a| a == args.admin.as_str()) => {}
            Some(list) => list.push(json!(args.admin)),
            None => config["adminUsers"] = json!([args.admin]),
        }
    }
    let written = write_config(&layout.config_file, &config)?;
    let path = layout.config_arg();
    if let Some(import) = &import {
        if rqlite {
            let (file, node) = (import.file.to_string_lossy(), import.node_id.as_str());
            let out = ops.as_daemon(&strings(&["cluster", "import", &file, "--node", node, "--config", &path])).await?;
            say_all(ops, &out);
        }
        ops.say("the users kept their tokens");
        if written.admin_users.is_empty() {
            ops.say("warning: adminUsers is empty, so no user may use the admin API (--remote)");
        }
    } else {
        if written.isolation.mode == IsolationMode::OsUser {
            ops.provision(&crate::admin::os_user_for(&written, &args.admin))?;
        }
        let out = ops.as_daemon(&strings(&["user", "add", &args.admin, "--config", &path])).await?;
        if args.show_token {
            say_all(ops, &out);
        } else {
            ops.say(&format!(
                "admin user {} added; its token is not shown: `seiji user rotate-token {}` gives one",
                args.admin, args.admin
            ));
        }
    }
    ops.start_daemon(&layout.config_file, &[layout.cluster_dir.clone(), written.data_dir.clone()]).await?;
    check_node(ops, layout).await?;
    match root_key {
        Some(root_key) => {
            ops.say(&format!(
                "Move {} off this host and keep it offline: it signs only a new enrollment CA.",
                root_key.display()
            ));
            ops.say("next: make a join token for each new host, here or with --remote after `seiji login`:");
            ops.say("  sudo -u seiji seiji cluster token create --role device --ttl 1h");
        }
        None => {
            ops.say("next: make a join token for each new host, in this container or with --remote:");
            ops.say("  seiji cluster token create --role device --ttl 1h");
        }
    }
    Ok(())
}

/// The config of a new control node: no platforms, the example's limits, shared isolation.
pub(crate) fn new_control_config(layout: &Layout) -> Value {
    json!({
        "listen": { "host": "127.0.0.1", "port": 4780 },
        "dataDir": layout.data_dir,
        "seats": 10,
        "capacity": { "ios": 0, "android": 0 },
        "defaultQuota": { "monthlyMinutes": 1200, "maxConcurrent": 2, "maxLeaseMinutes": 60, "idleMinutes": 15 },
        "isolation": { "mode": "shared" }
    })
}

// ---- seiji node join ----

/// What `seiji node join` joins.
#[derive(Debug, Clone)]
pub struct JoinArgs {
    /// The enrollment URL of the join command.
    pub url: String,
    /// The control node's id (`--control`).
    pub control: String,
    /// The join token, read with [`join::read_token`].
    pub token: String,
    /// `--ca sha256:…`.
    pub ca_pin: String,
    /// From the host name when `None`.
    pub node_id: Option<String>,
    pub network: Network,
    pub advertise: Vec<String>,
    /// Over the token's labels.
    pub labels: BTreeMap<String, String>,
}

/// Joins this host to a cluster: checks its addresses, enrolls (the key stays here), writes the
/// node's files, waits for an admin's approval when the token asks for it, then starts
/// `rqlited` joined to the store's voters, writes `cluster` and `store` into the existing
/// `seiji.json`, provisions the tenant accounts of the cluster's users (under `os_user`),
/// starts the daemon and waits for its first heartbeat and the cluster checks.
pub async fn join(ops: &dyn HostOps, layout: &Layout, args: &JoinArgs) -> Result<()> {
    let config = read_config(&layout.config_file)?.with_context(|| {
        format!("{} is missing: write the node's config first (install.md)", layout.config_file.display())
    })?;
    refuse_in_cluster(&config)?;
    let base = Config::parse(&config.to_string(), config_dir(layout)).context("the current seiji.json")?;
    check_new_dirs(layout, false)?;
    let advertise = addresses(ops, args.network, &args.advertise, layout.node_api_port).await?;
    let node_id = args.node_id.clone().unwrap_or_default();
    let e =
        join::enroll(&args.url, &args.control, &args.token, &args.ca_pin, &node_id, &advertise, &host_facts()).await?;
    ops.say(&format!("enrolled as node {} ({}, {})", e.node_id, e.role.as_str(), e.state));
    let joined = finish_join(ops, layout, args, config, &base, &advertise, &e).await;
    if joined.is_err() {
        ops.say(&format!(
            "node {} is enrolled but did not finish: remove it with `seiji cluster remove {}`, then `sudo seiji node leave` here, before you join again",
            e.node_id, e.node_id
        ));
    }
    joined
}

async fn finish_join(
    ops: &dyn HostOps,
    layout: &Layout,
    args: &JoinArgs,
    mut config: Value,
    base: &Config,
    advertise: &[String],
    e: &Enrollment,
) -> Result<()> {
    let owner = ops.daemon_owner()?;
    let files = ClusterFiles::new(&layout.cluster_dir);
    make_private_dir(&layout.cluster_dir)?;
    write_new(&files.root, &e.root_ca_pem, 0o644, owner)?;
    write_new(&files.cert, &e.cert_pem, 0o644, owner)?;
    write_new(&files.key, &e.key_pem, 0o600, owner)?;
    write_new(&files.store_key, &e.store_key_pem, 0o600, owner)?;
    // The directory is still root's: the client reads files nobody else could change.
    let api = NodeApi {
        listen: String::new(),
        ca_file: files.root.clone(),
        cert_file: files.cert.clone(),
        key_file: files.key.clone(),
    };
    let client = node_api::Client::new(&api)?;
    for peer in &e.peers {
        for addr in &peer.advertise {
            match client.ping(&peer.id, addr).await {
                Ok(_) => ops.say(&format!("peer {} answers at {addr}", peer.id)),
                Err(err) => ops.say(&format!("warning: peer {} at {addr}: {err:#}", peer.id)),
            }
        }
    }
    let admission = match &e.admission {
        Some(a) => a.clone(),
        None => wait_for_approval(ops, layout, &client, &args.control, e).await?,
    };
    // What the control node answered goes into a service file and into account names: check it
    // before anything starts.
    check_raft_join(&admission.raft_join)?;
    let accounts = tenant_accounts(base, &admission.users)?;
    if admission.store_cert_pem.is_empty() || admission.store_ca_pem.is_empty() {
        bail!("the control node sent no store certificate with the admission");
    }
    ca::check_store_cert(&admission.store_cert_pem, &admission.store_ca_pem, &e.store_key_pem, &e.node_id)
        .context("the control node sent a store certificate this node cannot use")?;
    write_new(&files.store_ca, &admission.store_ca_pem, 0o644, owner)?;
    write_new(&files.store_cert, &admission.store_cert_pem, 0o644, owner)?;
    let signers: Vec<_> = e.peers.iter().filter(|p| p.id == args.control).collect();
    write_new(&files.enrollers, &serde_json::to_string(&signers)?, 0o644, owner)?;
    give_dir(&layout.cluster_dir, owner)?;

    let host = address_host(&advertise[0]).context("an advertise address")?.to_string();
    let plan = RqlitePlan {
        node_id: e.node_id.clone(),
        bind: layout.bind.clone(),
        host,
        http_port: layout.rqlite_port,
        raft_port: layout.raft_port,
        join: Some(admission.raft_join.clone()),
        voter: admission.voter,
        data_dir: base.data_dir.join("rqlite"),
        files: files.clone(),
    };
    let rqlite = ops.start_rqlited(&plan).await?;
    ops.say(&format!("rqlited joined the store as a {}", if admission.voter { "voter" } else { "read-only replica" }));
    let mut labels = e.labels.clone();
    labels.extend(args.labels.clone());
    config["cluster"] = cluster_section(&e.node_id, e.role, advertise, &labels, layout, &files, false);
    if rqlite {
        config["store"] = plan.store_section();
    }
    let written = write_config(&layout.config_file, &config)?;
    if written.isolation.mode == IsolationMode::OsUser {
        for os_user in &accounts {
            ops.provision(os_user)?;
            ops.say(&format!("tenant account {os_user} ready"));
        }
    }
    ops.start_daemon(&layout.config_file, &[layout.cluster_dir.clone(), written.data_dir.clone()]).await?;
    check_node(ops, layout).await
}

/// Asks the control node for the node's admission until an admin approved it (`409` until
/// then). Refused for good (`403`: removed) is an error; anything else is tried again.
async fn wait_for_approval(
    ops: &dyn HostOps,
    layout: &Layout,
    client: &node_api::Client,
    control: &str,
    e: &Enrollment,
) -> Result<Admission> {
    let addrs = e.peers.iter().find(|p| p.id == control).map(|p| p.advertise.clone()).unwrap_or_default();
    if addrs.is_empty() {
        bail!("the enrollment names no address of the control node {control:?}");
    }
    ops.say(&format!(
        "node {} waits as pending: an admin must run `seiji cluster approve {}`; nothing joins the store until then",
        e.node_id, e.node_id
    ));
    let request = join::AdmissionRequest { store_csr_pem: ca::request_for(&e.store_key_pem, &e.node_id)? };
    loop {
        for addr in &addrs {
            match client.admission(control, addr, &request).await {
                Ok(admission) => {
                    ops.say(&format!("node {} is approved", e.node_id));
                    return Ok(admission);
                }
                Err(err) if format!("{err:#}").contains("403 Forbidden") => return Err(err),
                Err(_) => {}
            }
        }
        tokio::time::sleep(layout.poll).await;
    }
}

/// The Raft addresses to join must be `host:port` with an IP address or a DNS name: they go
/// into `rqlited`'s service file.
fn check_raft_join(raft_join: &[String]) -> Result<()> {
    for addr in raft_join {
        let host = address_host(addr).filter(|_| valid_address(addr));
        if !host.is_some_and(ca::valid_host) {
            bail!("the control node sent a Raft address {addr:?} that is not host:port");
        }
    }
    Ok(())
}

/// The most users a join takes from the control node: a sanity bound, not a seat count (the
/// cluster's `seats` may differ from this host's).
const MAX_JOIN_USERS: usize = 10_000;

/// The tenant accounts of `users` under this host's `isolation.userPrefix`. Each name must be a
/// valid user name, and its account the one this host would give it (`admin::os_user_for`), or
/// the join stops (after the enrollment, which [`join`] then tells how to undo): the names come
/// from the network and become accounts made as root. At most [`MAX_JOIN_USERS`].
fn tenant_accounts(config: &Config, users: &[join::TenantUser]) -> Result<Vec<String>> {
    if users.len() > MAX_JOIN_USERS {
        bail!("the control node sent {} users, more than {MAX_JOIN_USERS}", users.len());
    }
    let mut accounts = Vec::new();
    for u in users {
        crate::admin::valid_name(&u.name).with_context(|| format!("the cluster's user {:?}", u.name))?;
        let Some(os_user) = &u.os_user else { continue };
        let expected = crate::admin::os_user_for(config, &u.name);
        if *os_user != expected {
            bail!(
                "the cluster's user {} has the account {os_user:?}, not {expected:?} as isolation.userPrefix of this host gives",
                u.name
            );
        }
        accounts.push(expected);
    }
    Ok(accounts)
}

/// The `cluster` section of a node's `seiji.json`. With `enrolls`, the node holds the
/// enrollment CA and enrolls the next nodes.
fn cluster_section(
    node_id: &str,
    role: Role,
    advertise: &[String],
    labels: &BTreeMap<String, String>,
    layout: &Layout,
    files: &ClusterFiles,
    enrolls: bool,
) -> Value {
    let port = advertise[0].rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(layout.node_api_port);
    let mut section = json!({
        "nodeId": node_id,
        "role": role.as_str(),
        "advertise": advertise,
        "labels": labels,
        "nodeApi": {
            "listen": host_port(&layout.bind, port),
            "caFile": files.root,
            "certFile": files.cert,
            "keyFile": files.key,
        },
    });
    if enrolls {
        section["enrollment"] = json!({
            "listen": host_port(&layout.bind, layout.enrollment_port),
            "caCertFile": files.enrollment_cert,
            "caKeyFile": files.enrollment_key,
            "storeCaCertFile": files.store_ca,
            "storeCaKeyFile": files.store_ca_key,
        });
    }
    section
}

/// Waits for the node's first heartbeat and runs `seiji doctor --cluster`, as the daemon.
async fn check_node(ops: &dyn HostOps, layout: &Layout) -> Result<()> {
    let wait = layout.heartbeat_wait.as_secs().to_string();
    let out =
        ops.as_daemon(&strings(&["doctor", "--cluster", "--wait", &wait, "--config", &layout.config_arg()])).await;
    let out = out.context("the cluster checks failed; `sudo -u seiji seiji doctor --cluster` shows them again")?;
    say_all(ops, &out);
    Ok(())
}

// ---- seiji node leave ----

/// What `seiji node leave` does with the node's leases and data.
#[derive(Debug, Clone)]
pub struct LeaveArgs {
    /// How long to wait for the node's leases to end.
    pub timeout: Duration,
    /// After `timeout`, end them: stopping the daemon releases them (`server_shutdown`).
    pub force: bool,
    /// Keep the node's copy of the store (`<dataDir>/rqlite`).
    pub keep_data: bool,
}

/// Undoes the join: drains the node and waits for its leases to end (or ends them with
/// `force`), asks the cluster to remove it (`seiji cluster remove` as the daemon: the node's
/// certificates go on the deny list and it leaves Raft), stops and removes the daemon and
/// `rqlited` services, deletes the node's TLS files and, unless `keep_data`, its copy of the
/// store, and takes `cluster` and `store` out of `seiji.json`.
pub async fn leave(ops: &dyn HostOps, layout: &Layout, args: &LeaveArgs) -> Result<()> {
    let mut value =
        read_config(&layout.config_file)?.with_context(|| format!("{} is missing", layout.config_file.display()))?;
    let config = Config::parse(&value.to_string(), config_dir(layout))?;
    let me = config
        .cluster
        .as_ref()
        .context("this host is in no cluster: seiji.json has no cluster section")?
        .node_id
        .clone();
    let remove = strings(&["cluster", "remove", &me, "--config", &layout.config_arg()]);
    let deadline = Instant::now() + args.timeout;
    let mut stopped = false;
    let mut said = false;
    loop {
        match ops.as_daemon(&remove).await {
            Ok(out) => {
                say_all(ops, &out);
                break;
            }
            Err(e) if format!("{e:#}").contains("it is draining now") => {
                if !said {
                    ops.say(&format!(
                        "node {me} drains: waiting up to {}s for its leases to end",
                        args.timeout.as_secs()
                    ));
                    said = true;
                }
                if Instant::now() < deadline {
                    tokio::time::sleep(layout.poll).await;
                    continue;
                }
                if !args.force || stopped {
                    bail!(
                        "node {me} still holds leases after {}s: wait for them to end, or run again with --force to end them",
                        args.timeout.as_secs()
                    );
                }
                ops.say("ending the node's leases: the daemon stops and releases them (server_shutdown)");
                ops.stop(Service::Daemon).await?;
                stopped = true;
            }
            Err(e) => return Err(e.context(format!("removing node {me} from the cluster"))),
        }
    }
    if !stopped {
        ops.stop(Service::Daemon).await?;
    }
    ops.stop(Service::Rqlited).await?;
    if layout.cluster_dir.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(&layout.cluster_dir)
            .with_context(|| format!("deleting {}", layout.cluster_dir.display()))?;
        ops.say(&format!("deleted the node's key and certificates in {}", layout.cluster_dir.display()));
    }
    let replica = config.data_dir.join("rqlite");
    if !args.keep_data && replica.symlink_metadata().is_ok() {
        // Only a directory of the daemon account's: the config is not root's to trust.
        let meta = replica.symlink_metadata()?;
        let owner = ops.daemon_owner()?.map_or(unsafe { libc::geteuid() }, |(uid, _)| uid);
        if !meta.is_dir() || meta.uid() != owner {
            bail!("{} is not a directory of the daemon account; delete it yourself", replica.display());
        }
        std::fs::remove_dir_all(&replica).with_context(|| format!("deleting {}", replica.display()))?;
        ops.say(&format!("deleted the node's copy of the store in {}", replica.display()));
    }
    let object = value.as_object_mut().context("seiji.json is not an object")?;
    object.remove("cluster");
    object.remove("store");
    write_config(&layout.config_file, &value)?;
    ops.say(&format!(
        "node {me} left the cluster; {} has no cluster or store section any more, and its services are removed",
        layout.config_file.display()
    ));
    Ok(())
}

// ---- files ----

fn config_dir(layout: &Layout) -> &Path {
    layout.config_file.parent().unwrap_or(Path::new("/"))
}

/// The config as JSON; `None` when the file is missing.
fn read_config(path: &Path) -> Result<Option<Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let value: Value = serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if !value.is_object() {
        bail!("{} is not a JSON object", path.display());
    }
    Ok(Some(value))
}

fn refuse_in_cluster(config: &Value) -> Result<()> {
    if config.get("cluster").is_some_and(|c| !c.is_null()) {
        bail!(
            "this host is in a cluster already (seiji.json has a cluster section): run `sudo seiji node leave` first"
        );
    }
    Ok(())
}

/// Checks the config and writes it in place, owned by the account that runs the command (root),
/// mode `644`, through a new file and a rename. Returns it parsed.
pub(crate) fn write_config(path: &Path, config: &Value) -> Result<Config> {
    let text = format!("{}\n", serde_json::to_string_pretty(config)?);
    let dir = path.parent().unwrap_or(Path::new("/"));
    let parsed = Config::parse(&text, dir).context("the new seiji.json")?;
    let name = path.file_name().context("the config path names no file")?.to_string_lossy();
    let tmp = dir.join(format!(".{name}.new"));
    let _ = std::fs::remove_file(&tmp);
    write_new(&tmp, &text, 0o644, None)?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(parsed)
}

/// The root commands write into the config's directory as root, so only root may write it:
/// owned by the account that runs the command and not writable by its group or others. The
/// node's directories must not exist yet.
fn check_new_dirs(layout: &Layout, ca: bool) -> Result<()> {
    for dir in [config_dir(layout), layout.cluster_dir.parent().unwrap_or(Path::new("/"))] {
        let meta = std::fs::metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
            bail!("{} must be owned by root and writable only by it: the root commands write there", dir.display());
        }
    }
    let mut dirs = vec![&layout.cluster_dir];
    if ca {
        dirs.push(&layout.ca_dir);
    }
    if let Some(dir) = dirs.into_iter().find(|d| d.symlink_metadata().is_ok()) {
        bail!("{} exists: this host was a node before; run `sudo seiji node leave`, or move it away", dir.display());
    }
    Ok(())
}

/// Creates `dir` with mode `700`, owned by the account that runs the command; fails when it
/// exists.
fn make_private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new().mode(0o700).create(dir).with_context(|| format!("creating {}", dir.display()))
}

/// Gives `dir` to `owner` once its files are written.
fn give_dir(dir: &Path, owner: Option<(u32, u32)>) -> Result<()> {
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::lchown(dir, Some(uid), Some(gid)).with_context(|| format!("chown {}", dir.display()))?;
    }
    Ok(())
}

/// Creates `path` with `mode` (whatever the umask) and `owner`; fails when it exists, a
/// symlink included.
fn write_new(path: &Path, text: &str, mode: u32, owner: Option<(u32, u32)>) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::fchown(&file, Some(uid), Some(gid)).with_context(|| format!("chown {}", path.display()))?;
    }
    file.write_all(text.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    file.sync_all().with_context(|| format!("writing {}", path.display()))
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

fn say_all(ops: &dyn HostOps, text: &str) {
    for line in text.lines() {
        ops.say(line);
    }
}

// ---- addresses and host facts ----

/// The node's `host:port` addresses: `given`, or what `network` finds with `port`. Each must be
/// one this host can listen on now, and all share one port (the node API listens on one).
async fn addresses(ops: &dyn HostOps, network: Network, given: &[String], port: u16) -> Result<Vec<String>> {
    let list: Vec<String> = if given.is_empty() {
        ops.discover(network).await?.iter().map(|h| host_port(h, port)).collect()
    } else {
        given.to_vec()
    };
    if list.is_empty() {
        bail!("no address found on {network:?}: give --advertise host:port");
    }
    let mut ports = Vec::new();
    for addr in &list {
        if !valid_address(addr) {
            bail!("--advertise {addr:?} is not host:port");
        }
        ports.push(addr.rsplit_once(':').map(|(_, p)| p.to_string()));
        TcpListener::bind(addr.as_str())
            .with_context(|| format!("{addr} is not an address this host can listen on now"))?;
    }
    ports.dedup();
    if ports.len() > 1 {
        bail!("the addresses must share one port: the node API listens on one");
    }
    Ok(list)
}

/// The operating system and architecture, for the enrollment. The first heartbeat replaces
/// them with what the daemon reads (Xcode, AXe), which root does not run.
fn host_facts() -> HostFacts {
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    let os = if unsafe { libc::uname(&mut uts) } == 0 {
        let field = |f: &[libc::c_char]| unsafe { CStr::from_ptr(f.as_ptr()) }.to_string_lossy().into_owned();
        format!("{} {}", field(&uts.sysname).to_lowercase(), field(&uts.release))
    } else {
        std::env::consts::OS.to_string()
    };
    HostFacts { os, arch: std::env::consts::ARCH.to_string(), ..HostFacts::default() }
}

/// The IPv4 addresses of this host's interfaces, with the interface names.
fn interface_addresses() -> Vec<(String, Ipv4Addr)> {
    let mut list = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list that is read here and released with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return list;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() && i32::from((*ifa.ifa_addr).sa_family) == libc::AF_INET {
                let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy().into_owned();
                list.push((name, Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))));
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    list
}

// ---- the real host ----

/// The real host: launchd on macOS, systemd on Linux, the daemon account `seiji`.
pub struct SystemOps {
    /// The `rqlited` binary.
    pub rqlited: PathBuf,
}

const LAUNCH_DAEMONS: &str = "/Library/LaunchDaemons";
const SYSTEMD_UNITS: &str = "/etc/systemd/system";
const DAEMON_PLIST: &str = include_str!("../deploy/dev.seiji.daemon.plist");
const DAEMON_UNIT: &str = include_str!("../deploy/seiji.service");
/// The config path the plist and the unit name.
const DEFAULT_CONFIG: &str = "/usr/local/etc/seiji/seiji.json";

impl Service {
    fn label(self) -> &'static str {
        match self {
            Service::Daemon => "dev.seiji.daemon",
            Service::Rqlited => "dev.seiji.rqlited",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Service::Daemon => "seiji.service",
            Service::Rqlited => "seiji-rqlited.service",
        }
    }

    /// Where its launchd plist or systemd unit goes.
    fn file(self) -> PathBuf {
        if cfg!(target_os = "macos") {
            Path::new(LAUNCH_DAEMONS).join(format!("{}.plist", self.label()))
        } else {
            Path::new(SYSTEMD_UNITS).join(self.unit())
        }
    }
}

impl SystemOps {
    /// Runs a service manager command; its error text on a failure.
    async fn run(program: &str, args: &[&str]) -> Result<()> {
        let out = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .with_context(|| format!("running {program}"))?;
        if !out.status.success() {
            bail!("{program} {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Writes a service file (root, `644`) and (re)starts the service.
    async fn install(&self, service: Service, text: &str) -> Result<()> {
        let path = service.file();
        let dir = path.parent().context("a service file's directory")?;
        let tmp = dir.join(format!(".{}.new", path.file_name().unwrap_or_default().to_string_lossy()));
        let _ = std::fs::remove_file(&tmp);
        write_new(&tmp, text, 0o644, None)?;
        std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
        if cfg!(target_os = "macos") {
            let _ = Self::run("/bin/launchctl", &["bootout", &format!("system/{}", service.label())]).await;
            Self::run("/bin/launchctl", &["bootstrap", "system", &path.to_string_lossy()]).await
        } else {
            Self::run("/bin/systemctl", &["daemon-reload"]).await?;
            Self::run("/bin/systemctl", &["enable", service.unit()]).await?;
            Self::run("/bin/systemctl", &["restart", service.unit()]).await
        }
    }

    fn rqlited_service(&self, plan: &RqlitePlan) -> Result<String> {
        let program = self.rqlited.to_string_lossy().into_owned();
        let args = plan.args();
        if let Some(bad) = std::iter::once(&program).chain(&args).find(|a| a.chars().any(char::is_control)) {
            bail!("an rqlited argument holds a control character: {bad:?}");
        }
        if cfg!(target_os = "macos") {
            let log = "/usr/local/var/log/seiji-rqlited.log";
            if Path::new(log).symlink_metadata().is_err() {
                write_new(Path::new(log), "", 0o644, self.daemon_owner()?)?;
            }
            let xml = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let strings: String = std::iter::once(program.as_str())
                .chain(args.iter().map(String::as_str))
                .map(|a| format!("    <string>{}</string>\n", xml(a)))
                .collect();
            Ok(format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Written by seiji cluster init or seiji node join: this node's rqlited, as the daemon account. -->
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>UserName</key>
  <string>{DAEMON_ACCOUNT}</string>
  <key>ProgramArguments</key>
  <array>
{strings}  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
                label = Service::Rqlited.label()
            ))
        } else {
            let exec: Vec<String> = std::iter::once(program.as_str())
                .chain(args.iter().map(String::as_str))
                .map(systemd_quote)
                .collect::<Result<_>>()?;
            let data = plan.data_dir.parent().unwrap_or(&plan.data_dir).to_string_lossy().into_owned();
            Ok(format!(
                "# Written by seiji cluster init or seiji node join: this node's rqlited, as the daemon account.
[Unit]
Description=rqlited: the replicated store of Seiji
Wants=network-online.target
After=network-online.target

[Service]
User={DAEMON_ACCOUNT}
Group={DAEMON_ACCOUNT}
ExecStart={}
Restart=always
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=full
ProtectHome=yes
ReadWritePaths={}
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
",
                exec.join(" "),
                systemd_quote(&data)?
            ))
        }
    }

    async fn tailscale() -> Result<Vec<String>> {
        let candidates = [
            "/usr/bin/tailscale",
            "/usr/local/bin/tailscale",
            "/opt/homebrew/bin/tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ];
        let bin = candidates.iter().find(|p| Path::new(p).is_file()).context("no tailscale CLI on this host")?;
        let run = |args: &'static [&'static str]| async move {
            let out =
                tokio::time::timeout(Duration::from_secs(10), tokio::process::Command::new(bin).args(args).output())
                    .await
                    .context("tailscale did not answer in 10 s")??;
            if !out.status.success() {
                bail!("tailscale {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        };
        let ip = run(&["ip", "-4"]).await?;
        let ip =
            ip.lines().next().map(str::trim).filter(|l| l.parse::<IpAddr>().is_ok()).context("no tailnet address")?;
        let mut found = vec![ip.to_string()];
        if let Ok(status) = run(&["status", "--json"]).await
            && let Ok(status) = serde_json::from_str::<Value>(&status)
            && let Some(name) = status["Self"]["DNSName"].as_str().map(|n| n.trim_end_matches('.'))
            && ca::valid_host(name)
        {
            found.push(name.to_string());
        }
        Ok(found)
    }

    /// The One Client's device address: an address in `100.96.0.0/12` of its interface
    /// (`CloudflareWARP` on Linux, a `utun` on macOS), not the tailnet's.
    async fn mesh() -> Result<Vec<String>> {
        let tailnet = Self::tailscale().await.unwrap_or_default();
        let found: Vec<String> = interface_addresses()
            .into_iter()
            .filter(|(name, ip)| {
                let warp = ip.octets()[0] == 100 && ip.octets()[1] & 0xf0 == 96;
                let interface =
                    if cfg!(target_os = "macos") { name.starts_with("utun") } else { name == "CloudflareWARP" };
                warp && interface
            })
            .map(|(_, ip)| ip.to_string())
            .filter(|ip| !tailnet.contains(ip))
            .collect();
        if found.is_empty() {
            bail!("no Cloudflare One Client address (100.96.0.0/12) on this host");
        }
        Ok(found)
    }

    /// The address of the default route: the source address of a route to a documentation
    /// address (no packet is sent).
    fn lan() -> Result<Vec<String>> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect("192.0.2.1:9").context("no default route")?;
        let ip = socket.local_addr()?.ip();
        if ip.is_loopback() || ip.is_unspecified() {
            bail!("no LAN address");
        }
        Ok(vec![ip.to_string()])
    }
}

/// `s` as one quoted word of a systemd unit (`%` and `$` escaped too). A control character is
/// refused: a newline would end the line and start a directive of its own.
fn systemd_quote(s: &str) -> Result<String> {
    if s.chars().any(char::is_control) {
        bail!("{s:?} holds a control character, which a systemd unit cannot carry");
    }
    Ok(format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$")))
}

/// `deploy/seiji.service` for this node: `--config` names `config`, and `ReadWritePaths=` lists
/// `writable` (the node's TLS directory, where renewal writes, and `dataDir`) instead of the
/// defaults.
fn daemon_unit(config: &Path, writable: &[PathBuf]) -> Result<String> {
    let paths: Vec<String> = writable.iter().map(|p| systemd_quote(&p.to_string_lossy())).collect::<Result<_>>()?;
    let config = systemd_quote(&config.to_string_lossy())?;
    let mut unit = String::new();
    for line in DAEMON_UNIT.lines() {
        if line.starts_with("ReadWritePaths=") {
            unit.push_str(&format!("ReadWritePaths={}", paths.join(" ")));
        } else {
            unit.push_str(&line.replace(DEFAULT_CONFIG, &config));
        }
        unit.push('\n');
    }
    Ok(unit)
}

#[async_trait]
impl HostOps for SystemOps {
    fn say(&self, line: &str) {
        println!("{line}");
    }

    async fn discover(&self, network: Network) -> Result<Vec<String>> {
        match network {
            Network::Tailscale => Self::tailscale().await,
            Network::Mesh => Self::mesh().await,
            Network::Lan => Self::lan(),
            Network::Auto => {
                let mut found = Vec::new();
                for list in [Self::tailscale().await, Self::mesh().await, Self::lan()].into_iter().flatten() {
                    for host in list {
                        if !found.contains(&host) {
                            found.push(host);
                        }
                    }
                }
                if found.is_empty() {
                    bail!("no Tailscale, Mesh or LAN address found: give --advertise host:port");
                }
                Ok(found)
            }
        }
    }

    fn daemon_owner(&self) -> Result<Option<(u32, u32)>> {
        let account = crate::tenant::lookup(DAEMON_ACCOUNT)?
            .with_context(|| format!("no account {DAEMON_ACCOUNT:?}: create the daemon account first (install.md)"))?;
        Ok(Some((account.uid, account.gid)))
    }

    async fn start_rqlited(&self, plan: &RqlitePlan) -> Result<bool> {
        if plan.join.as_ref().is_some_and(Vec::is_empty) {
            bail!(
                "the cluster's store is a SQLite file, not rqlite: a host joins only a cluster whose store is rqlite"
            );
        }
        if !self.rqlited.is_file() {
            bail!("no rqlited at {}: install it, or give --rqlited", self.rqlited.display());
        }
        self.install(Service::Rqlited, &self.rqlited_service(plan)?).await?;
        let addr = host_port(&plan.host, plan.http_port);
        let deadline = Instant::now() + Duration::from_secs(60);
        while tokio::net::TcpStream::connect(&addr).await.is_err() {
            if Instant::now() > deadline {
                bail!("rqlited does not listen on {addr} after 60 s; see its log");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(true)
    }

    async fn start_daemon(&self, config: &Path, writable: &[PathBuf]) -> Result<()> {
        let text = if cfg!(target_os = "macos") {
            DAEMON_PLIST.replace(DEFAULT_CONFIG, &config.to_string_lossy())
        } else {
            daemon_unit(config, writable)?
        };
        self.install(Service::Daemon, &text).await
    }

    async fn stop(&self, service: Service) -> Result<()> {
        let path = service.file();
        if cfg!(target_os = "macos") {
            let _ = Self::run("/bin/launchctl", &["bootout", &format!("system/{}", service.label())]).await;
        } else {
            let _ = Self::run("/bin/systemctl", &["disable", "--now", service.unit()]).await;
        }
        if path.symlink_metadata().is_ok() {
            std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
            if !cfg!(target_os = "macos") {
                Self::run("/bin/systemctl", &["daemon-reload"]).await?;
            }
        }
        Ok(())
    }

    fn provision(&self, os_user: &str) -> Result<()> {
        crate::tenant::provision(os_user).map(|_| ())
    }

    async fn as_daemon(&self, args: &[String]) -> Result<String> {
        let account =
            crate::tenant::lookup(DAEMON_ACCOUNT)?.with_context(|| format!("no account {DAEMON_ACCOUNT:?}"))?;
        let me = std::env::current_exe().context("finding the seiji binary")?;
        // As root, `uid` also drops the supplementary groups.
        let mut cmd = tokio::process::Command::new(&me);
        cmd.args(args)
            .uid(account.uid)
            .gid(account.gid)
            .env_clear()
            .env("HOME", &account.home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("RUST_LOG", "seiji=warn")
            .current_dir("/")
            .stdin(std::process::Stdio::null());
        // A session of its own, without the operator's terminal: the child cannot push input into
        // it (TIOCSTI) for root's shell to run.
        // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
        unsafe {
            cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        let out =
            cmd.output().await.with_context(|| format!("running seiji {} as {DAEMON_ACCOUNT}", args.join(" ")))?;
        if !out.status.success() {
            bail!("seiji {}: {}", args.first().map_or("", String::as_str), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

// ---- seiji doctor --cluster ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

/// One line of `seiji doctor --cluster`.
#[derive(Debug, Clone)]
pub struct Check {
    pub level: Level,
    pub text: String,
}

impl std::fmt::Display for Check {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = match self.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        write!(f, "{tag} {}", self.text)
    }
}

/// `3d`, `5h`, `12m` or `30s`.
fn span(secs: i64) -> String {
    let s = secs.abs();
    match s {
        s if s >= 86400 => format!("{}d", s / 86400),
        s if s >= 3600 => format!("{}h", s / 3600),
        s if s >= 60 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// `ahead by 3s`, `behind by 2s` or `in step`.
fn skew(secs: i64) -> String {
    match secs {
        0 => "in step".into(),
        s if s > 0 => format!("ahead by {}", span(s)),
        s => format!("behind by {}", span(s)),
    }
}

/// The cluster checks of this node, as `seiji doctor --cluster` prints them: its first
/// heartbeat (waiting up to `wait` for it), quorum, every peer on every address over the node
/// API's mutual TLS, certificate expiry, clock skew and version skew.
pub async fn doctor_cluster(config: &Config, store: &Store, wait: Duration) -> Result<Vec<Check>> {
    let node = config.cluster.as_ref().context("seiji.json has no cluster section: this host is a single node")?;
    let mut checks = Vec::new();
    let mut add = |level: Level, text: String| checks.push(Check { level, text });
    let me = &node.node_id;

    let deadline = Instant::now() + wait;
    let row = loop {
        let row = store.nodes().await?.into_iter().find(|n| n.id == *me);
        match row {
            Some(r) if r.started_at > 0 => break Some(r),
            r if Instant::now() >= deadline => break r,
            _ => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    };
    match row {
        Some(r) if r.started_at > 0 => {
            // `lost`: the others ended its leases; `removed`: it is out of the cluster.
            let gone = r.state == LOST || r.state == REMOVED;
            let late = r.heartbeat_age > node.worker_lost_seconds as i64;
            let level = if gone || late { Level::Fail } else { Level::Ok };
            add(level, format!("this node {me}: {}, last heartbeat {} ago", r.state, span(r.heartbeat_age)));
        }
        Some(r) => add(
            Level::Fail,
            format!("this node {me} ({}) has no heartbeat since it enrolled: is `seiji serve` running?", r.state),
        ),
        None => add(Level::Fail, format!("this node {me} is not in the store: is `seiji serve` running?")),
    }

    match store.raft_nodes().await {
        Ok(None) => add(Level::Ok, "store: the SQLite file, no Raft".into()),
        Ok(Some(raft)) => {
            let voters: Vec<_> = raft.iter().filter(|n| n.voter).collect();
            let reachable = voters.iter().filter(|n| n.reachable).count();
            let replicas = raft.len() - voters.len();
            match raft.iter().find(|n| n.leader) {
                Some(leader) if reachable * 2 > voters.len() => add(
                    Level::Ok,
                    format!(
                        "quorum: leader {}, {reachable} of {} voters reachable, {replicas} replica(s)",
                        leader.id,
                        voters.len()
                    ),
                ),
                leader => add(
                    Level::Fail,
                    format!(
                        "no quorum: leader {}, {reachable} of {} voters reachable",
                        leader.map_or("none", |l| l.id.as_str()),
                        voters.len()
                    ),
                ),
            }
            for n in raft.iter().filter(|n| !n.reachable) {
                add(Level::Warn, format!("raft node {} at {} is unreachable", n.id, n.addr));
            }
        }
        Err(e) => add(Level::Fail, format!("store: {e:#}")),
    }
    match store.clock().await {
        Ok(t) => {
            let d = t - now();
            let level = if d.abs() > SKEW_WARN { Level::Warn } else { Level::Ok };
            add(level, format!("clock: the store's clock is {} against this node's", skew(d)));
        }
        Err(e) => add(Level::Fail, format!("reading the store's clock: {e:#}")),
    }

    let nodes = store.nodes().await?;
    let live: Vec<_> = nodes.iter().filter(|n| n.state != REMOVED).collect();
    match &node.node_api {
        None => add(Level::Fail, "this node has no cluster.nodeApi: it cannot reach its peers".into()),
        Some(api) => {
            let client = node_api::Client::new(api)?;
            for peer in live.iter().filter(|n| n.id != *me) {
                let mut answered = false;
                for addr in &peer.advertise {
                    let before = now();
                    match client.ping(&peer.id, addr).await {
                        Ok(ping) => {
                            answered = true;
                            let d = if ping.time > 0 { ping.time - before } else { 0 };
                            let level = if d.abs() > SKEW_WARN { Level::Warn } else { Level::Ok };
                            add(
                                level,
                                format!(
                                    "peer {} at {addr}: mutual TLS, seiji {}, clock {}",
                                    peer.id,
                                    ping.version,
                                    skew(d)
                                ),
                            );
                        }
                        Err(e) => add(Level::Warn, format!("peer {} at {addr}: {e:#}", peer.id)),
                    }
                }
                if !answered {
                    add(Level::Fail, format!("peer {} ({}) answers on none of its addresses", peer.id, peer.state));
                }
            }
            let own = std::fs::read_to_string(&api.cert_file)
                .with_context(|| format!("reading {}", api.cert_file.display()))
                .and_then(|pem| ca::not_after(&pem));
            match own {
                Ok(not_after) => add(
                    expiry(not_after - now()),
                    format!("this node's certificate expires in {}", span(not_after - now())),
                ),
                Err(e) => add(Level::Fail, format!("this node's certificate: {e:#}")),
            }
        }
    }
    for (id, not_after) in store.cert_expiries().await? {
        if id == *me || !live.iter().any(|n| n.id == id) {
            continue;
        }
        let left = not_after - now();
        let text = if left < 0 {
            format!("node {id}: its newest certificate expired {} ago", span(left))
        } else {
            format!("node {id}: its newest certificate expires in {}", span(left))
        };
        add(expiry(left), text);
    }

    let mut commits: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for n in live.iter().filter(|n| !n.commit.is_empty()) {
        commits.entry(n.commit.get(..12).unwrap_or(&n.commit)).or_default().push(&n.id);
    }
    match commits.len() {
        0 | 1 => add(Level::Ok, format!("version: every node runs {}", commits.keys().next().copied().unwrap_or("-"))),
        _ => {
            let list: Vec<String> = commits.iter().map(|(c, ids)| format!("{c} on {}", ids.join(","))).collect();
            add(Level::Warn, format!("version skew: {}", list.join("; ")))
        }
    }
    Ok(checks)
}

/// A certificate with `left` seconds: expired fails; less than the renewal margin warns (the
/// renewal should have run).
fn expiry(left: i64) -> Level {
    if left <= 0 {
        Level::Fail
    } else if left < join::RENEW_BEFORE.as_secs() as i64 {
        Level::Warn
    } else {
        Level::Ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(prefix: &str, seats: i64) -> Config {
        let text = json!({
            "seats": seats,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": { "monthlyMinutes": 1, "maxConcurrent": 1, "maxLeaseMinutes": 1, "idleMinutes": 1 },
            "isolation": { "mode": "shared", "userPrefix": prefix }
        });
        Config::parse(&text.to_string(), Path::new("/")).unwrap()
    }

    fn user(name: &str, os_user: Option<&str>) -> join::TenantUser {
        join::TenantUser { name: name.into(), os_user: os_user.map(str::to_string) }
    }

    #[test]
    fn tenant_accounts_are_only_those_this_host_would_make() {
        let c = config("seiji-", 3);
        let ok = [user("alice", Some("seiji-alice")), user("bob", None)];
        assert_eq!(tenant_accounts(&c, &ok).unwrap(), ["seiji-alice"]);
        for bad in [user("alice", Some("root")), user("alice", Some("seiji-bob")), user("Alice", Some("seiji-Alice"))] {
            assert!(tenant_accounts(&c, std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        // More users than this host's seats is fine; only an absurd count is refused.
        let crowd: Vec<_> = (0..4).map(|i| user(&format!("u{i}"), None)).collect();
        assert!(tenant_accounts(&c, &crowd).unwrap().is_empty());
        let flood: Vec<_> = (0..=MAX_JOIN_USERS).map(|i| user(&format!("u{i}"), None)).collect();
        let err = tenant_accounts(&c, &flood).unwrap_err().to_string();
        assert!(err.contains("more than 10000"), "{err}");
    }

    #[test]
    fn raft_join_addresses_are_host_and_port() {
        check_raft_join(&["10.0.0.1:4002".into(), "control-1.example.internal:4002".into(), "[fd7a::1]:4002".into()])
            .unwrap();
        for bad in ["10.0.0.1", "host:4002\nExecStartPre=/bin/sh", "a b:4002", "*.example.com:4002", ":4002"] {
            assert!(check_raft_join(&[bad.into()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_systemd_word_cannot_carry_a_control_character() {
        assert_eq!(systemd_quote(r#"a "b" 100% $x\y"#).unwrap(), r#""a \"b\" 100%% $$x\\y""#);
        for bad in ["a\nExecStartPre=/bin/sh", "a\rb", "a\0b", "a\tb"] {
            assert!(systemd_quote(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_daemon_unit_writes_where_the_layout_says() {
        let unit = daemon_unit(
            Path::new("/etc/x/seiji.json"),
            &[PathBuf::from("/etc/x/cluster"), PathBuf::from("/srv/seiji data")],
        )
        .unwrap();
        let lines: Vec<&str> = unit.lines().filter(|l| l.starts_with("ReadWritePaths=")).collect();
        assert_eq!(lines, [r#"ReadWritePaths="/etc/x/cluster" "/srv/seiji data""#]);
        assert!(unit.contains(r#"--config "/etc/x/seiji.json""#), "{unit}");
        assert!(daemon_unit(Path::new("/etc/x/seiji.json"), &[PathBuf::from("/a\nb")]).is_err());
    }
}
