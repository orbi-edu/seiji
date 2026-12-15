//! Nodes, the heartbeat, the model catalog, placement and routing: several Seiji nodes in one
//! process on one database, each with its own config, fake host, HTTP server and node API.

mod common;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};

use common::*;
use seiji::config::{Config, Platform, Quota};
use seiji::store::{Store, User, now};

const ROOMY: Quota = Quota { max_concurrent: 3, ..QUOTA };

/// The `cluster` section of node `id`, with `more` over its keys. The harness gives it a node
/// API, its address as `advertise` and its HTTP URL as `publicUrl`.
fn node(id: &str, more: Value) -> Value {
    let mut cluster = json!({ "nodeId": id });
    for (k, v) in more.as_object().unwrap() {
        cluster[k] = v.clone();
    }
    json!({ "cluster": cluster })
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// Two iOS models; the second needs runtime `iOS-17`.
fn two_models(mut extra: Value) -> Value {
    extra["ios"] = json!({
        "models": {
            "iphone-16": { "deviceType": "iPhone-16", "runtime": "iOS-18" },
            "iphone-15": { "deviceType": "iPhone-15", "runtime": "iOS-17" }
        },
        "defaultModel": "iphone-16"
    });
    extra
}

fn lacking(what: &[&str]) -> FakeDevices {
    let fake = FakeDevices::default();
    *fake.missing.lock().unwrap() = what.iter().map(|s| s.to_string()).collect();
    fake
}

async fn user(store: &Store) -> User {
    store.add_user("alice", None, ROOMY, 3).await.unwrap().0
}

/// The line of `seiji cluster nodes` for node `id`.
fn line<'a>(table: &'a str, id: &str) -> &'a str {
    table.lines().find(|l| l.split_whitespace().next() == Some(id)).unwrap_or_else(|| panic!("no {id} in\n{table}"))
}

#[tokio::test]
async fn two_nodes_list_each_other_with_models_and_capacity() {
    let mut b = node("mac-b", json!({ "labels": { "site": "lab" } }));
    b["capacity"] = json!({ "ios": 1, "android": 0 });
    let nodes =
        start_nodes(vec![(node("mac-a", json!({})), FakeDevices::default()), (b, FakeDevices::default())]).await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);

    // Each node's store holds both rows.
    for n in [a, b] {
        let rows = n.pool.store.nodes().await.unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["mac-a", "mac-b"]);
        let caps: Vec<(i64, Vec<String>)> = rows
            .iter()
            .map(|r| (r.capabilities.platforms["ios"].capacity, r.capabilities.platforms["ios"].models.clone()))
            .collect();
        assert_eq!(caps, [(2, vec!["iphone-16".to_string()]), (1, vec!["iphone-16".to_string()])]);
        // Each node publishes its boot timeout, which a node that asks it for a boot waits out.
        assert!(rows.iter().all(|r| r.capabilities.platforms["ios"].boot_timeout_seconds == 180));
        assert_eq!(rows[1].capabilities.labels["site"], "lab");
        assert_eq!(rows[1].advertise, [b.node_api.unwrap().to_string()]);
        assert_eq!(rows[1].public_url, b.url);
        assert!(rows.iter().all(|r| r.state == "active" && r.heartbeat_age <= 1));
    }

    // Labels pick the node: a lease on B counts on B only.
    let alice = user(&b.pool.store).await;
    let lab = labels(&[("site", "lab")]);
    let lease = b.pool.acquire(&alice, Platform::Ios, None, &lab).await.unwrap();
    assert_eq!(lease.node, "mac-b");
    assert_eq!(b.pool.store.lease(&lease.lease_id).await.unwrap().unwrap().node_id, "mac-b");
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(line(&table, "mac-a").contains(" 0/2 ") && line(&table, "mac-a").ends_with("iphone-16"), "{table}");
    assert!(line(&table, "mac-b").contains(" 1/1 "), "{table}");
    // B is full: asked for its label, the call gets B's refusal; no node has a label nobody has.
    let full = b.pool.acquire(&alice, Platform::Ios, None, &lab).await.unwrap_err();
    assert_eq!(full.to_string(), "host is full: 1/1 ios devices in use; try again later");
    let mars = b.pool.acquire(&alice, Platform::Ios, None, &labels(&[("site", "mars")])).await.unwrap_err();
    assert_eq!(
        mars.to_string(),
        r#"no node can run ios model "iphone-16" with labels site=mars now; available: ["iphone-16"]"#
    );
    // A full B with a free A: the lease that B receives goes to A, and boots there.
    let on_a = b.pool.acquire(&alice, Platform::Ios, None, &BTreeMap::new()).await.unwrap();
    assert_eq!((on_a.node.as_str(), on_a.status.as_str()), ("mac-a", "ready"));
    assert_eq!(a.pool.store.lease(&on_a.lease_id).await.unwrap().unwrap().node_id, "mac-a");
    assert_eq!((a.fake.created.load(Ordering::SeqCst), b.fake.created.load(Ordering::SeqCst)), (1, 1));

    let status = nodes.cli(&["cluster", "status"]).unwrap();
    assert!(status.contains("schema version  6"), "{status}");
    assert!(status.contains("nodes           2: 2 active, 0 draining, 0 pending, 0 removed"), "{status}");
    assert!(status.contains("models          1: 1 ios, 0 android"), "{status}");
    match &nodes.db {
        TestDb::Sqlite(_) => {
            assert!(status.contains("store           sqlite ") && !status.contains("raft"), "{status}")
        }
        TestDb::Rqlite(_) => {
            assert!(status.contains("store           rqlite http://"), "{status}");
            assert!(status.contains("raft leader     n1\n"), "{status}");
            assert!(status.contains("raft voters     n1 127.0.0.1:"), "{status}");
            assert!(status.contains("raft replicas   -\n"), "{status}");
        }
    }
}

/// A config with `ios.models` from `models` and, when `cluster` is set, a `cluster` section.
fn catalog_config(dir: &std::path::Path, models: Value, cluster: bool) -> Config {
    let mut config = json!({
        "seats": 1,
        "capacity": { "ios": 1, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "ios": { "models": models, "defaultModel": "iphone-16" }
    });
    if cluster {
        config["cluster"] = json!({ "nodeId": "mac-a" });
    }
    Config::parse(&config.to_string(), dir).unwrap()
}

async fn catalog(store: &Store) -> Vec<(String, String)> {
    store.models().await.unwrap().into_iter().map(|m| (m.name, m.spec.describe())).collect()
}

#[tokio::test]
async fn a_single_hosts_config_models_win_at_every_start_and_a_clusters_only_fill_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = TestDb::from_env(dir.path().join("seiji.db")).await;
    let store = db.open().await;
    let first = json!({ "iphone-16": { "deviceType": "iPhone-16", "runtime": "iOS-18" } });
    let edited = json!({
        "iphone-16": { "deviceType": "iPhone-16", "runtime": "iOS-19" },
        "iphone-17": { "deviceType": "iPhone-17", "runtime": "iOS-19" }
    });

    // A single host: each start writes the config's models; a model only the catalog has stays.
    seiji::cluster::fill_catalog(&catalog_config(dir.path(), first.clone(), false), &store).await.unwrap();
    assert_eq!(catalog(&store).await, [("iphone-16".to_string(), "iPhone-16 iOS-18".to_string())]);
    let ipad = seiji::cluster::CatalogModel {
        name: "ipad".into(),
        spec: seiji::cluster::ModelSpec::Ios(seiji::config::IosModel {
            device_type: "iPad".into(),
            runtime: "iOS-18".into(),
        }),
    };
    store.set_models(&[ipad]).await.unwrap();
    seiji::cluster::fill_catalog(&catalog_config(dir.path(), edited.clone(), false), &store).await.unwrap();
    let after_edit = [
        ("ipad".to_string(), "iPad iOS-18".to_string()),
        ("iphone-16".to_string(), "iPhone-16 iOS-19".to_string()),
        ("iphone-17".to_string(), "iPhone-17 iOS-19".to_string()),
    ];
    assert_eq!(catalog(&store).await, after_edit);

    // A cluster node: the config does not touch a catalog that has models.
    seiji::cluster::fill_catalog(&catalog_config(dir.path(), first.clone(), true), &store).await.unwrap();
    assert_eq!(catalog(&store).await, after_edit);

    // A cluster node on an empty catalog fills it.
    let dir = tempfile::tempdir().unwrap();
    let db = TestDb::from_env(dir.path().join("seiji.db")).await;
    let store = db.open().await;
    seiji::cluster::fill_catalog(&catalog_config(dir.path(), edited, true), &store).await.unwrap();
    assert_eq!(catalog(&store).await, after_edit[1..]);
}

#[tokio::test]
async fn a_node_without_a_models_runtime_does_not_offer_it() {
    let nodes = start_nodes(vec![
        (two_models(node("mac-a", json!({}))), FakeDevices::default()),
        (two_models(node("mac-b", json!({}))), lacking(&["iOS-17"])),
    ])
    .await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let offered = |rows: &[seiji::cluster::NodeRow], i: usize| rows[i].capabilities.platforms["ios"].models.clone();
    let rows = a.pool.store.nodes().await.unwrap();
    assert_eq!(offered(&rows, 0), ["iphone-15", "iphone-16"]);
    assert_eq!(offered(&rows, 1), ["iphone-16"]);
    // `list_device_models` reads the cluster: every model a node runs, with its free slots.
    let models = serde_json::to_value(b.pool.models().await.unwrap()).unwrap();
    assert_eq!(
        models,
        json!([{ "platform": "ios", "models": ["iphone-15", "iphone-16"], "default_model": "iphone-16",
                 "capacity": 4, "in_use": 0, "free_slots": { "iphone-15": 2, "iphone-16": 4 } }])
    );

    // B, which lacks the runtime, places the lease on A.
    let alice = user(&a.pool.store).await;
    let none = BTreeMap::new();
    let on_a = b.pool.acquire(&alice, Platform::Ios, Some("iphone-15".into()), &none).await.unwrap();
    assert_eq!(on_a.node, "mac-a");
    assert_eq!((a.fake.created.load(Ordering::SeqCst), b.fake.created.load(Ordering::SeqCst)), (1, 0));
    let unknown = b.pool.acquire(&alice, Platform::Ios, Some("pixel".into()), &none).await.unwrap_err();
    assert_eq!(unknown.to_string(), r#"unknown ios model "pixel"; available: ["iphone-15", "iphone-16"]"#);
    let models = b.pool.models().await.unwrap();
    assert_eq!((models[0].in_use, models[0].free_slots["iphone-15"], models[0].free_slots["iphone-16"]), (1, 1, 3));
    a.pool.acquire(&alice, Platform::Ios, Some("iphone-15".into()), &none).await.unwrap();
    let full = b.pool.acquire(&alice, Platform::Ios, Some("iphone-15".into()), &none).await.unwrap_err();
    assert_eq!(full.to_string(), "host is full: 2/2 ios devices in use; try again later");

    // A catalog change reaches each node at its next read of the catalog.
    nodes
        .cli(&[
            "cluster",
            "models",
            "set",
            "iphone-14",
            "--platform",
            "ios",
            "--device-type",
            "iPhone-14",
            "--runtime",
            "iOS-17",
        ])
        .unwrap();
    nodes.cli(&["cluster", "models", "remove", "iphone-16"]).unwrap();
    for n in [a, b] {
        n.pool.refresh_catalog().await.unwrap();
    }
    assert_eq!(a.pool.offered(Platform::Ios), ["iphone-14", "iphone-15"]);
    assert!(b.pool.offered(Platform::Ios).is_empty());
    let list = nodes.cli(&["cluster", "models"]).unwrap();
    assert!(
        list.lines().any(|l| l.split_whitespace().collect::<Vec<_>>() == ["iphone-14", "ios", "iPhone-14", "iOS-17"]),
        "{list}"
    );
    assert!(!list.contains("iphone-16"), "{list}");
    let err =
        nodes.cli(&["cluster", "models", "set", "x", "--platform", "android", "--runtime", "iOS-17"]).unwrap_err();
    assert!(err.contains("an Android model takes --avd"), "{err}");
}

#[tokio::test]
async fn drain_shows_in_nodes_and_refuses_new_leases_on_that_node() {
    // Fast beats, so two come within the test; a lost-node limit well above them, so a slow beat
    // under load does not drop a node from placement.
    let fast = json!({ "heartbeatSeconds": 1, "workerLostSeconds": 10 });
    let nodes = start_nodes(vec![
        (node("mac-a", fast.clone()), FakeDevices::default()),
        (node("mac-b", fast), FakeDevices::default()),
    ])
    .await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let alice = user(&a.pool.store).await;

    let out = nodes.cli(&["cluster", "drain", "mac-b"]).unwrap();
    assert!(out.contains("node mac-b is draining"), "{out}");
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(line(&table, "mac-b").contains(" draining "), "{table}");
    assert!(line(&table, "mac-a").contains(" active "), "{table}");

    // A draining node is no candidate: B places the lease on A.
    let none = BTreeMap::new();
    assert_eq!(b.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap().node, "mac-a");
    assert_eq!(a.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap().node, "mac-a");
    let full = b.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap_err();
    assert_eq!(full.to_string(), "host is full: 2/2 ios devices in use; try again later");

    // The node's own heartbeats keep the drain.
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    let rows = b.pool.store.nodes().await.unwrap();
    assert_eq!(rows[1].state, "draining");
    assert!(rows[1].heartbeat_age <= 1, "heartbeat stopped: {}s", rows[1].heartbeat_age);

    nodes.cli(&["cluster", "undrain", "mac-b"]).unwrap();
    assert_eq!(b.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap().node, "mac-b");
    let err = nodes.cli(&["cluster", "drain", "mac-z"]).unwrap_err();
    assert!(err.contains(r#"no node "mac-z""#), "{err}");
}

#[tokio::test]
async fn a_pending_node_gets_no_lease_until_approved() {
    let nodes = start_nodes(vec![
        (node("mac-a", json!({})), FakeDevices::default()),
        (node("mac-b", json!({})), FakeDevices::default()),
    ])
    .await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let alice = user(&a.pool.store).await;
    // As enrollment leaves a node whose join token needs approval.
    nodes.db.exec("UPDATE nodes SET state = 'pending' WHERE id = 'mac-b'", json!([])).await;
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(line(&table, "mac-b").contains(" pending "), "{table}");

    // A pending node is no candidate: the leases that mac-a receives stay on mac-a.
    let none = BTreeMap::new();
    for _ in 0..2 {
        assert_eq!(a.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap().node, "mac-a");
    }
    let full = a.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap_err();
    assert_eq!(full.to_string(), "host is full: 2/2 ios devices in use; try again later");
    assert_eq!(b.fake.created.load(Ordering::SeqCst), 0, "no device on the pending node");
    // Nor does it act for a user on another node: mac-a refuses its boot request.
    let refused = b.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap_err();
    assert!(format!("{refused:#}").contains(r#"node "mac-b" is pending"#), "{refused:#}");

    assert!(nodes.cli(&["cluster", "approve", "mac-b"]).unwrap().starts_with("node mac-b is approved"));
    assert_eq!(b.pool.acquire(&alice, Platform::Ios, None, &none).await.unwrap().node, "mac-b");
}

#[tokio::test]
async fn the_single_host_is_node_local() {
    let env = setup(2).await;
    let rows = env.pool.store.nodes().await.unwrap();
    assert_eq!(rows.len(), 1);
    let local = &rows[0];
    assert_eq!((local.id.as_str(), local.state.as_str()), ("local", "active"));
    assert_eq!(local.capabilities.role, seiji::config::Role::Device);
    assert_eq!(local.capabilities.platforms["ios"].capacity, 2);
    assert_eq!(local.capabilities.platforms["ios"].models, ["iphone-16"]);
    assert!(!local.capabilities.platforms.contains_key("android"));
    assert_eq!(local.capabilities.host.os, "fakeos 1.0");
    assert_eq!(local.capabilities.isolation, "shared");
    assert!(!local.commit.is_empty());

    // The catalog comes from the config's models; leases are the single host's.
    let catalog: Vec<String> = env.pool.store.models().await.unwrap().into_iter().map(|m| m.name).collect();
    assert_eq!(catalog, ["iphone-16"]);
    let alice = user(&env.pool.store).await;
    let lab = labels(&[("site", "lab")]);
    let refused = env.pool.acquire(&alice, Platform::Ios, None, &lab).await.unwrap_err();
    assert_eq!(refused.to_string(), "this host carries no labels; ask without labels site=lab");
    let lease = env.pool.acquire(&alice, Platform::Ios, None, &BTreeMap::new()).await.unwrap();
    assert_eq!(lease.node, "local");
    assert_eq!(env.pool.store.lease(&lease.lease_id).await.unwrap().unwrap().node_id, "local");
}

#[tokio::test]
async fn a_control_node_runs_no_devices() {
    let mut control = node("control-1", json!({ "role": "control" }));
    control["ios"] = Value::Null;
    let nodes = start_nodes(vec![(control, FakeDevices::default())]).await;
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    let row: Vec<&str> = line(&table, "control-1").split_whitespace().collect();
    assert_eq!(&row[..5], ["control-1", "control", "active", "-", "-"], "{table}");
    assert_eq!(row.last(), Some(&"-"), "{table}");
}

/// Node A (`site=office`) runs only `iphone-16`; node B (`site=lab`) runs `iphone-15` too.
async fn office_and_lab() -> Nodes {
    start_nodes(vec![
        (two_models(node("mac-a", json!({ "labels": { "site": "office" } }))), lacking(&["iOS-17"])),
        (two_models(node("mac-b", json!({ "labels": { "site": "lab" } }))), FakeDevices::default()),
    ])
    .await
}

async fn token(store: &Store, name: &str) -> String {
    store.add_user(name, None, ROOMY, 3).await.unwrap().1
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

/// `GET /v1/leases/{lease}/forward` on `url` as a WebSocket upgrade, not followed.
async fn forward_request(url: &str, token: &str, lease: &str) -> reqwest::Response {
    http()
        .get(format!("{url}/v1/leases/{lease}/forward"))
        .bearer_auth(token)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn an_agent_on_one_node_drives_a_device_that_only_another_node_runs() {
    let nodes = office_and_lab().await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let alice = token(&a.pool.store, "alice").await;
    let agent = client_at(&a.url, &alice).await;
    // B's first addresses fail: one names a host its certificate lacks, one takes no connection.
    // (B's next heartbeat, seconds away, writes its own list back.)
    let real = b.node_api.unwrap();
    let advertise = json!([format!("localhost:{}", real.port()), "127.0.0.1:1", real.to_string()]).to_string();
    nodes.db.exec("UPDATE nodes SET advertise = ?1 WHERE id = 'mac-b'", json!([advertise])).await;

    let args = json!({ "platform": "ios", "model": "iphone-15", "labels": { "site": "lab" } });
    let lease = ok_json(&call(&agent, "acquire_device", args).await);
    let id = lease["lease_id"].as_str().unwrap().to_string();
    assert_eq!((lease["node"].as_str(), lease["status"].as_str()), (Some("mac-b"), Some("ready")));
    let budget = ok_json(&call(&agent, "budget_status", json!({})).await);
    assert_eq!(budget["active_leases"][0]["node"], "mac-b");

    // A device tool and a run, called on A, act on B's device.
    let screen = call(&agent, "inspect_screen", json!({})).await;
    assert!(text(&screen).contains("Sign In"), "{}", text(&screen));
    let actions = json!({ "actions": [{ "tap": { "label": "Sign In" } }], "capture_logs": false });
    let run = ok_json(&call(&agent, "run_actions", actions).await);
    assert_eq!(run["status"], "passed", "{run}");
    assert!(b.fake.log().contains(&"tap label=Sign In".to_string()), "{:?}", b.fake.log());
    assert!(a.fake.log().is_empty());

    // Viewer links point at B's own URL, from the tool and from A's HTTP endpoint.
    let link = ok_json(&call(&agent, "share_screen", json!({})).await);
    let url = link["url"].as_str().unwrap();
    assert!(url.starts_with(&format!("{}/view/open/", b.url)), "{url}");
    assert_eq!(http().get(url).send().await.unwrap().status(), 303);
    let res = http().post(format!("{}/v1/leases/{id}/viewer", a.url)).bearer_auth(&alice).send().await.unwrap();
    let link: Value = res.json().await.unwrap();
    assert!(link["url"].as_str().unwrap().starts_with(&format!("{}/view/open/", b.url)), "{link}");
    let shot = http().get(format!("{}/v1/leases/{id}/screenshot.jpg", a.url)).bearer_auth(&alice).send().await.unwrap();
    assert_eq!((shot.status().as_u16(), shot.headers()["content-type"].to_str().unwrap()), (200, "image/jpeg"));
    assert_eq!(shot.bytes().await.unwrap().as_ref(), [0xff, 0xd8, 0xff, 0xd9]);

    // The tunnel on A redirects to B, and `seiji forward` follows it.
    let res = forward_request(&a.url, &alice, &id).await;
    assert_eq!(res.status(), 307);
    assert_eq!(res.headers()[seiji::forward::HOME_NODE_HEADER], "mac-b");
    assert_eq!(res.headers()["location"], format!("{}/v1/leases/{id}/forward", b.url).as_str());
    let ws = format!("{}/v1/leases/{id}/forward", a.url.replacen("http://", "ws://", 1));
    let (stop, (tx, rx)) = (tokio_util::sync::CancellationToken::new(), tokio::sync::oneshot::channel());
    let tunnel = tokio::spawn({
        let (token, stop) = (alice.clone(), stop.clone());
        async move { seiji::forward::connect(&ws, &token, 9, stop, move |h| drop(tx.send(h.lease_id.clone()))).await }
    });
    assert_eq!(rx.await.unwrap(), id);
    stop.cancel();
    tunnel.await.unwrap().unwrap();

    let released = call(&agent, "release_device", json!({})).await;
    assert_eq!(text(&released), format!("released {id}"));
    assert_eq!(*b.fake.destroyed.lock().unwrap(), [id.as_str()]);
    assert!(b.fake.live.lock().unwrap().is_empty());
    assert!(a.fake.destroyed.lock().unwrap().is_empty() && a.fake.created.load(Ordering::SeqCst) == 0);
    assert_eq!(nodes.db.query_i64("SELECT COUNT(*) FROM leases", json!([])).await, 1);
    let on_b = "SELECT COUNT(*) FROM leases WHERE node_id = 'mac-b' AND status = 'ended' AND end_reason = 'released'";
    assert_eq!(nodes.db.query_i64(on_b, json!([])).await, 1);
}

#[tokio::test]
async fn a_non_owner_on_one_node_cannot_reach_a_lease_on_another() {
    let nodes = office_and_lab().await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let alice = token(&a.pool.store, "alice").await;
    let bob = token(&a.pool.store, "bob").await;
    let lease = ok_json(
        &call(&client_at(&a.url, &alice).await, "acquire_device", json!({ "platform": "ios", "model": "iphone-15" }))
            .await,
    );
    let id = lease["lease_id"].as_str().unwrap().to_string();
    assert_eq!(lease["node"], "mac-b");

    let intruder = client_at(&a.url, &bob).await;
    for (tool, args) in [
        ("take_screenshot", json!({ "lease_id": id })),
        ("run_actions", json!({ "lease_id": id, "actions": [{ "tap": { "label": "Sign In" } }] })),
        ("release_device", json!({ "lease_id": id })),
    ] {
        let r = call(&intruder, tool, args).await;
        assert!(is_err(&r) && text(&r).contains("no active lease"), "{tool}: {}", text(&r));
    }
    let shot = http().get(format!("{}/v1/leases/{id}/screenshot.jpg", a.url)).bearer_auth(&bob).send().await.unwrap();
    assert_eq!(shot.status(), 404);
    let link = http().post(format!("{}/v1/leases/{id}/viewer", a.url)).bearer_auth(&bob).send().await.unwrap();
    assert_eq!(link.status(), 404);
    assert_eq!(forward_request(&a.url, &bob, &id).await.status(), 404);
    assert!(b.fake.log().is_empty() && b.fake.destroyed.lock().unwrap().is_empty());
    assert_eq!(a.pool.store.lease(&id).await.unwrap().unwrap().status, seiji::store::LeaseStatus::Ready);
}

#[tokio::test]
async fn a_release_from_another_node_during_the_boot_leaves_no_device_behind() {
    let nodes = office_and_lab().await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    b.fake.hang_boot.store(true, Ordering::SeqCst);
    let alice = token(&a.pool.store, "alice").await;
    let booting = client_at(&a.url, &alice).await;
    let acquire = tokio::spawn(async move {
        call(&booting, "acquire_device", json!({ "platform": "ios", "model": "iphone-15" })).await
    });
    b.fake.boot_entered.notified().await;
    let id = a.pool.store.active_leases().await.unwrap()[0].id.clone();

    let released = call(&client_at(&a.url, &alice).await, "release_device", json!({ "lease_id": id })).await;
    assert_eq!(text(&released), format!("released {id}"));
    let acquired = acquire.await.unwrap();
    assert!(is_err(&acquired) && text(&acquired).contains("released while the device booted"), "{}", text(&acquired));
    assert!(b.fake.live.lock().unwrap().is_empty(), "orphan: {:?}", b.fake.live.lock().unwrap());
    assert_eq!(*b.fake.destroyed.lock().unwrap(), [id.as_str()]);
    let lease = a.pool.store.lease(&id).await.unwrap().unwrap();
    assert_eq!((lease.node_id.as_str(), lease.end_reason.as_deref()), ("mac-b", Some("released")));
}

#[tokio::test]
async fn a_boot_that_fails_after_the_asking_node_ended_its_lease_deletes_the_device() {
    let nodes = office_and_lab().await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    b.fake.hold_boot.store(true, Ordering::SeqCst);
    b.fake.fail_boot.store(true, Ordering::SeqCst);
    let alice = user(&a.pool.store).await;
    let pool = a.pool.clone();
    let acquire =
        tokio::spawn(
            async move { pool.acquire(&alice, Platform::Ios, Some("iphone-15".into()), &BTreeMap::new()).await },
        );
    b.fake.boot_entered.notified().await;
    let lease = a.pool.store.active_leases().await.unwrap().remove(0);
    // What A does when the boot's answer is lost: it ends the lease, without the device.
    a.pool
        .store
        .end_unanswered_boot(&lease.id, lease.user_id, lease.platform, &lease.model, "mac-b", now())
        .await
        .unwrap();
    b.fake.boot_gate.notify_one();
    assert!(acquire.await.unwrap().is_err());
    assert!(b.fake.live.lock().unwrap().is_empty(), "orphan: {:?}", b.fake.live.lock().unwrap());
}

#[tokio::test]
async fn a_boot_whose_asking_node_left_ends_unbilled_and_deletes_the_device() {
    let nodes = office_and_lab().await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    b.fake.hold_boot.store(true, Ordering::SeqCst);
    let alice = user(&a.pool.store).await;
    let pool = a.pool.clone();
    let acquire =
        tokio::spawn(
            async move { pool.acquire(&alice, Platform::Ios, Some("iphone-15".into()), &BTreeMap::new()).await },
        );
    b.fake.boot_entered.notified().await;
    let id = a.pool.store.active_leases().await.unwrap()[0].id.clone();
    // A goes away mid-boot (a crash, a restart): its request closes, and it ends nothing.
    acquire.abort();
    assert!(acquire.await.unwrap_err().is_cancelled());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    b.fake.boot_gate.notify_one();

    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let lease = loop {
        let lease = b.pool.store.lease(&id).await.unwrap().unwrap();
        if lease.status == seiji::store::LeaseStatus::Ended {
            break lease;
        }
        assert!(std::time::Instant::now() < until, "the unanswered lease is still {:?}", lease.status);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(lease.end_reason.as_deref(), Some("boot_failed"));
    let billable = nodes.db.query_i64("SELECT billable FROM leases WHERE id = ?1", json!([id])).await;
    assert_eq!(billable, 0);
    assert!(b.fake.live.lock().unwrap().is_empty() && *b.fake.destroyed.lock().unwrap() == [id.as_str()]);
}

#[tokio::test]
async fn a_control_node_places_leases_on_the_device_nodes() {
    let mut control = node("control-1", json!({ "role": "control" }));
    control["ios"] = Value::Null;
    let nodes =
        start_nodes(vec![(control, FakeDevices::default()), (node("mac-b", json!({})), FakeDevices::default())]).await;
    let (control, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    // The control node started before mac-b filled the catalog; it reads it again at its next beat.
    control.pool.refresh_catalog().await.unwrap();
    let alice = token(&control.pool.store, "alice").await;
    let agent = client_at(&control.url, &alice).await;
    let models = ok_json(&call(&agent, "list_device_models", json!({})).await);
    assert_eq!((models[0]["default_model"].as_str(), models[0]["capacity"].as_i64()), (Some("iphone-16"), Some(2)));
    // No model: the default model that the device node publishes.
    let lease = ok_json(&call(&agent, "acquire_device", json!({ "platform": "ios" })).await);
    assert_eq!((lease["node"].as_str(), lease["model"].as_str()), (Some("mac-b"), Some("iphone-16")));
    assert_eq!(b.fake.created.load(Ordering::SeqCst), 1);
    let android = call(&agent, "acquire_device", json!({ "platform": "android" })).await;
    assert!(is_err(&android) && text(&android) == "no node offers android now", "{}", text(&android));
}

#[test]
fn the_cluster_section_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let base = json!({
        "seats": 1,
        "capacity": { "ios": 1, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "ios": { "models": { "m": { "deviceType": "t", "runtime": "r" } }, "defaultModel": "m" }
    });
    let parse = |cluster: Value| {
        let mut config = base.clone();
        config["cluster"] = cluster;
        Config::parse(&config.to_string(), dir.path()).map(|_| ()).map_err(|e| format!("{e:#}"))
    };
    assert_eq!(parse(json!({ "nodeId": "mac-a" })), Ok(()));
    assert!(parse(json!({})).unwrap_err().contains("nodeId"));
    assert!(parse(json!({ "nodeId": "Mac A" })).unwrap_err().contains("cluster.nodeId"));
    assert!(parse(json!({ "nodeId": "a", "advertise": ["mac-a.lan"] })).unwrap_err().contains("host:port"));
    assert!(parse(json!({ "nodeId": "a", "heartbeatSeconds": 31 })).unwrap_err().contains("workerLostSeconds"));
    assert!(parse(json!({ "nodeId": "a", "role": "control" })).unwrap_err().contains("runs no devices"));
    assert!(parse(json!({ "nodeId": "a", "colour": "red" })).unwrap_err().contains("unknown field"));
    let files = json!({ "caFile": "ca.pem", "certFile": "node.pem", "keyFile": "node-key.pem" });
    assert_eq!(parse(json!({ "nodeId": "a", "nodeApi": files })), Ok(()));
    let mut api = files.clone();
    api["listen"] = json!("4781");
    assert!(parse(json!({ "nodeId": "a", "nodeApi": api })).unwrap_err().contains("cluster.nodeApi.listen"));
    assert!(parse(json!({ "nodeId": "a", "nodeApi": { "listen": "0.0.0.0:4781" } })).unwrap_err().contains("caFile"));
    let mut api = files.clone();
    api["port"] = json!(4781);
    assert!(parse(json!({ "nodeId": "a", "nodeApi": api })).unwrap_err().contains("unknown field"));
}

#[test]
fn the_enrollment_section_is_checked() {
    let dir = tempfile::tempdir().unwrap();
    let parse = |role: &str, enrollment: Value| {
        let config = json!({
            "seats": 1,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": QUOTA,
            "isolation": { "mode": "shared" },
            "cluster": {
                "nodeId": "control-a",
                "role": role,
                "advertise": ["[fd7a::1]:4781", "control-a.example.internal:4781"],
                "nodeApi": { "caFile": "ca.pem", "certFile": "node.pem", "keyFile": "node-key.pem" },
                "enrollment": enrollment
            }
        });
        Config::parse(&config.to_string(), dir.path()).map_err(|e| format!("{e:#}"))
    };
    let files = json!({ "caCertFile": "enrollment-ca.pem", "caKeyFile": "enrollment-ca-key.pem" });
    let config = parse("control", files.clone()).unwrap();
    assert_eq!(config.enrollment_url().as_deref(), Some("https://[fd7a::1]:4782"));
    let e = config.node().enrollment.as_ref().unwrap();
    assert_eq!(e.ca_key_file, dir.path().join("enrollment-ca-key.pem"));
    // A cluster may start on a device node, and that node enrolls the others.
    let config = parse("device", files.clone()).unwrap();
    assert!(config.node().enrollment.is_some());

    let mut url = files.clone();
    url["url"] = json!("https://control-a.example.internal:443/");
    let config = parse("control", url.clone()).unwrap();
    assert_eq!(config.enrollment_url().as_deref(), Some("https://control-a.example.internal:443"));
    url["url"] = json!("https://elsewhere.example.com");
    assert!(parse("control", url.clone()).unwrap_err().contains("certificate names"));
    url["url"] = json!("http://control-a:4782");
    assert!(parse("control", url).unwrap_err().contains("must be https://"));
    let mut listen = files;
    listen["listen"] = json!("4782");
    assert!(parse("control", listen).unwrap_err().contains("cluster.enrollment.listen"));
}
