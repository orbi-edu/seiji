//! Nodes, the heartbeat and the model catalog: several Seiji nodes in one process on one
//! database, each with its own config and fake host.

mod common;

use serde_json::{Value, json};

use common::*;
use seiji::config::{Config, Platform, Quota};
use seiji::store::{Store, User};

const ROOMY: Quota = Quota { max_concurrent: 3, ..QUOTA };

/// The `cluster` section of node `id`, with `more` over its keys.
fn node(id: &str, more: Value) -> Value {
    let mut cluster = json!({ "nodeId": id, "advertise": [format!("{id}.lan:4781")] });
    for (k, v) in more.as_object().unwrap() {
        cluster[k] = v.clone();
    }
    json!({ "cluster": cluster })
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
        assert_eq!(rows[1].capabilities.labels["site"], "lab");
        assert_eq!(rows[1].advertise, ["mac-b.lan:4781"]);
        assert!(rows.iter().all(|r| r.state == "active" && r.heartbeat_age <= 1));
    }

    // A lease on B counts on B only.
    let alice = user(&b.pool.store).await;
    let lease = b.pool.acquire(&alice, Platform::Ios, None).await.unwrap();
    assert_eq!(b.pool.store.lease(&lease.lease_id).await.unwrap().unwrap().node_id, "mac-b");
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(line(&table, "mac-a").contains(" 0/2 ") && line(&table, "mac-a").ends_with("iphone-16"), "{table}");
    assert!(line(&table, "mac-b").contains(" 1/1 "), "{table}");
    // B is full; A still has room.
    let full = b.pool.acquire(&alice, Platform::Ios, None).await.unwrap_err();
    assert_eq!(full.to_string(), "host is full: 1/1 ios devices in use; try again later");
    a.pool.acquire(&alice, Platform::Ios, None).await.unwrap();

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
    assert_eq!(b.pool.models().await.unwrap()[0].models, ["iphone-16"]);

    let alice = user(&a.pool.store).await;
    let refused = b.pool.acquire(&alice, Platform::Ios, Some("iphone-15".into())).await.unwrap_err();
    assert_eq!(refused.to_string(), r#"ios model "iphone-15" is not available on this host; available: ["iphone-16"]"#);
    assert_eq!(b.fake.created.load(std::sync::atomic::Ordering::SeqCst), 0);
    let unknown = b.pool.acquire(&alice, Platform::Ios, Some("pixel".into())).await.unwrap_err();
    assert_eq!(unknown.to_string(), r#"unknown ios model "pixel"; available: ["iphone-16"]"#);
    a.pool.acquire(&alice, Platform::Ios, Some("iphone-15".into())).await.unwrap();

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
    let fast = json!({ "heartbeatSeconds": 1, "workerLostSeconds": 2 });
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

    let refused = b.pool.acquire(&alice, Platform::Ios, None).await.unwrap_err();
    assert_eq!(refused.to_string(), r#"this host (node "mac-b") is draining and takes no new leases; try again later"#);
    a.pool.acquire(&alice, Platform::Ios, None).await.unwrap();

    // The node's own heartbeats keep the drain.
    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    let rows = b.pool.store.nodes().await.unwrap();
    assert_eq!(rows[1].state, "draining");
    assert!(rows[1].heartbeat_age <= 1, "heartbeat stopped: {}s", rows[1].heartbeat_age);

    nodes.cli(&["cluster", "undrain", "mac-b"]).unwrap();
    b.pool.acquire(&alice, Platform::Ios, None).await.unwrap();
    let err = nodes.cli(&["cluster", "drain", "mac-z"]).unwrap_err();
    assert!(err.contains(r#"no node "mac-z""#), "{err}");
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
    let lease = env.pool.acquire(&alice, Platform::Ios, None).await.unwrap();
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
    assert!(parse("device", files.clone()).unwrap_err().contains("only for a node with cluster.role \"control\""));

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
