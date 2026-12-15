//! End-to-end over real HTTP + MCP with the device layer faked (no simulators in CI) and a stub
//! `maestro` script. Exercises quotas, capacity, lease ownership, billing and the reaper.

mod common;

use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use common::*;
use seiji::config::{Platform, Quota};
use seiji::store::{Lease, LeaseStatus, now};

/// A release that arrives while `acquire_device` admits the lease waits for the boot: no device
/// outlives its lease, and no acquire succeeds for a lease that already ended. Before the fix the
/// release could end the lease between admission and the device's creation; the race is
/// probabilistic, so the test runs many rounds with a release loop that hammers the window.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_during_admission_never_orphans_a_device() {
    let env = setup(2).await;
    add_user(&env, "alice", Quota { max_concurrent: 1, monthly_minutes: 100_000, ..QUOTA }).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    for round in 0..100 {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let releaser = {
            let (pool, user, done) = (env.pool.clone(), user.clone(), done.clone());
            tokio::spawn(async move {
                while !done.load(Ordering::SeqCst) {
                    let _ = pool.release_for(&user, None).await;
                    tokio::task::yield_now().await;
                }
            })
        };
        let acquired = env.pool.acquire(&user, Platform::Ios, None, &Default::default()).await;
        done.store(true, Ordering::SeqCst);
        releaser.await.unwrap();
        if let Ok(view) = &acquired {
            assert_eq!(view.status, "ready", "round {round}: acquire returned a lease that is {}", view.status);
        }
        let _ = env.pool.release_for(&user, None).await;
        assert!(env.pool.store.active_leases().await.unwrap().is_empty(), "round {round}");
        assert!(env.fake.live.lock().unwrap().is_empty(), "round {round}: a device outlived its lease");
    }
}

/// A store on one `rqlited` behind a fake follower, and the follower's faults. `None` without
/// `rqlited`.
async fn setup_behind_a_follower() -> Option<(Env, common::db::Faults)> {
    if !common::db::rqlite_available() {
        return None;
    }
    let mut node = common::db::Rqlited::start("n1", None).await;
    let faults = node.front().await;
    Some((setup_on(TestDb::Rqlite(Box::new(node)), 2).await, faults))
}

/// The leader commits the admission and dies before it answers, so the follower answers with a
/// forwarding error, and once more for the next write while a new leader is elected. The acquire
/// fails, its lease ends unbilled as `boot_failed`, and the slot is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admission_whose_answer_is_lost_ends_unbilled() {
    let Some((env, faults)) = setup_behind_a_follower().await else { return };
    add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    faults.add(common::db::Fault { path: "/db/execute", body: "INSERT INTO leases", applied: true, times: 1 });
    faults.add(common::db::Fault { path: "/db/execute", body: "SET status = 'ended'", applied: false, times: 1 });
    let err = env.pool.acquire(&user, Platform::Ios, None, &Default::default()).await.unwrap_err();
    assert!(format!("{err:#}").contains("not billed"), "{err:#}");
    assert_eq!(faults.left(), 0);
    let sql = "SELECT COUNT(*) FROM leases WHERE status = 'ended' AND end_reason = 'boot_failed' AND billable = 0";
    assert_eq!(env.db.query_i64(sql, json!([])).await, 1);
    assert!(env.fake.live.lock().unwrap().is_empty());
    // maxConcurrent is 1: the next acquire gets the slot.
    assert_eq!(env.pool.acquire(&user, Platform::Ios, None, &Default::default()).await.unwrap().status, "ready");
}

/// The leader commits a release's `end_lease` and dies before it answers: the release still
/// succeeds and deletes the device.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_whose_answer_is_lost_deletes_the_device() {
    let Some((env, faults)) = setup_behind_a_follower().await else { return };
    add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let view = env.pool.acquire(&user, Platform::Ios, None, &Default::default()).await.unwrap();
    faults.add(common::db::Fault { path: "/db/execute", body: "SET status = 'ended'", applied: true, times: 1 });
    env.pool.release_for(&user, None).await.unwrap();
    assert_eq!(faults.left(), 0);
    assert!(env.fake.live.lock().unwrap().is_empty(), "the device outlived its lease");
    let lease = env.pool.store.lease(&view.lease_id).await.unwrap().unwrap();
    assert_eq!((lease.status, lease.end_reason.as_deref()), (LeaseStatus::Ended, Some("released")));
}

#[tokio::test]
async fn rejects_missing_and_wrong_tokens() {
    let env = setup(2).await;
    let http = reqwest::Client::new();
    let body = json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    let no_token = http.post(format!("{}/mcp", env.url)).json(&body).send().await.unwrap();
    assert_eq!(no_token.status(), 401);
    let wrong = http.post(format!("{}/mcp", env.url)).bearer_auth("sj_nope").json(&body).send().await.unwrap();
    assert_eq!(wrong.status(), 401);
}

#[tokio::test]
async fn full_session_acquire_upload_install_flow_release() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let c = client(&env, &token).await;

    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    assert_eq!(lease["status"], "ready");
    let lease_id = lease["lease_id"].as_str().unwrap().to_string();

    // Upload over HTTP, install through MCP.
    let up: Value = reqwest::Client::new()
        .post(format!("{}/v1/apps", env.url))
        .bearer_auth(&token)
        .header("X-Filename", "My App.zip")
        .body("ZIPBYTES")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let app_id = up["app_id"].as_str().unwrap();
    let installed = call(&c, "install_app", json!({"app_id": app_id})).await;
    assert!(!is_err(&installed), "{}", text(&installed));
    assert_eq!(env.fake.installed.lock().unwrap().as_slice(), ["My_App.zip:ZIPBYTES"]);

    // Flow runs through the Maestro CLI pinned to this lease's device and driver port.
    let flow =
        call(&c, "run_flow", json!({"yaml": "appId: com.example\n---\n- launchApp", "env": {"USER_NAME": "bob"}}))
            .await;
    let run = ok_json(&flow);
    assert_eq!(run["status"], "passed", "{run}");
    let output = call(&c, "get_run_artifact", json!({"run_id": run["run_id"], "path": "maestro/output.txt"})).await;
    let out = text(&output);
    assert!(out.contains(&format!("--device FAKE-{lease_id}")), "{out}");
    assert!(out.contains("--driver-host-port"), "{out}");
    assert!(out.contains("-e USER_NAME=bob"), "{out}");
    let manifest = ok_json(&call(&c, "get_run", json!({"run_id": run["run_id"]})).await);
    assert_eq!(manifest["input"]["env_keys"], json!(["USER_NAME"]), "env values stay out of the evidence");
    assert!(!manifest.to_string().contains("\"bob\""), "{manifest}");

    // A failing flow is an error result with a screenshot attached.
    let failed = call(&c, "run_flow", json!({"yaml": "appId: x\n---\n- assertVisible: FAILME"})).await;
    assert!(is_err(&failed));
    assert_eq!(any_json(&failed)["status"], "failed");
    assert!(any_json(&failed)["verdict"].as_str().unwrap().contains("exit 1"), "{}", text(&failed));
    assert!(has_image(&failed));

    let tree = call(&c, "inspect_screen", json!({})).await;
    assert!(text(&tree).contains("Button label=\"Sign In\" id=\"signin\""), "{}", text(&tree));

    let released = call(&c, "release_device", json!({"lease_id": lease_id})).await;
    assert!(!is_err(&released), "{}", text(&released));
    assert_eq!(env.fake.destroyed.lock().unwrap().as_slice(), std::slice::from_ref(&lease_id));

    let again = call(&c, "take_screenshot", json!({})).await;
    assert!(text(&again).contains("no device"), "{}", text(&again));
}

#[tokio::test]
async fn enforces_concurrency_capacity_and_ownership() {
    let env = setup(2).await;
    let alice = client(&env, &add_user(&env, "alice", QUOTA).await).await;
    let bob = client(&env, &add_user(&env, "bob", QUOTA).await).await;
    let carol = client(&env, &add_user(&env, "carol", QUOTA).await).await;

    let a = ok_json(&call(&alice, "acquire_device", json!({"platform": "ios"})).await);
    let second = call(&alice, "acquire_device", json!({"platform": "ios"})).await;
    assert!(is_err(&second) && text(&second).contains("your limit is 1"), "{}", text(&second));

    ok_json(&call(&bob, "acquire_device", json!({"platform": "ios"})).await);
    let full = call(&carol, "acquire_device", json!({"platform": "ios"})).await;
    assert!(is_err(&full) && text(&full).contains("host is full: 2/2"), "{}", text(&full));

    let android = call(&carol, "acquire_device", json!({"platform": "android"})).await;
    assert!(is_err(&android) && text(&android).contains("not available on this host"), "{}", text(&android));

    // Bob cannot touch Alice's device.
    let steal = call(&bob, "release_device", json!({"lease_id": a["lease_id"]})).await;
    assert!(is_err(&steal) && text(&steal).contains("no active lease"), "{}", text(&steal));
    let peek = call(&bob, "take_screenshot", json!({"lease_id": a["lease_id"]})).await;
    assert!(is_err(&peek));
    assert!(env.fake.destroyed.lock().unwrap().is_empty());

    // Fourth seat does not exist.
    let err = env.pool.store.add_user("dave", None, QUOTA, env.pool.config.seats).await.unwrap_err();
    assert!(err.to_string().contains("all 3 seats are taken"));
}

#[tokio::test]
async fn monthly_budget_blocks_new_devices_and_reaper_reclaims() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let c = client(&env, &token).await;

    // 50 of 60 minutes already used this month.
    let t = now();
    let past = Lease {
        id: "l_past".into(),
        user_id: user.id,
        platform: Platform::Ios,
        model: "iphone-16".into(),
        device_id: Some("X".into()),
        driver_port: 1,
        console_port: None,
        status: LeaseStatus::Booting,
        started_at: t - 50 * 60 - 5,
        last_activity_at: t,
        ended_at: None,
        end_reason: None,
        node_id: "local".into(),
    };
    env.pool.store.admit(&past, 2).await.unwrap();
    env.pool.store.end_lease("l_past", "released", t - 5, true).await.unwrap();

    let status = ok_json(&call(&c, "budget_status", json!({})).await);
    assert_eq!(status["used_minutes"], 50.0);
    assert_eq!(status["remaining_minutes"], 10.0);
    assert_eq!(status["estimated_cost_usd"], 1.25);

    // A running lease that started 11 minutes ago crosses the budget: the reaper releases it.
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    env.db.exec("UPDATE leases SET started_at = ?1 WHERE id = ?2", json!([t - 11 * 60, id])).await;
    env.pool.reap().await.unwrap();
    let ended = env.pool.store.lease(id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("budget_exhausted"));
    assert_eq!(env.fake.destroyed.lock().unwrap().as_slice(), [id.to_string()]);

    let blocked = call(&c, "acquire_device", json!({"platform": "ios"})).await;
    assert!(is_err(&blocked) && text(&blocked).contains("monthly budget exhausted"), "{}", text(&blocked));
}

#[tokio::test]
async fn idle_leases_are_released_and_failed_boots_are_free() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let c = client(&env, &token).await;

    env.fake.fail_boot.store(true, Ordering::SeqCst);
    let failed = call(&c, "acquire_device", json!({"platform": "ios"})).await;
    assert!(is_err(&failed) && text(&failed).contains("not billed"), "{}", text(&failed));
    assert_eq!(env.fake.destroyed.lock().unwrap().len(), 1);
    env.fake.fail_boot.store(false, Ordering::SeqCst);

    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    let t = now();
    // Booted 15 min ago, last tool call 11 min ago (idle limit 10).
    env.db
        .exec(
            "UPDATE leases SET started_at = ?1, last_activity_at = ?2 WHERE id = ?3",
            json!([t - 15 * 60, t - 11 * 60, id]),
        )
        .await;
    env.pool.reap().await.unwrap();
    assert_eq!(env.pool.store.lease(id).await.unwrap().unwrap().end_reason.as_deref(), Some("idle"));

    // Only the 15 minutes of the real lease are billed; the failed boot costs nothing.
    let (from, to) = seiji::store::month_window(t);
    let used = env.pool.store.used_seconds(user.id, from, to, now()).await.unwrap();
    assert!((15 * 60..15 * 60 + 5).contains(&used), "{used}");
}

/// Counts every write of `last_activity_at` from now on; read it with [`activity_writes`].
async fn count_activity_writes(env: &Env) {
    env.db.exec("CREATE TABLE activity_writes (lease_id TEXT NOT NULL)", json!([])).await;
    env.db
        .exec(
            "CREATE TRIGGER count_activity AFTER UPDATE OF last_activity_at ON leases
             BEGIN INSERT INTO activity_writes (lease_id) VALUES (new.id); END",
            json!([]),
        )
        .await;
}

async fn activity_writes(env: &Env) -> i64 {
    env.db.query_i64("SELECT COUNT(*) FROM activity_writes", json!([])).await
}

#[tokio::test]
async fn a_burst_of_operations_writes_the_activity_once() {
    let env = setup(2).await;
    let c = client(&env, &add_user(&env, "alice", QUOTA).await).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    count_activity_writes(&env).await;

    // Each call records activity before and after; well within 30 s, the store gets it once.
    for _ in 0..20 {
        assert!(!is_err(&call(&c, "take_screenshot", json!({})).await));
    }
    assert_eq!(activity_writes(&env).await, 1);
    env.pool.reap().await.unwrap();
    assert_eq!(env.pool.store.lease(id).await.unwrap().unwrap().end_reason, None);

    // The end writes what the store lacks, at most once more.
    assert!(!is_err(&call(&c, "release_device", json!({})).await));
    assert!(activity_writes(&env).await <= 2);
}

#[tokio::test]
async fn the_idle_check_counts_activity_the_store_has_not_got_yet() {
    let env = setup(2).await;
    let c = client(&env, &add_user(&env, "alice", QUOTA).await).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    assert!(!is_err(&call(&c, "take_screenshot", json!({})).await));
    // The store says 11 minutes without activity (limit 10); the home node knows of the call.
    env.db.exec("UPDATE leases SET last_activity_at = ?1 WHERE id = ?2", json!([now() - 11 * 60, id])).await;
    env.pool.reap().await.unwrap();
    assert_eq!(env.pool.store.lease(id).await.unwrap().unwrap().end_reason, None, "the call counts");
}

#[tokio::test]
async fn a_restart_bills_up_to_the_last_activity_written() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let c = client(&env, &token).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap();
    assert!(!is_err(&call(&c, "take_screenshot", json!({})).await));
    // The last activity written: 100 s ago, on a lease 200 s old.
    let t = now();
    env.db
        .exec("UPDATE leases SET started_at = ?1, last_activity_at = ?2 WHERE id = ?3", json!([t - 200, t - 100, id]))
        .await;
    // Calls since then live only in the home node's memory, which a crash loses.
    assert!(!is_err(&call(&c, "take_screenshot", json!({})).await));
    env.pool.recover().await.unwrap();

    let ended = env.pool.store.lease(id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("server_restart"));
    assert_eq!(ended.ended_at, Some(t - 100));
    let (from, to) = seiji::store::month_window(t);
    assert_eq!(env.pool.store.used_seconds(user.id, from, to, now()).await.unwrap(), 100);
}

/// A lease that a restart (or a loss) cuts during a long operation bills up to within 30 s of the
/// cut. Before the fix only the start and the end of an operation counted, so the time of the
/// operation so far was not billed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_during_a_long_operation_bills_the_operation_so_far() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let c = client(&env, &token).await;
    let lease = ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let id = lease["lease_id"].as_str().unwrap().to_string();
    // The last activity written is 100 s old, and the write at the operation's start does not
    // reach the store: from the store's view the operation started 100 s ago.
    let t = now();
    env.db
        .exec("UPDATE leases SET started_at = ?1, last_activity_at = ?2 WHERE id = ?3", json!([t - 200, t - 100, id]))
        .await;
    env.db.exec("CREATE TABLE activity_blocked (x INTEGER)", json!([])).await;
    env.db
        .exec(
            "CREATE TRIGGER block_activity BEFORE UPDATE OF last_activity_at ON leases
             WHEN EXISTS (SELECT 1 FROM activity_blocked) BEGIN SELECT RAISE(ABORT, 'blocked'); END",
            json!([]),
        )
        .await;
    env.db.exec("INSERT INTO activity_blocked (x) VALUES (1)", json!([])).await;
    let run = tokio::spawn(async move {
        call(&c, "run_actions", json!({"record_video": false, "actions": [{"sleep": {"seconds": 3}}]})).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    env.db.exec("DELETE FROM activity_blocked", json!([])).await;

    // A reaper pass during the operation, then the crash.
    env.pool.reap().await.unwrap();
    env.pool.recover().await.unwrap();
    let ended = env.pool.store.lease(&id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("server_restart"));
    let at = ended.ended_at.unwrap();
    assert!(at >= t - 30, "billed up to {} s before the cut", t - at);
    run.await.unwrap();
}

/// A `booting` lease that no boot runs for: what an admission leaves when its undo cannot reach
/// the store. Before the fix it stayed `booting`, and billed, until `maxLeaseMinutes`.
#[tokio::test]
async fn a_booting_lease_that_no_boot_runs_for_ends_unbilled() {
    let env = setup(2).await;
    add_user(&env, "alice", Quota { max_concurrent: 2, ..QUOTA }).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let t = now();
    let stuck = |id: &str, age: i64, port: u16| Lease {
        id: id.into(),
        user_id: user.id,
        platform: Platform::Ios,
        model: "iphone-16".into(),
        device_id: None,
        driver_port: port,
        console_port: None,
        status: LeaseStatus::Booting,
        started_at: t - age,
        last_activity_at: t - age,
        ended_at: None,
        end_reason: None,
        node_id: "local".into(),
    };
    // The boot timeout is 180 s; the reaper gives a boot 5 minutes more to end its own lease.
    env.pool.store.admit(&stuck("l_stuck", 181 + 300, 1), 2).await.unwrap();
    // A minute younger: the test may take a few seconds before the reaper runs.
    env.pool.store.admit(&stuck("l_young", 120 + 300, 2), 2).await.unwrap();
    env.pool.reap().await.unwrap();

    let ended = env.pool.store.lease("l_stuck").await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("boot_failed"));
    let billable = env.db.query_i64("SELECT billable FROM leases WHERE id = 'l_stuck'", json!([])).await;
    assert_eq!(billable, 0);
    assert_eq!(env.pool.store.lease("l_young").await.unwrap().unwrap().status, LeaseStatus::Booting);
}

#[tokio::test]
async fn expired_builds_are_deleted() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let c = client(&env, &token).await;
    let up: Value = reqwest::Client::new()
        .post(format!("{}/v1/apps", env.url))
        .bearer_auth(&token)
        .header("X-Filename", "app.zip")
        .body("ZIP")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let app_id = up["app_id"].as_str().unwrap();
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let dir = env.pool.apps_dir(user.id, app_id);
    assert!(dir.exists());
    let old = now() - env.pool.config.app_retention_hours * 3600 - 1;
    env.db.exec("UPDATE apps SET created_at = ?1 WHERE id = ?2", json!([old, app_id])).await;
    env.pool.retention().await.unwrap();
    assert!(!dir.exists());
    ok_json(&call(&c, "acquire_device", json!({"platform": "ios"})).await);
    let install = call(&c, "install_app", json!({"app_id": app_id})).await;
    assert!(is_err(&install) && text(&install).contains("no uploaded app"), "{}", text(&install));
}

#[tokio::test]
async fn uploads_respect_size_and_count_limits() {
    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let upload = |body: &'static str| {
        reqwest::Client::new()
            .post(format!("{}/v1/apps", env.url))
            .bearer_auth(&token)
            .header("X-Filename", "app.apk")
            .body(body)
            .send()
    };
    let too_big = upload("0123456789abcdefX").await.unwrap();
    assert_eq!(too_big.status(), 413);
    assert!(!env.pool.config.data_dir.join("apps").join(user.id.to_string()).read_dir().unwrap().any(|_| true));
    assert_eq!(upload("").await.unwrap().status(), 400);
    assert_eq!(upload("one").await.unwrap().status(), 200);
    assert_eq!(upload("two").await.unwrap().status(), 200);
    let third = upload("three").await.unwrap();
    assert_eq!(third.status(), 429);
    assert!(third.text().await.unwrap().contains("the limit is 2"));
}

#[tokio::test]
async fn deleting_a_build_frees_its_place() {
    let env = setup(2).await;
    let alice = add_user(&env, "alice", QUOTA).await;
    let bob = add_user(&env, "bob", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    let http = reqwest::Client::new();
    let upload = |body: &'static str| {
        http.post(format!("{}/v1/apps", env.url)).bearer_auth(&alice).header("X-Filename", "app.apk").body(body).send()
    };
    let delete = |token: &str, app_id: &str| {
        http.delete(format!("{}/v1/apps/{app_id}", env.url)).bearer_auth(token.to_string()).send()
    };
    let first: Value = upload("one").await.unwrap().json().await.unwrap();
    let app_id = first["app_id"].as_str().unwrap();
    assert_eq!(upload("two").await.unwrap().status(), 200);
    assert_eq!(upload("three").await.unwrap().status(), 429);

    let foreign = delete(&bob, app_id).await.unwrap();
    assert_eq!(foreign.status(), 404);
    assert_eq!(foreign.json::<Value>().await.unwrap()["error"], format!("no uploaded app \"{app_id}\""));
    let dir = env.pool.apps_dir(user.id, app_id);
    assert!(dir.exists());

    assert_eq!(delete(&alice, app_id).await.unwrap().status(), 204);
    assert!(!dir.exists());
    assert!(env.pool.store.app(app_id, user.id).await.unwrap().is_none());
    assert_eq!(upload("three").await.unwrap().status(), 200);

    let again = delete(&alice, app_id).await.unwrap();
    assert_eq!(again.status(), 404);
    assert_eq!(again.json::<Value>().await.unwrap()["error"], format!("no uploaded app \"{app_id}\""));
    assert_eq!(delete("sj_invalid", app_id).await.unwrap().status(), 401);
}

#[tokio::test]
async fn a_user_build_limit_overrides_the_default() {
    let env = setup_with(2, json!({ "maxBuildsPerUser": 10 })).await;
    let service = add_user(&env, "alice", seiji::config::Quota { max_builds: Some(3), ..QUOTA }).await;
    let person = add_user(&env, "bob", QUOTA).await;
    let http = reqwest::Client::new();
    let upload = |token: &str| {
        http.post(format!("{}/v1/apps", env.url))
            .bearer_auth(token.to_string())
            .header("X-Filename", "app.apk")
            .body("x")
            .send()
    };
    let me = |token: &str| {
        let req = http.get(format!("{}/v1/me", env.url)).bearer_auth(token.to_string());
        async move { req.send().await.unwrap().json::<Value>().await.unwrap() }
    };
    let full =
        |n: i64, limit: i64| format!("you already keep {n} builds, the limit is {limit}; they expire 72h after upload");

    for _ in 0..3 {
        assert_eq!(upload(&service).await.unwrap().status(), 200);
    }
    let fourth = upload(&service).await.unwrap();
    assert_eq!(fourth.status(), 429);
    assert_eq!(fourth.json::<Value>().await.unwrap()["error"], full(3, 3));
    for _ in 0..10 {
        assert_eq!(upload(&person).await.unwrap().status(), 200);
    }
    let eleventh = upload(&person).await.unwrap();
    assert_eq!(eleventh.status(), 429);
    assert_eq!(eleventh.json::<Value>().await.unwrap()["error"], full(10, 10));

    let alice = me(&service).await;
    assert_eq!(alice["quota"]["maxBuilds"], 3);
    assert_eq!(alice["app_retention_hours"], 72);
    assert_eq!(me(&person).await["quota"]["maxBuilds"], 10);

    // A new limit applies to the next upload, without a restart.
    let quota = env.pool.store.user_by_name("alice").await.unwrap().unwrap().quota;
    env.pool.store.set_quota("alice", seiji::config::Quota { max_builds: Some(5), ..quota }).await.unwrap();
    assert_eq!(upload(&service).await.unwrap().status(), 200);
    assert_eq!(upload(&service).await.unwrap().status(), 200);
    assert_eq!(upload(&service).await.unwrap().json::<Value>().await.unwrap()["error"], full(5, 5));
    assert_eq!(me(&service).await["quota"]["maxBuilds"], 5);

    let c = client(&env, &service).await;
    let budget = ok_json(&call(&c, "budget_status", json!({})).await);
    assert_eq!(budget["max_builds"], 5);
    assert_eq!(budget["app_retention_hours"], 72);
}

#[tokio::test]
async fn reaper_ends_leases_of_disabled_users_and_overlong_leases() {
    let env = setup(2).await;
    let alice = client(&env, &add_user(&env, "alice", QUOTA).await).await;
    let bob = client(&env, &add_user(&env, "bob", QUOTA).await).await;
    let a = ok_json(&call(&alice, "acquire_device", json!({"platform": "ios"})).await);
    let b = ok_json(&call(&bob, "acquire_device", json!({"platform": "ios"})).await);
    let (a, b) = (a["lease_id"].as_str().unwrap(), b["lease_id"].as_str().unwrap());

    env.pool.store.set_disabled("alice", true).await.unwrap();
    // Bob's lease is 31 minutes old (limit 30) but was used a minute ago.
    let t = now();
    env.db
        .exec("UPDATE leases SET started_at = ?1, last_activity_at = ?2 WHERE id = ?3", json!([t - 31 * 60, t - 60, b]))
        .await;
    env.pool.reap().await.unwrap();
    assert_eq!(env.pool.store.lease(a).await.unwrap().unwrap().end_reason.as_deref(), Some("user_disabled"));
    assert_eq!(env.pool.store.lease(b).await.unwrap().unwrap().end_reason.as_deref(), Some("max_lease_duration"));

    let again = call(&bob, "release_device", json!({"lease_id": b})).await;
    assert!(is_err(&again) && text(&again).contains("no active lease"), "{}", text(&again));
}

#[tokio::test]
async fn releasing_during_boot_is_billed_and_destroys_the_device() {
    let env = setup(2).await;
    add_user(&env, "alice", QUOTA).await;
    let user = env.pool.store.user_by_name("alice").await.unwrap().unwrap();
    env.fake.hang_boot.store(true, Ordering::SeqCst);

    let pool = env.pool.clone();
    let booting_user = user.clone();
    let acquire =
        tokio::spawn(async move { pool.acquire(&booting_user, Platform::Ios, None, &Default::default()).await });
    let id = loop {
        if let Some(l) = env.pool.store.active_leases().await.unwrap().into_iter().next()
            && l.device_id.is_some()
        {
            break l.id;
        }
        tokio::task::yield_now().await;
    };
    assert!(env.pool.release(&id, "released").await.unwrap());
    let err = acquire.await.unwrap().unwrap_err();
    assert!(format!("{err:#}").contains("released while the device booted"), "{err:#}");

    let lease = env.pool.store.lease(&id).await.unwrap().unwrap();
    assert_eq!(lease.end_reason.as_deref(), Some("released"));
    assert_eq!(env.fake.destroyed.lock().unwrap().as_slice(), std::slice::from_ref(&id));
    let billable = env.db.query_i64("SELECT billable FROM leases WHERE id = ?1", json!([id])).await;
    assert_eq!(billable, 1);
}

#[tokio::test]
async fn sse_streams_headers_and_keepalive_before_tool_completes() {
    use std::time::Duration;

    let env = setup(2).await;
    let token = add_user(&env, "alice", QUOTA).await;
    env.fake.hang_boot.store(true, Ordering::SeqCst);

    let http = reqwest::Client::new();
    let body = json!({
        "jsonrpc": "2.0", "id": 1,
        "method": "tools/call",
        "params": {"name": "acquire_device", "arguments": {"platform": "ios"}}
    });

    // Send the request. The server returns SSE headers at once, before the boot completes.
    let mut resp = tokio::time::timeout(Duration::from_secs(5), async {
        http.post(format!("{}/mcp", env.url))
            .bearer_auth(&token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&body)
            .send()
            .await
            .unwrap()
    })
    .await
    .expect("headers did not arrive within 5 s");

    assert_eq!(resp.status(), 200);
    assert_eq!(resp.headers()["content-type"], "text/event-stream");
    assert_eq!(resp.headers()["cache-control"], "no-cache");
    assert_eq!(resp.headers()["x-accel-buffering"], "no");

    // Confirm the boot is active before we start reading the stream.
    tokio::time::timeout(Duration::from_secs(5), env.fake.boot_entered.notified())
        .await
        .expect("boot did not enter within 5 s");

    // Read until at least one keepalive comment (`:`) arrives (15 s interval).
    let mut buf = String::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match resp.chunk().await.unwrap() {
                Some(bytes) => {
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    if buf.lines().any(|l| l.starts_with(':')) {
                        return;
                    }
                }
                None => panic!("SSE stream ended before a keepalive comment"),
            }
        }
    })
    .await
    .expect("no keepalive within 20 s");

    // Release the lease now that the keepalive proves the stream is alive.
    let lease_id = env
        .pool
        .store
        .active_leases()
        .await
        .unwrap()
        .into_iter()
        .find(|l| l.device_id.is_some())
        .expect("no active lease with a device")
        .id;
    env.pool.release(&lease_id, "released").await.unwrap();

    // Read the complete final SSE data event (JSON may span chunks).
    let msg: Value = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(val) = sse_data_json(&buf) {
                return val;
            }
            match resp.chunk().await.unwrap() {
                Some(bytes) => buf.push_str(&String::from_utf8_lossy(&bytes)),
                None => return sse_data_json(&buf).expect("stream ended without data event"),
            }
        }
    })
    .await
    .expect("data event did not arrive within 10 s");

    assert_eq!(msg["jsonrpc"], "2.0");
    assert_eq!(msg["id"], 1);
    assert_eq!(msg["result"]["isError"], true);
    let content = msg["result"]["content"][0]["text"].as_str().unwrap();
    assert!(content.contains("released while the device booted"), "unexpected: {content}");

    // The specific lease was destroyed and ended with the right reason.
    {
        let destroyed = env.fake.destroyed.lock().unwrap();
        assert!(destroyed.contains(&lease_id), "lease {lease_id} not in destroyed: {destroyed:?}");
    }
    let ended = env.pool.store.lease(&lease_id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("released"));
}

/// Extracts the first complete JSON-RPC message from SSE `data:` lines in `buf`.
fn sse_data_json(buf: &str) -> Option<Value> {
    for line in buf.lines() {
        if let Some(payload) = line.strip_prefix("data:")
            && let Ok(val) = serde_json::from_str::<Value>(payload.trim())
        {
            return Some(val);
        }
    }
    None
}
