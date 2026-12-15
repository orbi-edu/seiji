//! `seiji updater` against a release server in the test: manifests and tarballs signed with
//! throwaway ed25519 keys the test makes, a daemon (`setup`) that answers on its question socket,
//! and a fake host that counts restarts. The installed `seiji` is a shell script that prints its
//! `--version` line.

mod common;

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use base64::Engine;
use blake2::{Blake2b512, Digest};
use serde_json::{Value, json};
use sha2::Sha256;
use tokio_util::sync::CancellationToken;

use common::*;
use seiji::config::Platform;
use seiji::updater::{self, Answer, Host, Outcome, Question, TARGET, UpdaterConfig};

const COMMIT: &str = "1a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d";
const OLD_SEIJI: &str = "#!/bin/sh\necho 'seiji 1.0.0 (0000000000)'\n";
const OLD_SIM: &str = "#!/bin/sh\necho 'seiji-sim 1.0.0'\n";

fn version(v: &str) -> semver::Version {
    semver::Version::parse(v).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// A minisign key: prehashed ed25519 (`ED`), as `minisign -S` signs.
struct Key {
    pair: Ed25519KeyPair,
    id: [u8; 8],
}

impl Key {
    fn new(seed: u8) -> Self {
        Self { pair: Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap(), id: [seed; 8] }
    }

    /// The base64 line of the `.pub` file.
    fn public(&self) -> String {
        b64(&[b"Ed".as_slice(), &self.id, self.pair.public_key().as_ref()].concat())
    }

    /// The `.minisig` file of `data`.
    fn sign(&self, data: &[u8]) -> String {
        let signature = self.pair.sign(Blake2b512::digest(data).as_slice());
        let comment = "seiji test release";
        let global = self.pair.sign(&[signature.as_ref(), comment.as_bytes()].concat());
        format!(
            "untrusted comment: test key\n{}\ntrusted comment: {comment}\n{}\n",
            b64(&[b"ED".as_slice(), &self.id, signature.as_ref()].concat()),
            b64(global.as_ref())
        )
    }
}

/// A `.tar.gz` with one executable file `name`, as the release workflow packs it.
fn tarball(name: &str, content: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    std::fs::write(&file, content).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.path().join("out.tar.gz");
    let status =
        std::process::Command::new("tar").arg("-czf").arg(&out).arg("-C").arg(dir.path()).arg(name).status().unwrap();
    assert!(status.success());
    std::fs::read(out).unwrap()
}

/// The release server's files, by URL path.
#[derive(Clone, Default)]
struct Files(Arc<Mutex<HashMap<String, Vec<u8>>>>);

impl Files {
    fn put(&self, path: &str, body: impl Into<Vec<u8>>) {
        self.0.lock().unwrap().insert(path.to_string(), body.into());
    }
    fn get(&self, path: &str) -> Vec<u8> {
        self.0.lock().unwrap()[path].clone()
    }
    fn remove(&self, path: &str) {
        self.0.lock().unwrap().remove(path);
    }
}

async fn serve(files: Files) -> String {
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let files = files.clone();
        async move {
            match files.0.lock().unwrap().get(uri.path()) {
                Some(body) => body.clone().into_response(),
                None => StatusCode::NOT_FOUND.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[derive(Default)]
struct FakeHost {
    restarts: AtomicUsize,
    tools: HashMap<String, String>,
}

#[async_trait::async_trait]
impl Host for FakeHost {
    async fn restart(&self) -> anyhow::Result<()> {
        self.restarts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn tool_version(&self, name: &str) -> anyhow::Result<Option<String>> {
        Ok(self.tools.get(name).cloned())
    }
}

/// A host on 1.0.0 with a daemon, a release server and the updater's config.
struct World {
    env: Env,
    dir: tempfile::TempDir,
    files: Files,
    url: String,
    key: Key,
    config: UpdaterConfig,
    host: FakeHost,
}

impl World {
    async fn new() -> Self {
        Self::with(json!({})).await
    }

    /// `extra` overrides keys of the updater config.
    async fn with(extra: Value) -> Self {
        let env = setup(1).await;
        updater::listen(env.pool.clone(), CancellationToken::new()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (name, content) in [("seiji", OLD_SEIJI), ("seiji-sim", OLD_SIM)] {
            std::fs::write(bin.join(name), content).unwrap();
            std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let files = Files::default();
        let url = serve(files.clone()).await;
        let key = Key::new(7);
        let mut config = json!({
            "publicKey": key.public(),
            "manifestUrl": format!("{url}/release-manifest.json"),
            "installDir": dir.path().join("libexec").join("seiji"),
            "bin": bin.join("seiji"),
            "simBin": bin.join("seiji-sim"),
            "healthTimeoutSeconds": 1,
            "questionSocket": updater::question_socket(&env.pool.config),
            "healthUrl": format!("{}/healthz", env.url),
            "restartCommand": ["/usr/bin/true"]
        });
        for (k, v) in extra.as_object().unwrap() {
            config[k] = v.clone();
        }
        // The test's server speaks plain HTTP, which `UpdaterConfig::parse` refuses: the test
        // builds the config value directly.
        let config: UpdaterConfig = serde_json::from_value(config).unwrap();
        Self { env, dir, files, url, key, config, host: FakeHost::default() }
    }

    /// Publishes release `v` signed with the world's key; `host` is its host requirements.
    fn publish(&self, v: &str, channel: &str, host: Value) {
        let mut artifacts = Vec::new();
        for (name, content) in [
            ("seiji", format!("#!/bin/sh\necho 'seiji {v} ({})'\n", &COMMIT[..10])),
            ("seiji-sim", format!("#!/bin/sh\necho 'seiji-sim {v}'\n")),
        ] {
            let path = artifact_path(v, name);
            let body = tarball(name, &content);
            artifacts.push(json!({
                "name": name,
                "target": TARGET,
                "url": format!("{}{path}", self.url),
                "bytes": body.len(),
                "sha256": hex::encode(Sha256::digest(&body)),
            }));
            self.files.put(&path, body);
        }
        let manifest = json!({
            "version": v,
            "commit": COMMIT,
            "channel": channel,
            "schema": { "expands_to": 4, "requires_at_least": 0 },
            "updates_from": "0.6.0",
            "host": host,
            "artifacts": artifacts,
        })
        .to_string();
        self.files.put("/release-manifest.json.minisig", self.key.sign(manifest.as_bytes()));
        self.files.put("/release-manifest.json", manifest);
    }

    async fn run(&self, current: &str) -> anyhow::Result<Outcome> {
        updater::run(&self.config, &version(current), &reqwest::Client::new(), &self.host).await
    }

    fn bin(&self) -> PathBuf {
        self.config.bin.clone()
    }

    fn read(&self, path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    /// The versions in the install directory.
    fn kept(&self) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(&self.config.install_dir) else { return Vec::new() };
        let mut kept: Vec<String> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| semver::Version::parse(n).is_ok())
            .collect();
        kept.sort();
        kept
    }

    fn restarts(&self) -> usize {
        self.host.restarts.load(Ordering::SeqCst)
    }

    /// The run failed with an error that contains `needle`, and nothing changed.
    fn assert_refused(&self, result: anyhow::Result<Outcome>, needle: &str) {
        let err = format!("{:#}", result.expect_err("the updater must refuse"));
        assert!(err.contains(needle), "{err}");
        self.assert_unchanged();
    }

    fn assert_unchanged(&self) {
        assert_eq!(self.read(&self.bin()), OLD_SEIJI);
        assert_eq!(self.read(self.config.sim_bin.as_ref().unwrap()), OLD_SIM);
        assert!(!self.kept().contains(&"1.1.0".to_string()), "{:?}", self.kept());
        assert_eq!(self.restarts(), 0);
    }
}

fn artifact_path(v: &str, name: &str) -> String {
    format!("/download/v{v}/{name}-v{v}-{TARGET}.tar.gz")
}

fn run_version(bin: &Path) -> String {
    let out = std::process::Command::new(bin).arg("--version").output().unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[tokio::test]
async fn an_approved_newer_release_installs_atomically_and_runs() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    let mut old = std::fs::File::open(w.bin()).unwrap();

    assert_eq!(w.run("1.0.0").await.unwrap(), Outcome::Installed(version("1.1.0")));

    assert_eq!(run_version(&w.bin()), format!("seiji 1.1.0 ({})", &COMMIT[..10]));
    assert_eq!(w.read(w.config.sim_bin.as_ref().unwrap()), "#!/bin/sh\necho 'seiji-sim 1.1.0'\n");
    // A rename, not a write: a process that has the old file open still reads the old file.
    let mut before = String::new();
    old.read_to_string(&mut before).unwrap();
    assert_eq!(before, OLD_SEIJI);
    assert!(!w.dir.path().join("bin").join("seiji.new").exists());
    // The new version, and the old one for a rollback.
    assert_eq!(w.kept(), ["1.0.0", "1.1.0"]);
    assert_eq!(w.read(&w.config.install_dir.join("1.0.0").join("seiji")), OLD_SEIJI);
    assert_eq!(w.restarts(), 1);

    assert_eq!(w.run("1.1.0").await.unwrap(), Outcome::Current(version("1.1.0")));
    assert_eq!(w.restarts(), 1);
}

#[tokio::test]
async fn keeps_the_newest_versions() {
    let w = World::with(json!({ "keepVersions": 2 })).await;
    for (from, to) in [("1.0.0", "1.1.0"), ("1.1.0", "1.2.0")] {
        w.publish(to, "stable", json!({}));
        assert_eq!(w.run(from).await.unwrap(), Outcome::Installed(version(to)));
    }
    assert_eq!(w.kept(), ["1.1.0", "1.2.0"]);
}

#[tokio::test]
async fn refuses_an_unsigned_release() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    w.files.remove("/release-manifest.json.minisig");
    w.assert_refused(w.run("1.0.0").await, "release-manifest.json.minisig");
}

#[tokio::test]
async fn refuses_a_release_signed_with_another_key() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    let manifest = w.files.get("/release-manifest.json");
    w.files.put("/release-manifest.json.minisig", Key::new(8).sign(&manifest));
    w.assert_refused(w.run("1.0.0").await, "signed with another key");
}

#[tokio::test]
async fn refuses_a_changed_manifest() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    let manifest = String::from_utf8(w.files.get("/release-manifest.json")).unwrap();
    w.files.put("/release-manifest.json", manifest.replace("1.1.0", "1.1.1"));
    w.assert_refused(w.run("1.0.0").await, "the manifest was changed");
}

#[tokio::test]
async fn refuses_an_older_release_unless_downgrades_are_allowed() {
    let w = World::new().await;
    w.publish("0.9.0", "stable", json!({}));
    w.assert_refused(w.run("1.0.0").await, "older than the current version 1.0.0");

    let w = World::with(json!({ "allowDowngrade": true })).await;
    w.publish("0.9.0", "stable", json!({}));
    assert_eq!(w.run("1.0.0").await.unwrap(), Outcome::Installed(version("0.9.0")));
}

#[tokio::test]
async fn refuses_a_download_with_the_wrong_checksum() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    let path = artifact_path("1.1.0", "seiji-sim");
    let mut body = w.files.get(&path);
    let last = body.len() - 1;
    body[last] ^= 0xff;
    w.files.put(&path, body);
    w.assert_refused(w.run("1.0.0").await, "not the manifest's");
    assert_eq!(std::fs::read_dir(&w.config.install_dir).unwrap().filter_map(|e| e.ok()).count(), 1, "only .lock");
}

#[tokio::test]
async fn refuses_a_download_of_the_wrong_size() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    let path = artifact_path("1.1.0", "seiji");
    let mut body = w.files.get(&path);
    body.push(0);
    w.files.put(&path, body);
    w.assert_refused(w.run("1.0.0").await, "larger than the manifest's");
}

#[tokio::test]
async fn a_release_that_fails_its_health_check_is_rolled_back() {
    let mut w = World::new().await;
    w.config.health_url = format!("{}/no-healthz", w.url);
    w.publish("1.1.0", "stable", json!({}));

    let err = format!("{:#}", w.run("1.0.0").await.expect_err("the health check fails"));
    assert!(err.contains("release 1.1.0 failed (not healthy within 1 s") && err.contains("404"), "{err}");
    assert_eq!(w.read(&w.bin()), OLD_SEIJI);
    assert_eq!(w.read(w.config.sim_bin.as_ref().unwrap()), OLD_SIM);
    assert_eq!(w.kept(), ["1.0.0"]);
    assert_eq!(w.restarts(), 2, "the new version, then the old one");

    // The next run does not try the same release again.
    match w.run("1.0.0").await.unwrap() {
        Outcome::Skipped(why) => assert!(why.contains("failed on this host before"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(w.restarts(), 2);
}

#[tokio::test]
async fn a_daemon_with_an_active_lease_defers_the_update() {
    let w = World::new().await;
    w.publish("1.1.0", "stable", json!({}));
    add_user(&w.env, "alice", QUOTA).await;
    let alice = w.env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let lease = w.env.pool.acquire(&alice, Platform::Ios, None, &Default::default()).await.unwrap();

    let question = Question {
        version: "1.1.0".into(),
        commit: COMMIT.into(),
        schema: seiji::release::Schema { expands_to: 4, requires_at_least: 0 },
        skipped: None,
        outside_window: false,
    };
    let answer = updater::ask(&w.config.question_socket, &question).await.unwrap();
    assert_eq!(answer, Answer { active_leases: 1, draining: false, may_restart: false, wait: None });
    match w.run("1.0.0").await.unwrap() {
        Outcome::Deferred(why) => assert!(why.contains("1 active lease"), "{why}"),
        other => panic!("{other:?}"),
    }
    w.assert_unchanged();

    w.env.pool.release(&lease.lease_id, "released").await.unwrap();
    assert_eq!(w.run("1.0.0").await.unwrap(), Outcome::Installed(version("1.1.0")));
}

#[tokio::test]
async fn no_answer_from_the_daemon_defers_the_update() {
    let mut w = World::new().await;
    w.config.question_socket = w.dir.path().join("missing.sock");
    w.publish("1.1.0", "stable", json!({}));
    match w.run("1.0.0").await.unwrap() {
        Outcome::Deferred(why) => assert!(why.contains("no answer from the daemon"), "{why}"),
        other => panic!("{other:?}"),
    }
    w.assert_unchanged();
}

#[tokio::test]
async fn outside_the_window_defers_the_update() {
    let hour = time::OffsetDateTime::now_utc().hour();
    let w = World::with(json!({ "windowHours": [(hour + 12) % 24] })).await;
    w.publish("1.1.0", "stable", json!({}));
    match w.run("1.0.0").await.unwrap() {
        Outcome::Deferred(why) => assert!(why.contains("outside windowHours"), "{why}"),
        other => panic!("{other:?}"),
    }
    w.assert_unchanged();
}

#[tokio::test]
async fn a_release_for_another_channel_or_host_is_skipped() {
    let w = World::new().await;
    w.publish("1.1.0", "canary", json!({}));
    match w.run("1.0.0").await.unwrap() {
        Outcome::Skipped(why) => assert!(why.contains("canary release; this host follows stable"), "{why}"),
        other => panic!("{other:?}"),
    }

    let mut w = World::new().await;
    w.host.tools.insert("xcode".into(), "26.0".into());
    w.publish("1.1.0", "stable", json!({ "xcode": ">=27.2", "rqlite": "9.x" }));
    match w.run("1.0.0").await.unwrap() {
        Outcome::Skipped(why) => assert!(why.contains("needs xcode >=27.2; this host has 26.0"), "{why}"),
        other => panic!("{other:?}"),
    }
    w.assert_unchanged();

    // A requirement the host does not check (here `rqlite`) does not stop the update.
    w.host.tools.insert("xcode".into(), "27.2.1".into());
    assert_eq!(w.run("1.0.0").await.unwrap(), Outcome::Installed(version("1.1.0")));
}

#[test]
fn the_config_must_be_owned_by_root_and_writable_only_by_it() {
    let path = Path::new("/usr/local/etc/seiji/updater.json");
    updater::check_trusted(path, 0, 0o100644, 0).unwrap();
    updater::check_trusted(path, 0, 0o40755, 0).unwrap();
    for (uid, mode, needle) in [
        (0, 0o100664, "writable by its group or others (mode 664)"),
        (0, 0o100646, "writable by its group or others (mode 646)"),
        (0, 0o40775, "writable by its group or others (mode 775)"),
        (501, 0o100644, "owned by uid 501"),
    ] {
        let err = format!("{:#}", updater::check_trusted(path, uid, mode, 0).unwrap_err());
        assert!(err.contains(needle), "{err}");
    }

    // A file the test's account owns is not root's.
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("updater.json");
    std::fs::write(&file, "{}").unwrap();
    let err = format!("{:#}", updater::load(&file).unwrap_err());
    assert!(err.contains("it must be owned by uid 0"), "{err}");
}

#[test]
fn the_config_is_validated() {
    let key = Key::new(7).public();
    let parse = |v: Value| UpdaterConfig::parse(&v.to_string()).map_err(|e| format!("{e:#}"));
    let ok = parse(json!({ "publicKey": key })).unwrap();
    assert_eq!(ok.install_dir, Path::new("/usr/local/libexec/seiji"));
    assert_eq!(ok.keep_versions, 3);
    assert!(!ok.allow_downgrade);
    for (config, needle) in [
        (json!({ "publicKey": key, "manifestUrl": "http://example.com/m.json" }), "https://"),
        (json!({ "publicKey": key, "healthUrl": "http://example.com:4780/healthz" }), "on loopback"),
        (json!({ "publicKey": key, "keepVersions": 1 }), "at least 2"),
        (json!({ "publicKey": key, "windowHours": [24] }), "0 to 23"),
        (json!({ "publicKey": key, "restartCommand": ["launchctl"] }), "absolute path"),
        (json!({ "publicKey": key, "bin": "seiji" }), "bin must be an absolute path"),
        (json!({ "publicKey": key, "dataDir": "/tmp" }), "unknown field `dataDir`"),
    ] {
        let err = parse(config).unwrap_err();
        assert!(err.contains(needle), "{needle}: {err}");
    }
}

#[test]
fn the_cli_runs_only_as_root() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
        .args(["updater", "--config", "/nonexistent/updater.json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("seiji updater runs as root"), "{stderr}");
}
