//! The root updater, `seiji updater`, and the daemon's side of it.
//!
//! The updater runs as root: launchd or systemd start it, never sudo. It reads only its own
//! root-owned config ([`CONFIG_PATH`]) and the release it downloads. The release signature, the
//! pinned key, the channel and the no-downgrade rule decide what it installs. The daemon only
//! answers, on a unix socket in its data directory, whether this host may restart now: it sets
//! when, never what ([security.md](../docs/security.md#the-root-updater)).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use minisign_verify::PublicKey;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::cluster::DRAINING;
use crate::config::Config;
use crate::pool::Pool;
use crate::release::{self, Artifact, Channel, Schema, Verified};
use crate::rollout::Turn;

/// The updater's config file.
pub const CONFIG_PATH: &str = "/usr/local/etc/seiji/updater.json";
/// The Rust target triple of this build: the updater installs the release's files for it.
pub const TARGET: &str = env!("SEIJI_TARGET");

const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 16 * 1024;
const MAX_ANSWER_BYTES: u64 = 4096;
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
const RESTART_TIMEOUT: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

/// `updater.json` ([configuration.md](../docs/configuration.md#the-updater-config)).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdaterConfig {
    /// `stable` takes full releases; `canary` takes prereleases and full releases.
    #[serde(default = "default_channel")]
    pub channel: Channel,
    /// The release public key, the base64 line of a minisign `.pub` file. `None`: the key this
    /// build pins (`release/signing.pub`).
    #[serde(default)]
    pub public_key: Option<String>,
    /// `release-manifest.json`; its signature is at the same URL with `.minisig` appended.
    #[serde(default = "default_manifest_url")]
    pub manifest_url: String,
    /// Holds each installed version in `<installDir>/<version>/`.
    #[serde(default = "default_install_dir")]
    pub install_dir: PathBuf,
    /// Where `seiji` is installed.
    #[serde(default = "default_bin")]
    pub bin: PathBuf,
    /// Where `seiji-sim` is installed; `None` installs no `seiji-sim`.
    #[serde(default = "default_sim_bin")]
    pub sim_bin: Option<PathBuf>,
    /// Versions kept in `installDir`, the installed one included.
    #[serde(default = "default_keep_versions")]
    pub keep_versions: usize,
    /// How long a new release has to pass the health check.
    #[serde(default = "default_health_timeout")]
    pub health_timeout_seconds: u64,
    /// The UTC hours in which the daemon may restart.
    #[serde(default = "every_hour")]
    pub window_hours: Vec<u8>,
    /// Take a signed release older than the running version.
    #[serde(default)]
    pub allow_downgrade: bool,
    /// The daemon's question socket, `<dataDir>/run/update.sock`.
    #[serde(default = "default_question_socket")]
    pub question_socket: PathBuf,
    /// The daemon's `/healthz`, on loopback.
    #[serde(default = "default_health_url")]
    pub health_url: String,
    /// Restarts the daemon: the program (absolute path) and its arguments.
    #[serde(default = "default_restart_command")]
    pub restart_command: Vec<String>,
    /// AXe, for the `axe` host requirement (macOS).
    #[serde(default = "default_axe_bin")]
    pub axe_bin: PathBuf,
}

fn default_channel() -> Channel {
    Channel::Stable
}
fn default_manifest_url() -> String {
    concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest/download/release-manifest.json").into()
}
fn default_install_dir() -> PathBuf {
    PathBuf::from("/usr/local/libexec/seiji")
}
fn default_bin() -> PathBuf {
    PathBuf::from("/usr/local/bin/seiji")
}
fn default_sim_bin() -> Option<PathBuf> {
    cfg!(target_os = "macos").then(|| PathBuf::from("/usr/local/bin/seiji-sim"))
}
fn default_keep_versions() -> usize {
    3
}
fn default_health_timeout() -> u64 {
    300
}
fn every_hour() -> Vec<u8> {
    (0..24).collect()
}
fn default_question_socket() -> PathBuf {
    PathBuf::from("/usr/local/var/seiji/run/update.sock")
}
fn default_health_url() -> String {
    "http://127.0.0.1:4780/healthz".into()
}
fn default_restart_command() -> Vec<String> {
    let argv: &[&str] = if cfg!(target_os = "macos") {
        &["/bin/launchctl", "kickstart", "-k", "system/dev.seiji.daemon"]
    } else {
        &["/usr/bin/systemctl", "restart", "seiji"]
    };
    argv.iter().map(|s| s.to_string()).collect()
}
fn default_axe_bin() -> PathBuf {
    PathBuf::from("/opt/homebrew/bin/axe")
}

impl UpdaterConfig {
    /// Reads and validates `updater.json`'s text.
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = serde_json::from_str(text).context("not a valid updater config")?;
        config.public_key().context("publicKey")?;
        let manifest = reqwest::Url::parse(&config.manifest_url).context("manifestUrl")?;
        ensure!(manifest.scheme() == "https", "manifestUrl must be an https:// URL");
        let health = reqwest::Url::parse(&config.health_url).context("healthUrl")?;
        ensure!(
            matches!(health.scheme(), "http" | "https")
                && matches!(health.host_str(), Some("127.0.0.1" | "[::1]" | "localhost")),
            "healthUrl must be an http:// URL on loopback (127.0.0.1, [::1] or localhost)"
        );
        let paths = [
            ("installDir", Some(&config.install_dir)),
            ("bin", Some(&config.bin)),
            ("simBin", config.sim_bin.as_ref()),
            ("questionSocket", Some(&config.question_socket)),
            ("axeBin", Some(&config.axe_bin)),
        ];
        for (key, path) in paths {
            ensure!(path.is_none_or(|p| p.is_absolute()), "{key} must be an absolute path");
        }
        ensure!(
            config.keep_versions >= 2,
            "keepVersions must be at least 2: the installed version and the one a rollback puts back"
        );
        ensure!(config.health_timeout_seconds > 0, "healthTimeoutSeconds must be > 0");
        ensure!(
            !config.window_hours.is_empty() && config.window_hours.iter().all(|h| *h < 24),
            "windowHours must list UTC hours, 0 to 23"
        );
        ensure!(
            config.restart_command.first().is_some_and(|p| Path::new(p).is_absolute()),
            "restartCommand must start with the absolute path of a program"
        );
        Ok(config)
    }

    /// `publicKey`, or the key this build pins.
    pub fn public_key(&self) -> Result<PublicKey> {
        match &self.public_key {
            Some(key) => release::parse_key(key),
            None => release::pinned_key().context("set publicKey to the release key"),
        }
    }
}

/// Reads `updater.json` at `path`. Refuses it unless root owns the file and its directory and
/// neither is writable by its group or others: the daemon account must not be able to change
/// what root installs.
pub fn load(path: &Path) -> Result<UpdaterConfig> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    check_trusted(path, meta.uid(), meta.mode(), 0)?;
    let dir = parent_of(path);
    let dir_meta = fs::metadata(&dir).with_context(|| format!("reading {}", dir.display()))?;
    check_trusted(&dir, dir_meta.uid(), dir_meta.mode(), 0)?;
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES).read_to_string(&mut text).with_context(|| format!("reading {}", path.display()))?;
    UpdaterConfig::parse(&text).with_context(|| format!("reading {}", path.display()))
}

/// Refuses a file or directory with owner `uid` and `mode` unless `owner` owns it and neither
/// its group nor others may write it.
pub fn check_trusted(path: &Path, uid: u32, mode: u32, owner: u32) -> Result<()> {
    ensure!(uid == owner, "{} is owned by uid {uid}; it must be owned by uid {owner}", path.display());
    ensure!(
        mode & 0o022 == 0,
        "{} is writable by its group or others (mode {:o}); only its owner may write it",
        path.display(),
        mode & 0o7777
    );
    Ok(())
}

fn parent_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The updater's question on the question socket: may this host restart for this release? The
/// facts come from the verified manifest. The daemon uses them only for the cluster's rollout
/// ([`crate::rollout`]): they set when, never what the updater installs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub version: String,
    pub commit: String,
    pub schema: Schema,
    /// The updater does not take the release, for this reason: the rollout pauses at this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// The hour is outside `windowHours`: the updater will not restart now, whatever the
    /// answer. It asks so that a node in turn, or next, still counts as there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside_window: bool,
}

impl Question {
    pub fn of(release: &Verified) -> Self {
        let m = &release.manifest;
        Self {
            version: release.version.to_string(),
            commit: m.commit.clone(),
            schema: m.schema,
            skipped: None,
            outside_window: false,
        }
    }
}

/// The daemon's answer on the question socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// Leases on this node that have not ended.
    pub active_leases: u64,
    /// The node takes no new leases (`seiji cluster drain`, or its rollout turn).
    pub draining: bool,
    /// The daemon may restart now: it has no active lease and, in a cluster, holds the
    /// release's rollout turn.
    pub may_restart: bool,
    /// Why the cluster's rollout holds this node back, when it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<String>,
}

/// The daemon's question socket: `<dataDir>/run/update.sock`.
pub fn question_socket(config: &Config) -> PathBuf {
    config.data_dir.join("run").join("update.sock")
}

/// The daemon's answer to the updater's question. A single host may restart when it has no
/// active lease. A node of a cluster may restart only when it holds the release's rollout turn
/// and has drained ([`Pool::rollout_turn`]).
pub async fn answer(pool: &Pool, question: &Question) -> Result<Answer> {
    let node = &pool.config.node().node_id;
    let turn = match pool.config.cluster {
        Some(_) => Some(pool.rollout_turn(question).await?),
        None => None,
    };
    let active_leases = pool.store.active_leases_on(node).await?.len() as u64;
    let draining = pool.store.nodes().await?.iter().any(|n| n.id == *node && n.state == DRAINING);
    let (may_restart, wait) = match turn {
        None => (active_leases == 0, None),
        Some(Turn::Restart) => (true, None),
        Some(Turn::Drain) => (false, None),
        Some(Turn::Wait(why)) => (false, Some(why)),
    };
    Ok(Answer { active_leases, draining, may_restart, wait })
}

/// Listens on the question socket (mode `600`, the daemon account's) until `shutdown`. Each
/// connection gets one [`Answer`] as a JSON line, then the socket closes. It is not on the HTTP
/// listener, so nothing reaches it through the public entry.
pub fn listen(pool: Arc<Pool>, shutdown: CancellationToken) -> Result<()> {
    let path = question_socket(&pool.config);
    if let Err(e) = fs::remove_file(&path)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e).with_context(|| format!("removing the old {}", path.display()));
    }
    let listener = tokio::net::UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                conn = listener.accept() => match conn {
                    Ok((stream, _)) => {
                        let pool = pool.clone();
                        tokio::spawn(async move {
                            if let Err(e) = reply(&pool, stream).await {
                                tracing::warn!("answering the updater: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!("update socket: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
                _ = shutdown.cancelled() => break,
            }
        }
        let _ = fs::remove_file(&path);
    });
    Ok(())
}

async fn reply(pool: &Pool, stream: tokio::net::UnixStream) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = Vec::new();
    let mut read = tokio::io::BufReader::new(read.take(MAX_ANSWER_BYTES));
    tokio::time::timeout(Duration::from_secs(5), read.read_until(b'\n', &mut line)).await.context("timed out")??;
    let question: Question = serde_json::from_slice(&line).context("not a question")?;
    let answer = answer(pool, &question).await?;
    tracing::info!(
        version = %question.version,
        active_leases = answer.active_leases,
        may_restart = answer.may_restart,
        wait = answer.wait.as_deref().unwrap_or_default(),
        "the updater asked whether this node may restart"
    );
    let mut line = serde_json::to_vec(&answer)?;
    line.push(b'\n');
    tokio::time::timeout(Duration::from_secs(5), write.write_all(&line)).await.context("timed out")??;
    Ok(())
}

/// Asks the daemon on its question socket whether it may restart now for `question`'s release.
pub async fn ask(socket: &Path, question: &Question) -> Result<Answer> {
    tokio::time::timeout(ANSWER_TIMEOUT, async {
        let stream = tokio::net::UnixStream::connect(socket).await?;
        let (read, mut write) = stream.into_split();
        let mut line = serde_json::to_vec(question)?;
        line.push(b'\n');
        write.write_all(&line).await?;
        write.shutdown().await?;
        let mut buf = Vec::new();
        read.take(MAX_ANSWER_BYTES).read_to_end(&mut buf).await?;
        serde_json::from_slice::<Answer>(&buf).context("not an answer")
    })
    .await
    .context("no answer within 10 s")?
}

/// What one run of the updater did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This host runs the release.
    Current(Version),
    /// The release may install at a later run.
    Deferred(String),
    /// The release is not for this host.
    Skipped(String),
    /// The release is installed and passed the health check.
    Installed(Version),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Current(v) => write!(f, "up to date: this host runs {v}"),
            Outcome::Deferred(why) => write!(f, "deferred: {why}"),
            Outcome::Skipped(why) => write!(f, "skipped: {why}"),
            Outcome::Installed(v) => write!(f, "installed {v}"),
        }
    }
}

/// What the updater does to the host besides its files: restarting the daemon and reading the
/// versions of the host requirements. Tests replace it.
#[async_trait]
pub trait Host: Send + Sync {
    /// Restarts the daemon.
    async fn restart(&self) -> Result<()>;
    /// The installed version of a host requirement's tool (`macos`, `xcode`, `axe`), or `None`
    /// when this host does not check that requirement.
    async fn tool_version(&self, name: &str) -> Result<Option<String>>;
}

/// The real host: `restartCommand`, and the tools' `--version`.
pub struct System {
    restart_command: Vec<String>,
    axe_bin: PathBuf,
}

impl System {
    pub fn new(config: &UpdaterConfig) -> Self {
        Self { restart_command: config.restart_command.clone(), axe_bin: config.axe_bin.clone() }
    }
}

#[async_trait]
impl Host for System {
    async fn restart(&self) -> Result<()> {
        let (program, args) = self.restart_command.split_first().context("restartCommand is empty")?;
        let status = tokio::time::timeout(
            RESTART_TIMEOUT,
            tokio::process::Command::new(program).args(args).stdin(Stdio::null()).kill_on_drop(true).status(),
        )
        .await
        .context("the restart command did not finish within 300 s")?
        .with_context(|| format!("running {program}"))?;
        ensure!(status.success(), "{} exited with {status}", self.restart_command.join(" "));
        Ok(())
    }

    /// The macOS requirements only. On Linux none applies.
    async fn tool_version(&self, name: &str) -> Result<Option<String>> {
        if !cfg!(target_os = "macos") {
            return Ok(None);
        }
        let (program, arg) = match name {
            "macos" => (Path::new("/usr/bin/sw_vers"), "-productVersion"),
            "xcode" => (Path::new("/usr/bin/xcodebuild"), "-version"),
            "axe" => (self.axe_bin.as_path(), "--version"),
            _ => return Ok(None),
        };
        let out = probe(program, arg).await?;
        version_in(&out)
            .map(Some)
            .ok_or_else(|| anyhow!("no version in `{} {arg}`: {:?}", program.display(), out.trim()))
    }
}

/// Runs `program arg` for its output, as `nobody` when the updater is root: Xcode and AXe may
/// belong to an admin account, and root does not run their code.
async fn probe(program: &Path, arg: &str) -> Result<String> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.arg(arg)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", "/var/empty")
        .current_dir("/")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if unsafe { libc::geteuid() } == 0 {
        let nobody = crate::tenant::lookup("nobody")?.context("no account nobody")?;
        cmd.uid(nobody.uid).gid(nobody.gid);
    }
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .with_context(|| format!("`{} {arg}` did not finish within 60 s", program.display()))?
        .with_context(|| format!("running {}", program.display()))?;
    ensure!(
        out.status.success(),
        "`{} {arg}` exited with {}: {}",
        program.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first word of `text` that starts with a digit, up to its last digit or dot:
/// `Xcode 26.0` gives `26.0`.
fn version_in(text: &str) -> Option<String> {
    let word = text.split_whitespace().find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let version: String = word.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    Some(version.trim_end_matches('.').to_string())
}

/// Whether version `have` meets `requirement`, a `>=X.Y[.Z…]` string.
fn meets(have: &str, requirement: &str) -> Result<bool> {
    let min = requirement
        .trim()
        .strip_prefix(">=")
        .ok_or_else(|| anyhow!("host requirement {requirement:?} is not of the form >=X.Y"))?;
    let parts = |s: &str| -> Result<Vec<u64>> {
        s.trim().split('.').map(|p| p.parse().map_err(|_| anyhow!("{s:?} is not a version"))).collect()
    };
    let (mut have, mut min) = (parts(have)?, parts(min)?);
    let len = have.len().max(min.len());
    have.resize(len, 0);
    min.resize(len, 0);
    Ok(have >= min)
}

/// The HTTP client for the release: HTTPS only, redirects included.
pub fn release_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .https_only(true)
        .user_agent(crate::USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(600))
        .build()?)
}

/// `seiji updater`: one check, logged on stderr. Exits 1 when the run fails.
pub async fn main(config_path: &Path) -> Result<()> {
    use tracing_subscriber::{EnvFilter, fmt};
    fmt()
        .with_writer(io::stderr)
        .with_ansi(false)
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "seiji=info".into()))
        .init();
    let result = async {
        ensure!(
            unsafe { libc::geteuid() } == 0,
            "seiji updater runs as root: launchd (dev.seiji.updater) or systemd (seiji-updater.timer) starts it"
        );
        let config = load(config_path)?;
        let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
        run(&config, &current, &release_client()?, &System::new(&config)).await
    }
    .await;
    match result {
        Ok(outcome) => {
            tracing::info!("{outcome}");
            Ok(())
        }
        Err(e) => {
            tracing::error!("{e:#}");
            std::process::exit(1);
        }
    }
}

/// One check: fetch and verify the manifest, decide, and install the release when it is newer,
/// for this host, in the window and the daemon may restart. `current` is the version this host
/// runs. An error leaves the installed files as they were, or puts the previous version back
/// when the new one is not healthy.
pub async fn run(
    config: &UpdaterConfig,
    current: &Version,
    client: &reqwest::Client,
    host: &dyn Host,
) -> Result<Outcome> {
    let key = config.public_key()?;
    let manifest = fetch(client, &config.manifest_url, MAX_MANIFEST_BYTES).await?;
    let signature = fetch(client, &format!("{}.minisig", config.manifest_url), MAX_SIGNATURE_BYTES).await?;
    let signature = String::from_utf8(signature).context("the manifest's signature is not text")?;
    let floor = (!config.allow_downgrade).then_some(current);
    let release = release::verify(&manifest, &signature, &key, floor).context("refusing the release")?;
    let version = release.version.clone();
    let m = &release.manifest;
    tracing::info!("release {version} ({}, commit {}) is signed with the release key", m.channel, m.commit);
    let question = Question::of(&release);

    if !(m.channel == Channel::Stable || config.channel == Channel::Canary) {
        let why = format!("release {version} is a {} release; this host follows {}", m.channel, config.channel);
        return Ok(skip(config, &question, why).await);
    }
    if version == *current {
        return Ok(Outcome::Current(version));
    }
    let updates_from = Version::parse(&m.updates_from)?;
    if *current < updates_from {
        let why = format!("release {version} updates only from {updates_from} or later; this host runs {current}");
        return Ok(skip(config, &question, why).await);
    }
    let targets = targets(config, &release)?;
    let Some(dir) = InstallDir::open(&config.install_dir)? else {
        return Ok(Outcome::Deferred("another seiji updater is running".into()));
    };
    if let Some(reason) = dir.failed(&version)? {
        let why = format!(
            "release {version} failed on this host before ({reason}); delete {} to try it again",
            dir.failed_marker(&version).display()
        );
        return Ok(skip(config, &question, why).await);
    }
    if let Some(reason) = unmet(&m.host, host).await? {
        return Ok(skip(config, &question, format!("release {version}: {reason}")).await);
    }
    let hour = time::OffsetDateTime::now_utc().hour();
    if !config.window_hours.contains(&hour) {
        let outside = Question { outside_window: true, ..question.clone() };
        if let Err(e) = ask(&config.question_socket, &outside).await {
            tracing::warn!("telling the daemon that this hour is outside windowHours: {e:#}");
        }
        return Ok(Outcome::Deferred(format!("{hour}:00 UTC is outside windowHours")));
    }
    if let Some(reason) = not_now(&config.question_socket, &question).await {
        return Ok(Outcome::Deferred(reason));
    }

    let staged = dir.stage(client, &version, &targets).await?;
    // The downloads take a while: ask again right before the restart.
    if let Some(reason) = not_now(&config.question_socket, &question).await {
        let _ = fs::remove_dir_all(&staged);
        return Ok(Outcome::Deferred(reason));
    }
    dir.keep(current, &targets)?;
    let installed = dir.commit(&staged, &version)?;
    let started = async {
        install(&installed, &targets)?;
        tracing::info!("installed {version}; restarting the daemon");
        host.restart().await.context("restarting the daemon")?;
        healthy(config, &version, &m.commit).await
    }
    .await;
    if let Err(e) = started {
        let reason = format!("{e:#}");
        tracing::error!("release {version} failed: {reason}; putting {current} back");
        install(&dir.version_dir(current), &targets)?;
        let _ = fs::remove_dir_all(&installed);
        dir.mark_failed(&version, &reason)?;
        host.restart().await.with_context(|| format!("restarting the daemon on {current}"))?;
        bail!("release {version} failed ({reason}); {current} is back");
    }
    dir.prune(config.keep_versions, &[&version, current])?;
    Ok(Outcome::Installed(version))
}

/// The release's files for this host, and where each goes. Refuses a binary directory that
/// someone but the updater's account may write.
fn targets<'a>(config: &'a UpdaterConfig, release: &'a Verified) -> Result<Vec<(&'a Artifact, &'a Path)>> {
    let mut targets = vec![(release.artifact("seiji", TARGET)?, config.bin.as_path())];
    if let Some(sim) = &config.sim_bin {
        targets.push((release.artifact("seiji-sim", TARGET)?, sim.as_path()));
    }
    for (_, bin) in &targets {
        trusted_dir(&parent_of(bin))?;
    }
    Ok(targets)
}

fn trusted_dir(path: &Path) -> Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(meta.is_dir(), "{} is not a directory", path.display());
    check_trusted(path, meta.uid(), meta.mode(), unsafe { libc::geteuid() })
}

/// The first host requirement this host does not meet.
async fn unmet(requirements: &BTreeMap<String, String>, host: &dyn Host) -> Result<Option<String>> {
    for (name, requirement) in requirements {
        let have = host
            .tool_version(name)
            .await
            .with_context(|| format!("checking the host requirement {name} {requirement}"))?;
        let Some(have) = have else {
            tracing::info!("host requirement {name} {requirement} is not checked on this host");
            continue;
        };
        if !meets(&have, requirement)? {
            return Ok(Some(format!("it needs {name} {requirement}; this host has {have}")));
        }
    }
    Ok(None)
}

/// Why the daemon may not restart now for `question`'s release, or `None` when it may.
async fn not_now(socket: &Path, question: &Question) -> Option<String> {
    match ask(socket, question).await {
        Ok(a) if a.may_restart => None,
        Ok(Answer { wait: Some(why), .. }) => Some(format!("the cluster's rollout: {why}; not now")),
        Ok(a) => Some(format!(
            "the daemon has {} active lease(s){}; not now",
            a.active_leases,
            if a.draining { " and drains" } else { "" }
        )),
        Err(e) => Some(format!("no answer from the daemon on {}: {e:#}", socket.display())),
    }
}

/// Skips the release for `why`, and tells the daemon, so that a cluster's rollout does not wait
/// for this host.
async fn skip(config: &UpdaterConfig, question: &Question, why: String) -> Outcome {
    let skipped = Question { skipped: Some(why.clone()), ..question.clone() };
    if let Err(e) = ask(&config.question_socket, &skipped).await {
        tracing::warn!("telling the daemon that this host skips the release: {e:#}");
    }
    Outcome::Skipped(why)
}

async fn fetch(client: &reqwest::Client, url: &str, max: u64) -> Result<Vec<u8>> {
    let mut resp =
        client.get(url).send().await.and_then(|r| r.error_for_status()).with_context(|| format!("fetching {url}"))?;
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.with_context(|| format!("fetching {url}"))? {
        body.extend_from_slice(&chunk);
        ensure!(body.len() as u64 <= max, "{url} is larger than {max} bytes");
    }
    Ok(body)
}

/// Downloads `artifact` to `to` and checks its size and SHA-256 against the manifest.
async fn download(client: &reqwest::Client, artifact: &Artifact, to: &Path) -> Result<()> {
    let url = &artifact.url;
    let mut resp = client
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .with_context(|| format!("downloading {url}"))?;
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(to)?;
    let mut sha = Sha256::new();
    let mut bytes = 0u64;
    while let Some(chunk) = resp.chunk().await.with_context(|| format!("downloading {url}"))? {
        bytes += chunk.len() as u64;
        ensure!(bytes <= artifact.bytes, "{url} is larger than the manifest's {} bytes", artifact.bytes);
        sha.update(&chunk);
        file.write_all(&chunk)?;
    }
    ensure!(bytes == artifact.bytes, "{url} has {bytes} bytes, not the manifest's {}", artifact.bytes);
    let sum = hex::encode(sha.finalize());
    ensure!(sum == artifact.sha256, "the SHA-256 of {url} is {sum}, not the manifest's {}", artifact.sha256);
    file.sync_all()?;
    Ok(())
}

/// Unpacks the file `name`, and nothing else, from the `.tar.gz` `archive` into `dir`: a
/// regular file, owned by the updater's account, mode `755`.
async fn unpack(archive: &Path, dir: &Path, name: &str) -> Result<()> {
    let out = tokio::process::Command::new("/usr/bin/tar")
        .args(["-x", "-z", "--no-same-owner", "-f"])
        .arg(archive)
        .arg("-C")
        .arg(dir)
        .arg(name)
        .stdin(Stdio::null())
        .output()
        .await
        .context("running /usr/bin/tar")?;
    ensure!(
        out.status.success(),
        "unpacking {name} from {}: {}",
        archive.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let file = dir.join(name);
    let meta = fs::symlink_metadata(&file).with_context(|| format!("{} has no {name}", archive.display()))?;
    ensure!(meta.is_file(), "{name} in {} is not a regular file", archive.display());
    std::os::unix::fs::chown(&file, Some(unsafe { libc::geteuid() }), Some(unsafe { libc::getegid() }))?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Puts each target's file from `from` in place: a copy to `<bin>.new`, then a rename over
/// `<bin>`, so a running process keeps the old file and a new one sees the whole new file. A
/// target without a file in `from` stays as it is.
fn install(from: &Path, targets: &[(&Artifact, &Path)]) -> Result<()> {
    for (artifact, bin) in targets {
        let src = from.join(&artifact.name);
        if !src.is_file() {
            continue;
        }
        let mut new = OsString::from(bin.as_os_str());
        new.push(".new");
        let new = PathBuf::from(new);
        if let Err(e) = fs::remove_file(&new)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e).with_context(|| format!("removing {}", new.display()));
        }
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&new)
            .with_context(|| format!("creating {}", new.display()))?;
        io::copy(&mut fs::File::open(&src)?, &mut out)?;
        out.set_permissions(fs::Permissions::from_mode(0o755))?;
        out.sync_all()?;
        fs::rename(&new, bin).with_context(|| format!("renaming {} over {}", new.display(), bin.display()))?;
        fs::File::open(parent_of(bin))?.sync_all()?;
        tracing::info!("{} is {}", bin.display(), src.display());
    }
    Ok(())
}

/// The install directory: one directory per version, failed versions under `failed/`, and a
/// lock that keeps two runs apart.
struct InstallDir {
    path: PathBuf,
    _lock: fs::File,
}

impl InstallDir {
    /// Creates the directory when it is missing and checks that only the updater's account may
    /// write it and its parent; `None` while another run holds the lock.
    fn open(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        trusted_dir(path)?;
        trusted_dir(&parent_of(path))?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.join(".lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Ok(None);
        }
        Ok(Some(Self { path: path.to_path_buf(), _lock: lock }))
    }

    fn version_dir(&self, version: &Version) -> PathBuf {
        self.path.join(version.to_string())
    }

    fn failed_marker(&self, version: &Version) -> PathBuf {
        self.path.join("failed").join(version.to_string())
    }

    fn failed(&self, version: &Version) -> Result<Option<String>> {
        match fs::read_to_string(self.failed_marker(version)) {
            Ok(reason) => Ok(Some(reason.trim().to_string())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn mark_failed(&self, version: &Version, reason: &str) -> Result<()> {
        fs::create_dir_all(self.path.join("failed"))?;
        fs::write(self.failed_marker(version), format!("{reason}\n"))?;
        Ok(())
    }

    /// Downloads, checks and unpacks the targets into a fresh staging directory. On an error
    /// the staging directory is gone and nothing else changed.
    async fn stage(
        &self,
        client: &reqwest::Client,
        version: &Version,
        targets: &[(&Artifact, &Path)],
    ) -> Result<PathBuf> {
        let stage = self.path.join(format!(".staging-{version}"));
        let result = async {
            fresh_dir(&stage)?;
            for (artifact, _) in targets {
                let archive = stage.join(format!("{}.tar.gz", artifact.name));
                download(client, artifact, &archive).await?;
                unpack(&archive, &stage, &artifact.name).await?;
                fs::remove_file(&archive)?;
            }
            fs::set_permissions(&stage, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = fs::remove_dir_all(&stage);
        }
        result.map(|()| stage)
    }

    /// Keeps the running version's files in `<installDir>/<current>/` for a rollback, unless
    /// they are there already.
    fn keep(&self, current: &Version, targets: &[(&Artifact, &Path)]) -> Result<()> {
        let dest = self.version_dir(current);
        if dest.is_dir() {
            return Ok(());
        }
        let tmp = self.path.join(format!(".keeping-{current}"));
        fresh_dir(&tmp)?;
        for (artifact, bin) in targets {
            if bin.is_file() {
                let to = tmp.join(&artifact.name);
                fs::copy(bin, &to).with_context(|| format!("copying {}", bin.display()))?;
                fs::set_permissions(&to, fs::Permissions::from_mode(0o755))?;
            }
        }
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, &dest)?;
        Ok(())
    }

    /// Moves the staged files to `<installDir>/<version>/`.
    fn commit(&self, stage: &Path, version: &Version) -> Result<PathBuf> {
        let dest = self.version_dir(version);
        if dest.exists() {
            fs::remove_dir_all(&dest)?;
        }
        fs::rename(stage, &dest)?;
        Ok(dest)
    }

    /// Removes all but the newest `keep` versions; `protect` stays in any case.
    fn prune(&self, keep: usize, protect: &[&Version]) -> Result<()> {
        let mut versions = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if let Some(v) = entry.file_name().to_str().and_then(|n| Version::parse(n).ok())
                && entry.file_type()?.is_dir()
            {
                versions.push(v);
            }
        }
        versions.sort_by(|a, b| b.cmp(a));
        for v in versions.iter().skip(keep).filter(|v| !protect.contains(v)) {
            fs::remove_dir_all(self.version_dir(v))?;
            tracing::info!("removed {v} from {}", self.path.display());
        }
        Ok(())
    }
}

fn fresh_dir(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)?;
    }
    fs::create_dir(path).with_context(|| format!("creating {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Within `healthTimeoutSeconds`: the installed `seiji --version` reports the release's commit
/// and the daemon answers `healthUrl`.
async fn healthy(config: &UpdaterConfig, version: &Version, commit: &str) -> Result<()> {
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build()?;
    let expected = format!("seiji {version} ({})", &commit[..10]);
    let timeout = Duration::from_secs(config.health_timeout_seconds);
    let deadline = Instant::now() + timeout;
    loop {
        let err = match check_health(&client, config, &expected).await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        let now = Instant::now();
        if now >= deadline {
            return Err(err.context(format!("not healthy within {} s", timeout.as_secs())));
        }
        tokio::time::sleep((deadline - now).min(Duration::from_secs(1))).await;
    }
}

async fn check_health(client: &reqwest::Client, config: &UpdaterConfig, expected: &str) -> Result<()> {
    let bin = &config.bin;
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::process::Command::new(bin).arg("--version").stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .with_context(|| format!("{} --version did not finish", bin.display()))?
    .with_context(|| format!("running {}", bin.display()))?;
    let printed = String::from_utf8_lossy(&out.stdout);
    let printed = printed.trim();
    ensure!(
        out.status.success() && printed == expected,
        "{} --version prints {printed:?}, not {expected:?}",
        bin.display()
    );
    let url = &config.health_url;
    let resp = client.get(url).send().await.with_context(|| format!("{url} does not answer"))?;
    ensure!(resp.status().is_success(), "{url} answers {}", resp.status());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tool_versions() {
        assert_eq!(version_in("Xcode 26.0\nBuild version 17A324\n").as_deref(), Some("26.0"));
        assert_eq!(version_in("26.0.1\n").as_deref(), Some("26.0.1"));
        assert_eq!(version_in("axe version 2.0.4.").as_deref(), Some("2.0.4"));
        assert_eq!(version_in("no version"), None);
    }

    #[test]
    fn compares_host_requirements() {
        assert!(meets("26.0", ">=26.0").unwrap());
        assert!(meets("26.0.1", ">=26").unwrap());
        assert!(meets("2.0.10", ">=2.0.4").unwrap());
        assert!(!meets("25.4", ">=26.0").unwrap());
        assert!(!meets("2.0", ">=2.0.4").unwrap());
        assert!(meets("1.0", "9.x").is_err());
    }
}
