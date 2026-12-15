//! Builds and run files in S3 (`storage`): nodes on one store and one bucket of an
//! S3-compatible server ([`common::s3`]). The tests that need one skip without it; those on a
//! bucket that never answers ([`s3::silent`]) and the config check always run.

mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

use common::s3::{self, S3};
use common::*;
use seiji::config::{Config, Platform, Quota};
use seiji::store::{User, now};

const ROOMY: Quota = Quota { max_concurrent: 3, ..QUOTA };

/// Nodes `mac-a` and `mac-b`, each labelled with its id, on the bucket of `section`.
async fn two_nodes(section: &Value) -> Nodes {
    let node = |id: &str| {
        let extra = json!({ "cluster": { "nodeId": id, "labels": { "node": id } }, "storage": section });
        (extra, FakeDevices::default())
    };
    start_nodes(vec![node("mac-a"), node("mac-b")]).await
}

async fn alice(nodes: &Nodes) -> (User, String) {
    nodes.nodes[0].pool.store.add_user("alice", None, ROOMY, 3).await.unwrap()
}

/// A lease of `user` on node `id`, placed through node A.
async fn lease_on(nodes: &Nodes, user: &User, id: &str) -> String {
    let labels = BTreeMap::from([("node".to_string(), id.to_string())]);
    let view = nodes.nodes[0].pool.acquire(user, Platform::Ios, None, &labels).await.unwrap();
    assert_eq!(view.node, id);
    view.lease_id
}

async fn upload_to(url: &str, token: &str, name: &str, body: &'static str) -> Value {
    let res = reqwest::Client::new()
        .post(format!("{url}/v1/apps"))
        .bearer_auth(token)
        .header("X-Filename", name)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    res.json().await.unwrap()
}

/// Copies of builds that a node fetched from storage, left in `<dataDir>/run/`.
fn build_copies(nodes: &Nodes) -> usize {
    let run = nodes.nodes[0].pool.config.data_dir.join("run");
    std::fs::read_dir(run)
        .map(|d| d.filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("build-")).count())
        .unwrap_or(0)
}

#[test]
fn the_storage_section_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let parse = |storage: Value, max_upload: u64| {
        let config = json!({
            "seats": 1,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": QUOTA,
            "isolation": { "mode": "shared" },
            "maxUploadBytes": max_upload,
            "storage": storage,
        });
        Config::parse(&config.to_string(), dir.path()).map_err(|e| format!("{e:#}"))
    };
    let ok = parse(json!({ "bucket": "seiji-builds", "region": "eu-west-1", "prefix": "seiji/" }), 1 << 20).unwrap();
    let storage = ok.storage.unwrap();
    assert_eq!((storage.prefix.as_str(), storage.path_style, storage.endpoint), ("seiji/", false, None));
    let local =
        json!({ "bucket": "b-1", "region": "us-east-1", "endpoint": "http://127.0.0.1:9000", "pathStyle": true });
    parse(local, 1 << 20).unwrap();

    let refused = |storage: Value, max_upload: u64, message: &str| {
        let e = parse(storage.clone(), max_upload).unwrap_err();
        assert!(e.contains(message), "{storage}: {e}");
    };
    for bucket in ["ab", "Upper", "-dash", "dot.", "under_score"] {
        refused(json!({ "bucket": bucket, "region": "eu-west-1" }), 1, "storage.bucket must be 3-63 chars");
    }
    refused(json!({ "bucket": "b-1", "region": "" }), 1, "storage.region must be a region name");
    refused(json!({ "bucket": "b-1", "region": "eu-west-1", "endpoint": "nope" }), 1, "storage.endpoint must be a URL");
    for endpoint in ["http://minio.example.com", "ftp://127.0.0.1"] {
        refused(
            json!({ "bucket": "b-1", "region": "eu-west-1", "endpoint": endpoint }),
            1,
            "storage.endpoint must be https://, or http:// to a loopback address",
        );
    }
    for prefix in ["seiji", "/seiji/", "a//b/", "sp ace/"] {
        refused(
            json!({ "bucket": "b-1", "region": "eu-west-1", "prefix": prefix }),
            1,
            "storage.prefix must be empty or",
        );
    }
    // A virtual-hosted bucket needs a host name to put the bucket in.
    refused(json!({ "bucket": "b-1", "region": "us-east-1", "endpoint": "http://127.0.0.1:9000" }), 1, "storage: ");
    refused(json!({ "bucket": "b-1", "region": "eu-west-1" }), (5 << 30) + 1, "must be at most 5368709120");
    refused(json!({ "bucket": "b-1", "region": "eu-west-1", "secret": "x" }), 1, "unknown field `secret`");
    refused(json!({ "region": "eu-west-1" }), 1, "missing field `bucket`");
}

#[tokio::test]
async fn a_build_uploaded_on_one_node_installs_on_another() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(&section).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let (alice, token) = alice(&nodes).await;

    let up = upload_to(&a.url, &token, "Demo.zip", "BUILD").await;
    let app_id = up["app_id"].as_str().unwrap();
    let key = format!("apps/{}/{app_id}/Demo.zip", alice.id);
    assert!(s3::has(&section, &key).await, "the build is in the bucket");
    let row = a.pool.store.app(app_id, alice.id).await.unwrap().unwrap();
    assert_eq!((row.node_id.as_str(), row.object_key.as_deref()), ("mac-a", Some(key.as_str())));
    assert!(!a.pool.apps_dir(alice.id, app_id).exists(), "A keeps no copy once storage has it");

    // A lease on B installs it, through A: B fetches it from storage.
    let lease = lease_on(&nodes, &alice, "mac-b").await;
    let c = client_at(&a.url, &token).await;
    let installed = ok_json(&call(&c, "install_app", json!({"app_id": app_id, "lease_id": lease})).await);
    assert_eq!(installed["bundle_id"], "com.example.demo");
    assert_eq!(*b.fake.installed.lock().unwrap(), ["Demo.zip:BUILD"]);
    assert!(a.fake.installed.lock().unwrap().is_empty());
    assert_eq!(build_copies(&nodes), 0, "B deletes its copy after the install");

    // B deletes it: the object goes with the row.
    let res =
        reqwest::Client::new().delete(format!("{}/v1/apps/{app_id}", b.url)).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), 204);
    assert!(!s3::has(&section, &key).await);
}

#[tokio::test]
async fn a_runs_files_download_from_a_node_that_did_not_run_it() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(&section).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let (alice, token) = alice(&nodes).await;
    let lease = lease_on(&nodes, &alice, "mac-b").await;
    let c = client_at(&a.url, &token).await;
    let run = ok_json(
        &call(
            &c,
            "run_actions",
            json!({"lease_id": lease, "actions": [{"tap": {"label": "Sign In"}}, {"screenshot": {"name": "home"}}]}),
        )
        .await,
    );
    assert_eq!(run["status"], "passed", "{run}");
    let run_id = run["run_id"].as_str().unwrap().to_string();
    assert_eq!(b.fake.log(), ["tap label=Sign In"], "the run ran on B");
    let row = a.pool.store.run(&run_id, alice.id).await.unwrap().unwrap();
    assert_eq!(row.object_key.as_deref(), Some(format!("runs/{}/{run_id}/", alice.id).as_str()));
    let dir = seiji::evidence::run_dir(&b.pool.config, alice.id, &run_id);
    assert!(!dir.exists(), "B keeps no copy once storage has the files");

    // A reads everything from storage: the manifest, each file, a preview, the zip, the report.
    let manifest = ok_json(&call(&c, "get_run", json!({"run_id": run_id})).await);
    let files = manifest["files"].as_array().unwrap();
    assert!(files.iter().any(|f| f["path"] == "steps/001-screenshot-home.png"), "{manifest}");
    let http = reqwest::Client::new();
    let get = |path: String| http.get(format!("{}/v1/runs/{run_id}/{path}", a.url)).bearer_auth(&token).send();
    let mut kept = 0;
    for f in files {
        let body = get(format!("files/{}", f["path"].as_str().unwrap())).await.unwrap().bytes().await.unwrap();
        assert_eq!(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&body)), f["sha256"], "{f}");
        kept += body.len() as i64;
    }
    let stored_manifest = get("files/manifest.json".into()).await.unwrap().bytes().await.unwrap();
    kept += stored_manifest.len() as i64;
    let image = call(&c, "get_run_artifact", json!({"run_id": run_id, "path": "steps/001-screenshot-home.png"})).await;
    assert!(has_image(&image), "{}", text(&image));
    let inline = text(&call(&c, "get_run_artifact", json!({"run_id": run_id, "path": "manifest.json"})).await);
    assert!(inline.contains(&run_id), "{inline}");
    let zip = get("evidence.zip".into()).await.unwrap();
    assert_eq!(zip.status(), 200);
    assert!(zip.bytes().await.unwrap().starts_with(b"PK"));
    let report = get("report.md".into()).await.unwrap().text().await.unwrap();
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&stored_manifest));
    assert!(report.contains(&sha), "the report names the stored manifest's SHA-256: {report}");

    // Another user gets nothing; every byte in the bucket counts against the owner's budget.
    let (_, bob) = a.pool.store.add_user("bob", None, ROOMY, 3).await.unwrap();
    let other = http.get(format!("{}/v1/runs/{run_id}/files/manifest.json", a.url)).bearer_auth(&bob).send().await;
    assert_eq!(other.unwrap().status(), 404);
    assert_eq!(a.pool.store.evidence_bytes(alice.id).await.unwrap(), kept);
}

#[tokio::test]
async fn retention_deletes_the_objects_on_any_node_and_a_missing_object_is_fine() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let nodes = two_nodes(&section).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let (alice, token) = alice(&nodes).await;
    let kept = upload_to(&b.url, &token, "Kept.zip", "ONE").await["app_id"].as_str().unwrap().to_string();
    let gone = upload_to(&b.url, &token, "Gone.zip", "TWO").await["app_id"].as_str().unwrap().to_string();
    let lease = lease_on(&nodes, &alice, "mac-b").await;
    let c = client_at(&b.url, &token).await;
    let actions = json!([{"screenshot": {"name": "home"}}]);
    let run = ok_json(&call(&c, "run_actions", json!({"lease_id": lease, "actions": actions})).await);
    let run_id = run["run_id"].as_str().unwrap();
    let prefix = format!("runs/{}/{run_id}/", alice.id);
    let manifest = ok_json(&call(&c, "get_run", json!({"run_id": run_id})).await);
    let files = manifest["files"].as_array().unwrap();
    assert!(!files.is_empty());
    let run_keys: Vec<String> = files.iter().map(|f| format!("{prefix}{}", f["path"].as_str().unwrap())).collect();
    let manifest_key = format!("{prefix}manifest.json");
    for key in run_keys.iter().chain([&manifest_key]) {
        assert!(s3::has(&section, key).await, "{key}");
    }
    let (kept_key, gone_key) =
        (format!("apps/{}/{kept}/Kept.zip", alice.id), format!("apps/{}/{gone}/Gone.zip", alice.id));
    // One build's object is gone already, behind Seiji's back.
    s3::client(&section).delete(&gone_key).await.unwrap();
    assert!(!s3::has(&section, &gone_key).await);

    // Older than `appRetentionHours` (72) and `evidence.retentionHours` (168).
    let old = now() - 1000 * 3600;
    nodes.db.exec("UPDATE apps SET created_at = ?1", json!([old])).await;
    nodes.db.exec("UPDATE runs SET ended_at = ?1", json!([old])).await;

    // A received none of them and ran nothing; it deletes them all.
    assert_eq!(a.pool.retention().await.unwrap(), 3);
    for key in run_keys.iter().chain([&manifest_key, &kept_key]) {
        assert!(!s3::has(&section, key).await, "{key} is still there");
    }
    let rows = "SELECT (SELECT COUNT(*) FROM apps) + (SELECT COUNT(*) FROM runs)";
    assert_eq!(nodes.db.query_i64(rows, json!([])).await, 0);
    assert_eq!(b.pool.retention().await.unwrap(), 0);
}

#[tokio::test]
async fn files_wait_on_their_node_while_storage_is_unreachable() {
    let Some(s3) = S3::start().await else { return };
    // The bucket does not exist yet: every upload fails.
    let section = s3.section();
    let nodes = two_nodes(&section).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let (alice, token) = alice(&nodes).await;

    let app_id = upload_to(&a.url, &token, "Demo.zip", "BUILD").await["app_id"].as_str().unwrap().to_string();
    let row = a.pool.store.app(&app_id, alice.id).await.unwrap().unwrap();
    assert_eq!(row.object_key, None);
    assert!(a.pool.apps_dir(alice.id, &app_id).join("Demo.zip").exists(), "the build waits on A");
    let (on_a, on_b) = (lease_on(&nodes, &alice, "mac-a").await, lease_on(&nodes, &alice, "mac-b").await);
    let c = client_at(&a.url, &token).await;
    let refused = call(&c, "install_app", json!({"app_id": app_id, "lease_id": on_b})).await;
    assert!(text(&refused).contains("is on node mac-a and not in storage yet"), "{}", text(&refused));
    ok_json(&call(&c, "install_app", json!({"app_id": app_id, "lease_id": on_a})).await);

    let actions = json!([{"screenshot": {"name": "home"}}]);
    let run = ok_json(&call(&c, "run_actions", json!({"lease_id": on_a, "actions": actions})).await);
    let run_id = run["run_id"].as_str().unwrap().to_string();
    assert_eq!(run["status"], "passed", "a failed upload does not fail the run");
    ok_json(&call(&c, "get_run", json!({"run_id": run_id})).await);
    let cb = client_at(&b.url, &token).await;
    let elsewhere = text(&call(&cb, "get_run", json!({"run_id": run_id})).await);
    assert!(elsewhere.contains("are on node mac-a and not in storage yet"), "{elsewhere}");
    // B holds neither, so its retention would not take them.
    assert_eq!(b.pool.upload_pending().await.unwrap(), 0);

    // Storage is back: A's next pass uploads both, and B reads them.
    s3.create(&section).await;
    assert_eq!(a.pool.upload_pending().await.unwrap(), 2);
    assert_eq!(a.pool.upload_pending().await.unwrap(), 0);
    assert!(!a.pool.apps_dir(alice.id, &app_id).exists());
    assert!(!seiji::evidence::run_dir(&a.pool.config, alice.id, &run_id).exists());
    ok_json(&call(&cb, "get_run", json!({"run_id": run_id})).await);
    ok_json(&call(&c, "install_app", json!({"app_id": app_id, "lease_id": on_b})).await);
    assert_eq!(*b.fake.installed.lock().unwrap(), ["Demo.zip:BUILD"]);
}

/// A pending build of `user` on the single host: its file on disk under `<dataDir>/apps/`, a
/// row with no object key, created at `created`. Returns its directory.
async fn pending_build(env: &Env, user: &User, id: &str, filename: &str, created: i64) -> std::path::PathBuf {
    let dir = env.pool.apps_dir(user.id, id);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("app.zip");
    std::fs::write(&path, "BUILD").unwrap();
    env.db
        .exec(
            "INSERT INTO apps (id, user_id, filename, path, size, created_at, node_id) VALUES (?1, ?2, ?3, ?4, 5, ?5, 'local')",
            json!([id, user.id, filename, path, created]),
        )
        .await;
    dir
}

/// Before the fix, `upload_pending` stopped at the first item that failed, so one build storage
/// refuses kept every later one on the node.
#[tokio::test]
async fn one_failed_upload_does_not_keep_the_others_waiting() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let env = setup_with(2, json!({ "storage": section })).await;
    add_user(&env, "alice", QUOTA).await;
    let alice = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    // A key longer than S3's 1024 bytes: storage refuses it with a 4xx, every time.
    pending_build(&env, &alice, "a_00000000long", &"x".repeat(1100), now() - 60).await;
    let dir = pending_build(&env, &alice, "a_0000000short", "Demo.zip", now()).await;

    assert_eq!(env.pool.upload_pending().await.unwrap(), 1);
    let short = env.pool.store.app("a_0000000short", alice.id).await.unwrap().unwrap();
    let key = format!("apps/{}/a_0000000short/Demo.zip", alice.id);
    assert_eq!(short.object_key.as_deref(), Some(key.as_str()));
    assert!(s3::has(&section, &key).await && !dir.exists());
    let long = env.pool.store.app("a_00000000long", alice.id).await.unwrap().unwrap();
    assert_eq!(long.object_key, None, "the refused build waits on the node");
}

/// Before the fix, an upload whose row went away (or that a retention pass claimed) in the
/// meantime left its objects in the bucket for good. A trigger makes the store skip the update
/// that names the object, as a row deleted meanwhile would.
#[tokio::test]
async fn an_upload_whose_row_went_away_leaves_no_object() {
    let Some(s3) = S3::start().await else { return };
    let section = s3.bucket().await;
    let env = setup_with(2, json!({ "storage": section })).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let alice = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    for table in ["apps", "runs"] {
        let sql = format!(
            "CREATE TRIGGER skip_{table} BEFORE UPDATE OF object_key ON {table} WHEN new.object_key IS NOT NULL
             BEGIN SELECT RAISE(IGNORE); END"
        );
        env.db.exec(&sql, json!([])).await;
    }
    let dir = pending_build(&env, &alice, "a_0000000build", "Demo.zip", now()).await;
    assert_eq!(env.pool.upload_pending().await.unwrap(), 0);
    assert!(!s3::has(&section, &format!("apps/{}/a_0000000build/Demo.zip", alice.id)).await);
    assert!(dir.exists(), "the build stays where it is");

    let c = client(&env, &token).await;
    ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let run = ok_json(&call(&c, "run_actions", json!({"actions": [{"screenshot": {"name": "home"}}]})).await);
    let run_id = run["run_id"].as_str().unwrap();
    let prefix = format!("runs/{}/{run_id}/", alice.id);
    for path in ["manifest.json", "steps/000-screenshot-home.png"] {
        assert!(!s3::has(&section, &format!("{prefix}{path}")).await, "{path} is in the bucket");
    }
    // The run is still read from its home node.
    ok_json(&call(&c, "get_run", json!({"run_id": run_id})).await);
}

/// Before the fix, retention ran inside `reap()`, so a bucket that hangs held back the release
/// of a lease that ran too long.
#[tokio::test]
async fn a_bucket_that_hangs_does_not_delay_the_reaper() {
    let env = setup_with(2, json!({ "storage": s3::silent().await })).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let alice = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    // An expired build in storage, which retention would delete from the bucket.
    env.db
        .exec(
            "INSERT INTO apps (id, user_id, filename, path, size, created_at, node_id, object_key)
             VALUES ('a_0000000stored', ?1, 'Demo.zip', '/nowhere', 5, ?2, 'local', 'apps/x/Demo.zip')",
            json!([alice.id, now() - 1000 * 3600]),
        )
        .await;
    let c = client(&env, &token).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    env.db.exec("UPDATE leases SET started_at = ?1 WHERE id = ?2", json!([now() - 31 * 60, id])).await;

    tokio::time::timeout(Duration::from_secs(10), env.pool.reap()).await.expect("the reaper hung").unwrap();
    let ended = env.pool.store.lease(id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("max_lease_duration"));
}

/// Before the fix, a run uploaded its files under the lease's op lock, so a release waited for
/// a bucket that hangs.
#[tokio::test]
async fn a_release_does_not_wait_for_a_runs_upload() {
    let env = setup_with(2, json!({ "storage": s3::silent().await })).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let c = client(&env, &token).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap().to_string();
    let runner = client(&env, &token).await;
    let run = tokio::spawn(async move {
        call(&runner, "run_actions", json!({"actions": [{"screenshot": {"name": "home"}}]})).await
    });
    // The run ends (its row) while its upload hangs.
    let ended = "SELECT COUNT(*) FROM runs WHERE status != 'running'";
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while env.db.query_i64(ended, json!([])).await == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let release = call(&c, "release_device", json!({"lease_id": id}));
    let released = tokio::time::timeout(Duration::from_secs(5), release).await.expect("the release waited");
    assert!(!is_err(&released), "{}", text(&released));
    assert_eq!(env.pool.store.lease(&id).await.unwrap().unwrap().end_reason.as_deref(), Some("released"));
    run.abort();
}
