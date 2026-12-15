use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use seiji::cluster::{self, ACTIVE, CatalogModel, DRAINING, ModelSpec};
use seiji::config::{AndroidModel, Config, IosModel, IsolationMode, Platform, Quota, StoreKind};
use seiji::devices::{Capture, DeviceCtx, Devices, HostDevices};
use seiji::exec::{CmdSpec, Runner};
use seiji::pool::{self, Pool, account_for, free_console_port};
use seiji::store::{Store, month_label, month_window, now, parse_month};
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

#[derive(Subcommand)]
enum Cmd {
    /// Run the MCP server.
    Serve(ConfigArg),
    /// Manage users (seats, tokens, quotas).
    User {
        #[command(flatten)]
        config: ConfigArg,
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Device-minutes per user for a month.
    Usage {
        #[command(flatten)]
        config: ConfigArg,
        /// YYYY-MM (UTC); current month by default.
        #[arg(long)]
        month: Option<String>,
    },
    /// Tenant accounts (os_user isolation). Run with sudo.
    Tenant {
        #[command(subcommand)]
        cmd: TenantCmd,
    },
    /// Boot, inspect and delete a throwaway device as a user, end to end.
    Doctor {
        #[command(flatten)]
        config: ConfigArg,
        user: String,
        #[arg(long, value_parser = ["ios", "android"], default_value = "ios")]
        platform: String,
    },
    /// The cluster: its replicated store.
    Cluster {
        #[command(flatten)]
        config: ConfigArg,
        #[command(subcommand)]
        cmd: ClusterCmd,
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
    fn apply(&self, base: Quota) -> Result<Quota> {
        let q = Quota {
            monthly_minutes: self.monthly_minutes.unwrap_or(base.monthly_minutes),
            monthly_unlimited: self.monthly_unlimited.unwrap_or(base.monthly_unlimited),
            max_concurrent: self.max_concurrent.unwrap_or(base.max_concurrent),
            max_lease_minutes: self.max_lease_minutes.unwrap_or(base.max_lease_minutes),
            idle_minutes: self.idle_minutes.unwrap_or(base.idle_minutes),
            max_builds: self.max_builds.map_or(base.max_builds, |m| m.0),
        };
        if !q.is_valid() {
            bail!("quotas must be positive (monthly-minutes may be 0)");
        }
        Ok(q)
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
    /// Load a single host's SQLite database into the empty rqlite that `store` names.
    Import {
        /// The SQLite file, `<dataDir>/seiji.db` of the host.
        db: PathBuf,
    },
    /// The nodes: role, state, devices in use, commit, heartbeat age, models.
    Nodes,
    /// The store, its schema version, the nodes and the model catalog.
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

fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 32
        || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        bail!("user names must be 1-32 chars of [a-z0-9-]");
    }
    Ok(())
}

fn os_user_for(config: &Config, name: &str) -> String {
    format!("{}{name}", config.isolation.user_prefix)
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
            valid_name(&name)?;
            let config = Config::load(&config.config)?;
            let account = tenant::provision(&os_user_for(&config, &name))?;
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
        Cmd::User { config, cmd } => runtime()?.block_on(user_cmd(&Config::load(&config.config)?, cmd)),
        Cmd::Usage { config, month } => runtime()?.block_on(usage(&Config::load(&config.config)?, month.as_deref())),
        Cmd::Serve(config) => runtime()?.block_on(serve(Config::load(&config.config)?)),
        Cmd::Doctor { config, user, platform } => {
            runtime()?.block_on(doctor(Config::load(&config.config)?, &user, Platform::parse(&platform)?))
        }
        Cmd::Cluster { cmd: ClusterCmd::Ca { cmd: CaCmd::Init { dir } }, .. } => ca_init(&dir),
        Cmd::Cluster { config, cmd } => runtime()?.block_on(cluster_cmd(&Config::load(&config.config)?, cmd)),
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

async fn user_cmd(config: &Config, cmd: UserCmd) -> Result<()> {
    let store = Store::open(config).await?;
    match cmd {
        UserCmd::Add { name, quota } => {
            valid_name(&name)?;
            let quota = quota.apply(config.default_quota)?;
            let os_user = match config.isolation.mode {
                IsolationMode::OsUser => {
                    let os_user = os_user_for(config, &name);
                    tenant::validate_tenant(&os_user)
                        .with_context(|| format!("run `sudo seiji tenant provision {name}` first"))?;
                    Some(os_user)
                }
                IsolationMode::Shared => None,
            };
            let (user, token) = store.add_user(&name, os_user.as_deref(), quota, config.seats).await?;
            println!("user {} added", user.name);
            println!("token (shown once): {token}");
        }
        UserCmd::List => {
            println!(
                "{:<16} {:<20} {:>10} {:>5} {:>9} {:>6} {:>6}  status",
                "name", "os account", "min/mo", "conc", "lease-min", "idle", "builds"
            );
            for u in store.users().await? {
                let budget = if u.quota.monthly_unlimited {
                    "unlimited".to_string()
                } else {
                    u.quota.monthly_minutes.to_string()
                };
                println!(
                    "{:<16} {:<20} {:>10} {:>5} {:>9} {:>6} {:>6}  {}",
                    u.name,
                    u.os_user.as_deref().unwrap_or("-"),
                    budget,
                    u.quota.max_concurrent,
                    u.quota.max_lease_minutes,
                    u.quota.idle_minutes,
                    config.max_builds(&u.quota),
                    if u.disabled { "disabled" } else { "active" }
                );
            }
            println!("seats: {}/{}", store.users().await?.len(), config.seats);
        }
        UserCmd::Set { name, quota } => {
            let user = store.user_by_name(&name).await?.with_context(|| format!("no user {name:?}"))?;
            store.set_quota(&name, quota.apply(user.quota)?).await?;
            println!("updated {name}");
        }
        UserCmd::Disable { name } => {
            store.set_disabled(&name, true).await?;
            println!("disabled {name}; held devices are released within {}s", pool::REAP_INTERVAL.as_secs());
        }
        UserCmd::Enable { name } => {
            store.set_disabled(&name, false).await?;
            println!("enabled {name}");
        }
        UserCmd::RotateToken { name } => {
            println!("new token for {name} (shown once): {}", store.rotate_token(&name).await?)
        }
        UserCmd::Remove { name } => {
            let id = store.remove_user(&name).await?;
            for kind in ["apps", "runs"] {
                let dir = config.data_dir.join(kind).join(id.to_string());
                if dir.exists() {
                    std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
                }
            }
            println!("removed {name} (its tenant account, if any, is left in place)");
        }
    }
    Ok(())
}

async fn cluster_import(config: &Config, db: &std::path::Path) -> Result<()> {
    if config.store.kind != StoreKind::Rqlite {
        bail!("store.kind is \"sqlite\"; set store.kind \"rqlite\" and store.url to import into rqlite");
    }
    let store = seiji::store::import_sqlite(db, &config.store).await?;
    let url = config.store.url.as_deref().unwrap_or_default();
    println!("imported {} into rqlite at {url}: {} users", db.display(), store.users().await?.len());
    Ok(())
}

async fn usage(config: &Config, month: Option<&str>) -> Result<()> {
    let store = Store::open(config).await?;
    let t = now();
    let (from, to) = match month {
        Some(m) => parse_month(m)?,
        None => month_window(t),
    };
    let rows = store.usage(from, to, t).await?;
    println!("month {}", month_label(from));
    println!("{:<16} {:>10} {:>10} {:>6} {:>7}  est. USD", "user", "used min", "quota", "used%", "leases");
    let (mut total_min, mut total_usd) = (0.0, 0.0);
    for r in &rows {
        let used = r.used_seconds as f64 / 60.0;
        let (quota_str, pct_str) = if r.user.quota.monthly_unlimited {
            ("unlimited".to_string(), "    -".to_string())
        } else {
            let pct =
                if r.user.quota.monthly_minutes > 0 { used / r.user.quota.monthly_minutes as f64 * 100.0 } else { 0.0 };
            (r.user.quota.monthly_minutes.to_string(), format!("{pct:>5.0}%"))
        };
        let usd = config.cost_per_device_hour_usd.map(|rate| used / 60.0 * rate);
        total_min += used;
        total_usd += usd.unwrap_or(0.0);
        println!(
            "{:<16} {:>10.1} {:>10} {} {:>7}  {}",
            r.user.name,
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
        config.cost_per_device_hour_usd.map_or("-".into(), |_| format!("{total_usd:.2}"))
    );
    Ok(())
}

async fn cluster_cmd(config: &Config, cmd: ClusterCmd) -> Result<()> {
    match cmd {
        ClusterCmd::Import { db } => cluster_import(config, &db).await,
        ClusterCmd::Nodes => cluster_nodes(config).await,
        ClusterCmd::Status => cluster_status(config).await,
        ClusterCmd::Drain { node } => cluster_set_state(config, &node, DRAINING).await,
        ClusterCmd::Undrain { node } => cluster_set_state(config, &node, ACTIVE).await,
        ClusterCmd::Models { cmd } => cluster_models(config, cmd).await,
        ClusterCmd::Ca { .. } => unreachable!("seiji cluster ca needs no config"),
    }
}

fn ca_init(dir: &Path) -> Result<()> {
    let files = seiji::ca::init(dir)?;
    println!("root CA        {}", files.root_cert.display());
    println!("root CA key    {}", files.root_key.display());
    println!("enrollment CA  {}", files.enrollment_cert.display());
    println!("enrollment key {}", files.enrollment_key.display());
    println!();
    println!("Move the root CA key off this host and keep it offline: it signs only a new enrollment CA.");
    println!("Every node trusts {}; the enrollment CA signs node certificates.", files.root_cert.display());
    Ok(())
}

async fn cluster_nodes(config: &Config) -> Result<()> {
    let store = Store::open(config).await?;
    let nodes = store.nodes().await?;
    let active = store.active_leases().await?;
    println!(
        "{:<16} {:<8} {:<9} {:>7} {:>7} {:<12} {:>9}  models",
        "id", "role", "state", "ios", "android", "commit", "heartbeat"
    );
    for n in &nodes {
        // In use / capacity per platform the node runs.
        let devices = |p: Platform| {
            n.capabilities.platforms.get(p.as_str()).map_or("-".to_string(), |c| {
                let in_use = active.iter().filter(|l| l.node_id == n.id && l.platform == p).count();
                format!("{in_use}/{}", c.capacity)
            })
        };
        let models: Vec<&str> =
            n.capabilities.platforms.values().flat_map(|c| c.models.iter().map(String::as_str)).collect();
        println!(
            "{:<16} {:<8} {:<9} {:>7} {:>7} {:<12} {:>9}  {}",
            n.id,
            n.capabilities.role.as_str(),
            n.state,
            devices(Platform::Ios),
            devices(Platform::Android),
            n.commit.get(..12).unwrap_or(&n.commit),
            format!("{}s ago", n.heartbeat_age),
            if models.is_empty() { "-".to_string() } else { models.join(",") }
        );
    }
    if nodes.is_empty() {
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
        "nodes           {}: {} active, {} draining; {fresh} with a heartbeat in the last {lost_after}s",
        nodes.len(),
        count(ACTIVE),
        count(DRAINING)
    );
    let models = store.models().await?;
    let of = |p: Platform| models.iter().filter(|m| m.spec.platform() == p).count();
    println!("models          {}: {} ios, {} android", models.len(), of(Platform::Ios), of(Platform::Android));
    Ok(())
}

async fn cluster_set_state(config: &Config, node: &str, state: &str) -> Result<()> {
    let store = Store::open(config).await?;
    if !store.set_node_state(node, state).await? {
        bail!("no node {node:?}; see `seiji cluster nodes`");
    }
    if state == DRAINING {
        println!("node {node} is draining: it takes no new leases; its leases run to their end");
    } else {
        println!("node {node} is {state}");
    }
    Ok(())
}

async fn cluster_models(config: &Config, cmd: Option<ModelsCmd>) -> Result<()> {
    let store = Store::open(config).await?;
    match cmd {
        None => {
            println!("{:<20} {:<8} spec", "name", "platform");
            for m in store.models().await? {
                println!("{:<20} {:<8} {}", m.name, m.spec.platform().as_str(), m.spec.describe());
            }
        }
        Some(ModelsCmd::Set { name, platform, device_type, runtime, avd }) => {
            if name.is_empty()
                || name.len() > 64
                || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_'))
            {
                bail!("model names must be 1-64 chars of [a-z0-9._-]");
            }
            let spec = match (Platform::parse(&platform)?, device_type, runtime, avd) {
                (Platform::Ios, Some(device_type), Some(runtime), None) => {
                    ModelSpec::Ios(IosModel { device_type, runtime })
                }
                (Platform::Android, None, None, Some(avd)) => ModelSpec::Android(AndroidModel { avd }),
                (Platform::Ios, ..) => bail!("an iOS model takes --device-type and --runtime"),
                (Platform::Android, ..) => bail!("an Android model takes --avd"),
            };
            store.set_models(&[CatalogModel { name: name.clone(), spec }]).await?;
            println!("model {name} set; each node offers it from its next heartbeat if its host runs it");
        }
        Some(ModelsCmd::Remove { name }) => {
            if !store.remove_model(&name).await? {
                bail!("no model {name:?} in the catalog");
            }
            println!("model {name} removed; its leases run to their end");
        }
    }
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
    let pool = build_pool(config).await?;
    pool.recover().await?;
    let shutdown = CancellationToken::new();
    cluster::start(&pool, shutdown.clone()).await?;
    seiji::updater::listen(pool.clone(), shutdown.clone())?;
    if let Some(addr) = node_api::start(&pool, node_api::DENY_LIST_REFRESH, shutdown.clone()).await? {
        tracing::info!("node API listening on https://{addr}/node/v1/");
    }
    pool.spawn_reaper(shutdown.clone());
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
    init_tracing();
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
