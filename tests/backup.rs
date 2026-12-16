//! Backups of the store and restores (`src/backup.rs`): nodes on one store (SQLite, or rqlite
//! with `SEIJI_TEST_STORE=rqlite`). Restores go into a new SQLite file and, when `rqlited` is on
//! `PATH`, into an empty rqlite. The tests with a bucket use an S3-compatible server
//! ([`common::s3`]) and skip without one; the others always run, on a backup file that the
//! store writes on this host.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::Digest;

use common::db::{Rqlited, rqlite_available};
use common::s3::{self, S3};
use common::*;
use seiji::backup::{self, TAKEOVER_SECONDS};
use seiji::config::{Config, Platform, Quota};
use seiji::store::{Lease, LeaseStatus, Store, User, now};

const ROOMY: Quota = Quota { max_concurrent: 3, ..QUOTA };
const DAY: i64 = 24 * 3600;

/// Nodes `mac-a` and `mac-b`, each labelled with its id, with the bucket of `section` when there
/// is one; `alice` is an admin.
async fn two_nodes(section: Option<&Value>) -> Nodes {
    let node = |id: &str| {
        let mut extra = json!({ "cluster": { "nodeId": id, "labels": { "node": id } }, "adminUsers": ["alice"] });
        if let Some(section) = section {
            extra["storage"] = section.clone();
        }
        (extra, FakeDevices::default())
    };
    start_nodes(vec![node("mac-a"), node("mac-b")]).await
}

/// Runs the real `seiji <args> --config <config>` with the test server's keys as the daemon's
/// AWS credentials, and `env` on top; stdout, or stderr as the error.
async fn seiji(config: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_seiji"));
    cmd.args(args)
        .arg("--config")
        .arg(config)
        .env("AWS_ACCESS_KEY_ID", s3::access_key())
        .env("AWS_SECRET_ACCESS_KEY", s3::secret_key())
        .env("AWS_EC2_METADATA_DISABLED", "true")
        .env_remove("AWS_SESSION_TOKEN")
        .env_remove("AWS_PROFILE");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().await.unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
}

/// `seiji cluster restore <source> --into <into> [--sha256 <sha>]` on the config `config`.
async fn restore(config: &Path, source: &str, into: &str, sha256: Option<&str>) -> Result<String, String> {
    let mut args = vec!["cluster", "restore", source, "--into", into];
    if let Some(sha) = sha256 {
        args.extend(["--sha256", sha]);
    }
    seiji(config, &args, &[]).await
}

/// A single host's config with its data in `data`, no cluster and no storage, written into
/// `dir/single-host.json` for the CLI. Returns the file.
fn single_host(dir: &Path, data: &Path) -> PathBuf {
    let config = json!({
        "dataDir": data,
        "seats": 3,
        "capacity": { "ios": 0, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" }
    });
    let path = dir.join("single-host.json");
    std::fs::write(&path, config.to_string()).unwrap();
    path
}

/// The config of node `i`, as the harness wrote it.
fn node_config(nodes: &Nodes, i: usize) -> Value {
    let path = nodes.config_path.with_file_name(format!("node-{i}.json"));
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// What the cluster holds when the backup is taken: two users, a lease that ended on A, a lease
/// still active on B and a run on it.
struct Scene {
    alice: User,
    token: String,
    ended: String,
    active: String,
    run_id: String,
}

async fn scene(nodes: &Nodes) -> Scene {
    let a = &nodes.nodes[0];
    let (alice, token) = a.pool.store.add_user("alice", None, ROOMY, 3).await.unwrap();
    a.pool.store.add_user("bob", None, QUOTA, 3).await.unwrap();
    let on = |id: &str| BTreeMap::from([("node".to_string(), id.to_string())]);
    let ended = a.pool.acquire(&alice, Platform::Ios, None, &on("mac-a")).await.unwrap().lease_id;
    let active = a.pool.acquire(&alice, Platform::Ios, None, &on("mac-b")).await.unwrap().lease_id;
    let c = client_at(&a.url, &token).await;
    let actions = json!([{"screenshot": {"name": "home"}}]);
    let run = ok_json(&call(&c, "run_actions", json!({"lease_id": active, "actions": actions})).await);
    let run_id = run["run_id"].as_str().unwrap().to_string();
    let released = call(&c, "release_device", json!({"lease_id": ended})).await;
    assert!(!is_err(&released), "{}", text(&released));
    Scene { alice, token, ended, active, run_id }
}

/// The rows a restore must bring back, as the store has them right after the backup.
struct Rows {
    users: String,
    leases: Vec<String>,
    run: String,
    active: Lease,
}

async fn rows(store: &Store, s: &Scene) -> Rows {
    Rows {
        users: format!("{:?}", store.users().await.unwrap()),
        leases: ledger(store, &[&s.ended, &s.active]).await,
        run: format!("{:?}", store.run(&s.run_id, s.alice.id).await.unwrap().unwrap()),
        active: store.lease(&s.active).await.unwrap().unwrap(),
    }
}

/// The leases `ids` as the store has them, for comparison.
async fn ledger(store: &Store, ids: &[&str]) -> Vec<String> {
    let mut rows = Vec::new();
    for id in ids {
        rows.push(format!("{:?}", store.lease(id).await.unwrap().unwrap()));
    }
    rows
}

/// Restores the cluster's backup `source` with the real CLI: refused into a new SQLite file
/// (before the fix it went in, and a single host on it never ended the nodes' leases: billed up
/// to now, for ever); with `rqlited`, into an empty rqlite. Then starts node B on the restored
/// store, as after the restore: the users' tokens work, the ledger rows and the run are the
/// backup's, `carol` (added after the backup) is gone, and the lease active at the backup ends at
/// B's first start, billed up to its last activity.
async fn restores_everywhere(nodes: &Nodes, s: &Scene, before: &Rows, source: &str, sha256: &str) {
    let dir = tempfile::tempdir().unwrap();
    let sqlite = dir.path().join("sqlite").join("seiji.db");
    let err = restore(&nodes.config_path, source, sqlite.to_str().unwrap(), None).await.unwrap_err();
    assert!(err.contains("the backup is a cluster's (nodes mac-a, mac-b): restore it into an empty rqlite"), "{err}");
    assert!(!sqlite.exists());
    if !rqlite_available() {
        return;
    }
    let r = Rqlited::start("r1", None).await;
    let out = restore(&nodes.config_path, source, &r.url(), None).await.unwrap();
    assert!(out.contains(&format!("sha256 {sha256}")), "{out}");
    assert!(out.contains("2 users, 1 leases active at the backup"), "{out}");

    let mut config = node_config(nodes, 1);
    config["dataDir"] = json!(dir.path().join("rqlite"));
    config["cluster"]["nodeApi"] = Value::Null;
    config["store"] = json!({ "kind": "rqlite", "url": r.url() });
    let stop = tokio_util::sync::CancellationToken::new();
    let node = start_node(&config, dir.path(), FakeDevices::default(), stop.clone(), None).await;
    let restored = &node.pool.store;
    assert_eq!(format!("{:?}", restored.users().await.unwrap()), before.users);
    assert!(restored.user_by_name("carol").await.unwrap().is_none(), "carol came after the backup");
    assert_eq!(ledger(restored, &[&s.ended, &s.active]).await, before.leases, "the ledger rows are the backup's");
    assert_eq!(format!("{:?}", restored.run(&s.run_id, s.alice.id).await.unwrap().unwrap()), before.run);
    let me = reqwest::Client::new().get(format!("{}/v1/me", node.url)).bearer_auth(&s.token).send().await.unwrap();
    assert_eq!(me.status(), 200, "alice's token still works");
    assert_eq!(me.json::<Value>().await.unwrap()["user"], "alice");

    node.pool.recover().await.unwrap();
    let lease = restored.lease(&s.active).await.unwrap().unwrap();
    assert_eq!(lease.status, LeaseStatus::Ended);
    assert_eq!(lease.end_reason.as_deref(), Some("server_restart"));
    assert_eq!(lease.ended_at, Some(before.active.last_activity_at.max(before.active.started_at)));
    stop.cancel();
}

/// A backup file written by the store on this host, with its SHA-256 file beside it, as a
/// node uploads them. Returns its path and SHA-256.
async fn backup_file(store: &Store, dir: &Path) -> (PathBuf, String) {
    let file = dir.join("backup.sqlite.gz");
    store.write_backup(&file).await.unwrap();
    let sha = hex::encode(sha2::Sha256::digest(std::fs::read(&file).unwrap()));
    std::fs::write(dir.join("backup.sqlite.gz.sha256"), format!("{sha}  backup.sqlite.gz\n")).unwrap();
    (file, sha)
}

#[test]
fn the_backup_section_is_checked() {
    let parse = |backup: Option<Value>| {
        let mut config = json!({
            "seats": 1,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": QUOTA,
            "isolation": { "mode": "shared" }
        });
        if let Some(b) = backup {
            config["backup"] = b;
        }
        Config::parse(&config.to_string(), Path::new("/")).map_err(|e| format!("{e:#}"))
    };
    let config = parse(None).unwrap();
    assert!(config.backup.enabled);
    assert_eq!(config.backup.keep_days, 30);
    let off = parse(Some(json!({ "enabled": false, "keepDays": 7 }))).unwrap();
    assert_eq!((off.backup.enabled, off.backup.keep_days), (false, 7));
    for bad in [json!({ "keepDays": 0 }), json!({ "keepDays": 3651 })] {
        let err = parse(Some(bad)).unwrap_err();
        assert!(err.contains("backup.keepDays must be 1-3650"), "{err}");
    }
    assert!(parse(Some(json!({ "keepHours": 1 }))).is_err(), "unknown keys are refused");
}

#[tokio::test]
async fn a_backup_file_restores_into_an_empty_store() {
    let nodes = two_nodes(None).await;
    let s = scene(&nodes).await;
    let dir = tempfile::tempdir().unwrap();
    let store = &nodes.nodes[0].pool.store;
    let (file, sha) = backup_file(store, dir.path()).await;
    let before = rows(store, &s).await;
    store.add_user("carol", None, QUOTA, 3).await.unwrap();
    restores_everywhere(&nodes, &s, &before, file.to_str().unwrap(), &sha).await;
}

/// A single host's backup restores into a new SQLite file, and the single host's first start
/// ends the lease active at the backup, billed up to its last activity.
#[tokio::test]
async fn a_single_hosts_backup_restores_into_a_new_sqlite_file() {
    let env = setup(1).await;
    let (alice, token) = env.pool.store.add_user("alice", None, ROOMY, 3).await.unwrap();
    let lease = env.pool.acquire(&alice, Platform::Ios, None, &BTreeMap::new()).await.unwrap().lease_id;
    let dir = tempfile::tempdir().unwrap();
    let (file, sha) = backup_file(&env.pool.store, dir.path()).await;
    let before = env.pool.store.lease(&lease).await.unwrap().unwrap();
    let data = dir.path().join("restored");
    let config = single_host(dir.path(), &data);
    let into = data.join("seiji.db");
    let out = restore(&config, file.to_str().unwrap(), into.to_str().unwrap(), None).await.unwrap();
    assert!(out.contains(&format!("sha256 {sha}")) && out.contains("1 users, 1 leases active at the backup"), "{out}");

    let stop = tokio_util::sync::CancellationToken::new();
    let config: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let node = start_node(&config, dir.path(), FakeDevices::default(), stop.clone(), None).await;
    let restored = &node.pool.store;
    assert_eq!(format!("{:?}", restored.lease(&lease).await.unwrap().unwrap()), format!("{before:?}"));
    assert_eq!(restored.user_by_token(&token).await.unwrap().unwrap().name, "alice");
    node.pool.recover().await.unwrap();
    let ended = restored.lease(&lease).await.unwrap().unwrap();
    assert_eq!((ended.status, ended.end_reason.as_deref()), (LeaseStatus::Ended, Some("server_restart")));
    assert_eq!(ended.ended_at, Some(before.last_activity_at.max(before.started_at)));
    stop.cancel();
}

#[tokio::test]
async fn a_restore_refuses_a_non_empty_target_and_a_wrong_checksum() {
    let env = setup(1).await;
    let store = &env.pool.store;
    let (_, token) = store.add_user("alice", None, ROOMY, 3).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = single_host(dir.path(), &dir.path().join("data"));
    let (file, sha) = backup_file(store, dir.path()).await;
    let file = file.to_str().unwrap();
    let into = |name: &str| dir.path().join(name).to_str().unwrap().to_string();

    // A SQLite file that is there, and an rqlite that holds tables.
    std::fs::write(dir.path().join("existing.db"), b"").unwrap();
    let err = restore(&config, file, &into("existing.db"), None).await.unwrap_err();
    assert!(err.contains("exists; restore only into a new SQLite file"), "{err}");
    if rqlite_available() {
        let r = Rqlited::start("r1", None).await;
        Store::open_rqlite(&r.store_config()).await.unwrap();
        let err = restore(&config, file, &r.url(), None).await.unwrap_err();
        assert!(err.contains("is not empty"), "{err}");
    }
    // Before the fix, a -wal, -shm or -journal file left beside a new file was taken in: SQLite
    // would replay an old WAL or journal into the restored database.
    for suffix in ["-wal", "-shm", "-journal"] {
        let left = dir.path().join(format!("left.db{suffix}"));
        std::fs::write(&left, b"").unwrap();
        let err = restore(&config, file, &into("left.db"), Some(&sha)).await.unwrap_err();
        assert!(err.contains(&format!("left.db{suffix} exists; restore only into a new SQLite file")), "{err}");
        // The store checks again right before it links the file.
        let image = dir.path().join("image.db");
        let mut gz = flate2::read::GzDecoder::new(std::fs::File::open(file).unwrap());
        std::io::copy(&mut gz, &mut std::fs::File::create(&image).unwrap()).unwrap();
        let err = seiji::store::restore_sqlite(&image, &dir.path().join("left.db")).await.err().unwrap();
        assert!(err.to_string().contains(&format!("left.db{suffix} exists")), "{err:#}");
        std::fs::remove_file(&left).unwrap();
        assert!(!dir.path().join("left.db").exists());
    }

    // A wrong --sha256, a wrong checksum file, a damaged file, no checksum at all.
    let wrong = "0".repeat(64);
    let err = restore(&config, file, &into("a.db"), Some(&wrong)).await.unwrap_err();
    assert!(err.contains("does not match its checksum"), "{err}");
    let checksum = format!("{file}.sha256");
    std::fs::write(&checksum, format!("{wrong}  backup.sqlite.gz\n")).unwrap();
    let err = restore(&config, file, &into("b.db"), None).await.unwrap_err();
    assert!(err.contains("does not match its checksum"), "{err}");
    let mut bytes = std::fs::read(file).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let damaged = dir.path().join("damaged.gz");
    std::fs::write(&damaged, &bytes).unwrap();
    let err = restore(&config, damaged.to_str().unwrap(), &into("c.db"), Some(&sha)).await.unwrap_err();
    assert!(err.contains("does not match its checksum"), "{err}");
    std::fs::remove_file(&checksum).unwrap();
    let err = restore(&config, file, &into("d.db"), None).await.unwrap_err();
    assert!(err.contains("no checksum"), "{err}");
    for name in ["a.db", "b.db", "c.db", "d.db"] {
        assert!(!dir.path().join(name).exists(), "{name}");
    }

    // The right one restores.
    let out = restore(&config, file, &into("e.db"), Some(&sha)).await.unwrap();
    assert!(out.contains("1 users"), "{out}");
    let restored = Store::open_sqlite(&dir.path().join("e.db")).await.unwrap();
    assert_eq!(restored.user_by_token(&token).await.unwrap().unwrap().name, "alice");
}

/// The claim is the conditional write that gives each backup to one node.
#[tokio::test]
async fn one_node_claims_each_backup_and_a_stopped_claim_is_taken_over() {
    let nodes = two_nodes(None).await;
    let (a, b) = (&nodes.nodes[0].pool.store, &nodes.nodes[1].pool.store);
    let t = now();
    assert!(a.claim_backup("hourly-1", "mac-a", "k-a", t, TAKEOVER_SECONDS).await.unwrap());
    assert!(!b.claim_backup("hourly-1", "mac-b", "k-b", t + 1, TAKEOVER_SECONDS).await.unwrap());
    // Sent again, A's claim still holds.
    assert!(a.claim_backup("hourly-1", "mac-a", "k-a", t, TAKEOVER_SECONDS).await.unwrap());

    // A stops midway: after TAKEOVER_SECONDS, B takes it over, and A can no longer finish it.
    let late = t + TAKEOVER_SECONDS + 1;
    assert!(b.claim_backup("hourly-1", "mac-b", "k-b", late, TAKEOVER_SECONDS).await.unwrap());
    assert!(!a.finish_backup("hourly-1", "mac-a", t, 10, "aa", late).await.unwrap());
    assert!(b.finish_backup("hourly-1", "mac-b", late, 10, "bb", late + 5).await.unwrap());
    assert!(!a.claim_backup("hourly-1", "mac-a", "k-a", late + 2 * TAKEOVER_SECONDS, TAKEOVER_SECONDS).await.unwrap());

    // A failed backup is not taken over: the next hour is the next try.
    assert!(a.claim_backup("hourly-2", "mac-a", "k-a2", t, TAKEOVER_SECONDS).await.unwrap());
    a.fail_backup("hourly-2", "mac-a", t, "storage answered 500").await.unwrap();
    assert!(!b.claim_backup("hourly-2", "mac-b", "k-b2", late, TAKEOVER_SECONDS).await.unwrap());

    let out = nodes.cli(&["cluster", "backup", "list"]).unwrap();
    let line = |key: &str| out.lines().find(|l| l.ends_with(key)).unwrap_or_else(|| panic!("{key}: {out}")).to_string();
    assert!(line("k-b").contains(" mac-b ") && line("k-b").contains(" done "), "{out}");
    assert!(line("k-a2").contains(" failed "), "{out}");
    assert!(out.contains("  storage answered 500"), "{out}");
}

#[tokio::test]
async fn the_backup_routes_need_an_admin_and_storage() {
    let nodes = two_nodes(None).await;
    let a = &nodes.nodes[0];
    let (_, admin) = a.pool.store.add_user("alice", None, ROOMY, 3).await.unwrap();
    let (_, other) = a.pool.store.add_user("bob", None, ROOMY, 3).await.unwrap();
    let http = reqwest::Client::new();
    let ask = |method: reqwest::Method, token: &str| {
        http.request(method, format!("{}/v1/admin/backups", a.url)).bearer_auth(token.to_string()).send()
    };
    assert_eq!(ask(reqwest::Method::GET, &other).await.unwrap().status(), 403);
    assert_eq!(ask(reqwest::Method::POST, &other).await.unwrap().status(), 403);
    let list = ask(reqwest::Method::GET, &admin).await.unwrap();
    assert_eq!(list.status(), 200);
    assert_eq!(list.json::<Value>().await.unwrap(), json!({ "backups": [], "keep_days": 30 }));
    let now_ = ask(reqwest::Method::POST, &admin).await.unwrap();
    assert_eq!(now_.status(), 409);
    assert!(now_.text().await.unwrap().contains("this node has no storage section"));
    let err = seiji(&nodes.config_path, &["cluster", "backup", "now"], &[]).await.unwrap_err();
    assert!(err.contains("this node has no storage section"), "{err}");
    let err = seiji(&nodes.config_path, &["cluster", "restore", "x", "--into", "y", "--remote"], &[]).await;
    assert!(err.unwrap_err().contains("--remote takes"));
}

/// Before the fix, `POST /v1/admin/backups` answered only after the upload, so the CLI's 60 s
/// timeout failed it on a large store, and a dropped connection cancelled the upload midway.
/// It answers `202` with the key once claimed; the backup goes on behind it.
#[tokio::test]
async fn a_backup_on_request_answers_before_the_upload() {
    let env = setup_with(1, json!({ "storage": s3::silent().await, "adminUsers": ["alice"] })).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
    let url = format!("{}/v1/admin/backups", env.url);
    let res = http.post(&url).bearer_auth(&token).send().await.expect("it answers while the bucket hangs");
    assert_eq!(res.status(), 202);
    let started: Value = res.json().await.unwrap();
    let key = started["key"].as_str().unwrap();
    assert!(key.starts_with("backups/") && key.contains("-local-") && key.ends_with(".sqlite.gz"), "{started}");
    assert_eq!(started["node"], "local");
    let list: Value = http.get(&url).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    assert_eq!((&list["backups"][0]["key"], &list["backups"][0]["state"]), (&json!(key), &json!("taking")));
}

/// Before the fix, a backup cut short (a dropped request, a shutdown) left its scratch
/// directory in `<dataDir>/run`: a whole copy of the store, token hashes and ledger included.
#[tokio::test]
async fn a_backup_cut_short_leaves_no_copy_of_the_store() {
    let env = setup_with(1, json!({ "storage": s3::silent().await })).await;
    let storage = env.pool.storage.as_ref().unwrap();
    let take = backup::take_now(&env.pool.config, &env.pool.store, storage);
    assert!(tokio::time::timeout(Duration::from_secs(2), take).await.is_err(), "the bucket hangs");
    let run = env.pool.config.data_dir.join("run");
    let left: Vec<_> = std::fs::read_dir(&run)
        .map(|d| d.flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with("backup-")).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(env.pool.store.backups().await.unwrap().len(), 1, "it was claimed");
}

#[test]
fn a_backup_on_request_has_part_of_its_claim_in_its_key() {
    let storage = s3::client(&json!({ "bucket": "seiji-test", "region": "us-east-1", "prefix": "seiji/" }));
    let at = 1797327012; // 2026-12-15 09:30:12 UTC
    assert_eq!(storage.backup_key(at, "mac-a", None), "seiji/backups/2026/12/15/09-mac-a.sqlite.gz");
    let key = storage.backup_key(at, "mac-a", Some("0f3a9c1e"));
    assert_eq!(key, "seiji/backups/2026/12/15/093012-mac-a-0f3a9c1e.sqlite.gz");
}

// ---- with a bucket ----

#[tokio::test]
async fn the_hourly_backup_restores_from_the_bucket() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    let s = scene(&nodes).await;
    let a = &nodes.nodes[0];
    let taken = backup::hourly(&a.pool, now()).await.unwrap().expect("A takes the hour");
    assert!(taken.key.starts_with("backups/") && taken.key.ends_with("-mac-a.sqlite.gz"), "{}", taken.key);
    assert!(s3::has(&section, &taken.key).await && s3::has(&section, &backup::checksum_key(&taken.key)).await);
    let before = rows(&a.pool.store, &s).await;
    a.pool.store.add_user("carol", None, QUOTA, 3).await.unwrap();
    restores_everywhere(&nodes, &s, &before, &taken.key, &taken.sha256).await;
}

#[tokio::test]
async fn two_nodes_in_the_same_hour_upload_once() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let hour = now() - now().rem_euclid(3600);

    let (ta, tb) = tokio::join!(backup::hourly(&a.pool, hour + 60), backup::hourly(&b.pool, hour + 61));
    let taken: Vec<_> = [ta.unwrap(), tb.unwrap()].into_iter().flatten().collect();
    assert_eq!(taken.len(), 1, "one node takes the hour");
    let key = &taken[0].key;
    assert!(s3::has(&section, key).await);
    let theirs = match key.strip_suffix("-mac-a.sqlite.gz") {
        Some(stem) => format!("{stem}-mac-b.sqlite.gz"),
        None => key.replace("-mac-b.sqlite.gz", "-mac-a.sqlite.gz"),
    };
    assert!(!s3::has(&section, &theirs).await, "the other node uploaded nothing");
    assert_eq!(nodes.db.query_i64("SELECT COUNT(*) FROM backups", json!([])).await, 1);
    // Later in the same hour, and after the takeover time, the hour is done.
    assert!(backup::hourly(&b.pool, hour + TAKEOVER_SECONDS + 60).await.unwrap().is_none());
    assert!(backup::hourly(&a.pool, hour + TAKEOVER_SECONDS + 60).await.unwrap().is_none());
}

#[tokio::test]
async fn backups_older_than_keep_days_are_deleted() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    let a = &nodes.nodes[0];
    let t = now();
    let old = backup::hourly(&a.pool, t - 40 * DAY).await.unwrap().unwrap();
    let kept = backup::hourly(&a.pool, t - 10 * DAY).await.unwrap().unwrap();
    assert_eq!(old.pruned + kept.pruned, 0);
    assert!(s3::has(&section, &old.key).await);

    // The default keeps 30 days: the backup of 40 days ago goes, object, checksum and row.
    let new = backup::hourly(&a.pool, t).await.unwrap().unwrap();
    assert_eq!(new.pruned, 1);
    assert!(!s3::has(&section, &old.key).await);
    assert!(!s3::has(&section, &backup::checksum_key(&old.key)).await);
    assert!(s3::has(&section, &kept.key).await && s3::has(&section, &new.key).await);
    let rows: Vec<String> = a.pool.store.backups().await.unwrap().into_iter().map(|b| b.object_key).collect();
    assert_eq!(rows, [new.key, kept.key]);
}

#[tokio::test]
async fn a_damaged_backup_in_the_bucket_is_refused() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    nodes.nodes[0].pool.store.add_user("alice", None, ROOMY, 3).await.unwrap();
    let taken = backup::hourly(&nodes.nodes[0].pool, now()).await.unwrap().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("copy.gz");
    s3::client(&section).download(&taken.key, &copy).await.unwrap();
    let mut bytes = std::fs::read(&copy).unwrap();
    bytes[20] ^= 1;
    std::fs::write(&copy, &bytes).unwrap();
    s3::client(&section).put_file(&taken.key, &copy).await.unwrap();
    let into = dir.path().join("x.db");
    let err = restore(&nodes.config_path, &taken.key, into.to_str().unwrap(), None).await.unwrap_err();
    assert!(err.contains("does not match its checksum"), "{err}");
    assert!(!into.exists());
}

/// Waits until the store has backup `key` done.
async fn done(store: &Store, key: &str) {
    for _ in 0..150 {
        if store.backups().await.unwrap().iter().any(|b| b.object_key == key && b.done_at.is_some()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("backup {key} is not done after 30 s");
}

/// Before the fix, two backups on request on one node in one second had one key: the second
/// upload replaced the first.
#[tokio::test]
async fn two_backups_on_request_at_once_keep_apart() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    let a = &nodes.nodes[0].pool;
    let storage = a.storage.as_ref().unwrap();
    let (x, y) =
        tokio::join!(backup::take_now(&a.config, &a.store, storage), backup::take_now(&a.config, &a.store, storage));
    let (x, y) = (x.unwrap(), y.unwrap());
    assert_ne!(x.key, y.key);
    for t in [&x, &y] {
        assert!(s3::has(&section, &t.key).await, "{}", t.key);
    }
}

#[tokio::test]
async fn an_admin_takes_and_lists_backups_remotely() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(Some(&section)).await;
    let b = &nodes.nodes[1];
    let (_, admin) = b.pool.store.add_user("alice", None, ROOMY, 3).await.unwrap();
    let remote = [("SEIJI_URL", b.url.as_str()), ("SEIJI_TOKEN", admin.as_str())];
    let out = seiji(&nodes.config_path, &["cluster", "backup", "now", "--remote"], &remote).await.unwrap();
    assert!(out.starts_with("node mac-b is backing up the store to backups/"), "the node that answers: {out}");
    let key = out.split_whitespace().nth(8).unwrap().trim_end_matches(';');
    assert!(key.contains("-mac-b-") && key.ends_with(".sqlite.gz"), "{key}");
    done(&b.pool.store, key).await;
    assert!(s3::has(&section, key).await);
    let list = seiji(&nodes.config_path, &["cluster", "backup", "list", "--remote"], &remote).await.unwrap();
    assert!(list.contains(key) && list.contains(" done "), "{list}");
    assert!(list.contains("kept 30 days"), "{list}");
    // On node A's config, with the store, the backup is done when the command ends.
    let local = seiji(&nodes.config_path, &["cluster", "backup", "now"], &[]).await.unwrap();
    assert!(local.starts_with("backed up the store to backups/") && local.contains("-mac-a-"), "{local}");
    let list = seiji(&nodes.config_path, &["cluster", "backup", "list"], &[]).await.unwrap();
    assert!(list.contains(key) && list.contains("-mac-a-"), "{list}");
}
