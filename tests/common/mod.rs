//! Test harness: real HTTP + MCP, the device layer faked (no simulators in CI), a stub `maestro`.

#![allow(dead_code)]

pub mod db;
pub mod s3;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use async_trait::async_trait;
use rmcp::{
    RoleClient, ServiceExt,
    model::{CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation},
    service::RunningService,
    transport::{StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig},
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use seiji::cluster::{CatalogModel, HostFacts, ModelSpec};
use seiji::config::{Config, Quota};
use seiji::devices::{
    Capture, DeviceCtx, DeviceOp, Devices, InstalledApp, ScreenCommand, ScreenEvent, ScreenFormat, StreamOpts, UiInput,
    VideoFrame, XctestOptions, XctestOutcome,
};
use seiji::exec::{Account, Runner};
use seiji::pool::Pool;
use seiji::store::Store;

pub use db::TestDb;

/// A loopback port for a server that a test starts later (`rqlited`, a node API, an S3 server).
///
/// Port 0 asks the kernel for a free port, but it races: until the server binds the port, the
/// kernel can give it to the next caller or to an outgoing connection. These ports come from
/// 20000–32767, below the kernel's ephemeral range (from 32768 on Linux, 49152 on macOS), and one
/// test binary never gives out a port twice. Binaries that run at once start at other places.
pub fn free_port() -> u16 {
    const FIRST: u64 = 20_000;
    const COUNT: u64 = 12_768;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let start = u64::from(std::process::id()) * 397;
    loop {
        let n = u64::from(NEXT.fetch_add(1, Ordering::Relaxed));
        assert!(n < COUNT, "the test ports ran out");
        let port = (FIRST + (start + n) % COUNT) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

/// A valid 1x1 PNG, so image previews work in tests.
pub const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0xd, 0xa, 0x1a, 0xa, 0x0, 0x0, 0x0, 0xd, 0x49, 0x48, 0x44, 0x52, 0x0, 0x0, 0x0, 0x1, 0x0,
    0x0, 0x0, 0x1, 0x8, 0x2, 0x0, 0x0, 0x0, 0x90, 0x77, 0x53, 0xde, 0x0, 0x0, 0x0, 0xc, 0x49, 0x44, 0x41, 0x54, 0x78,
    0x9c, 0x63, 0xf8, 0xcf, 0xc0, 0x0, 0x0, 0x3, 0x1, 0x1, 0x0, 0xc9, 0xfe, 0x92, 0xef, 0x0, 0x0, 0x0, 0x0, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// A simulator stand-in: a login screen that shows "Welcome, Ana!" after "Sign In" is tapped.
#[derive(Default)]
pub struct FakeDevices {
    pub created: AtomicUsize,
    pub destroyed: Mutex<Vec<String>>,
    pub installed: Mutex<Vec<String>>,
    pub fail_boot: AtomicBool,
    /// Boot blocks until the lease is released.
    pub hang_boot: AtomicBool,
    /// Notified (with a stored permit) when `boot()` enters the `hang_boot` or `hold_boot` wait.
    pub boot_entered: tokio::sync::Notify,
    /// Boot waits for `boot_gate`, then goes on as usual (`fail_boot` included).
    pub hold_boot: AtomicBool,
    pub boot_gate: tokio::sync::Notify,
    /// Every input and operation, in order, with when it happened, e.g. `tap label=Sign In`,
    /// `type ana`, `op launch_app com.example.demo`.
    pub log: Mutex<Vec<(std::time::Instant, String)>>,
    pub signed_in: AtomicBool,
    pub stopped_captures: AtomicUsize,
    pub streams_started: AtomicUsize,
    /// Keyframe requests the helper got.
    pub keyframes: AtomicUsize,
    /// JPEGs `screenshot` returns; a tiny placeholder when empty.
    pub frames: Mutex<Vec<Vec<u8>>>,
    /// A still screen: the helper sends frames only when asked for a keyframe.
    pub still: AtomicBool,
    /// `simctl pbcopy` fails, as under `os_user` isolation (no login session for the tenant).
    pub no_pasteboard: AtomicBool,
    /// Pads each frame to this many bytes, to fill a socket that the page does not read.
    pub frame_bytes: AtomicUsize,
    /// Device types, runtimes and AVDs this host lacks: catalog models that need one are not
    /// runnable here.
    pub missing: Mutex<Vec<String>>,
    /// Leases whose device exists: created and not destroyed since.
    pub live: Mutex<Vec<String>>,
}

impl FakeDevices {
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().map(|(_, s)| s.clone()).collect()
    }
    pub fn timed_log(&self) -> Vec<(std::time::Instant, String)> {
        self.log.lock().unwrap().clone()
    }
    fn note(&self, s: String) {
        self.log.lock().unwrap().push((std::time::Instant::now(), s));
    }
}

#[async_trait]
impl Devices for FakeDevices {
    async fn create(&self, ctx: &DeviceCtx, _model: &ModelSpec) -> Result<String> {
        std::fs::create_dir_all(ctx.dir())?;
        self.created.fetch_add(1, Ordering::SeqCst);
        self.live.lock().unwrap().push(ctx.lease_id.clone());
        Ok(format!("FAKE-{}", ctx.lease_id))
    }
    async fn boot(&self, _ctx: &DeviceCtx, cancel: &CancellationToken) -> Result<()> {
        if self.hang_boot.load(Ordering::SeqCst) {
            self.boot_entered.notify_one();
            cancel.cancelled().await;
            bail!("cancelled");
        }
        if self.hold_boot.load(Ordering::SeqCst) {
            self.boot_entered.notify_one();
            self.boot_gate.notified().await;
        }
        if self.fail_boot.load(Ordering::SeqCst) {
            bail!("runtime missing");
        }
        Ok(())
    }
    async fn destroy(&self, ctx: &DeviceCtx) {
        self.destroyed.lock().unwrap().push(ctx.lease_id.clone());
        self.live.lock().unwrap().retain(|l| *l != ctx.lease_id);
    }
    async fn install(&self, _ctx: &DeviceCtx, app: &std::path::Path, filename: &str) -> Result<InstalledApp> {
        let bytes = std::fs::read(app)?;
        self.installed.lock().unwrap().push(format!("{filename}:{}", String::from_utf8_lossy(&bytes)));
        Ok(InstalledApp {
            filename: filename.to_string(),
            bundle_id: Some("com.example.demo".into()),
            executable: Some("Demo".into()),
            version: Some("1.2.3".into()),
        })
    }
    async fn screenshot(&self, _ctx: &DeviceCtx) -> Result<Vec<u8>> {
        Ok(self.frames.lock().unwrap().first().cloned().unwrap_or_else(|| vec![0xff, 0xd8, 0xff, 0xd9]))
    }
    async fn cleanup_orphans(&self, _account: &Account, _keep: &[String]) {}
    async fn runnable_models(&self, models: &[CatalogModel]) -> Vec<String> {
        let missing = self.missing.lock().unwrap();
        let lacks = |s: &String| missing.contains(s);
        models
            .iter()
            .filter(|m| match &m.spec {
                ModelSpec::Ios(s) => !lacks(&s.device_type) && !lacks(&s.runtime),
                ModelSpec::Android(s) => !lacks(&s.avd),
            })
            .map(|m| m.name.clone())
            .collect()
    }
    async fn host_facts(&self) -> HostFacts {
        HostFacts {
            os: "fakeos 1.0".into(),
            xcode: Some("26.2".into()),
            axe: Some("1.0.0".into()),
            arch: "arm64".into(),
        }
    }

    async fn ui(&self, _ctx: &DeviceCtx, input: &UiInput) -> Result<()> {
        match input {
            UiInput::Tap(t) => {
                let label = t.label.clone().unwrap_or_default();
                if label == "Missing" {
                    bail!("tap failed (elementNotFound): No accessibility element matched --label 'Missing'.");
                }
                if label == "Sign In" {
                    self.signed_in.store(true, Ordering::SeqCst);
                }
                match (t.x, t.y) {
                    (Some(x), Some(y)) if t.label.is_none() => self.note(format!(
                        "tap {x:.0},{y:.0}{}",
                        t.hold_seconds.map(|h| format!(" hold {h:.1}")).unwrap_or_default()
                    )),
                    _ => self.note(format!("tap label={label}")),
                }
            }
            UiInput::Type { text_file } => self.note(format!("type {}", std::fs::read_to_string(text_file)?)),
            UiInput::Key(k) => self.note(format!("key {k}")),
            other => self.note(format!("{other:?}")),
        }
        Ok(())
    }
    async fn describe_ui(&self, _ctx: &DeviceCtx) -> Result<Value> {
        let mut children = vec![json!({"type": "Button", "AXLabel": "Sign In", "AXUniqueId": "signin",
            "frame": {"x": 20, "y": 700, "width": 362, "height": 50}})];
        if self.signed_in.load(Ordering::SeqCst) {
            children.push(json!({"type": "StaticText", "AXLabel": "Welcome, Ana!"}));
        }
        Ok(json!([{"type": "Application", "AXLabel": "Demo",
            "frame": {"x": 0, "y": 0, "width": 402, "height": 874}, "children": children}]))
    }
    async fn save_screenshot(&self, _ctx: &DeviceCtx, dest: &std::path::Path) -> Result<()> {
        std::fs::write(dest, PNG)?;
        Ok(())
    }
    async fn start_capture(&self, _ctx: &DeviceCtx, capture: &Capture) -> Result<String> {
        match capture {
            Capture::Video { dest } => std::fs::write(dest, b"fake mp4")?,
            Capture::Log { predicate, out } => std::fs::write(out, format!("predicate: {predicate}\nDemo: started\n"))?,
        }
        Ok(format!("cap-{}", uuid::Uuid::new_v4().simple()))
    }
    async fn stop_capture(&self, _ctx: &DeviceCtx, _handle: &str) {
        self.stopped_captures.fetch_add(1, Ordering::SeqCst);
    }
    async fn device_op(&self, _ctx: &DeviceCtx, op: &DeviceOp) -> Result<String> {
        let detail = match op {
            DeviceOp::Launch { bundle_id, .. }
            | DeviceOp::Terminate { bundle_id }
            | DeviceOp::Uninstall { bundle_id } => bundle_id.clone(),
            DeviceOp::Push { bundle_id, payload_file } => {
                format!("{bundle_id} {}", std::fs::read_to_string(payload_file)?)
            }
            DeviceOp::Pasteboard { text_file } => {
                if self.no_pasteboard.load(Ordering::SeqCst) {
                    anyhow::bail!("simctl pasteboard killed: ");
                }
                format!("pasteboard:{}", std::fs::read_to_string(text_file)?)
            }
            DeviceOp::Privacy { action, service, bundle_id } => {
                format!("{} {} {bundle_id}", action.as_str(), service.as_str())
            }
            DeviceOp::LogShow { predicate, .. } => {
                return Ok(format!("log for {}\n", predicate.clone().unwrap_or_default()));
            }
            other => format!("{other:?}"),
        };
        self.note(format!("op {} {detail}", op.name()));
        Ok(String::new())
    }
    async fn run_xctest(
        &self,
        _ctx: &DeviceCtx,
        _bundle: &std::path::Path,
        _filename: &str,
        opts: &XctestOptions,
        out_dir: &std::path::Path,
        _timeout: Duration,
        _cancel: &CancellationToken,
    ) -> Result<XctestOutcome> {
        std::fs::create_dir_all(out_dir.join("attachments"))?;
        std::fs::write(out_dir.join("xcodebuild.log"), "** TEST FAILED **\n")?;
        std::fs::write(out_dir.join("result.xcresult.zip"), b"PK fake")?;
        std::fs::write(out_dir.join("attachments/Login.png"), PNG)?;
        std::fs::write(
            out_dir.join("xcresult-tests.json"),
            json!({"testNodes": [{"nodeType": "Test Plan", "name": "Plan", "children": [
                {"nodeType": "UI test bundle", "name": "DemoUITests", "children": [
                    {"nodeType": "Test Suite", "name": "LoginTests", "children": [
                        {"nodeType": "Test Case", "name": "testLogin()", "result": "Passed", "durationInSeconds": 2.0},
                        {"nodeType": "Test Case", "name": "testLogout()", "result": "Failed", "durationInSeconds": 1.0,
                         "children": [{"nodeType": "Failure Message", "name": "XCTAssertTrue failed"}]}
                    ]}
                ]}
            ]}]})
            .to_string(),
        )?;
        self.note(format!("xctest only={:?}", opts.only_testing));
        Ok(XctestOutcome {
            exit_code: Some(65),
            timed_out: false,
            cancelled: false,
            output_tail: "** TEST FAILED **".into(),
        })
    }
    async fn collect_crashes(&self, _ctx: &DeviceCtx, run_dir: &std::path::Path, executable: &str) -> Result<usize> {
        std::fs::create_dir_all(run_dir.join("crashes"))?;
        std::fs::write(run_dir.join(format!("crashes/{executable}-2026-11-16.ips")), "{\"bug_type\":\"309\"}")?;
        Ok(1)
    }
    /// Like `seiji-sim`: ready, a format, then frames at `fps` (every 10th a keyframe), a keyframe at
    /// once when asked. Touches, keys and buttons go to the log, e.g. `touch down 0.50,0.25`.
    async fn screen(
        &self,
        _ctx: &DeviceCtx,
        opts: StreamOpts,
        mut commands: tokio::sync::mpsc::Receiver<ScreenCommand>,
        events: tokio::sync::mpsc::Sender<ScreenEvent>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.streams_started.fetch_add(1, Ordering::SeqCst);
        // An avcC with one SPS and one PPS, as `seiji-sim` sends it.
        let format = ScreenFormat {
            codec: "avc1.64001f".into(),
            width: 402,
            height: 874,
            description: "AWQAH//hAARnZAAfAQACaM4=".into(),
        };
        let size = self.frame_bytes.load(Ordering::SeqCst);
        // One length-prefixed NAL unit, an IDR slice (5) or a non-IDR one (1), that carries the
        // frame number. Like the encoder: two temporal layers, so every odd delta is one nothing
        // refers to (`nal_ref_idc` 0).
        let frame = |n: u64, key: bool| {
            let captured_us =
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros()
                    as i64;
            let header = if key {
                0x65
            } else if n.is_multiple_of(2) {
                0x41
            } else {
                0x01
            };
            let mut nal = vec![header];
            nal.extend_from_slice(&n.to_be_bytes());
            nal.resize(size.saturating_sub(4).max(nal.len()), 0);
            let mut data = (nal.len() as u32).to_be_bytes().to_vec();
            data.extend_from_slice(&nal);
            let encoded_us = Some(captured_us + 2_000);
            ScreenEvent::Frame(VideoFrame {
                key,
                captured_us,
                encoded_us,
                data: bytes::Bytes::from(data),
                repeat: false,
            })
        };
        events.send(ScreenEvent::Ready).await?;
        events.send(ScreenEvent::Format(format)).await?;
        events.send(frame(0, true)).await?;
        let mut tick = tokio::time::interval(Duration::from_millis(1000 / u64::from(opts.fps.max(1))));
        tick.tick().await;
        let mut n: u64 = 1;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tick.tick(), if !self.still.load(Ordering::SeqCst) => {
                    events.send(frame(n, false)).await?;
                    n += 1;
                }
                cmd = commands.recv() => match cmd {
                    None => return Ok(()),
                    Some(ScreenCommand::Keyframe) => {
                        self.keyframes.fetch_add(1, Ordering::SeqCst);
                        events.send(frame(n, true)).await?;
                        n += 1;
                    }
                    // Like `seiji-sim`: debug lines on stderr once asked for.
                    Some(ScreenCommand::Debug(on)) => {
                        self.note(format!("debug {on}"));
                        if on {
                            let line = "seiji-sim[debug]: encoder busy: 3 frames in flight for 1000.0 ms";
                            events.send(ScreenEvent::Log(line.into())).await?;
                        }
                    }
                    Some(ScreenCommand::Touch { phase, x, y, edge }) => self.note(format!(
                        "touch {} {x:.2},{y:.2}{}",
                        serde_json::to_value(phase)?.as_str().unwrap_or("?"),
                        edge.map(|e| format!(" edge {}", serde_json::to_value(e).unwrap().as_str().unwrap())).unwrap_or_default()
                    )),
                    Some(ScreenCommand::Key { usage, down }) => {
                        self.note(format!("hid key {usage} {}", if down { "down" } else { "up" }))
                    }
                    Some(ScreenCommand::Button { button, down }) => self.note(format!(
                        "hid button {} {}",
                        serde_json::to_value(button)?.as_str().unwrap_or("?"),
                        if down { "down" } else { "up" }
                    )),
                    Some(ScreenCommand::Encode(o)) => self.note(format!("encode {} {} {}", o.fps, o.scale, o.bitrate)),
                    Some(ScreenCommand::Sync(done)) => {
                        let _ = done.send(());
                    }
                },
            }
        }
    }
}

/// Prints its arguments; fails flows containing FAILME; answers `hierarchy`.
pub const MAESTRO_STUB: &str = r#"#!/bin/sh
echo "ARGS: $*"
case " $* " in *" hierarchy "*) echo '{"elements":[{"txt":"Login"}]}'; exit 0 ;; esac
for last; do :; done
if grep -q FAILME "$last"; then echo "Assertion is false: Login visible"; exit 1; fi
echo "Flow passed"
"#;

pub struct Env {
    _dir: tempfile::TempDir,
    pub pool: Arc<Pool>,
    pub fake: Arc<FakeDevices>,
    pub url: String,
    /// The store behind `pool`, for statements the tests run behind its back.
    pub db: TestDb,
    shutdown: CancellationToken,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

pub const QUOTA: Quota = Quota {
    monthly_minutes: 60,
    monthly_unlimited: false,
    max_concurrent: 1,
    max_lease_minutes: 30,
    idle_minutes: 10,
    max_builds: None,
};

pub async fn setup(ios_capacity: i64) -> Env {
    setup_with(ios_capacity, json!({})).await
}

/// The test config: shared isolation, the stub `maestro`, one iOS model. `extra` overrides
/// top-level config keys.
fn test_config(dir: &Path, ios_capacity: i64, extra: &Value, db: &TestDb) -> Value {
    let stub = dir.join("maestro");
    std::fs::write(&stub, MAESTRO_STUB).unwrap();
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut config = json!({
        "dataDir": dir.join("data"),
        "seats": 3,
        "costPerDeviceHourUsd": 1.5,
        "capacity": { "ios": ios_capacity, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "ios": {
            "models": { "iphone-16": { "deviceType": "iPhone-16", "runtime": "iOS-18" } },
            "defaultModel": "iphone-16"
        },
        "maestro": { "bin": stub },
        "maxUploadBytes": 16,
        "maxBuildsPerUser": 2
    });
    for (k, v) in extra.as_object().unwrap() {
        config[k] = v.clone();
    }
    if let Some(store) = db.store_config() {
        config["store"] = store;
    }
    config
}

/// One Seiji node in this process: its pool, its fake host, its HTTP URL and, with
/// `cluster.nodeApi`, the node API's address; with `cluster.enrollment`, the enrollment
/// endpoint's. `stop` stops it.
pub struct Node {
    pub pool: Arc<Pool>,
    pub fake: Arc<FakeDevices>,
    pub url: String,
    pub node_api: Option<std::net::SocketAddr>,
    pub enroll: Option<std::net::SocketAddr>,
    pub stop: CancellationToken,
}

/// How often a test node reads the deny list again.
pub const DENY_LIST_REFRESH: Duration = Duration::from_millis(200);

/// Starts a node as `seiji serve` does: the store, the catalog and the first heartbeat, the node
/// API and the enrollment endpoint (reading the deny list and the certificate files every
/// [`DENY_LIST_REFRESH`]), the HTTP server. A `cluster` section without `publicUrl` gets the
/// node's HTTP URL. A `storage` section uses the keys of the test's S3 server ([`s3`]). It stops
/// with `stop`. `commit` stands for the binary's commit.
pub async fn start_node(
    config: &Value,
    base: &Path,
    fake: FakeDevices,
    stop: CancellationToken,
    commit: Option<&str>,
) -> Node {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let mut config = config.clone();
    if let Some(cluster) = config.get_mut("cluster").and_then(Value::as_object_mut) {
        cluster.entry("publicUrl").or_insert_with(|| json!(url));
    }
    let config = Arc::new(Config::parse(&config.to_string(), base).unwrap());
    let store = Arc::new(Store::open(&config).await.unwrap());
    let runner = Arc::new(Runner::new(&config).unwrap());
    let fake = Arc::new(fake);
    let mut pool = Pool::new(config.clone(), store, runner, fake.clone());
    if let Some(storage) = &config.storage {
        pool.storage = Some(s3::storage(storage));
    }
    if let Some(commit) = commit {
        pool = pool.with_commit(commit);
    }
    let pool = Arc::new(pool);
    seiji::cluster::start(&pool, stop.child_token()).await.unwrap();
    let node_api = seiji::node_api::start(&pool, DENY_LIST_REFRESH, stop.child_token()).await.unwrap();
    let enroll = seiji::join::start(&pool, DENY_LIST_REFRESH, stop.child_token()).await.unwrap();
    let app = seiji::http::router(pool.clone(), stop.child_token());
    let done = stop.clone();
    tokio::spawn(async move {
        axum::serve(listener, app).with_graceful_shutdown(async move { done.cancelled().await }).await.unwrap();
    });
    Node { pool, fake, url, node_api, enroll, stop }
}

/// `extra` overrides top-level config keys.
pub async fn setup_with(ios_capacity: i64, extra: Value) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let db = TestDb::from_env(dir.path().join("data").join("seiji.db")).await;
    setup_in(dir, db, ios_capacity, &extra).await
}

/// Like [`setup`], on `db`.
pub async fn setup_on(db: TestDb, ios_capacity: i64) -> Env {
    setup_in(tempfile::tempdir().unwrap(), db, ios_capacity, &json!({})).await
}

async fn setup_in(dir: tempfile::TempDir, db: TestDb, ios_capacity: i64, extra: &Value) -> Env {
    let config = test_config(dir.path(), ios_capacity, extra, &db);
    let shutdown = CancellationToken::new();
    let Node { pool, fake, url, .. } =
        start_node(&config, dir.path(), FakeDevices::default(), shutdown.clone(), None).await;
    Env { _dir: dir, pool, fake, url, db, shutdown }
}

/// Several nodes in one process on one store: they share the `dataDir`, so `seiji.db`, or the
/// rqlite that `SEIJI_TEST_STORE=rqlite` starts.
pub struct Nodes {
    _dir: tempfile::TempDir,
    pub nodes: Vec<Node>,
    /// The first node's config file, for the CLI.
    pub config_path: PathBuf,
    /// The store every node uses.
    pub db: TestDb,
    shutdown: CancellationToken,
}

impl Drop for Nodes {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

impl Nodes {
    /// Runs `seiji <args> --config <first node's config>`; returns its stdout, or its stderr
    /// as the error.
    pub fn cli(&self, args: &[&str]) -> Result<String, String> {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
            .args(args)
            .arg("--config")
            .arg(&self.config_path)
            .output()
            .unwrap();
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
    }

    /// Stops node `i`, as when its host dies: its heartbeat, node API and HTTP server stop.
    pub fn stop(&self, i: usize) {
        self.nodes[i].stop.cancel();
    }

    /// Stops node `i` and starts it again from its config on commit `commit`, with a new fake
    /// host, as `seiji serve` after an update or a rollback.
    pub async fn restart(&mut self, i: usize, commit: &str) {
        self.stop(i);
        let path = self._dir.path().join(format!("node-{i}.json"));
        let config: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let stop = self.shutdown.child_token();
        self.nodes[i] = start_node(&config, self._dir.path(), FakeDevices::default(), stop, Some(commit)).await;
    }
}

/// Starts one node per `(extra, fake)`, in order: each with its own config (the test config,
/// 2 iOS slots, `extra` over its top-level keys, e.g. `cluster`) and its own fake host. A
/// `cluster` section without a `nodeApi` key gets one: a certificate of one cluster CA for
/// `127.0.0.1`, a free loopback port, and that port as `advertise` unless the section has one.
/// `"nodeApi": null` leaves the node without a node API.
pub async fn start_nodes(nodes: Vec<(Value, FakeDevices)>) -> Nodes {
    let dir = tempfile::tempdir().unwrap();
    let db = TestDb::from_env(dir.path().join("data").join("seiji.db")).await;
    let shutdown = CancellationToken::new();
    let mut ca = None;
    let mut started = Vec::new();
    for (i, (extra, fake)) in nodes.into_iter().enumerate() {
        let mut config = test_config(dir.path(), 2, &extra, &db);
        if let Some(cluster) = config.get_mut("cluster").and_then(Value::as_object_mut)
            && !cluster.contains_key("nodeApi")
        {
            let ca = &*ca.get_or_insert_with(|| seiji::ca::init(&dir.path().join("ca")).unwrap());
            let node = cluster["nodeId"].as_str().unwrap().to_string();
            let (api, _) = node_cert(ca, &ca.root_cert, dir.path(), &node, &["127.0.0.1"]);
            let port = free_port();
            let listen = format!("127.0.0.1:{port}");
            cluster.insert(
                "nodeApi".into(),
                json!({ "listen": listen, "caFile": api.ca_file, "certFile": api.cert_file, "keyFile": api.key_file }),
            );
            cluster.entry("advertise").or_insert_with(|| json!([listen]));
        }
        std::fs::write(dir.path().join(format!("node-{i}.json")), config.to_string()).unwrap();
        started.push(start_node(&config, dir.path(), fake, shutdown.child_token(), None).await);
    }
    let config_path = dir.path().join("node-0.json");
    Nodes { _dir: dir, nodes: started, config_path, db, shutdown }
}

/// Signs a certificate for `node` (naming `hosts`) with `ca`'s enrollment CA and writes its key
/// and chain into `dir`. The node trusts `root` (a root CA certificate file). Returns its node API
/// files (listening on port 0) and the certificate's serial.
pub fn node_cert(
    ca: &seiji::ca::CaFiles,
    root: &Path,
    dir: &Path,
    node: &str,
    hosts: &[&str],
) -> (seiji::config::NodeApi, String) {
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    let req = seiji::ca::node_request(node).unwrap();
    let hosts: Vec<String> = hosts.iter().map(|h| h.to_string()).collect();
    let cert = seiji::ca::sign_node(&read(&ca.enrollment_cert), &read(&ca.enrollment_key), &req.csr_pem, node, &hosts)
        .unwrap();
    let (cert_file, key_file) = (dir.join(format!("{node}.pem")), dir.join(format!("{node}-key.pem")));
    std::fs::write(&cert_file, cert.chain_pem).unwrap();
    std::fs::write(&key_file, req.key_pem).unwrap();
    let api = seiji::config::NodeApi { listen: "127.0.0.1:0".into(), ca_file: root.to_path_buf(), cert_file, key_file };
    (api, cert.serial)
}

pub async fn add_user(env: &Env, name: &str, quota: Quota) -> String {
    env.pool.store.add_user(name, None, quota, env.pool.config.seats).await.unwrap().1
}

pub async fn client(env: &Env, token: &str) -> RunningService<RoleClient, ClientConfig> {
    client_at(&env.url, token).await
}

/// An MCP client of the server at `url`.
pub async fn client_at(url: &str, token: &str) -> RunningService<RoleClient, ClientConfig> {
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("{url}/mcp")).auth_header(token),
    );
    ClientConfig::new(ClientCapabilities::default(), Implementation::new("test", "0")).serve(transport).await.unwrap()
}

pub async fn call(c: &RunningService<RoleClient, ClientConfig>, tool: &str, args: Value) -> CallToolResult {
    let params = CallToolRequestParams::new(tool.to_string()).with_arguments(args.as_object().unwrap().clone());
    c.call_tool(params).await.unwrap()
}

pub fn text(r: &CallToolResult) -> String {
    r.content.iter().filter_map(|c| c.as_text()).map(|t| t.text.as_str()).collect::<Vec<_>>().join("\n")
}

pub fn ok_json(r: &CallToolResult) -> Value {
    assert_ne!(r.is_error, Some(true), "tool failed: {}", text(r));
    serde_json::from_str(&text(r)).unwrap()
}

/// The JSON text of a tool result whether or not it is an error.
pub fn any_json(r: &CallToolResult) -> Value {
    serde_json::from_str(&text(r)).unwrap_or_else(|_| panic!("not JSON: {}", text(r)))
}

pub fn is_err(r: &CallToolResult) -> bool {
    r.is_error == Some(true)
}

pub fn has_image(r: &CallToolResult) -> bool {
    r.content.iter().any(|c| matches!(c, rmcp::model::ContentBlock::Image(_)))
}

pub async fn upload(env: &Env, token: &str, name: &str, body: &'static str) -> Value {
    reqwest::Client::new()
        .post(format!("{}/v1/apps", env.url))
        .bearer_auth(token)
        .header("X-Filename", name)
        .body(body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// A cluster CA in `dir/ca`, and the config keys of a control node `control-a` that holds its
/// enrollment CA: a certificate for `127.0.0.1` in `dir`, the node API and the enrollment
/// endpoint on free loopback ports, no platform. For [`start_nodes`] or [`setup_with`].
pub fn control_node(dir: &Path) -> (Value, seiji::ca::CaFiles) {
    let ca = seiji::ca::init(&dir.join("ca")).unwrap();
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    let req = seiji::ca::node_request("control-a").unwrap();
    let cert = seiji::ca::sign_node(
        &read(&ca.enrollment_cert),
        &read(&ca.enrollment_key),
        &req.csr_pem,
        "control-a",
        &["127.0.0.1".into()],
    )
    .unwrap();
    let (cert_file, key_file) = (dir.join("control-a.pem"), dir.join("control-a-key.pem"));
    std::fs::write(&cert_file, cert.chain_pem).unwrap();
    std::fs::write(&key_file, req.key_pem).unwrap();
    let extra = json!({
        "ios": null,
        "cluster": {
            "nodeId": "control-a",
            "role": "control",
            "advertise": ["127.0.0.1:4781"],
            "nodeApi": { "listen": "127.0.0.1:0", "caFile": ca.root_cert, "certFile": cert_file, "keyFile": key_file },
            "enrollment": {
                "listen": "127.0.0.1:0",
                "caCertFile": ca.enrollment_cert,
                "caKeyFile": ca.enrollment_key,
                "storeCaCertFile": ca.store_cert,
                "storeCaKeyFile": ca.store_key
            }
        }
    });
    (extra, ca)
}
