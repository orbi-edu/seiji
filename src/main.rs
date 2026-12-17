use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use reqwest::Method;
use seiji::admin::{
    self, Backups, Done, JoinTokens, Model, Models, NewJoinToken, NewToken, Nodes, QuotaChange, RolloutChange,
    Rollouts, TokenRequest, Usage, Users,
};
use seiji::client::AdminApi;
use seiji::cluster::{self, ACTIVE, DRAINING, LOST, PENDING, REMOVED};
use seiji::config::{Config, Platform, Role, StoreKind};
use seiji::devices::{Capture, DeviceCtx, Devices, HostDevices};
use seiji::exec::{CmdSpec, Runner};
use seiji::pool::{Pool, account_for, free_console_port};
use seiji::store::Store;
use seiji::{http, node_api, tenant};

#[derive(Parser)]
#[command(
    name = "seiji",
    version = env!("SEIJI_VERSION"),
    about = "Budgeted iOS simulator / Android emulator pool for AI agents (MCP + Maestro)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct ConfigArg {
    /// Path to seiji.json. Accepted before or after the subcommand.
    #[arg(long, short, global = true, env = "SEIJI_CONFIG", default_value = "/usr/local/etc/seiji/seiji.json")]
    config: PathBuf,
}

#[derive(Args)]
struct RemoteArg {
    /// Act through the admin API of the server `seiji login` signed in to, with its token,
    /// instead of on the store of this host's config. Accepted before or after the subcommand.
    #[arg(long, global = true)]
    remote: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the MCP server.
    Serve(ConfigArg),
    /// Manage users (seats, tokens, quotas).
    User {
        #[command(flatten)]
        config: ConfigArg,
        #[command(flatten)]
        remote: RemoteArg,
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Device-minutes per user for a month.
    Usage {
        #[command(flatten)]
        config: ConfigArg,
        #[command(flatten)]
        remote: RemoteArg,
        /// YYYY-MM (UTC); current month by default.
        #[arg(long)]
        month: Option<String>,
    },
    /// Tenant accounts (os_user isolation). Run with sudo.
    Tenant {
        #[command(subcommand)]
        cmd: TenantCmd,
    },
    /// Check this host: boot, inspect and delete a throwaway device as a user, end to end;
    /// with `--cluster`, the node in its cluster.
    Doctor {
        #[command(flatten)]
        config: ConfigArg,
        /// The user whose account boots the device; leave it out with `--cluster` alone.
        user: Option<String>,
        #[arg(long, value_parser = ["ios", "android"], default_value = "ios")]
        platform: String,
        /// Check the cluster: quorum, every peer on every address over mutual TLS, certificate
        /// expiry, clock skew, version skew.
        #[arg(long)]
        cluster: bool,
        /// With `--cluster`: wait up to this many seconds for this node's first heartbeat.
        #[arg(long, value_name = "SECONDS", default_value_t = 0)]
        wait: u64,
    },
    /// The cluster: its replicated store.
    Cluster {
        #[command(flatten)]
        config: ConfigArg,
        #[command(flatten)]
        remote: RemoteArg,
        #[command(subcommand)]
        cmd: ClusterCmd,
    },
    /// [root] This host as a node of a cluster: join one, or leave it. Run with sudo.
    Node {
        #[command(flatten)]
        config: ConfigArg,
        #[command(subcommand)]
        cmd: NodeCmd,
    },
    /// Client: sign in to a Seiji server (the token is read from stdin and kept in the keychain).
    Login {
        /// Server URL, e.g. https://seiji.example.com
        #[arg(long)]
        url: String,
    },
    /// Client: forget the stored token.
    Logout,
    /// Client: the stored credential.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Client: let your device reach a port on this machine (Metro, a dev server) until Ctrl-C.
    Forward(ForwardCli),
    /// Client: bring this CLI and the Tern plugin to the commit the server runs.
    Update {
        /// Only report what is current or outdated; change nothing.
        #[arg(long)]
        check: bool,
        /// Print one JSON object (or `{"error":{"code","message"}}` and exit 1), for Tern's plugin.
        #[arg(long)]
        json: bool,
        /// The Tern plugin's directory, to update it as well.
        #[arg(long, value_name = "DIR")]
        tern_plugin: Option<PathBuf>,
    },
    /// Release manifests: check one, or print this build's schema range.
    Release {
        #[command(subcommand)]
        cmd: ReleaseCmd,
    },
    /// [root] Install a newer signed release on this host: one check per run. launchd or
    /// systemd run it as root; it reads only its own root-owned config.
    Updater {
        /// The updater's config. It must be owned by root, and so must its directory.
        #[arg(long, value_name = "FILE", default_value = seiji::updater::CONFIG_PATH)]
        config: PathBuf,
    },
    /// [root helper] Run a command as a tenant account inside its launchd domain.
    #[command(hide = true)]
    ExecAs(ExecArgsCli),
    #[command(hide = true)]
    ExecDrop(ExecArgsCli),
    /// [root helper] Signal a tenant's process group.
    #[command(hide = true)]
    KillAs { user: String, pgid: i32, signal: i32 },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Print the token (`--json`: url, token and user, for Tern's plugin).
    Print {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ReleaseCmd {
    /// Check a release manifest against its minisign signature and a public key.
    Verify {
        /// The manifest, release-manifest.json.
        manifest: PathBuf,
        /// Its signature, release-manifest.json.minisig.
        signature: PathBuf,
        /// The public key: a minisign .pub file, or its base64 key line. Default: the key this
        /// build pins.
        #[arg(long, value_name = "FILE|BASE64")]
        key: Option<String>,
        /// Refuse a release older than this version.
        #[arg(long, value_name = "VERSION")]
        current: Option<semver::Version>,
        /// Require a `seiji` artifact for this target, and print the target's artifacts.
        #[arg(long)]
        target: Option<String>,
    },
    /// Print the database schema range of this build as JSON.
    Schema,
}

#[derive(Args)]
struct ForwardCli {
    /// The local port the device should reach (Metro's is 8081).
    #[arg(default_value_t = 8081)]
    port: u16,
    /// The lease; the only device you hold by default.
    #[arg(long)]
    lease: Option<String>,
    /// Then open the tunnel in Expo Go (`exp://…`).
    #[arg(long, group = "point")]
    expo_go: bool,
    /// Then open the tunnel in an Expo development build with this URL scheme.
    #[arg(long, value_name = "SCHEME", group = "point")]
    dev_client: Option<String>,
    /// Then point a React Native debug build at the tunnel (`RCT_jsLocation`) and relaunch it;
    /// the app installed last when no bundle id is given.
    #[arg(long, value_name = "BUNDLE_ID", num_args = 0..=1, default_missing_value = "", group = "point")]
    react_native: Option<String>,
}

#[derive(Args)]
struct ExecArgsCli {
    user: String,
    #[arg(long)]
    pidfile: Option<PathBuf>,
    #[arg(long)]
    cwd: Option<PathBuf>,
    #[arg(long)]
    env: Vec<String>,
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

impl From<ExecArgsCli> for tenant::ExecArgs {
    fn from(a: ExecArgsCli) -> Self {
        Self { user: a.user, pidfile: a.pidfile, cwd: a.cwd, env: a.env, command: a.command }
    }
}

#[derive(Args, Default)]
struct QuotaFlags {
    /// Device-minutes per calendar month.
    #[arg(long)]
    monthly_minutes: Option<i64>,
    /// Unlimited monthly budget (true or false). Omission preserves the current value.
    #[arg(long)]
    monthly_unlimited: Option<bool>,
    /// Devices held at the same time.
    #[arg(long)]
    max_concurrent: Option<i64>,
    /// Longest single lease.
    #[arg(long)]
    max_lease_minutes: Option<i64>,
    /// Release after this long without a tool call.
    #[arg(long)]
    idle_minutes: Option<i64>,
    /// Builds kept at the same time, or `default` to follow `maxBuildsPerUser`.
    #[arg(long, value_name = "N|default", value_parser = parse_max_builds)]
    max_builds: Option<MaxBuilds>,
}

/// `--max-builds`: a number, or `default` (no limit of its own).
#[derive(Clone, Copy)]
struct MaxBuilds(Option<i64>);

fn parse_max_builds(s: &str) -> Result<MaxBuilds, String> {
    if s == "default" {
        return Ok(MaxBuilds(None));
    }
    s.parse().map(|n| MaxBuilds(Some(n))).map_err(|_| format!("{s:?} is not a number or `default`"))
}

impl QuotaFlags {
    fn change(&self) -> QuotaChange {
        QuotaChange {
            monthly_minutes: self.monthly_minutes,
            monthly_unlimited: self.monthly_unlimited,
            max_concurrent: self.max_concurrent,
            max_lease_minutes: self.max_lease_minutes,
            idle_minutes: self.idle_minutes,
            max_builds: self.max_builds.map(|m| m.0),
        }
    }
}

#[derive(Subcommand)]
enum UserCmd {
    /// Add a user and print its token (shown once).
    Add {
        name: String,
        #[command(flatten)]
        quota: QuotaFlags,
    },
    List,
    /// Change a user's quota.
    Set {
        name: String,
        #[command(flatten)]
        quota: QuotaFlags,
    },
    /// Block new devices; the reaper releases the ones held.
    Disable {
        name: String,
    },
    Enable {
        name: String,
    },
    RotateToken {
        name: String,
    },
    Remove {
        name: String,
    },
}

#[derive(Subcommand)]
enum TenantCmd {
    /// Create the tenant account `<prefix><name>` (hidden on macOS) in the seiji-tenants group.
    Provision {
        #[command(flatten)]
        config: ConfigArg,
        name: String,
    },
}

#[derive(Subcommand)]
enum ClusterCmd {
    /// [root] Start a cluster on this host, its first node: the cluster CA, this node's
    /// certificate, rqlited as the only voter, the config, the services, and the first admin
    /// user (its token is shown once). Run with sudo.
    Init {
        /// What this node does: `control` runs no devices.
        #[arg(long, value_parser = ["control", "device"])]
        role: String,
        #[command(flatten)]
        node: NodeFlags,
        /// The first admin user, added to `adminUsers`; its token is shown once.
        #[arg(long, default_value = "admin")]
        admin: String,
    },
    /// The control node in a container (the image's command): the first start on an empty
    /// volume runs `cluster init` with the CA from secret files; every start then runs rqlited
    /// and `seiji serve` as children until SIGTERM. The first admin's token is not shown: get
    /// one with `seiji user rotate-token admin` in the container. With `--import`, the first
    /// start loads a single host's database instead of adding the first admin.
    RunControl {
        /// The node id, and rqlite's; from the host name (a pod's name) by default.
        #[arg(long, env = "SEIJI_NODE_ID")]
        node_id: Option<String>,
        /// `host:port` that other nodes reach the node API on, comma-separated or repeated. The
        /// first host is rqlite's too, and must resolve in the container.
        #[arg(long, env = "SEIJI_ADVERTISE", value_name = "HOST:PORT", value_delimiter = ',')]
        advertise: Vec<String>,
        /// The cluster CA's files, named as `seiji cluster ca init` names them, without the root
        /// CA's key.
        #[arg(long, env = "SEIJI_CA_DIR", value_name = "DIR", default_value = "/run/secrets/seiji-ca")]
        ca_dir: PathBuf,
        /// The seiji.json to start from on the first start (no cluster, store or platforms).
        #[arg(long, env = "SEIJI_BASE_CONFIG", value_name = "FILE")]
        base_config: Option<PathBuf>,
        /// The first admin user, added to `adminUsers`. Not used with `--import`.
        #[arg(long, default_value = "admin")]
        admin: String,
        /// The rqlited binary.
        #[arg(long, value_name = "FILE", default_value = "/usr/local/bin/rqlited")]
        rqlited: PathBuf,
        /// A backup to load into a new rqlite, on a volume whose config has a cluster section
        /// but whose `<dataDir>/rqlite` is empty or missing: a key in the bucket of `storage`,
        /// or a file in the container. Refused once the node has Raft state; remove it then.
        #[arg(long, env = "SEIJI_RESTORE", value_name = "KEY|FILE")]
        restore: Option<String>,
        /// The backup's SHA-256; by default the one in the `.sha256` file beside it.
        #[arg(long, env = "SEIJI_RESTORE_SHA256", value_name = "HEX", requires = "restore")]
        sha256: Option<String>,
        /// A single host's `seiji.db`, on the volume, to load into the new store at the first
        /// start instead of adding the first admin: its users keep their tokens. Refused on a
        /// later start; remove it then.
        #[arg(long, env = "SEIJI_IMPORT", value_name = "FILE", requires = "import_node", conflicts_with = "restore")]
        import: Option<PathBuf>,
        /// The node id that the single host joins with later (`seiji node join --node-id`): its
        /// leases and builds go to that node, whose disk holds their files.
        #[arg(long, env = "SEIJI_IMPORT_NODE", value_name = "ID", requires = "import")]
        import_node: Option<String>,
    },
    /// Load a single host's SQLite database into the empty rqlite that `store` names.
    Import {
        /// The SQLite file, `<dataDir>/seiji.db` of the host.
        db: PathBuf,
        /// The node that the single host's leases and builds go to: the node id it runs or joins
        /// with. By default this node's, `cluster.nodeId`.
        #[arg(long, value_name = "ID")]
        node: Option<String>,
    },
    /// Backups of the store in the bucket of `storage`.
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },
    /// Load a backup of the store into an empty store: an rqlite with no table, or a new
    /// SQLite file. Run as the daemon account, with every node stopped.
    Restore {
        /// The backup: a file on this host, or a key in the bucket of `storage`.
        source: String,
        /// The empty store: an rqlite URL (`http://` or `https://`, with the TLS files of
        /// `store`), or the path of a new SQLite file.
        #[arg(long, value_name = "URL|PATH")]
        into: String,
        /// The backup's SHA-256, from `seiji cluster backup list`; by default the one in the
        /// `.sha256` file beside it.
        #[arg(long, value_name = "HEX")]
        sha256: Option<String>,
    },
    /// The nodes: role, state, devices in use, commit, heartbeat age, models.
    Nodes,
    /// The store, its schema version, the nodes, the model catalog and the newest rollout.
    Status,
    /// Stop new leases on a node; its leases run to their end.
    Drain { node: String },
    /// Let a drained node take new leases again.
    Undrain { node: String },
    /// The model catalog; without a subcommand, the list.
    Models {
        #[command(subcommand)]
        cmd: Option<ModelsCmd>,
    },
    /// The cluster CA.
    Ca {
        #[command(subcommand)]
        cmd: CaCmd,
    },
    /// Join tokens: a new host joins the cluster with one (`seiji node join`).
    Token {
        #[command(subcommand)]
        cmd: JoinTokenCmd,
    },
    /// Let a pending node take leases.
    Approve { node: String },
    /// Remove a node: revoke its certificates and take it out of Raft. A node that still holds
    /// leases is drained, and the removal waits until they end.
    Remove { node: String },
    /// The rollout of a new release over the nodes, one at a time.
    Update {
        #[command(subcommand)]
        cmd: UpdateCmd,
    },
    /// Sign a store certificate for a node without the store, on a host that holds the store CA:
    /// the way out of a cluster whose store certificates expired. Run as the daemon account.
    StoreCert {
        node: String,
        /// The node's certificate request (`openssl req -new -key store-key.pem -subj /CN=<node>`).
        #[arg(long, value_name = "FILE", conflicts_with = "key")]
        csr: Option<PathBuf>,
        /// The node's store key, when it is on this host (this node's own `store.keyFile`).
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// How long the certificate lasts.
        #[arg(long, default_value_t = seiji::ca::STORE_DAYS)]
        days: i64,
        /// The node's `host:port` addresses; by default those this host last read from the store.
        #[arg(long, value_name = "HOST:PORT")]
        advertise: Vec<String>,
        /// Write the certificate there (mode 644) instead of printing it.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// Take a backup now, whatever the hour.
    Now,
    /// The backups, the newest first: key, node, state, size, SHA-256.
    List,
}

#[derive(Subcommand)]
enum UpdateCmd {
    /// Every rollout, the newest first: its state, whose turn it is, the order and the reason.
    Status,
    /// Start a rollout that waits for approval (`cluster.updates.mode` `approve`).
    Approve { version: String },
    /// Pause a running rollout: no node takes a new turn.
    Pause { version: String },
    /// Resume a paused rollout: the node at its position takes its turn again.
    Resume { version: String },
    /// Abort a rollout: no node updates to its release any more.
    Abort { version: String },
}

/// How `cluster init` and `node join` name and reach the node.
#[derive(Args)]
struct NodeFlags {
    /// The node id; from the host name by default.
    #[arg(long)]
    node_id: Option<String>,
    /// Where to find the node's addresses when no `--advertise` is given.
    #[arg(long, value_parser = ["auto", "tailscale", "mesh", "lan"], default_value = "auto")]
    network: String,
    /// `host:port` that other nodes reach this node's API on; repeat it for more. It wins over
    /// `--network`.
    #[arg(long, value_name = "HOST:PORT")]
    advertise: Vec<String>,
    /// The node's labels, `name=value`, comma-separated or repeated.
    #[arg(long, value_name = "NAME=VALUE", value_delimiter = ',', value_parser = parse_label)]
    labels: Vec<(String, String)>,
    /// The rqlited binary to install as a service.
    #[arg(long, value_name = "FILE", default_value = "/usr/local/bin/rqlited")]
    rqlited: PathBuf,
}

#[derive(Subcommand)]
// Parsed once at start: the size of a variant does not matter.
#[allow(clippy::large_enum_variant)]
enum NodeCmd {
    /// [root] Join a cluster with a join token: the command that `seiji cluster token create`
    /// prints.
    Join {
        /// The control node's enrollment URL.
        url: String,
        /// The control node's id; its certificate must name it.
        #[arg(long)]
        control: String,
        /// `-` reads the token from stdin, or a file of mode 600. Never the token itself.
        #[arg(long)]
        token: String,
        /// The pin of the cluster's root CA, `sha256:<hex>`.
        #[arg(long, value_name = "sha256:HEX")]
        ca: String,
        #[command(flatten)]
        node: NodeFlags,
    },
    /// [root] Leave the cluster: drain, wait for the leases to end, be removed from the
    /// cluster, stop and remove the services, delete the node's files.
    Leave {
        /// How long to wait for the node's leases to end, in seconds.
        #[arg(long, value_name = "SECONDS", default_value_t = 600)]
        timeout: u64,
        /// After the timeout, end the leases that are left (`server_shutdown`).
        #[arg(long)]
        force: bool,
        /// Keep the node's copy of the store (`<dataDir>/rqlite`).
        #[arg(long)]
        keep_data: bool,
    },
}

#[derive(Subcommand)]
enum JoinTokenCmd {
    /// Make a join token and print the join command, once.
    Create {
        /// What the node does.
        #[arg(long, value_parser = ["device", "control"], default_value = "device")]
        role: String,
        /// Join Raft as a read-only replica instead of a voter.
        #[arg(long)]
        replica: bool,
        /// The node's labels, `name=value`, comma-separated or repeated.
        #[arg(long, value_name = "NAME=VALUE", value_delimiter = ',', value_parser = parse_label)]
        labels: Vec<(String, String)>,
        /// How long the token works: a number with s, m, h or d.
        #[arg(long, value_name = "DURATION", default_value = "1h", value_parser = parse_ttl)]
        ttl: i64,
        /// How many hosts may join with it.
        #[arg(long, default_value_t = 1)]
        uses: i64,
        /// The node waits as `pending` until `seiji cluster approve`.
        #[arg(long)]
        approve: bool,
    },
    /// The join tokens, without secrets.
    List,
    /// Revoke a join token, by its id or the whole token.
    Revoke { id: String },
}

fn parse_label(s: &str) -> Result<(String, String), String> {
    match s.split_once('=') {
        Some((k, v)) if !k.is_empty() => Ok((k.to_string(), v.to_string())),
        _ => Err(format!("{s:?} is not name=value")),
    }
}

/// `30m`, `1h`, `7d`: seconds.
fn parse_ttl(s: &str) -> Result<i64, String> {
    let unit = match s.chars().last() {
        Some('s') => 1,
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86400,
        _ => return Err(format!("{s:?} is not a number with s, m, h or d")),
    };
    s[..s.len() - 1].parse::<i64>().map(|n| n * unit).map_err(|_| format!("{s:?} is not a number with s, m, h or d"))
}

#[derive(Subcommand)]
enum CaCmd {
    /// Make a new cluster CA: an offline root and the enrollment CA under it. Never overwrites.
    Init {
        /// The directory for the four PEM files; created with mode 700 when missing.
        #[arg(long)]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum ModelsCmd {
    /// Add a model to the catalog, or change it.
    Set {
        name: String,
        #[arg(long, value_parser = ["ios", "android"])]
        platform: String,
        /// iOS: the simulator device type, e.g. `com.apple.CoreSimulator.SimDeviceType.iPhone-16`.
        #[arg(long)]
        device_type: Option<String>,
        /// iOS: the simulator runtime, e.g. `com.apple.CoreSimulator.SimRuntime.iOS-18-5`.
        #[arg(long)]
        runtime: Option<String>,
        /// Android: the AVD's name under `android.avdHome`.
        #[arg(long)]
        avd: Option<String>,
    },
    /// Remove a model from the catalog.
    Remove { name: String },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !matches!(cli.cmd, Cmd::ExecAs(_) | Cmd::ExecDrop(_) | Cmd::KillAs { .. }) {
        // The database, builds and logs are the daemon's alone; Runner opens `run/` explicitly.
        unsafe { libc::umask(0o077) };
    }
    match cli.cmd {
        // Root helpers: never read the (daemon-writable) config.
        Cmd::ExecAs(a) => tenant::exec_as(a.into()),
        Cmd::ExecDrop(a) => tenant::exec_drop(a.into()),
        Cmd::KillAs { user, pgid, signal } => tenant::kill_as(&user, pgid, signal),
        Cmd::Tenant { cmd: TenantCmd::Provision { config, name } } => {
            admin::valid_name(&name)?;
            let config = Config::load(&config.config)?;
            let account = tenant::provision(&admin::os_user_for(&config, &name))?;
            println!(
                "{} account {} ready (uid {}, home {})",
                tenant::OS_NAME,
                account.name,
                account.uid,
                account.home.display()
            );
            println!("next: seiji user add {name}");
            Ok(())
        }
        Cmd::User { config, remote, cmd } => {
            runtime()?.block_on(async { user_cmd(&Target::open(&config, &remote).await?, cmd).await })
        }
        Cmd::Usage { config, remote, month } => {
            runtime()?.block_on(async { usage(&Target::open(&config, &remote).await?, month.as_deref()).await })
        }
        Cmd::Serve(config) => runtime()?.block_on(serve(Config::load(&config.config)?)),
        Cmd::Doctor { config, user, platform, cluster, wait } => {
            if user.is_none() && !cluster {
                bail!("give the user to check, --cluster, or both");
            }
            let config = Config::load(&config.config)?;
            let platform = Platform::parse(&platform)?;
            runtime()?.block_on(async {
                init_tracing();
                if let Some(user) = user {
                    doctor(config.clone(), &user, platform).await?;
                }
                if cluster {
                    doctor_cluster(&config, Duration::from_secs(wait)).await?;
                }
                Ok(())
            })
        }
        Cmd::Cluster { config, remote, cmd } => runtime()?.block_on(cluster_cmd(&config, &remote, cmd)),
        Cmd::Node { config, cmd: NodeCmd::Join { url, control, token, ca, node } } => {
            // The token's refusal on the command line comes first, root or not.
            let token = seiji::join::read_token(&token)?;
            seiji::host::require_root("node join")?;
            let args = seiji::host::JoinArgs {
                url,
                control,
                token,
                ca_pin: ca,
                node_id: node.node_id,
                network: seiji::host::Network::parse(&node.network)?,
                advertise: node.advertise,
                labels: node.labels.into_iter().collect(),
            };
            let ops = seiji::host::SystemOps { rqlited: node.rqlited };
            let layout = seiji::host::Layout::for_config(&config.config);
            runtime()?.block_on(seiji::host::join(&ops, &layout, &args))
        }
        Cmd::Node { config, cmd: NodeCmd::Leave { timeout, force, keep_data } } => {
            seiji::host::require_root("node leave")?;
            let args = seiji::host::LeaveArgs { timeout: Duration::from_secs(timeout), force, keep_data };
            let ops = seiji::host::SystemOps { rqlited: PathBuf::new() };
            let layout = seiji::host::Layout::for_config(&config.config);
            runtime()?.block_on(seiji::host::leave(&ops, &layout, &args))
        }
        Cmd::Login { url } => runtime()?.block_on(seiji::client::login(&url)),
        Cmd::Logout => seiji::client::logout(),
        Cmd::Token { cmd: TokenCmd::Print { json } } => seiji::client::token_print(json),
        Cmd::Update { check, json, tern_plugin } => {
            runtime()?.block_on(seiji::client::update(check, json, tern_plugin.as_deref()))
        }
        Cmd::Forward(f) => {
            use seiji::client::Point;
            let point = if f.expo_go {
                Some(Point::ExpoGo)
            } else if let Some(scheme) = f.dev_client {
                Some(Point::DevClient(scheme))
            } else {
                f.react_native.map(|b| Point::ReactNative(Some(b).filter(|b| !b.is_empty())))
            };
            runtime()?.block_on(seiji::client::forward(f.port, f.lease, point))
        }
        Cmd::Release { cmd: ReleaseCmd::Verify { manifest, signature, key, current, target } } => {
            release_verify(&manifest, &signature, key.as_deref(), current.as_ref(), target.as_deref())
        }
        Cmd::Release { cmd: ReleaseCmd::Schema } => {
            println!("{}", serde_json::to_string(&seiji::release::Schema::current())?);
            Ok(())
        }
        // Root: reads only its own root-owned config, never seiji.json.
        Cmd::Updater { config } => runtime()?.block_on(seiji::updater::main(&config)),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread().enable_all().build()?)
}

fn release_verify(
    manifest: &std::path::Path,
    signature: &std::path::Path,
    key: Option<&str>,
    current: Option<&semver::Version>,
    target: Option<&str>,
) -> Result<()> {
    use seiji::release;
    let key = match key {
        None => release::pinned_key()?,
        Some(k) if std::path::Path::new(k).is_file() => {
            release::parse_key(&std::fs::read_to_string(k).with_context(|| format!("reading {k}"))?)
                .with_context(|| format!("reading the key {k}"))?
        }
        Some(k) => release::parse_key(k).context("--key is neither a file nor a base64 key")?,
    };
    let bytes = std::fs::read(manifest).with_context(|| format!("reading {}", manifest.display()))?;
    let sig = std::fs::read_to_string(signature).with_context(|| format!("reading {}", signature.display()))?;
    let verified = release::verify(&bytes, &sig, &key, current)
        .with_context(|| format!("{} is not a valid release", manifest.display()))?;
    let m = &verified.manifest;
    println!("verified seiji {} ({}, commit {})", verified.version, m.channel, m.commit);
    if let Some(target) = target {
        verified.artifact("seiji", target)?;
        for a in m.artifacts.iter().filter(|a| a.target == target) {
            println!("{} {} {} bytes sha256 {}", a.name, a.url, a.bytes, a.sha256);
        }
    }
    Ok(())
}

/// Where `seiji user`, `seiji usage` and `seiji cluster nodes|drain|undrain|models` act: the
/// store of this host's config, or the admin API of the server signed in to (`--remote`).
enum Target {
    Local { config: Box<Config>, store: Store },
    Remote(AdminApi),
}

impl Target {
    async fn open(config: &ConfigArg, remote: &RemoteArg) -> Result<Self> {
        if remote.remote {
            return Ok(Target::Remote(AdminApi::signed_in()?));
        }
        let config = Config::load(&config.config)?;
        let store = Store::open(&config).await?;
        Ok(Target::Local { config: Box::new(config), store })
    }
}

/// A path segment of an admin API route.
fn seg(s: &str) -> String {
    seiji::client::percent_encode(s)
}

async fn user_cmd(at: &Target, cmd: UserCmd) -> Result<()> {
    let done: Done = match (at, cmd) {
        (at, UserCmd::Add { name, quota }) => {
            let added: NewToken = match at {
                Target::Local { config, store } => admin::add_user(config, store, &name, &quota.change()).await?,
                Target::Remote(api) => {
                    let body = serde_json::json!({ "name": name, "quota": quota.change() });
                    api.call(Method::POST, "/v1/admin/users", Some(body)).await?
                }
            };
            println!("user {} added", added.user);
            println!("token (shown once): {}", added.token);
            return Ok(());
        }
        (at, UserCmd::List) => {
            let list: Users = match at {
                Target::Local { config, store } => admin::users(config, store).await?,
                Target::Remote(api) => api.call(Method::GET, "/v1/admin/users", None).await?,
            };
            print_users(&list);
            return Ok(());
        }
        (at, UserCmd::RotateToken { name }) => {
            let new: NewToken = match at {
                Target::Local { store, .. } => admin::rotate_token(store, &name).await?,
                Target::Remote(api) => {
                    api.call(Method::POST, &format!("/v1/admin/users/{}/token", seg(&name)), None).await?
                }
            };
            println!("new token for {} (shown once): {}", new.user, new.token);
            return Ok(());
        }
        (Target::Local { store, .. }, UserCmd::Set { name, quota }) => {
            admin::set_quota(store, &name, &quota.change()).await?
        }
        (Target::Local { store, .. }, UserCmd::Disable { name }) => admin::set_disabled(store, &name, true).await?,
        (Target::Local { store, .. }, UserCmd::Enable { name }) => admin::set_disabled(store, &name, false).await?,
        (Target::Local { config, store }, UserCmd::Remove { name }) => admin::remove_user(config, store, &name).await?,
        (Target::Remote(api), UserCmd::Set { name, quota }) => {
            let body = serde_json::to_value(quota.change())?;
            api.call(Method::PUT, &format!("/v1/admin/users/{}/quota", seg(&name)), Some(body)).await?
        }
        (Target::Remote(api), UserCmd::Disable { name }) => {
            api.call(Method::POST, &format!("/v1/admin/users/{}/disable", seg(&name)), None).await?
        }
        (Target::Remote(api), UserCmd::Enable { name }) => {
            api.call(Method::POST, &format!("/v1/admin/users/{}/enable", seg(&name)), None).await?
        }
        (Target::Remote(api), UserCmd::Remove { name }) => {
            api.call(Method::DELETE, &format!("/v1/admin/users/{}", seg(&name)), None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

fn print_users(list: &Users) {
    println!(
        "{:<16} {:<20} {:>10} {:>5} {:>9} {:>6} {:>6}  status",
        "name", "os account", "min/mo", "conc", "lease-min", "idle", "builds"
    );
    for u in &list.users {
        let budget = if u.monthly_unlimited { "unlimited".to_string() } else { u.monthly_minutes.to_string() };
        println!(
            "{:<16} {:<20} {:>10} {:>5} {:>9} {:>6} {:>6}  {}",
            u.name,
            u.os_user.as_deref().unwrap_or("-"),
            budget,
            u.max_concurrent,
            u.max_lease_minutes,
            u.idle_minutes,
            u.max_builds.unwrap_or(list.max_builds_per_user),
            if u.disabled { "disabled" } else { "active" }
        );
    }
    println!("seats: {}/{}", list.users.len(), list.seats);
}

async fn cluster_import(config: &Config, db: &std::path::Path, node: Option<&str>) -> Result<()> {
    if config.store.kind != StoreKind::Rqlite {
        bail!("store.kind is \"sqlite\"; set store.kind \"rqlite\" and store.url to import into rqlite");
    }
    let node = node.unwrap_or(&config.node().node_id);
    if !seiji::config::valid_node_id(node) {
        bail!("--node {node:?} must be 1-63 chars of [a-z0-9-], not starting with -");
    }
    let scratch = config.data_dir.join("run");
    let store = seiji::store::import_sqlite(db, &config.store, node, &scratch).await?;
    let url = config.store.url.as_deref().unwrap_or_default();
    println!(
        "imported {} into rqlite at {url}: {} users; its leases and builds are node {node}'s",
        db.display(),
        store.users().await?.len()
    );
    Ok(())
}

async fn usage(at: &Target, month: Option<&str>) -> Result<()> {
    let report: Usage = match at {
        Target::Local { config, store } => admin::usage(config, store, month).await?,
        Target::Remote(api) => {
            let query = month.map(|m| format!("?month={}", seg(m))).unwrap_or_default();
            api.call(Method::GET, &format!("/v1/admin/usage{query}"), None).await?
        }
    };
    println!("month {}", report.month);
    println!("{:<16} {:>10} {:>10} {:>6} {:>7}  est. USD", "user", "used min", "quota", "used%", "leases");
    let (mut total_min, mut total_usd) = (0.0, 0.0);
    for r in &report.users {
        let used = r.used_seconds as f64 / 60.0;
        let (quota_str, pct_str) = if r.monthly_unlimited {
            ("unlimited".to_string(), "    -".to_string())
        } else {
            let pct = if r.monthly_minutes > 0 { used / r.monthly_minutes as f64 * 100.0 } else { 0.0 };
            (r.monthly_minutes.to_string(), format!("{pct:>5.0}%"))
        };
        let usd = report.cost_per_device_hour_usd.map(|rate| used / 60.0 * rate);
        total_min += used;
        total_usd += usd.unwrap_or(0.0);
        println!(
            "{:<16} {:>10.1} {:>10} {} {:>7}  {}",
            r.user,
            used,
            quota_str,
            pct_str,
            r.leases,
            usd.map_or("-".into(), |u| format!("{u:.2}"))
        );
    }
    println!(
        "{:<16} {:>10.1} {:>8} {:>6} {:>7}  {}",
        "total",
        total_min,
        "",
        "",
        "",
        report.cost_per_device_hour_usd.map_or("-".into(), |_| format!("{total_usd:.2}"))
    );
    Ok(())
}

async fn cluster_cmd(config: &ConfigArg, remote: &RemoteArg, cmd: ClusterCmd) -> Result<()> {
    let target = || Target::open(config, remote);
    match cmd {
        ClusterCmd::Nodes => cluster_nodes(&target().await?).await,
        ClusterCmd::Drain { node } => cluster_set_state(&target().await?, &node, true).await,
        ClusterCmd::Undrain { node } => cluster_set_state(&target().await?, &node, false).await,
        ClusterCmd::Models { cmd } => cluster_models(&target().await?, cmd).await,
        ClusterCmd::Token { cmd } => cluster_token(&target().await?, cmd).await,
        ClusterCmd::Approve { node } => cluster_node_change(&target().await?, &node, false).await,
        ClusterCmd::Remove { node } => cluster_node_change(&target().await?, &node, true).await,
        ClusterCmd::Update { cmd } => cluster_update(&target().await?, cmd).await,
        ClusterCmd::Backup { cmd } => cluster_backup(&target().await?, cmd).await,
        _ if remote.remote => {
            bail!(
                "--remote takes `cluster nodes`, `drain`, `undrain`, `models`, `token`, `approve`, `remove`, `update` and `backup`; the others run only on the host"
            )
        }
        ClusterCmd::Restore { source, into, sha256 } => {
            cluster_restore(&Config::load(&config.config)?, &source, &into, sha256.as_deref()).await
        }
        ClusterCmd::Import { db, node } => cluster_import(&Config::load(&config.config)?, &db, node.as_deref()).await,
        ClusterCmd::Status => cluster_status(&Config::load(&config.config)?).await,
        ClusterCmd::Ca { cmd: CaCmd::Init { dir } } => ca_init(&dir),
        ClusterCmd::StoreCert { node, csr, key, days, advertise, out } => {
            let config = Config::load(&config.config)?;
            let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
            let csr_pem = match (csr, key) {
                (Some(csr), _) => read(&csr)?,
                (None, Some(key)) => seiji::ca::request_for(&read(&key)?, &node)?,
                (None, None) => bail!("give the node's certificate request (--csr FILE) or its store key (--key FILE)"),
            };
            let cert = seiji::join::offline_store_cert(&config, &node, &csr_pem, days, &advertise)?;
            match out {
                Some(out) => {
                    use std::os::unix::fs::PermissionsExt;
                    let tmp = out.with_extension("new");
                    std::fs::write(&tmp, &cert.chain_pem).with_context(|| format!("writing {}", tmp.display()))?;
                    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
                    std::fs::rename(&tmp, &out).with_context(|| format!("replacing {}", out.display()))?;
                    println!("store certificate for {node} until {} in {}", utc(cert.not_after), out.display());
                }
                None => print!("{}", cert.chain_pem),
            }
            Ok(())
        }
        ClusterCmd::Init { role, node, admin } => {
            seiji::host::require_root("cluster init")?;
            let args = seiji::host::InitArgs {
                role: if role == "control" { Role::Control } else { Role::Device },
                node_id: node.node_id,
                network: seiji::host::Network::parse(&node.network)?,
                advertise: node.advertise,
                labels: node.labels.into_iter().collect(),
                admin,
                ca: None,
                import: None,
                show_token: true,
            };
            let ops = seiji::host::SystemOps { rqlited: node.rqlited };
            seiji::host::init(&ops, &seiji::host::Layout::for_config(&config.config), &args).await
        }
        ClusterCmd::RunControl {
            node_id,
            advertise,
            ca_dir,
            base_config,
            admin,
            rqlited,
            restore,
            sha256,
            import,
            import_node,
        } => {
            use tokio::signal::unix::{SignalKind, signal};
            // Before the children start: a stop during the first start waits for it.
            let (mut term, mut int) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
            let shutdown = async move {
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
            };
            let seiji = std::env::current_exe().context("finding the seiji binary")?;
            let ops = seiji::container::ContainerOps::new(seiji, rqlited);
            let import = import.zip(import_node).map(|(file, node_id)| seiji::host::Import { file, node_id });
            let args =
                seiji::container::RunArgs { node_id, advertise, ca_dir, base_config, admin, restore, sha256, import };
            seiji::container::run(&ops, &seiji::container::layout(&config.config), &args, shutdown).await
        }
    }
}

/// `seiji doctor --cluster`: prints each check; fails when one failed.
async fn doctor_cluster(config: &Config, wait: Duration) -> Result<()> {
    let store = Store::open(config).await?;
    let checks = seiji::host::doctor_cluster(config, &store, wait).await?;
    for check in &checks {
        println!("{check}");
    }
    let failed = checks.iter().filter(|c| c.level == seiji::host::Level::Fail).count();
    if failed > 0 {
        bail!("{failed} cluster check(s) failed");
    }
    Ok(())
}

fn ca_init(dir: &Path) -> Result<()> {
    let files = seiji::ca::init(dir)?;
    println!("root CA        {}", files.root_cert.display());
    println!("root CA key    {}", files.root_key.display());
    println!("enrollment CA  {}", files.enrollment_cert.display());
    println!("enrollment key {}", files.enrollment_key.display());
    println!("store CA       {}", files.store_cert.display());
    println!("store CA key   {}", files.store_key.display());
    println!();
    println!("Move the root CA key off this host and keep it offline: it signs only a new enrollment CA.");
    println!("Every node trusts {}; the enrollment CA signs node certificates.", files.root_cert.display());
    println!("rqlited trusts only {}: it signs the store certificates of admitted nodes.", files.store_cert.display());
    Ok(())
}

async fn cluster_nodes(at: &Target) -> Result<()> {
    let list: Nodes = match at {
        Target::Local { store, .. } => admin::nodes(store).await?,
        Target::Remote(api) => api.call(Method::GET, "/v1/admin/nodes", None).await?,
    };
    println!(
        "{:<16} {:<8} {:<9} {:>7} {:>7} {:<12} {:>9}  models",
        "id", "role", "state", "ios", "android", "commit", "heartbeat"
    );
    for n in &list.nodes {
        // In use / capacity per platform the node runs.
        let devices = |p: Platform| {
            n.platforms.get(p.as_str()).map_or("-".to_string(), |c| format!("{}/{}", c.in_use, c.capacity))
        };
        let models: Vec<&str> = n.platforms.values().flat_map(|c| c.models.iter().map(String::as_str)).collect();
        println!(
            "{:<16} {:<8} {:<9} {:>7} {:>7} {:<12} {:>9}  {}",
            n.id,
            n.role,
            n.state,
            devices(Platform::Ios),
            devices(Platform::Android),
            n.commit.get(..12).unwrap_or(&n.commit),
            format!("{}s ago", n.heartbeat_age),
            if models.is_empty() { "-".to_string() } else { models.join(",") }
        );
    }
    if list.nodes.is_empty() {
        println!("no node has written a heartbeat yet; nodes appear once `seiji serve` runs");
    }
    Ok(())
}

async fn cluster_status(config: &Config) -> Result<()> {
    let store = Store::open(config).await?;
    match config.store.kind {
        StoreKind::Sqlite => println!("store           sqlite {}", config.db_path().display()),
        StoreKind::Rqlite => println!("store           rqlite {}", config.store.url.as_deref().unwrap_or_default()),
    }
    if let Some(raft) = store.raft_nodes().await? {
        let list = |voter: bool| {
            let names: Vec<String> = raft
                .iter()
                .filter(|n| n.voter == voter)
                .map(|n| format!("{} {}{}", n.id, n.addr, if n.reachable { "" } else { " (unreachable)" }))
                .collect();
            if names.is_empty() { "-".to_string() } else { names.join(", ") }
        };
        println!("raft leader     {}", raft.iter().find(|n| n.leader).map_or("none", |n| n.id.as_str()));
        println!("raft voters     {}", list(true));
        println!("raft replicas   {}", list(false));
    }
    println!("schema version  {}", store.schema_version().await?);
    let nodes = store.nodes().await?;
    let lost_after = config.node().worker_lost_seconds;
    let count = |state: &str| nodes.iter().filter(|n| n.state == state).count();
    let fresh = nodes.iter().filter(|n| n.heartbeat_age <= lost_after as i64).count();
    println!(
        "nodes           {}: {} active, {} draining, {} lost, {} pending, {} removed; {fresh} with a heartbeat in the last {lost_after}s",
        nodes.len(),
        count(ACTIVE),
        count(DRAINING),
        count(LOST),
        count(PENDING),
        count(REMOVED)
    );
    let models = store.models().await?;
    let of = |p: Platform| models.iter().filter(|m| m.spec.platform() == p).count();
    println!("models          {}: {} ios, {} android", models.len(), of(Platform::Ios), of(Platform::Android));
    match store.rollouts().await?.first() {
        Some(r) => println!("rollout         {}", rollout_line(r)),
        None => println!("rollout         -"),
    }
    Ok(())
}

/// A rollout in one line: its version, state, whose turn it is and the reason.
fn rollout_line(r: &seiji::rollout::Rollout) -> String {
    let reason = r.reason.as_deref().map(|why| format!(": {why}")).unwrap_or_default();
    format!("{} {}, {}{reason}", r.version, r.state, r.turn())
}

async fn cluster_update(at: &Target, cmd: UpdateCmd) -> Result<()> {
    let (version, change) = match cmd {
        UpdateCmd::Status => {
            let list: Rollouts = match at {
                Target::Local { store, .. } => admin::rollouts(store).await?,
                Target::Remote(api) => api.call(Method::GET, "/v1/admin/rollouts", None).await?,
            };
            for r in &list.rollouts {
                let canary = |(i, id): (usize, &String)| {
                    if (i as i64) < r.canaries { format!("{id} (canary)") } else { id.clone() }
                };
                let order: Vec<String> = r.order.iter().enumerate().map(canary).collect();
                let age = seiji::store::now() - r.since;
                println!("{} (commit {})", rollout_line(r), r.commit.get(..10).unwrap_or(&r.commit));
                println!("  order  {}", order.join(", "));
                println!("  since  {age}s ago");
            }
            if list.rollouts.is_empty() {
                println!("no rollout yet: one starts when a node's updater finds a newer signed release");
            }
            return Ok(());
        }
        UpdateCmd::Approve { version } => (version, RolloutChange::Approve),
        UpdateCmd::Pause { version } => (version, RolloutChange::Pause),
        UpdateCmd::Resume { version } => (version, RolloutChange::Resume),
        UpdateCmd::Abort { version } => (version, RolloutChange::Abort),
    };
    let done: Done = match at {
        Target::Local { store, .. } => admin::change_rollout(store, &version, change, "local").await?,
        Target::Remote(api) => {
            let path = format!("/v1/admin/rollouts/{}/{}", seg(&version), change.verb());
            api.call(Method::POST, &path, None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

async fn cluster_set_state(at: &Target, node: &str, draining: bool) -> Result<()> {
    let done: Done = match at {
        Target::Local { store, .. } => admin::set_node_state(store, node, draining).await?,
        Target::Remote(api) => {
            let verb = if draining { "drain" } else { "undrain" };
            api.call(Method::POST, &format!("/v1/admin/nodes/{}/{verb}", seg(node)), None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

async fn cluster_models(at: &Target, cmd: Option<ModelsCmd>) -> Result<()> {
    let done: Done = match (at, cmd) {
        (at, None) => {
            let list: Models = match at {
                Target::Local { store, .. } => admin::models(store).await?,
                Target::Remote(api) => api.call(Method::GET, "/v1/admin/models", None).await?,
            };
            println!("{:<20} {:<8} spec", "name", "platform");
            for m in &list.models {
                println!("{:<20} {:<8} {}", m.name, m.model.platform, m.model.spec()?.describe());
            }
            return Ok(());
        }
        (at, Some(ModelsCmd::Set { name, platform, device_type, runtime, avd })) => {
            let model = Model { platform, device_type, runtime, avd };
            match at {
                Target::Local { store, .. } => admin::set_model(store, &name, &model).await?,
                Target::Remote(api) => {
                    let body = serde_json::to_value(&model)?;
                    api.call(Method::PUT, &format!("/v1/admin/models/{}", seg(&name)), Some(body)).await?
                }
            }
        }
        (Target::Local { store, .. }, Some(ModelsCmd::Remove { name })) => admin::remove_model(store, &name).await?,
        (Target::Remote(api), Some(ModelsCmd::Remove { name })) => {
            api.call(Method::DELETE, &format!("/v1/admin/models/{}", seg(&name)), None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

/// `seiji cluster approve` and `remove`.
async fn cluster_node_change(at: &Target, node: &str, remove: bool) -> Result<()> {
    let done: Done = match (at, remove) {
        (Target::Local { store, .. }, false) => admin::approve_node(store, node).await?,
        (Target::Local { store, .. }, true) => admin::remove_node(store, node).await?,
        (Target::Remote(api), false) => {
            api.call(Method::POST, &format!("/v1/admin/nodes/{}/approve", seg(node)), None).await?
        }
        (Target::Remote(api), true) => {
            api.call(Method::DELETE, &format!("/v1/admin/nodes/{}", seg(node)), None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

async fn cluster_backup(at: &Target, cmd: BackupCmd) -> Result<()> {
    match cmd {
        BackupCmd::Now => match at {
            Target::Local { config, store } => {
                let storage = config.storage.as_ref().map(seiji::storage::Storage::new).transpose()?;
                let taken = admin::backup_now(config, store, storage.as_ref()).await?;
                println!("backed up the store to {}: {} bytes, sha256 {}", taken.key, taken.size, taken.sha256);
                if taken.pruned > 0 {
                    println!("deleted {} backups older than backup.keepDays", taken.pruned);
                }
            }
            Target::Remote(api) => {
                let started: seiji::backup::Started = api.call(Method::POST, "/v1/admin/backups", None).await?;
                println!(
                    "node {} is backing up the store to {}; `seiji cluster backup list --remote` shows when it is done",
                    started.node, started.key
                );
            }
        },
        BackupCmd::List => {
            let list: Backups = match at {
                Target::Local { config, store } => admin::backups(config, store).await?,
                Target::Remote(api) => api.call(Method::GET, "/v1/admin/backups", None).await?,
            };
            println!("{:<21} {:<16} {:<10} {:>10}  {:<64}  key", "taken", "node", "state", "bytes", "sha256");
            for b in &list.backups {
                println!(
                    "{:<21} {:<16} {:<10} {:>10}  {:<64}  {}",
                    utc(b.claimed_at),
                    b.node,
                    b.state,
                    b.size.map_or("-".to_string(), |s| s.to_string()),
                    b.sha256.as_deref().unwrap_or("-"),
                    b.key
                );
                if let Some(error) = &b.error {
                    println!("  {error}");
                }
            }
            if list.backups.is_empty() {
                println!("no backup yet; nodes with a storage section take one every hour");
            }
            println!("kept {} days (backup.keepDays)", list.keep_days);
        }
    }
    Ok(())
}

/// `seiji cluster restore`: loads the backup, then says what it brought back and what is left
/// to do.
async fn cluster_restore(config: &Config, source: &str, into: &str, sha256: Option<&str>) -> Result<()> {
    use seiji::backup::Target as Dest;
    let storage = config.storage.as_ref().map(seiji::storage::Storage::new).transpose()?;
    let target = Dest::parse(into, &config.store);
    let restored = seiji::backup::restore(storage.as_ref(), source, sha256, &target, &std::env::temp_dir()).await?;
    let store = &restored.store;
    let at = match &target {
        Dest::Rqlite(_) => format!("rqlite at {into}"),
        Dest::Sqlite(path) => path.display().to_string(),
    };
    let users = store.users().await?.len();
    let active = store.active_leases().await?;
    let nodes = store.nodes().await?;
    let tokens =
        store.join_tokens().await?.into_iter().filter(|t| t.uses_left > 0 && t.expires_at > seiji::store::now());
    let revoked = store.revoked_certs().await?.len();
    println!("restored {source} (sha256 {}) into {at}", restored.sha256);
    println!(
        "schema version {}, {users} users, {} leases active at the backup",
        store.schema_version().await?,
        active.len()
    );
    let names: Vec<String> = nodes.iter().map(|n| format!("{} ({})", n.id, n.state)).collect();
    println!("nodes: {}", if names.is_empty() { "-".to_string() } else { names.join(", ") });
    println!();
    println!("The store is as it was when the backup was taken; everything written later is gone. Next:");
    println!("1. Point the store section of every node at this store, then start the nodes.");
    println!(
        "2. The {} leases active at the backup end at their node's first start (server_restart), or as worker_lost when their node does not come back; both are billed up to their last activity in the backup.",
        active.len()
    );
    println!(
        "3. Users: add again those added after the backup, remove again those removed after it, and rotate the token of any user whose token changed after it: the backup's token works again."
    );
    println!(
        "4. Nodes: a host that joined after the backup leaves and joins again (`seiji node leave`, a new token, `seiji node join`). Remove again any node removed after it (`seiji cluster remove`): the deny list is the backup's ({revoked} certificates)."
    );
    println!(
        "5. Join tokens: {} were still usable at the backup, also those used since; revoke the ones you do not want (`seiji cluster token list`, `seiji cluster token revoke`).",
        tokens.count()
    );
    println!(
        "6. A new cluster CA (`seiji cluster ca init` again) means new node certificates: join every node again. With the same CA, the nodes keep theirs."
    );
    println!("7. Check `seiji cluster update status` and `seiji cluster nodes` before new leases.");
    Ok(())
}

/// A unix time as `YYYY-MM-DD HH:MM UTC`.
fn utc(ts: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(ts) {
        Ok(t) => format!("{:04}-{:02}-{:02} {:02}:{:02} UTC", t.year(), t.month() as u8, t.day(), t.hour(), t.minute()),
        Err(_) => ts.to_string(),
    }
}

async fn cluster_token(at: &Target, cmd: JoinTokenCmd) -> Result<()> {
    let done: Done = match (at, cmd) {
        (at, JoinTokenCmd::Create { role, replica, labels, ttl, uses, approve }) => {
            let req = TokenRequest {
                role: if role == "control" { Role::Control } else { Role::Device },
                voter: !replica,
                labels: labels.into_iter().collect(),
                ttl_seconds: ttl,
                uses,
                approval_required: approve,
            };
            let new: NewJoinToken = match at {
                Target::Local { config, store } => admin::create_join_token(config, store, "local", &req).await?,
                Target::Remote(api) => {
                    api.call(Method::POST, "/v1/admin/join-tokens", Some(serde_json::to_value(&req)?)).await?
                }
            };
            let t = &new.entry;
            let labels: Vec<String> = t.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
            println!(
                "join token {}: role {}, {}, labels {}, {} use(s){}, expires {}",
                t.id,
                t.role.as_str(),
                if t.voter { "voter" } else { "replica" },
                if labels.is_empty() { "-".to_string() } else { labels.join(",") },
                t.uses_left,
                if t.approval_required { ", needs approval" } else { "" },
                utc(t.expires_at)
            );
            println!("run this on the new host, and paste the token when it asks:");
            println!("  {}", new.command);
            println!("token (shown once): {}", new.token);
            return Ok(());
        }
        (at, JoinTokenCmd::List) => {
            let list: JoinTokens = match at {
                Target::Local { store, .. } => admin::join_tokens(store).await?,
                Target::Remote(api) => api.call(Method::GET, "/v1/admin/join-tokens", None).await?,
            };
            println!(
                "{:<14} {:<8} {:<8} {:>4} {:<9} {:<21} {:<12} labels",
                "id", "role", "raft", "uses", "approval", "expires", "created by"
            );
            for t in &list.tokens {
                let labels: Vec<String> = t.labels.iter().map(|(k, v)| format!("{k}={v}")).collect();
                println!(
                    "{:<14} {:<8} {:<8} {:>4} {:<9} {:<21} {:<12} {}",
                    t.id,
                    t.role.as_str(),
                    if t.voter { "voter" } else { "replica" },
                    t.uses_left,
                    if t.approval_required { "needed" } else { "-" },
                    if t.expired { "expired".to_string() } else { utc(t.expires_at) },
                    t.created_by,
                    if labels.is_empty() { "-".to_string() } else { labels.join(",") }
                );
            }
            return Ok(());
        }
        (Target::Local { store, .. }, JoinTokenCmd::Revoke { id }) => admin::revoke_join_token(store, &id).await?,
        (Target::Remote(api), JoinTokenCmd::Revoke { id }) => {
            let id = seiji::store::join_token_id_of(&id);
            api.call(Method::DELETE, &format!("/v1/admin/join-tokens/{}", seg(id)), None).await?
        }
    };
    println!("{}", done.message);
    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::{EnvFilter, fmt};
    fmt().with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "seiji=info".into())).init();
}

async fn build_pool(config: Config) -> Result<Arc<Pool>> {
    let config = Arc::new(config);
    let store = Arc::new(Store::open(&config).await?);
    let runner = Arc::new(Runner::new(&config)?);
    let devices: Arc<dyn Devices> = Arc::new(HostDevices::new(config.clone(), runner.clone()));
    Ok(Arc::new(Pool::new(config, store, runner, devices)))
}

async fn serve(config: Config) -> Result<()> {
    init_tracing();
    let addr = format!("{}:{}", config.listen.host, config.listen.port);
    #[cfg(target_os = "macos")]
    if config.ios.is_some() {
        share_prefs_table();
    }
    // The store opens with the store certificate, which lasts a day: renew it first when it is due
    // (a node that was off longer finds it expired).
    match seiji::join::renew_store_if_due(&config, None).await {
        Ok(Some(not_after)) => tracing::info!(not_after, "renewed this node's store certificate"),
        Ok(None) => {}
        Err(e) => tracing::warn!("renewing this node's store certificate: {e:#}"),
    }
    let pool = build_pool(config).await?;
    pool.recover().await?;
    let shutdown = CancellationToken::new();
    cluster::start(&pool, shutdown.clone()).await?;
    seiji::updater::listen(pool.clone(), shutdown.clone())?;
    if let Some(addr) = node_api::start(&pool, node_api::DENY_LIST_REFRESH, shutdown.clone()).await? {
        tracing::info!("node API listening on https://{addr}/node/v1/");
    }
    if let Some(addr) = seiji::join::start(&pool, node_api::DENY_LIST_REFRESH, shutdown.clone()).await? {
        tracing::info!("enrollment endpoint listening on https://{addr}/node/v1/enroll");
    }
    seiji::join::start_renewal(&pool, shutdown.clone());
    pool.spawn_reaper(shutdown.clone());
    cluster::spawn_jobs(&pool, shutdown.clone());
    seiji::backup::spawn(&pool, shutdown.clone());
    let app = http::router(pool.clone(), shutdown.child_token());
    let listener = tokio::net::TcpListener::bind(&addr).await.with_context(|| format!("binding {addr}"))?;
    // No Nagle: a viewer's small messages (pongs, replies) and the tail of each frame go out at
    // once, not after the peer acknowledges what came before.
    let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
        let _ = tcp.set_nodelay(true);
    });
    tracing::info!("seiji listening on http://{addr}/mcp");
    let releaser = pool.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            // Stop the reaper and new MCP requests, then release every lease. Releasing cancels
            // running flows, so in-flight requests end quickly and the drain below is short.
            shutdown.cancel();
            tracing::info!("shutting down: releasing devices");
            releaser.release_all("server_shutdown").await;
        })
        .await?;
    Ok(())
}

/// Creates the simulators' preferences table before any simulator does (`src/simprefs.rs`).
#[cfg(target_os = "macos")]
fn share_prefs_table() {
    use seiji::simprefs::{NAME, REMEDY, Table, share};
    match share(NAME) {
        Ok(Table::Created) => tracing::info!("created the simulators' preferences table {NAME} with mode 666"),
        Ok(Table::Shared) => {}
        Ok(table) => tracing::error!("the simulators' preferences table {NAME} is {table}: {REMEDY}"),
        Err(e) => tracing::warn!("cannot check the simulators' preferences table: {e:#}"),
    }
}

/// Exercises the real host path for one user without touching their budget.
async fn doctor(config: Config, name: &str, platform: Platform) -> Result<()> {
    let config = Arc::new(config);
    let store = Store::open(&config).await?;
    let user = store.user_by_name(name).await?.with_context(|| format!("no user {name:?}"))?;
    let runner = Arc::new(Runner::new(&config)?);
    let devices = HostDevices::new(config.clone(), runner.clone());
    let account = account_for(&config, &user)?;
    let never = CancellationToken::new();
    let step = |s: &str| println!("== {s}");

    step("identity");
    let out = runner.run(&account, CmdSpec::new("/usr/bin/id"), Duration::from_secs(10), &never).await?.check("id")?;
    print!("{}", out.text());

    if let Some(maestro) = &config.maestro {
        step("maestro --version");
        let mut spec = CmdSpec::new(&maestro.bin).arg("--version");
        if let Some(java) = &maestro.java_home {
            spec = spec.env("JAVA_HOME", java.to_string_lossy());
        }
        print!(
            "{}",
            runner.run(&account, spec, Duration::from_secs(120), &never).await?.check("maestro --version")?.text()
        );
    }
    if platform == Platform::Ios {
        step("axe --version");
        let spec = CmdSpec::new(&config.axe.bin).arg("--version");
        print!("{}", runner.run(&account, spec, Duration::from_secs(30), &never).await?.check("axe --version")?.text());
        step("seiji-sim --version");
        let spec = CmdSpec::new(&config.viewer.sim_bin).arg("--version");
        print!(
            "{}",
            runner.run(&account, spec, Duration::from_secs(30), &never).await?.check("seiji-sim --version")?.text()
        );
        #[cfg(target_os = "macos")]
        {
            step("simulator preferences table");
            let table = seiji::simprefs::share(seiji::simprefs::NAME)?;
            println!("{}: {table}", seiji::simprefs::NAME);
            let usable = match &account.os_user {
                // Every tenant's simulators must write it, not only this user's.
                Some(_) => table.is_shared(),
                None => table.serves(unsafe { libc::geteuid() }),
            };
            anyhow::ensure!(usable, "{table}: {}", seiji::simprefs::REMEDY);
        }
    }

    step("catalog models this host runs");
    cluster::fill_catalog(&config, &store).await?;
    let catalog: Vec<_> =
        store.models().await?.into_iter().filter(|m| config.capacity(m.spec.platform()) > 0).collect();
    let runnable = devices.runnable_models(&catalog).await;
    for m in &catalog {
        let runs = if runnable.contains(&m.name) { "runs" } else { "missing on this host" };
        println!("{:<20} {:<8} {}: {runs}", m.name, m.spec.platform().as_str(), m.spec.describe());
    }
    let model =
        config.default_model(platform).with_context(|| format!("{} not configured", platform.as_str()))?.to_string();
    let spec = catalog
        .iter()
        .find(|m| m.name == model && m.spec.platform() == platform)
        .with_context(|| format!("the default model {model:?} is not in the model catalog"))?
        .spec
        .clone();
    let lease_id = format!("doctor-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    let mut ctx = DeviceCtx {
        lease_id: lease_id.clone(),
        platform,
        model,
        device_id: None,
        console_port: match platform {
            Platform::Ios => None,
            Platform::Android => {
                let used: HashSet<u16> = store
                    .active_leases_on(&config.node().node_id)
                    .await?
                    .iter()
                    .flat_map(|l| [l.console_port, l.console_port.map(|p| p + 1)])
                    .flatten()
                    .collect();
                Some(free_console_port(&config, &used)?)
            }
        },
        account: account.clone(),
    };
    step(&format!("create {} {}", platform.as_str(), ctx.model));
    let result: Result<()> = async {
        ctx.device_id = Some(devices.create(&ctx, &spec).await?);
        println!("device {}", ctx.device_id.as_deref().unwrap_or("?"));
        step("boot");
        let started = std::time::Instant::now();
        devices.boot(&ctx, &never).await?;
        println!("booted in {:.0}s", started.elapsed().as_secs_f64());
        step("screenshot");
        println!("{} bytes of JPEG", devices.screenshot(&ctx).await?.len());
        if platform == Platform::Ios {
            step("accessibility tree (axe describe-ui)");
            let tree = devices.describe_ui(&ctx).await?;
            let count = seiji::actions::nodes(&tree).len();
            anyhow::ensure!(count > 0, "simulator returned an empty accessibility tree");
            println!("{count} elements");
            step("screen session (seiji-sim: capture, H.264, HID)");
            println!("{}", screen_session(&devices, &ctx, &config.viewer).await?);
            step("video and log capture (3 s)");
            let dir = ctx.dir().join("doctor");
            let mkdir = CmdSpec::new("/bin/mkdir").arg("-p").arg(&dir);
            runner.run(&account, mkdir, Duration::from_secs(10), &never).await?.check("mkdir")?;
            let log = config.data_dir.join("run").join(format!("{lease_id}-doctor.log"));
            let video = devices.start_capture(&ctx, &Capture::Video { dest: dir.join("video.mp4") }).await?;
            let logs = devices
                .start_capture(&ctx, &Capture::Log { predicate: "process == \"SpringBoard\"".into(), out: log.clone() })
                .await?;
            tokio::time::sleep(Duration::from_secs(3)).await;
            devices.stop_capture(&ctx, &video).await;
            devices.stop_capture(&ctx, &logs).await;
            let size = CmdSpec::new("/usr/bin/stat").args(["-f", "%z"]).arg(dir.join("video.mp4"));
            let size = runner.run(&account, size, Duration::from_secs(10), &never).await?.check("video file")?;
            println!(
                "video {} bytes, log {} bytes",
                size.text().trim(),
                std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0)
            );
            let _ = std::fs::remove_file(&log);
        }
        Ok(())
    }
    .await;
    step("destroy");
    devices.destroy(&ctx).await;
    result?;
    println!(
        "OK: {} can boot, capture and delete {} devices",
        account.os_user.as_deref().unwrap_or(&account.name),
        platform.as_str()
    );
    Ok(())
}

/// Starts the viewer's screen helper as the tenant and waits for its first keyframe.
async fn screen_session(devices: &HostDevices, ctx: &DeviceCtx, viewer: &seiji::config::Viewer) -> Result<String> {
    use seiji::devices::{ScreenEvent, StreamOpts};
    let opts = StreamOpts { fps: viewer.fps, scale: viewer.scale, bitrate: viewer.bitrate_kbps * 1000 };
    let (_commands, rx) = tokio::sync::mpsc::channel(8);
    let (tx, mut events) = tokio::sync::mpsc::channel(64);
    let stop = CancellationToken::new();
    let started = std::time::Instant::now();
    let wait = async {
        let mut format = None;
        while let Some(event) = events.recv().await {
            match event {
                ScreenEvent::Format(f) => format = Some(f),
                ScreenEvent::Frame(f) if f.key => {
                    let setup = format.context("a frame came before the format")?;
                    return Ok(format!(
                        "{} {}x{}, first keyframe {} bytes after {:.1}s",
                        setup.codec,
                        setup.width,
                        setup.height,
                        f.data.len(),
                        started.elapsed().as_secs_f64()
                    ));
                }
                ScreenEvent::Warning(w) => println!("warning: {w}"),
                _ => {}
            }
        }
        bail!("seiji-sim stopped before its first keyframe")
    };
    let (run, result) = tokio::join!(devices.screen(ctx, opts, rx, tx, &stop), async {
        let r = tokio::time::timeout(Duration::from_secs(20), wait).await;
        stop.cancel();
        r.context("no keyframe within 20 s")?
    });
    match (run, result) {
        (_, Ok(summary)) => Ok(summary),
        (Err(e), Err(_)) => Err(e),
        (Ok(()), Err(e)) => Err(e),
    }
}
