use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use rmcp::schemars;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Ios,
    Android,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Ios => "ios",
            Platform::Android => "android",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "ios" => Ok(Platform::Ios),
            "android" => Ok(Platform::Android),
            other => bail!("unknown platform {other:?}"),
        }
    }
}

/// How tenant commands (simctl, emulator, maestro) are executed on the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolationMode {
    /// Every tenant is a dedicated OS account; commands run as that account through
    /// `sudo seiji exec-as`, so simulators, files and processes are separated by the OS.
    OsUser,
    /// Every command runs as the daemon's own account; separation is enforced only by Seiji.
    Shared,
}

impl IsolationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationMode::OsUser => "os_user",
            IsolationMode::Shared => "shared",
        }
    }
}

/// What a node does in the cluster.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Runs devices.
    #[default]
    Device,
    /// Holds the store and runs no devices.
    Control,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Device => "device",
            Role::Control => "control",
        }
    }
}

/// This node in the cluster. Without a `cluster` section the host is the single node `local`.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Cluster {
    /// The node's id in every table (`nodes.id`, `leases.node_id`). Unique and stable.
    pub node_id: String,
    #[serde(default)]
    pub role: Role,
    /// `host:port` addresses other nodes reach this node on, in order of preference.
    #[serde(default)]
    pub advertise: Vec<String>,
    /// The node's own base URL, for viewer and forward links; `listen.publicUrl` when unset.
    pub public_url: Option<String>,
    /// Free key-value pairs: where the node is, a hardware trait.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default = "default_heartbeat")]
    pub heartbeat_seconds: u64,
    /// A node without a heartbeat for this long counts as lost.
    #[serde(default = "default_worker_lost")]
    pub worker_lost_seconds: u64,
    /// The node API: its listener and this node's TLS files. Without it the node serves no
    /// node API.
    pub node_api: Option<NodeApi>,
    /// Enrollment: this node holds the enrollment CA, signs the certificates of joining nodes
    /// and renews node certificates. Needs `nodeApi`; a node of any role may hold it.
    pub enrollment: Option<Enrollment>,
    /// The rollout of a new release over the nodes ([`crate::rollout`]). The node that finds a
    /// release first writes its values into the release's rollout.
    #[serde(default)]
    pub updates: Updates,
}

/// How a release rolls out over the cluster: one node at a time, canaries first.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Updates {
    /// `approve`: a rollout waits for `seiji cluster update approve`; `auto`: it starts at once.
    #[serde(default)]
    pub mode: UpdateMode,
    /// The nodes that update first, in order. Empty: the node with the fewest active leases.
    #[serde(default)]
    pub canary: Vec<String>,
    /// How long a canary runs the new release before the next node's turn.
    #[serde(default = "default_soak_minutes")]
    pub soak_minutes: u64,
    /// With `healthSeconds`: how long the node in turn may go without its updater asking before
    /// any node pauses the rollout. A node whose leases have not ended keeps its turn while its
    /// updater asks; no lease ends for an update.
    #[serde(default = "default_drain_max_minutes")]
    pub drain_max_minutes: u64,
    /// How long a node has, from its restart, to heartbeat with the release's commit.
    #[serde(default = "default_health_seconds")]
    pub health_seconds: u64,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            mode: UpdateMode::default(),
            canary: Vec::new(),
            soak_minutes: default_soak_minutes(),
            drain_max_minutes: default_drain_max_minutes(),
            health_seconds: default_health_seconds(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    #[default]
    Approve,
    Auto,
}

fn default_soak_minutes() -> u64 {
    30
}
fn default_drain_max_minutes() -> u64 {
    60
}
fn default_health_seconds() -> u64 {
    300
}

/// The enrollment listener and the enrollment CA's files ([`crate::join`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Enrollment {
    /// `host:port` the enrollment endpoint listens on: server-only TLS, no client certificate.
    #[serde(default = "default_enrollment_listen")]
    pub listen: String,
    /// The enrollment CA's certificate (`enrollment-ca.pem` of `seiji cluster ca init`).
    pub ca_cert_file: PathBuf,
    /// The enrollment CA's private key. It signs node certificates.
    pub ca_key_file: PathBuf,
    /// The store CA's certificate (`store-ca.pem`): it signs the short store certificates that an
    /// `active` or `draining` node gets for `rqlited`.
    pub store_ca_cert_file: PathBuf,
    /// The store CA's private key.
    pub store_ca_key_file: PathBuf,
    /// The enrollment URL that join commands name; `https://<first advertise host>:<listen
    /// port>` when unset. Its host must be one of this node's certificate names.
    pub url: Option<String>,
}

fn default_enrollment_listen() -> String {
    "0.0.0.0:4782".into()
}

/// The node API's listener and TLS files ([`crate::node_api`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NodeApi {
    /// `host:port` the node API listens on.
    #[serde(default = "default_node_api_listen")]
    pub listen: String,
    /// The cluster's root CA certificate: the only issuer the node API trusts, as server and as
    /// client.
    pub ca_file: PathBuf,
    /// This node's certificate, then the enrollment CA's certificate.
    pub cert_file: PathBuf,
    /// This node's private key.
    pub key_file: PathBuf,
}

fn default_node_api_listen() -> String {
    "0.0.0.0:4781".into()
}

fn default_heartbeat() -> u64 {
    5
}
fn default_worker_lost() -> u64 {
    60
}

/// The node id of a host without a `cluster` section.
pub const LOCAL_NODE: &str = "local";

static SINGLE_HOST: LazyLock<Cluster> = LazyLock::new(|| Cluster {
    node_id: LOCAL_NODE.into(),
    role: Role::Device,
    advertise: Vec::new(),
    public_url: None,
    labels: BTreeMap::new(),
    heartbeat_seconds: default_heartbeat(),
    worker_lost_seconds: default_worker_lost(),
    node_api: None,
    enrollment: None,
    updates: Updates::default(),
});

/// A node id: 1-63 chars of `[a-z0-9-]`, not starting with `-`.
pub fn valid_node_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `host:port` with a host and a port number.
pub fn valid_address(addr: &str) -> bool {
    addr.rsplit_once(':').is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0))
}

/// The host of `host:port`, without the brackets of an IPv6 address.
pub fn address_host(addr: &str) -> Option<&str> {
    let (host, _) = addr.rsplit_once(':')?;
    Some(host.trim_start_matches('[').trim_end_matches(']'))
}

/// The host of an `https://` URL, without the brackets of an IPv6 address; `None` for another
/// scheme.
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    Some(match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => authority.rsplit_once(':').map_or(authority, |(h, _)| h),
    })
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Isolation {
    pub mode: IsolationMode,
    /// OS account name = prefix + Seiji user name.
    #[serde(default = "default_user_prefix")]
    pub user_prefix: String,
    /// Absolute path of the seiji binary that sudoers allows (`exec-as`, `kill-as`).
    #[serde(default = "default_helper")]
    pub helper: PathBuf,
}

fn default_user_prefix() -> String {
    "seiji-".into()
}
fn default_helper() -> PathBuf {
    PathBuf::from("/usr/local/bin/seiji")
}

#[derive(Debug, Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Quota {
    /// Device-minutes per calendar month (UTC). Boot time counts: the device holds host resources while booting.
    pub monthly_minutes: i64,
    /// When true, admission and the reaper skip the monthly budget check. Usage is still metered.
    #[serde(default)]
    pub monthly_unlimited: bool,
    /// Devices one user may hold at the same time.
    pub max_concurrent: i64,
    /// Hard cap on one lease's wall-clock length.
    pub max_lease_minutes: i64,
    /// A lease with no tool call for this long is released.
    pub idle_minutes: i64,
    /// Builds the user may keep at the same time; `None` falls back to `maxBuildsPerUser`.
    #[serde(default)]
    pub max_builds: Option<i64>,
}

impl Quota {
    /// The budget may be 0; every other limit, `maxBuilds` included when set, is at least 1.
    pub fn is_valid(&self) -> bool {
        self.monthly_minutes >= 0
            && self.max_concurrent >= 1
            && self.max_lease_minutes >= 1
            && self.idle_minutes >= 1
            && self.max_builds.is_none_or(|n| n >= 1)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Listen {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// `Host` header values the MCP endpoint accepts (DNS-rebinding guard). Add your public hostname.
    #[serde(default = "default_allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    /// Base URL agents use to reach Seiji, e.g. `https://seiji.example.com`. Download links in
    /// tool results are absolute when it is set and server-relative otherwise.
    pub public_url: Option<String>,
}

fn default_host() -> String {
    "127.0.0.1".into()
}
fn default_port() -> u16 {
    4780
}
fn default_allowed_hosts() -> Vec<String> {
    vec!["localhost".into(), "127.0.0.1".into()]
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Capacity {
    pub ios: i64,
    pub android: i64,
}

#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IosModel {
    /// e.g. `com.apple.CoreSimulator.SimDeviceType.iPhone-16`
    pub device_type: String,
    /// e.g. `com.apple.CoreSimulator.SimRuntime.iOS-18-5`
    pub runtime: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Ios {
    pub models: BTreeMap<String, IosModel>,
    pub default_model: String,
    #[serde(default = "default_ios_boot_timeout")]
    pub boot_timeout_seconds: u64,
    /// Stop the push daemon (`apsd`) in each simulator after boot. Where the host cannot give a
    /// simulator its push certificate (a tenant account that never logged in), `apsd`
    /// reconnects several times a second and floods `cfprefsd`, which slows every app.
    #[serde(default = "default_stop_push_daemon")]
    pub stop_push_daemon: bool,
}

fn default_stop_push_daemon() -> bool {
    true
}

fn default_ios_boot_timeout() -> u64 {
    180
}

#[derive(Debug, Clone, PartialEq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AndroidModel {
    pub avd: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Android {
    pub sdk_root: PathBuf,
    /// AVD directory readable by every tenant (emulators run with `-read-only`, so it is never written).
    pub avd_home: PathBuf,
    pub models: BTreeMap<String, AndroidModel>,
    pub default_model: String,
    /// Even console ports reserved for Seiji's emulators.
    #[serde(default = "default_console_ports")]
    pub console_port_range: (u16, u16),
    #[serde(default = "default_android_boot_timeout")]
    pub boot_timeout_seconds: u64,
    /// Extra emulator flags. The default renders on the CPU, which works on a headless host.
    #[serde(default = "default_emulator_args")]
    pub emulator_args: Vec<String>,
}

fn default_emulator_args() -> Vec<String> {
    ["-gpu", "swiftshader_indirect", "-no-audio", "-no-boot-anim"].map(String::from).to_vec()
}

fn default_console_ports() -> (u16, u16) {
    (5600, 5640)
}
fn default_android_boot_timeout() -> u64 {
    240
}

impl Android {
    pub fn adb(&self) -> PathBuf {
        self.sdk_root.join("platform-tools/adb")
    }
    pub fn emulator(&self) -> PathBuf {
        self.sdk_root.join("emulator/emulator")
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Maestro {
    #[serde(default = "default_maestro_bin")]
    pub bin: PathBuf,
    /// JAVA_HOME passed to Maestro; tenant accounts have no shell profile.
    pub java_home: Option<PathBuf>,
    #[serde(default = "default_flow_timeout")]
    pub flow_timeout_seconds: u64,
}

fn default_maestro_bin() -> PathBuf {
    PathBuf::from("/opt/maestro/bin/maestro")
}
fn default_flow_timeout() -> u64 {
    600
}

/// AXe drives iOS simulators through the accessibility tree (taps, typing, gestures).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Axe {
    pub bin: PathBuf,
    /// Longest single AXe command (one action).
    pub step_timeout_seconds: u64,
}

impl Default for Axe {
    fn default() -> Self {
        Self { bin: PathBuf::from("/opt/homebrew/bin/axe"), step_timeout_seconds: 60 }
    }
}

/// Recorded runs: what is kept, how much, and for how long.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Evidence {
    /// Runs and their files are deleted this long after they end.
    pub retention_hours: i64,
    /// Total evidence one user may keep; a new run is refused above it.
    pub max_bytes_per_user: u64,
    /// Files one run may keep; files past it are listed as truncated in the manifest.
    pub max_run_bytes: u64,
    /// Longest `run_actions` run, all steps included.
    pub max_run_seconds: u64,
    /// Most steps in one `run_actions` call.
    pub max_steps: usize,
}

impl Default for Evidence {
    fn default() -> Self {
        Self {
            retention_hours: 168,
            max_bytes_per_user: 5 * 1024 * 1024 * 1024,
            max_run_bytes: 2 * 1024 * 1024 * 1024,
            max_run_seconds: 1800,
            max_steps: 200,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Xctest {
    /// `run_xctest` executes the uploaded test code as the tenant; set false to refuse it.
    pub enabled: bool,
    /// Longest `xcodebuild test-without-building` run.
    pub timeout_seconds: u64,
}

impl Default for Xctest {
    fn default() -> Self {
        Self { enabled: true, timeout_seconds: 3600 }
    }
}

/// The live screen viewer (`/view/…`), opened from Tern or from a `share_screen` link.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Viewer {
    /// The `seiji-sim` screen helper: captures and encodes the screen, sends touch and keys.
    pub sim_bin: PathBuf,
    /// Highest frames per second of the stream, 1-60.
    pub fps: u8,
    /// Frame scale, 0.1-1 (0.5 halves each side of the simulator's pixels).
    pub scale: f64,
    /// Target H.264 bitrate in kilobits per second, 100-20000.
    pub bitrate_kbps: u32,
    /// Open streams per lease.
    pub max_viewers_per_lease: usize,
    /// A viewer session lasts at most this long (and never past its lease).
    pub session_hours: i64,
    /// The longest a touch move or lift waits to keep a gesture's own spacing, 0-1000 ms. An
    /// admin can change it while Seiji runs (`PUT /v1/admin/viewer`).
    pub pace_max_ms: u32,
    /// The stream and input over WebRTC (UDP), next to the WebSocket.
    pub webrtc: Webrtc,
    /// Session recordings: the screen, every input and frame with its stages, and the app's log.
    pub recording: Recording,
}

impl Default for Viewer {
    fn default() -> Self {
        Self {
            sim_bin: PathBuf::from("/usr/local/bin/seiji-sim"),
            fps: 30,
            scale: 0.5,
            bitrate_kbps: 2500,
            max_viewers_per_lease: 4,
            session_hours: 12,
            pace_max_ms: 80,
            webrtc: Webrtc::default(),
            recording: Recording::default(),
        }
    }
}

/// Session recordings (`<dataDir>/recordings/`). An admin turns them on and off while Seiji runs
/// (`PUT /v1/admin/viewer`); this is the state at start.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Recording {
    /// On at start: every viewer session is recorded.
    pub enabled: bool,
    /// The reaper deletes a recording this long after it ended, 1-720.
    pub retention_hours: u64,
    /// The most bytes all recordings may take: the recording that passes it stops there.
    pub max_bytes: u64,
    /// An OTLP/HTTP collector (`<url>/v1/traces`) that also gets every recording's spans.
    pub otlp_endpoint: Option<String>,
}

impl Default for Recording {
    fn default() -> Self {
        Self { enabled: false, retention_hours: 72, max_bytes: 20 << 30, otlp_endpoint: None }
    }
}

impl Webrtc {
    /// Why WebRTC cannot run with these ports and addresses; `None` when it can. Checked at load
    /// when `enabled`, and when an admin turns it on.
    pub fn problem(&self) -> Option<&'static str> {
        if self.ports[0] == 0 || self.ports[0] > self.ports[1] {
            return Some("viewer.webrtc.ports must be [first, last] with 0 < first <= last");
        }
        if self.candidates.is_empty() && self.bind.is_unspecified() {
            return Some("viewer.webrtc.candidates: set the addresses that pages reach this host at");
        }
        None
    }
}

/// WebRTC for the viewer: each page that asks gets one UDP port from `ports` for its video and
/// input. The page keeps the WebSocket for everything else, and falls back to it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Webrtc {
    /// Off: pages stream over the WebSocket only.
    pub enabled: bool,
    /// The address the UDP sockets bind to.
    pub bind: std::net::IpAddr,
    /// The UDP ports to use, `[first, last]`: one per open WebRTC session.
    pub ports: [u16; 2],
    /// The addresses pages reach this host at (ICE host candidates). Empty: `bind`.
    pub candidates: Vec<std::net::IpAddr>,
}

impl Default for Webrtc {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            ports: [50000, 50099],
            candidates: Vec::new(),
        }
    }
}

/// `seiji forward`: tunnels from a lease's host loopback to a port on the developer's machine
/// (a Metro bundler, for one).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Forward {
    /// Off: `/v1/leases/{id}/forward` answers 403.
    pub enabled: bool,
    /// Open tunnels per lease.
    pub max_per_lease: usize,
}

impl Default for Forward {
    fn default() -> Self {
        Self { enabled: true, max_per_lease: 4 }
    }
}

/// Where the state lives: the SQLite file `<dataDir>/seiji.db`, or an rqlite cluster.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Store {
    pub kind: StoreKind,
    /// rqlite's HTTP API, usually the `rqlited` on this host: `https://127.0.0.1:4001`.
    pub url: Option<String>,
    /// The CA that signed rqlite's server certificate; then only that CA is trusted.
    pub ca_file: Option<PathBuf>,
    /// This node's client certificate for rqlite's mutual TLS, with `key_file`.
    pub cert_file: Option<PathBuf>,
    pub key_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoreKind {
    #[default]
    Sqlite,
    Rqlite,
}

impl Store {
    /// Why this section is wrong; `None` when it is fine.
    fn problem(&self) -> Option<&'static str> {
        let tls = self.ca_file.is_some() || self.cert_file.is_some() || self.key_file.is_some();
        let url = self.url.as_deref();
        if self.kind == StoreKind::Sqlite {
            return (url.is_some() || tls)
                .then_some("store.url, caFile, certFile and keyFile are only for store.kind \"rqlite\"");
        }
        let Some(url) = url else { return Some("store.url is required when store.kind is \"rqlite\"") };
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Some("store.url must start with https:// or http://");
        }
        if tls && !url.starts_with("https://") {
            return Some("store.caFile, certFile and keyFile need an https:// store.url");
        }
        if self.cert_file.is_some() != self.key_file.is_some() {
            return Some("store.certFile and store.keyFile must be set together");
        }
        None
    }
}

/// The largest object one S3 `PUT` takes.
pub const MAX_OBJECT_BYTES: u64 = 5 << 30;

/// The S3 bucket (or S3-compatible server) that keeps builds and run files, so that every node
/// reads them. The credentials come from the environment, never from this file
/// ([`crate::storage`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Storage {
    pub bucket: String,
    pub region: String,
    /// An S3-compatible server instead of `https://s3.<region>.amazonaws.com`.
    pub endpoint: Option<String>,
    /// Put before every key, e.g. `seiji/`.
    #[serde(default)]
    pub prefix: String,
    /// `<endpoint>/<bucket>/<key>` instead of `<bucket>.<endpoint host>/<key>`.
    #[serde(default)]
    pub path_style: bool,
}

impl Storage {
    /// Why this section is wrong; `None` when it is fine.
    fn problem(&self) -> Option<String> {
        let b = self.bucket.as_bytes();
        let edge = |c: Option<&u8>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
        if !(3..=63).contains(&b.len())
            || !b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'.' || *c == b'-')
            || !edge(b.first())
            || !edge(b.last())
        {
            return Some(
                "storage.bucket must be 3-63 chars of [a-z0-9.-], starting and ending with a letter or digit".into(),
            );
        }
        if self.region.is_empty()
            || !self.region.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Some("storage.region must be a region name such as \"eu-west-1\"".into());
        }
        if let Some(endpoint) = &self.endpoint {
            let Ok(url) = reqwest::Url::parse(endpoint) else {
                return Some("storage.endpoint must be a URL".into());
            };
            let loopback = match url.host_str() {
                Some("localhost") => true,
                Some(h) => h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback()),
                None => false,
            };
            if !(url.scheme() == "https" || url.scheme() == "http" && loopback) {
                return Some("storage.endpoint must be https://, or http:// to a loopback address".into());
            }
        }
        let p = &self.prefix;
        if !p.is_empty()
            && (!p.ends_with('/')
                || p.starts_with('/')
                || p.contains("//")
                || !p.chars().all(|c| c.is_ascii_alphanumeric() || "/-_.".contains(c)))
        {
            return Some("storage.prefix must be empty or like \"seiji/\": [A-Za-z0-9/-_.], ending with /".into());
        }
        if let Err(e) = crate::storage::bucket(self) {
            return Some(format!("storage: {e}"));
        }
        None
    }
}

/// The hourly backup of the store into the bucket of `storage` ([`crate::backup`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Backup {
    /// Takes the hourly backup when the config has `storage`; false: no node of this config does.
    pub enabled: bool,
    /// Backups are deleted this many days after they were taken.
    pub keep_days: i64,
}

impl Default for Backup {
    fn default() -> Self {
        Self { enabled: true, keep_days: 30 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: Listen,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub store: Store,
    /// The S3 bucket of builds, run files and backups; absent: builds and run files stay in
    /// `dataDir`, and no backup is taken.
    pub storage: Option<Storage>,
    #[serde(default)]
    pub backup: Backup,
    /// Maximum number of Seiji users (seats).
    pub seats: i64,
    /// Price of one device-hour, used to estimate spend.
    pub cost_per_device_hour_usd: Option<f64>,
    /// Host-wide simultaneous devices per platform. Rule of thumb: ~1.5 GiB RAM per iOS sim, ~4 GiB per emulator.
    pub capacity: Capacity,
    /// Quota given to `seiji user add` when flags are omitted.
    pub default_quota: Quota,
    pub isolation: Isolation,
    pub ios: Option<Ios>,
    pub android: Option<Android>,
    /// Optional: only `run_flow` and Android screen inspection need Maestro.
    pub maestro: Option<Maestro>,
    #[serde(default)]
    pub axe: Axe,
    #[serde(default)]
    pub evidence: Evidence,
    #[serde(default)]
    pub xctest: Xctest,
    #[serde(default)]
    pub viewer: Viewer,
    #[serde(default)]
    pub forward: Forward,
    #[serde(default = "default_max_upload")]
    pub max_upload_bytes: u64,
    /// Uploaded and downloaded builds are deleted this long after they arrive.
    #[serde(default = "default_app_retention")]
    pub app_retention_hours: i64,
    /// Builds a user without its own `maxBuilds` may keep at the same time; older ones expire
    /// with `appRetentionHours`.
    #[serde(default = "default_max_builds")]
    pub max_builds_per_user: i64,
    /// User names allowed to call admin endpoints. Authority is config-only, never client-supplied.
    #[serde(default)]
    pub admin_users: Vec<String>,
    /// This node in the cluster; absent on a single host.
    pub cluster: Option<Cluster>,
}

fn default_listen() -> Listen {
    Listen { host: default_host(), port: default_port(), allowed_hosts: default_allowed_hosts(), public_url: None }
}
fn default_data_dir() -> PathBuf {
    PathBuf::from("./data")
}
fn default_max_upload() -> u64 {
    1024 * 1024 * 1024
}
fn default_app_retention() -> i64 {
    72
}
fn default_max_builds() -> i64 {
    10
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("."));
        Self::parse(&text, base)
    }

    pub fn parse(text: &str, base_dir: &Path) -> Result<Self> {
        let mut config: Config = serde_json::from_str(text).context("parsing config")?;
        if let Some(ios) = &config.ios
            && !ios.models.contains_key(&ios.default_model)
        {
            bail!("ios.defaultModel {:?} is not in ios.models", ios.default_model);
        }
        if let Some(android) = &config.android {
            if !android.models.contains_key(&android.default_model) {
                bail!("android.defaultModel {:?} is not in android.models", android.default_model);
            }
            let (lo, hi) = android.console_port_range;
            // The emulator accepts even console ports 5554-5682; the adb port is console + 1.
            if lo % 2 != 0 || hi <= lo || lo < 5554 || hi > 5682 {
                bail!("android.consolePortRange must be [even, larger] within 5554-5682");
            }
            if android.boot_timeout_seconds == 0 {
                bail!("android.bootTimeoutSeconds must be > 0");
            }
        }
        if config.ios.as_ref().is_some_and(|ios| ios.boot_timeout_seconds == 0) {
            bail!("ios.bootTimeoutSeconds must be > 0");
        }
        if config.seats < 1 {
            bail!("seats must be >= 1");
        }
        if config.capacity.ios < 0 || config.capacity.android < 0 {
            bail!("capacity values must be >= 0");
        }
        if !config.default_quota.is_valid() {
            bail!("defaultQuota: monthlyMinutes must be >= 0 and the other limits >= 1");
        }
        if config.listen.allowed_hosts.is_empty() {
            // An empty list would switch the DNS-rebinding check off entirely.
            bail!("listen.allowedHosts must not be empty");
        }
        if config.maestro.as_ref().is_some_and(|m| m.flow_timeout_seconds == 0)
            || config.app_retention_hours < 1
            || config.max_builds_per_user < 1
        {
            bail!("maestro.flowTimeoutSeconds, appRetentionHours and maxBuildsPerUser must be > 0");
        }
        let ev = &config.evidence;
        if ev.retention_hours < 1
            || ev.max_run_seconds == 0
            || ev.max_steps == 0
            || ev.max_run_bytes == 0
            || ev.max_bytes_per_user == 0
        {
            bail!("evidence.retentionHours, maxRunSeconds, maxSteps, maxRunBytes and maxBytesPerUser must be > 0");
        }
        if config.axe.step_timeout_seconds == 0 || config.xctest.timeout_seconds == 0 {
            bail!("axe.stepTimeoutSeconds and xctest.timeoutSeconds must be > 0");
        }
        let v = &config.viewer;
        if !(1..=60).contains(&v.fps)
            || !(0.1..=1.0).contains(&v.scale)
            || !(100..=20_000).contains(&v.bitrate_kbps)
            || v.max_viewers_per_lease == 0
            || v.session_hours < 1
            || v.pace_max_ms > 1000
        {
            bail!(
                "viewer: fps 1-60, scale 0.1-1, bitrateKbps 100-20000, paceMaxMs 0-1000, maxViewersPerLease and sessionHours must be > 0"
            );
        }
        if v.webrtc.enabled
            && let Some(problem) = v.webrtc.problem()
        {
            bail!("{problem}");
        }
        let r = &v.recording;
        if !(1..=720).contains(&r.retention_hours) || r.max_bytes < 64 << 20 {
            bail!("viewer.recording: retentionHours 1-720, maxBytes at least 67108864 (64 MiB)");
        }
        if let Some(url) = &r.otlp_endpoint
            && !(url.starts_with("https://") || url.starts_with("http://"))
        {
            bail!("viewer.recording.otlpEndpoint must start with https:// or http://");
        }
        if config.forward.max_per_lease == 0 {
            bail!("forward.maxPerLease must be > 0");
        }
        if let Some(url) = &config.listen.public_url
            && !(url.starts_with("https://") || url.starts_with("http://"))
        {
            bail!("listen.publicUrl must start with https:// or http://");
        }
        for name in &config.admin_users {
            if name.is_empty()
                || name.len() > 32
                || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                bail!("adminUsers: {name:?} is not a valid user name (1-32 chars of [a-z0-9-])");
            }
        }
        if let Some(problem) = config.store.problem() {
            bail!("{problem}");
        }
        if let Some(s) = &config.storage {
            if let Some(problem) = s.problem() {
                bail!("{problem}");
            }
            if config.max_upload_bytes > MAX_OBJECT_BYTES || ev.max_run_bytes > MAX_OBJECT_BYTES {
                bail!(
                    "with storage, maxUploadBytes and evidence.maxRunBytes must be at most {MAX_OBJECT_BYTES} (5 GiB)"
                );
            }
        }
        if !(1..=3650).contains(&config.backup.keep_days) {
            bail!("backup.keepDays must be 1-3650");
        }
        if let Some(c) = &config.cluster {
            let id = &c.node_id;
            if !valid_node_id(id) {
                bail!("cluster.nodeId {id:?} must be 1-63 chars of [a-z0-9-], not starting with -");
            }
            if let Some(addr) = c.advertise.iter().find(|a| !valid_address(a)) {
                bail!("cluster.advertise: {addr:?} is not host:port");
            }
            if let Some(url) = &c.public_url
                && !(url.starts_with("https://") || url.starts_with("http://"))
            {
                bail!("cluster.publicUrl must start with https:// or http://");
            }
            if c.labels.keys().any(|k| k.is_empty()) {
                bail!("cluster.labels: a label name must not be empty");
            }
            if c.heartbeat_seconds == 0 || c.worker_lost_seconds < c.heartbeat_seconds.saturating_mul(2) {
                bail!("cluster.heartbeatSeconds must be > 0 and cluster.workerLostSeconds at least twice it");
            }
            if c.role == Role::Control && (config.ios.is_some() || config.android.is_some()) {
                bail!("cluster.role \"control\" runs no devices: remove the ios and android sections");
            }
            // Port 0 takes a free port, as the tests do.
            if let Some(api) = &c.node_api
                && !api
                    .listen
                    .rsplit_once(':')
                    .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
            {
                bail!("cluster.nodeApi.listen: {:?} is not host:port", api.listen);
            }
            if let Some(e) = &c.enrollment {
                if c.node_api.is_none() {
                    bail!("cluster.enrollment needs cluster.nodeApi");
                }
                if !e
                    .listen
                    .rsplit_once(':')
                    .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
                {
                    bail!("cluster.enrollment.listen: {:?} is not host:port", e.listen);
                }
                match &e.url {
                    Some(url) => {
                        let host = url_host(url);
                        let names = c.advertise.iter().filter_map(|a| address_host(a));
                        if !host.is_some_and(|h| h == c.node_id || names.clone().any(|n| n == h)) {
                            bail!(
                                "cluster.enrollment.url must be https:// with a host that the node's certificate names: cluster.nodeId or a host of cluster.advertise"
                            );
                        }
                    }
                    None if c.advertise.is_empty() => {
                        bail!("cluster.enrollment needs cluster.advertise or cluster.enrollment.url")
                    }
                    None => {}
                }
            }
            if let Some(id) = c.updates.canary.iter().find(|id| !valid_node_id(id)) {
                bail!("cluster.updates.canary: {id:?} is not a node id");
            }
            if c.updates.health_seconds == 0 || c.updates.drain_max_minutes == 0 {
                bail!("cluster.updates.healthSeconds and cluster.updates.drainMaxMinutes must be > 0");
            }
        }
        if config.data_dir.is_relative() {
            config.data_dir = base_dir.join(&config.data_dir);
        }
        let (node_api, enrollment) = match config.cluster.as_mut() {
            Some(c) => (c.node_api.as_mut(), c.enrollment.as_mut()),
            None => (None, None),
        };
        let node_api_files = node_api.into_iter().flat_map(|a| [&mut a.ca_file, &mut a.cert_file, &mut a.key_file]);
        let enrollment_files = enrollment.into_iter().flat_map(|e| {
            [&mut e.ca_cert_file, &mut e.ca_key_file, &mut e.store_ca_cert_file, &mut e.store_ca_key_file]
        });
        for f in node_api_files.chain(enrollment_files).chain(
            [&mut config.store.ca_file, &mut config.store.cert_file, &mut config.store.key_file].into_iter().flatten(),
        ) {
            if f.is_relative() {
                *f = base_dir.join(&*f);
            }
        }
        Ok(config)
    }

    /// Builds `quota`'s user may keep: its own `maxBuilds`, or `maxBuildsPerUser`.
    pub fn max_builds(&self, quota: &Quota) -> i64 {
        quota.max_builds.unwrap_or(self.max_builds_per_user)
    }

    pub fn capacity(&self, platform: Platform) -> i64 {
        match platform {
            Platform::Ios if self.ios.is_some() => self.capacity.ios,
            Platform::Android if self.android.is_some() => self.capacity.android,
            _ => 0,
        }
    }

    /// How long a boot of `platform` may take on this host; 0 without the platform.
    pub fn boot_timeout_seconds(&self, platform: Platform) -> u64 {
        match platform {
            Platform::Ios => self.ios.as_ref().map_or(0, |c| c.boot_timeout_seconds),
            Platform::Android => self.android.as_ref().map_or(0, |c| c.boot_timeout_seconds),
        }
    }

    /// This node: the `cluster` section, or the single host `local` with the defaults.
    pub fn node(&self) -> &Cluster {
        self.cluster.as_ref().unwrap_or(&SINGLE_HOST)
    }

    /// The node's own base URL: `cluster.publicUrl`, else `listen.publicUrl`, else empty.
    pub fn node_public_url(&self) -> &str {
        self.node().public_url.as_deref().or(self.listen.public_url.as_deref()).unwrap_or_default()
    }

    /// The URL join commands name for this node's enrollment endpoint: `cluster.enrollment.url`,
    /// else `https://<first advertise host>:<enrollment listen port>`. `None` without
    /// `cluster.enrollment`.
    pub fn enrollment_url(&self) -> Option<String> {
        let node = self.node();
        let e = node.enrollment.as_ref()?;
        if let Some(url) = &e.url {
            return Some(url.trim_end_matches('/').to_string());
        }
        let host = node.advertise.first()?.rsplit_once(':')?.0;
        let port = e.listen.rsplit_once(':')?.1;
        Some(format!("https://{host}:{port}"))
    }

    pub fn default_model(&self, platform: Platform) -> Option<&str> {
        match platform {
            Platform::Ios => self.ios.as_ref().map(|c| c.default_model.as_str()),
            Platform::Android => self.android.as_ref().map(|c| c.default_model.as_str()),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("seiji.db")
    }
}
