//! The admin API (`/v1/admin/users`, `usage`, `nodes`, `models`) and the CLI's `--remote` mode,
//! which calls it with the signed-in token.

mod common;

use common::*;
use reqwest::Method;
use serde_json::{Value, json};

use seiji::config::Platform;

/// `method path` with `token` and an optional JSON body: the status and the JSON answer.
async fn api(env: &Env, token: &str, method: Method, path: &str, body: Option<Value>) -> (u16, Value) {
    let mut req = reqwest::Client::new().request(method, format!("{}{path}", env.url)).bearer_auth(token);
    if let Some(body) = body {
        req = req.header("content-type", "application/json").body(body.to_string());
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

async fn admin_env() -> (Env, String, String) {
    let env = setup_with(2, json!({ "adminUsers": ["alice"] })).await;
    let alice = add_user(&env, "alice", QUOTA).await;
    let bob = add_user(&env, "bob", QUOTA).await;
    (env, alice, bob)
}

/// Every new admin route, with a body it accepts.
fn routes() -> Vec<(Method, &'static str, Option<Value>)> {
    vec![
        (Method::POST, "/v1/admin/users", Some(json!({ "name": "carol" }))),
        (Method::DELETE, "/v1/admin/users/bob", None),
        (Method::PUT, "/v1/admin/users/bob/quota", Some(json!({ "idle_minutes": 5 }))),
        (Method::POST, "/v1/admin/users/bob/disable", None),
        (Method::POST, "/v1/admin/users/bob/enable", None),
        (Method::POST, "/v1/admin/users/bob/token", None),
        (Method::GET, "/v1/admin/usage", None),
        (Method::GET, "/v1/admin/nodes", None),
        (Method::POST, "/v1/admin/nodes/local/drain", None),
        (Method::POST, "/v1/admin/nodes/local/undrain", None),
        (Method::GET, "/v1/admin/models", None),
        (Method::PUT, "/v1/admin/models/pixel", Some(json!({ "platform": "android", "avd": "Pixel" }))),
        (Method::DELETE, "/v1/admin/models/iphone-16", None),
        (Method::POST, "/v1/admin/join-tokens", Some(json!({ "role": "device" }))),
        (Method::GET, "/v1/admin/join-tokens", None),
        (Method::DELETE, "/v1/admin/join-tokens/0123456789ab", None),
        (Method::POST, "/v1/admin/nodes/local/approve", None),
        (Method::DELETE, "/v1/admin/nodes/local", None),
        (Method::GET, "/v1/admin/rollouts", None),
        (Method::POST, "/v1/admin/rollouts/1.1.0/pause", None),
    ]
}

#[tokio::test]
async fn a_non_admin_gets_403_from_every_admin_route_and_changes_nothing() {
    let (env, _alice, bob) = admin_env().await;
    for (method, path, body) in routes() {
        let (status, answer) = api(&env, &bob, method.clone(), path, body).await;
        assert_eq!(status, 403, "{method} {path}: {answer}");
        assert_eq!(answer["error"], "admin access required");
        let (status, _) = api(&env, "sj_wrong", method.clone(), path, None).await;
        assert_eq!(status, 401, "{method} {path} without a valid token");
    }
    let store = &env.pool.store;
    assert!(store.user_by_name("carol").await.unwrap().is_none());
    assert_eq!(store.user_by_name("bob").await.unwrap().unwrap().quota.idle_minutes, QUOTA.idle_minutes);
    assert_eq!(store.models().await.unwrap().len(), 1);
    assert_eq!(api(&env, &bob, Method::GET, "/v1/me", None).await.0, 200, "bob's token still works");
}

#[tokio::test]
async fn an_admin_adds_a_user_whose_token_is_shown_once() {
    let (env, alice, _bob) = admin_env().await;
    let (status, added) = api(
        &env,
        &alice,
        Method::POST,
        "/v1/admin/users",
        Some(json!({ "name": "carol", "quota": { "monthly_minutes": 120, "max_builds": 4 } })),
    )
    .await;
    assert_eq!(status, 200, "{added}");
    assert_eq!(added["user"], "carol");
    let token = added["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("sj_"), "{token}");
    let (_, me) = api(&env, &token, Method::GET, "/v1/me", None).await;
    assert_eq!(me["user"], "carol");

    let resp = reqwest::Client::new().get(format!("{}/v1/admin/users", env.url)).bearer_auth(&alice).send().await;
    let list = resp.unwrap().text().await.unwrap();
    assert!(!list.contains(&token), "a list never carries a token: {list}");
    let list: Value = serde_json::from_str(&list).unwrap();
    let carol = list["users"].as_array().unwrap().iter().find(|u| u["name"] == "carol").unwrap().clone();
    assert_eq!((carol["monthly_minutes"].as_i64(), carol["max_builds"].as_i64()), (Some(120), Some(4)));
    assert_eq!(carol["max_concurrent"], QUOTA.max_concurrent, "the default quota fills the rest");
    assert_eq!(list["seats"], 3);

    // All three seats are taken.
    let (status, e) = api(&env, &alice, Method::POST, "/v1/admin/users", Some(json!({ "name": "dave" }))).await;
    assert_eq!(status, 409, "{e}");
    assert!(e["error"].as_str().unwrap().contains("all 3 seats are taken"), "{e}");
    let (status, e) = api(&env, &alice, Method::POST, "/v1/admin/users", Some(json!({ "name": "Dave" }))).await;
    assert_eq!((status, e["error"].as_str()), (400, Some("user names must be 1-32 chars of [a-z0-9-]")));
    let bad_quota = json!({ "name": "dave", "quota": { "max_concurrent": 0 } });
    assert_eq!(api(&env, &alice, Method::POST, "/v1/admin/users", Some(bad_quota)).await.0, 400);
    let unknown = json!({ "name": "dave", "token": "sj_mine" });
    assert_eq!(api(&env, &alice, Method::POST, "/v1/admin/users", Some(unknown)).await.0, 400);
}

#[tokio::test]
async fn an_admin_removes_a_user_that_holds_no_device() {
    let (env, alice, bob) = admin_env().await;
    let bob_user = env.pool.store.user_by_name("bob").await.unwrap().unwrap();
    let lease = env.pool.acquire(&bob_user, Platform::Ios, None, &Default::default()).await.unwrap();

    let (status, e) = api(&env, &alice, Method::DELETE, "/v1/admin/users/bob", None).await;
    assert_eq!(status, 409, "{e}");
    assert!(e["error"].as_str().unwrap().contains("holds 1 device(s)"), "{e}");

    env.pool.release_for(&bob_user, Some(&lease.lease_id)).await.unwrap();
    let (status, done) = api(&env, &alice, Method::DELETE, "/v1/admin/users/bob", None).await;
    assert_eq!(
        (status, done["message"].as_str()),
        (200, Some("removed bob (its tenant account, if any, is left in place)"))
    );
    assert_eq!(api(&env, &bob, Method::GET, "/v1/me", None).await.0, 401);
    let (status, e) = api(&env, &alice, Method::DELETE, "/v1/admin/users/bob", None).await;
    assert_eq!((status, e["error"].as_str()), (404, Some(r#"no user "bob""#)));
}

#[tokio::test]
async fn an_admin_disables_enables_rotates_and_sets_a_quota() {
    let (env, alice, bob) = admin_env().await;
    let store = &env.pool.store;

    let (status, done) = api(&env, &alice, Method::POST, "/v1/admin/users/bob/disable", None).await;
    assert_eq!(status, 200);
    assert!(done["message"].as_str().unwrap().starts_with("disabled bob; held devices are released within"));
    assert_eq!(api(&env, &bob, Method::GET, "/v1/me", None).await.0, 401);
    let (status, done) = api(&env, &alice, Method::POST, "/v1/admin/users/bob/enable", None).await;
    assert_eq!((status, done["message"].as_str()), (200, Some("enabled bob")));
    assert_eq!(api(&env, &bob, Method::GET, "/v1/me", None).await.0, 200);

    let (status, new) = api(&env, &alice, Method::POST, "/v1/admin/users/bob/token", None).await;
    assert_eq!((status, new["user"].as_str()), (200, Some("bob")));
    let new = new["token"].as_str().unwrap();
    assert_eq!(api(&env, &bob, Method::GET, "/v1/me", None).await.0, 401, "the old token stops working");
    assert_eq!(api(&env, new, Method::GET, "/v1/me", None).await.0, 200);

    let change = json!({ "max_lease_minutes": 45, "monthly_unlimited": true, "max_builds": 5 });
    let (status, done) = api(&env, &alice, Method::PUT, "/v1/admin/users/bob/quota", Some(change)).await;
    assert_eq!((status, done["message"].as_str()), (200, Some("updated bob")));
    let q = store.user_by_name("bob").await.unwrap().unwrap().quota;
    assert_eq!((q.max_lease_minutes, q.monthly_unlimited, q.max_builds), (45, true, Some(5)));
    assert_eq!((q.monthly_minutes, q.idle_minutes), (QUOTA.monthly_minutes, QUOTA.idle_minutes), "the rest is kept");
    let (status, _) =
        api(&env, &alice, Method::PUT, "/v1/admin/users/bob/quota", Some(json!({ "max_builds": null }))).await;
    assert_eq!(status, 200);
    assert_eq!(store.user_by_name("bob").await.unwrap().unwrap().quota.max_builds, None, "null follows the default");

    let zero = json!({ "max_concurrent": 0 });
    let (status, e) = api(&env, &alice, Method::PUT, "/v1/admin/users/bob/quota", Some(zero)).await;
    assert_eq!((status, e["error"].as_str()), (400, Some("quotas must be positive (monthly-minutes may be 0)")));
    let typo = json!({ "idle_minute": 3 });
    assert_eq!(api(&env, &alice, Method::PUT, "/v1/admin/users/bob/quota", Some(typo)).await.0, 400);
    for (method, path, body) in [
        (Method::PUT, "/v1/admin/users/nobody/quota", Some(json!({ "idle_minutes": 3 }))),
        (Method::POST, "/v1/admin/users/nobody/disable", None),
        (Method::POST, "/v1/admin/users/nobody/enable", None),
        (Method::POST, "/v1/admin/users/nobody/token", None),
    ] {
        let (status, e) = api(&env, &alice, method.clone(), path, body).await;
        assert_eq!((status, e["error"].as_str()), (404, Some(r#"no user "nobody""#)), "{method} {path}");
    }
}

#[tokio::test]
async fn an_admin_reads_usage_and_manages_nodes_and_models() {
    let (env, alice, _bob) = admin_env().await;

    let (status, usage) = api(&env, &alice, Method::GET, "/v1/admin/usage", None).await;
    assert_eq!(status, 200, "{usage}");
    assert_eq!(usage["month"], seiji::store::month_label(seiji::store::now()));
    assert_eq!(usage["cost_per_device_hour_usd"], 1.5);
    let names: Vec<&str> = usage["users"].as_array().unwrap().iter().map(|u| u["user"].as_str().unwrap()).collect();
    assert_eq!(names, ["alice", "bob"]);
    let (_, january) = api(&env, &alice, Method::GET, "/v1/admin/usage?month=2026-01", None).await;
    assert_eq!(january["month"], "2026-01");
    assert_eq!(api(&env, &alice, Method::GET, "/v1/admin/usage?month=soon", None).await.0, 400);

    let (status, nodes) = api(&env, &alice, Method::GET, "/v1/admin/nodes", None).await;
    assert_eq!(status, 200, "{nodes}");
    let local = &nodes["nodes"][0];
    assert_eq!((local["id"].as_str(), local["state"].as_str()), (Some("local"), Some("active")));
    assert_eq!(local["platforms"]["ios"], json!({ "capacity": 2, "in_use": 0, "models": ["iphone-16"] }));
    let (status, done) = api(&env, &alice, Method::POST, "/v1/admin/nodes/local/drain", None).await;
    assert_eq!(status, 200);
    assert_eq!(done["message"], "node local is draining: it takes no new leases; its leases run to their end");
    assert_eq!(api(&env, &alice, Method::GET, "/v1/admin/nodes", None).await.1["nodes"][0]["state"], "draining");
    let (status, done) = api(&env, &alice, Method::POST, "/v1/admin/nodes/local/undrain", None).await;
    assert_eq!((status, done["message"].as_str()), (200, Some("node local is active")));
    let (status, e) = api(&env, &alice, Method::POST, "/v1/admin/nodes/mac-z/drain", None).await;
    assert_eq!((status, e["error"].as_str()), (404, Some(r#"no node "mac-z"; see `seiji cluster nodes`"#)));

    let (_, models) = api(&env, &alice, Method::GET, "/v1/admin/models", None).await;
    assert_eq!(
        models["models"],
        json!([{ "name": "iphone-16", "platform": "ios", "device_type": "iPhone-16", "runtime": "iOS-18" }])
    );
    let pixel = json!({ "platform": "android", "avd": "Pixel_8" });
    let (status, done) = api(&env, &alice, Method::PUT, "/v1/admin/models/pixel-8", Some(pixel)).await;
    assert_eq!(status, 200, "{done}");
    assert!(done["message"].as_str().unwrap().starts_with("model pixel-8 set"));
    let (_, models) = api(&env, &alice, Method::GET, "/v1/admin/models", None).await;
    assert!(models["models"].as_array().unwrap().iter().any(|m| m["name"] == "pixel-8" && m["avd"] == "Pixel_8"));
    let wrong = json!({ "platform": "android", "runtime": "iOS-17" });
    let (status, e) = api(&env, &alice, Method::PUT, "/v1/admin/models/x", Some(wrong)).await;
    assert_eq!((status, e["error"].as_str()), (400, Some("an Android model takes --avd")));
    let (status, done) = api(&env, &alice, Method::DELETE, "/v1/admin/models/pixel-8", None).await;
    assert_eq!((status, done["message"].as_str()), (200, Some("model pixel-8 removed; its leases run to their end")));
    let (status, e) = api(&env, &alice, Method::DELETE, "/v1/admin/models/pixel-8", None).await;
    assert_eq!((status, e["error"].as_str()), (404, Some(r#"no model "pixel-8" in the catalog"#)));
}

/// Runs the real `seiji <args> --remote` signed in to `env` with `token` (`SEIJI_URL` and
/// `SEIJI_TOKEN`, the credential the CLI takes instead of the keychain); stdout, or stderr as
/// the error.
async fn remote(env: &Env, token: &str, args: &[&str]) -> Result<String, String> {
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
        .args(args)
        .arg("--remote")
        .env("SEIJI_URL", &env.url)
        .env("SEIJI_TOKEN", token)
        .env("SEIJI_CONFIG", "/nonexistent/seiji.json")
        .output()
        .await
        .unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
}

#[tokio::test]
async fn the_remote_cli_manages_users_nodes_and_models() {
    let (env, alice, bob) = admin_env().await;
    let store = &env.pool.store;

    let out = remote(&env, &alice, &["user", "add", "carol", "--monthly-minutes", "90"]).await.unwrap();
    assert!(out.starts_with("user carol added\ntoken (shown once): sj_"), "{out}");
    let token = out.lines().nth(1).unwrap().rsplit(' ').next().unwrap();
    assert_eq!(api(&env, token, Method::GET, "/v1/me", None).await.1["user"], "carol");
    assert_eq!(store.user_by_name("carol").await.unwrap().unwrap().quota.monthly_minutes, 90);

    let list = remote(&env, &alice, &["user", "list"]).await.unwrap();
    assert!(list.lines().any(|l| l.starts_with("carol") && l.contains(" 90 ")), "{list}");
    assert!(list.contains("seats: 3/3") && !list.contains(token), "{list}");
    let out = remote(&env, &alice, &["user", "set", "carol", "--max-builds", "default", "--idle-minutes", "7"]).await;
    assert_eq!(out.unwrap(), "updated carol\n");
    assert_eq!(store.user_by_name("carol").await.unwrap().unwrap().quota.idle_minutes, 7);
    let usage = remote(&env, &alice, &["usage", "--month", "2026-01"]).await.unwrap();
    assert!(usage.starts_with("month 2026-01\n") && usage.contains("carol"), "{usage}");
    let out = remote(&env, &alice, &["user", "remove", "carol"]).await.unwrap();
    assert_eq!(out, "removed carol (its tenant account, if any, is left in place)\n");
    assert!(store.user_by_name("carol").await.unwrap().is_none());
    let err = remote(&env, &alice, &["user", "disable", "carol"]).await.unwrap_err();
    assert!(err.contains(r#"no user "carol""#), "{err}");

    let out = remote(&env, &alice, &["cluster", "drain", "local"]).await.unwrap();
    assert!(out.starts_with("node local is draining"), "{out}");
    assert_eq!(store.nodes().await.unwrap()[0].state, "draining");
    let table = remote(&env, &alice, &["cluster", "nodes"]).await.unwrap();
    assert!(table.lines().any(|l| l.starts_with("local") && l.contains(" draining ")), "{table}");
    remote(&env, &alice, &["cluster", "undrain", "local"]).await.unwrap();
    assert_eq!(store.nodes().await.unwrap()[0].state, "active");

    let out =
        remote(&env, &alice, &["cluster", "models", "set", "pixel-8", "--platform", "android", "--avd", "Pixel_8"])
            .await
            .unwrap();
    assert!(out.starts_with("model pixel-8 set"), "{out}");
    let models = remote(&env, &alice, &["cluster", "models"]).await.unwrap();
    assert!(models.lines().any(|l| l.starts_with("pixel-8") && l.ends_with("avd Pixel_8")), "{models}");
    remote(&env, &alice, &["cluster", "models", "remove", "pixel-8"]).await.unwrap();
    assert_eq!(store.models().await.unwrap().len(), 1);

    for local_only in [&["cluster", "status"][..], &["cluster", "ca", "init", "--dir", "/nonexistent/ca"]] {
        let err = remote(&env, &alice, local_only).await.unwrap_err();
        assert!(err.contains("--remote takes `cluster nodes`"), "{local_only:?}: {err}");
    }
    let err = remote(&env, &bob, &["user", "list"]).await.unwrap_err();
    assert!(err.contains("admin access required"), "{err}");
    let err = remote(&env, "sj_wrong", &["cluster", "nodes"]).await.unwrap_err();
    assert!(err.contains("the server refused the token"), "{err}");
}

#[tokio::test]
async fn the_remote_cli_makes_join_tokens_and_approves_and_removes_nodes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut extra, _ca) = control_node(dir.path());
    extra["adminUsers"] = json!(["alice"]);
    let env = setup_with(0, extra).await;
    let alice = add_user(&env, "alice", QUOTA).await;
    let store = &env.pool.store;

    // Over HTTP the token comes once, with the join command, and no cache keeps it.
    let res = reqwest::Client::new()
        .post(format!("{}/v1/admin/join-tokens", env.url))
        .bearer_auth(&alice)
        .header("content-type", "application/json")
        .body(json!({ "ttl_seconds": 600, "uses": 2, "labels": { "site": "lab" } }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.headers()["cache-control"], "no-store");
    let made: Value = res.json().await.unwrap();
    let token = made["token"].as_str().unwrap();
    let command = made["command"].as_str().unwrap();
    assert!(token.starts_with("sjn_") && command.ends_with(" --token -") && !command.contains(token), "{made}");
    assert_eq!((made["uses_left"].as_i64(), made["created_by"].as_str()), (Some(2), Some("alice")));
    let (status, listed) = api(&env, &alice, Method::GET, "/v1/admin/join-tokens", None).await;
    assert_eq!(status, 200);
    assert!(!listed.to_string().contains(token), "the list has no secret: {listed}");
    let (status, refused) = api(&env, &alice, Method::POST, "/v1/admin/join-tokens", Some(json!({ "uses": 0 }))).await;
    assert_eq!((status, refused["error"].as_str()), (400, Some("a join token has 1 to 100 uses")));

    let out = remote(&env, &alice, &["cluster", "token", "create", "--approve", "--ttl", "10m"]).await.unwrap();
    let command = "sudo seiji node join https://127.0.0.1:0 --control control-a --ca sha256:";
    assert!(out.contains("needs approval") && out.contains(command) && out.contains(" --token -\n"), "{out}");
    let pending = out.lines().nth(3).unwrap().strip_prefix("token (shown once): ").unwrap().to_string();
    assert!(!out.lines().nth(2).unwrap().contains(&pending), "{out}");
    let list = remote(&env, &alice, &["cluster", "token", "list"]).await.unwrap();
    assert_eq!(list.lines().count(), 3, "{list}");
    let out = remote(&env, &alice, &["cluster", "token", "revoke", token]).await.unwrap();
    assert!(out.starts_with(&format!("join token {} revoked", seiji::store::join_token_id_of(token))), "{out}");

    // A host that joined with the approval token waits until an admin approves it.
    let (advertise, host) = (vec!["10.9.0.5:4781".to_string()], seiji::cluster::HostFacts::default());
    let e = seiji::store::Enroll {
        token: &pending,
        node_id: "mac-p",
        advertise: &advertise,
        host: &host,
        serial: "5e71a1",
        not_after: seiji::store::now() + 86400,
        at: seiji::store::now(),
    };
    store.enroll(&e).await.unwrap();
    let out = remote(&env, &alice, &["cluster", "approve", "mac-p"]).await.unwrap();
    assert!(out.starts_with("node mac-p is approved"), "{out}");
    let out = remote(&env, &alice, &["cluster", "remove", "mac-p"]).await.unwrap();
    assert!(out.starts_with("node mac-p removed: 1 certificate(s) revoked"), "{out}");
    assert_eq!(store.revoked_certs().await.unwrap()[0].serial, "5e71a1");
    let err = remote(&env, &alice, &["cluster", "approve", "mac-p"]).await.unwrap_err();
    assert!(err.contains("node mac-p is removed, not pending"), "{err}");
}

#[tokio::test]
async fn the_remote_cli_approves_pauses_resumes_and_aborts_a_rollout() {
    let (env, alice, bob) = admin_env().await;
    let out = remote(&env, &alice, &["cluster", "update", "status"]).await.unwrap();
    assert!(out.starts_with("no rollout yet"), "{out}");
    // A rollout as the first node whose updater found release 1.1.0 inserts it.
    let order = ["mac-a".to_string(), "mac-b".to_string()];
    let new = seiji::rollout::NewRollout {
        version: "1.1.0",
        commit: "9f8e7d6c5b4a39281706f5e4d3c2b1a098765432",
        state: seiji::rollout::WAITING_APPROVAL,
        order: &order,
        canaries: 1,
        soak_seconds: 1800,
        drain_seconds: 3600,
        health_seconds: 300,
        schema: seiji::release::Schema::current(),
        at: seiji::store::now(),
    };
    assert!(env.pool.store.insert_rollout(&new).await.unwrap());
    let state = || async { env.pool.store.rollouts().await.unwrap()[0].state.clone() };

    let (status, refused) = api(&env, &bob, Method::POST, "/v1/admin/rollouts/1.1.0/abort", None).await;
    assert_eq!((status, refused["error"].as_str()), (403, Some("admin access required")));
    let (status, listed) = api(&env, &alice, Method::GET, "/v1/admin/rollouts", None).await;
    assert_eq!((status, listed["rollouts"][0]["order"].clone()), (200, json!(["mac-a", "mac-b"])));
    let out = remote(&env, &alice, &["cluster", "update", "status"]).await.unwrap();
    assert!(out.starts_with("1.1.0 waiting_approval, next: mac-a (1 of 2) (commit 9f8e7d6c5b)"), "{out}");

    for (verb, after) in [("approve", "running"), ("pause", "paused"), ("resume", "running"), ("abort", "aborted")] {
        let out = remote(&env, &alice, &["cluster", "update", verb, "1.1.0"]).await.unwrap();
        assert!(out.starts_with("rollout of 1.1.0 "), "{verb}: {out}");
        assert_eq!(state().await, after, "{verb}");
    }
    let reason = env.pool.store.rollouts().await.unwrap()[0].reason.clone();
    assert_eq!(reason.as_deref(), Some("aborted by alice"));
    let err = remote(&env, &alice, &["cluster", "update", "resume", "1.1.0"]).await.unwrap_err();
    assert!(err.contains("the rollout of 1.1.0 is aborted; resume takes a rollout that is paused"), "{err}");
    let (status, _) = api(&env, &alice, Method::POST, "/v1/admin/rollouts/1.1.0/resume", None).await;
    assert_eq!(status, 409);
    let (status, _) = api(&env, &alice, Method::POST, "/v1/admin/rollouts/9.9.9/pause", None).await;
    assert_eq!(status, 404);
    let (status, _) = api(&env, &alice, Method::POST, "/v1/admin/rollouts/1.1.0/skip", None).await;
    assert_eq!(status, 404);
}
