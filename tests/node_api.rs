//! The node API: mutual TLS with the cluster CA, the deny list and the version header, against a
//! node in this process.

mod common;

use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;

use common::*;
use seiji::ca;
use seiji::config::NodeApi;
use seiji::node_api::{Client, HEADER, VERSION};
use seiji::store::now;

/// A client with `api`'s identity but no version header of its own.
fn bare_client(api: &NodeApi) -> reqwest::Client {
    let mut pem = std::fs::read(&api.cert_file).unwrap();
    pem.extend(std::fs::read(&api.key_file).unwrap());
    reqwest::Client::builder()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(&api.ca_file).unwrap()).unwrap())
        .identity(reqwest::Identity::from_pem(&pem).unwrap())
        .build()
        .unwrap()
}

#[tokio::test]
async fn only_nodes_of_the_cluster_ca_that_are_not_revoked_get_through() {
    let dir = tempfile::tempdir().unwrap();
    let cluster = ca::init(&dir.path().join("ca")).unwrap();
    let other = ca::init(&dir.path().join("other-ca")).unwrap();
    let root = &cluster.root_cert;
    let (server, _) = node_cert(&cluster, root, dir.path(), "mac-a", &["127.0.0.1"]);
    let (peer, _) = node_cert(&cluster, root, dir.path(), "linux-a", &[]);
    let (revoked, revoked_serial) = node_cert(&cluster, root, dir.path(), "old-mac", &[]);
    let (stranger, _) = node_cert(&other, root, &dir.path().join("other-ca"), "linux-a", &[]);

    let api =
        json!({ "listen": "127.0.0.1:0", "caFile": root, "certFile": server.cert_file, "keyFile": server.key_file });
    let nodes = start_nodes(vec![
        (json!({ "cluster": { "nodeId": "mac-a", "nodeApi": api } }), FakeDevices::default()),
        (json!({ "cluster": { "nodeId": "mac-b", "nodeApi": null } }), FakeDevices::default()),
    ])
    .await;
    assert!(nodes.nodes[1].node_api.is_none(), "without cluster.nodeApi a node serves no node API");
    let addr = nodes.nodes[0].node_api.unwrap().to_string();
    let url = format!("https://{addr}/node/v1/ping");

    // A node of the cluster: the answer names both ends.
    let ping = Client::new(&peer).unwrap().ping("mac-a", &addr).await.unwrap();
    assert_eq!(
        (ping.node.as_str(), ping.version.as_str(), ping.peer.as_str()),
        ("mac-a", env!("CARGO_PKG_VERSION"), "linux-a")
    );

    // No client certificate.
    let anonymous = reqwest::Client::builder()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(root).unwrap()).unwrap())
        .build()
        .unwrap();
    assert!(anonymous.get(&url).header(HEADER, VERSION).send().await.is_err());

    // A certificate from another CA, with the same node id.
    assert!(Client::new(&stranger).unwrap().ping("mac-a", &addr).await.is_err());

    // A revoked certificate: refused once the node has read the deny list again.
    Client::new(&revoked).unwrap().ping("mac-a", &addr).await.unwrap();
    let store = &nodes.nodes[0].pool.store;
    assert!(store.revoke_cert(&revoked_serial, "old-mac", now()).await.unwrap());
    assert!(!store.revoke_cert(&revoked_serial, "old-mac", now()).await.unwrap(), "revoked once");
    assert_eq!(store.revoked_certs().await.unwrap()[0].node_id, "old-mac");
    let until = Instant::now() + DENY_LIST_REFRESH * 20;
    while Client::new(&revoked).unwrap().ping("mac-a", &addr).await.is_ok() {
        assert!(Instant::now() < until, "a revoked certificate still gets through");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(DENY_LIST_REFRESH * 2).await;
    assert!(Client::new(&revoked).unwrap().ping("mac-a", &addr).await.is_err());
    assert_eq!(Client::new(&peer).unwrap().ping("mac-a", &addr).await.unwrap().peer, "linux-a");

    // The version header: missing or another version is a 400 that still says which it speaks.
    let bare = bare_client(&peer);
    let res = bare.get(&url).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(res.headers()[HEADER], VERSION);
    assert!(res.text().await.unwrap().contains("missing the seiji-node-api header"));
    let res = bare.get(&url).header(HEADER, "2").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(res.text().await.unwrap().contains("node API version \"2\" is not supported"));
    let res = bare.get(&url).header(HEADER, VERSION).send().await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[HEADER], VERSION);
}

#[tokio::test]
async fn only_active_or_draining_nodes_act_on_leases() {
    let dir = tempfile::tempdir().unwrap();
    let cluster = ca::init(&dir.path().join("ca")).unwrap();
    let root = &cluster.root_cert;
    let (server, _) = node_cert(&cluster, root, dir.path(), "mac-a", &["127.0.0.1"]);
    let api =
        json!({ "listen": "127.0.0.1:0", "caFile": root, "certFile": server.cert_file, "keyFile": server.key_file });
    let nodes =
        start_nodes(vec![(json!({ "cluster": { "nodeId": "mac-a", "nodeApi": api } }), FakeDevices::default())]).await;
    let a = &nodes.nodes[0];
    let addr = a.node_api.unwrap().to_string();
    let store = &a.pool.store;
    let alice = store.add_user("alice", None, QUOTA, 3).await.unwrap().0;
    for id in ["mac-b", "mac-p", "mac-r"] {
        let beat = seiji::cluster::Beat {
            id: id.into(),
            advertise: vec![],
            public_url: String::new(),
            capabilities: Default::default(),
            commit: "c".into(),
            started_at: 0,
        };
        store.heartbeat(&beat).await.unwrap();
    }
    // As enrollment with an approval token and `seiji cluster remove` leave them.
    nodes.db.exec("UPDATE nodes SET state = 'pending' WHERE id = 'mac-p'", json!([])).await;
    nodes.db.exec("UPDATE nodes SET state = 'removed' WHERE id = 'mac-r'", json!([])).await;

    let boot = json!({ "user_id": alice.id, "platform": "ios", "model": "iphone-16" });
    let screenshot = json!({ "user_id": alice.id, "op": { "op": "screenshot" } });
    let post = |node: &str, path: &str, body: &serde_json::Value| {
        let (peer, _) = node_cert(&cluster, root, dir.path(), node, &[]);
        bare_client(&peer)
            .post(format!("https://{addr}/node/v1/leases/{path}"))
            .header(HEADER, VERSION)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
    };
    // A pending, a removed and an unknown node hold valid certificates, yet boot nothing and
    // reach no lease; they may still ping.
    for (node, state) in [("mac-p", "pending"), ("mac-r", "removed"), ("mac-z", "not in the cluster")] {
        for (path, body) in [("l_00000000000a/boot", &boot), ("l_00000000000a/call", &screenshot)] {
            let res = post(node, path, body).await.unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{node} {path}");
            let text = res.text().await.unwrap();
            assert!(text.contains(&format!("node \"{node}\" is {state}")), "{text}");
        }
    }
    assert_eq!(a.fake.created.load(std::sync::atomic::Ordering::SeqCst), 0);
    let (pending, _) = node_cert(&cluster, root, dir.path(), "mac-p", &[]);
    assert_eq!(Client::new(&pending).unwrap().ping("mac-a", &addr).await.unwrap().peer, "mac-p");

    // An active node boots a lease on mac-a and calls it.
    let res = post("mac-b", "l_00000000000b/boot", &boot).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let answer: serde_json::Value = serde_json::from_str(&res.text().await.unwrap()).unwrap();
    assert_eq!(answer["ok"]["lease_id"], "l_00000000000b", "{answer}");
    assert_eq!(a.fake.created.load(std::sync::atomic::Ordering::SeqCst), 1);
    let res = post("mac-b", "l_00000000000b/call", &screenshot).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Approval counts at the next request.
    nodes.cli(&["cluster", "approve", "mac-p"]).unwrap();
    let res = post("mac-p", "l_00000000000b/call", &screenshot).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // A certificate revoked while its connection is open: the next lease request on that
    // connection is refused, though the node id is still active (as after a rejoin).
    let (b_api, b_serial) = node_cert(&cluster, root, dir.path(), "mac-b", &[]);
    let open = bare_client(&b_api);
    let call = || {
        open.post(format!("https://{addr}/node/v1/leases/l_00000000000b/call"))
            .header(HEADER, VERSION)
            .header("content-type", "application/json")
            .body(screenshot.to_string())
            .send()
    };
    assert_eq!(call().await.unwrap().status(), StatusCode::OK);
    store.revoke_cert(&b_serial, "mac-b", now()).await.unwrap();
    tokio::time::sleep(DENY_LIST_REFRESH * 3).await;
    let res = call().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.text().await.unwrap().contains("is revoked"));

    // The client end: a node answers only for itself.
    let err = Client::new(&pending).unwrap().ping("mac-b", &addr).await.unwrap_err();
    assert!(format!("{err:#}").contains(r#"not node "mac-b""#), "{err:#}");
}

#[tokio::test]
async fn a_node_never_calls_a_peer_whose_certificate_is_revoked() {
    let nodes = start_nodes(vec![
        (json!({ "cluster": { "nodeId": "mac-a" } }), FakeDevices::default()),
        (json!({ "cluster": { "nodeId": "mac-b", "labels": { "site": "lab" } } }), FakeDevices::default()),
    ])
    .await;
    let (a, b) = (&nodes.nodes[0], &nodes.nodes[1]);
    let roomy = seiji::config::Quota { max_concurrent: 3, ..QUOTA };
    let alice = a.pool.store.add_user("alice", None, roomy, 3).await.unwrap().0;
    let lab: std::collections::BTreeMap<String, String> = [("site".to_string(), "lab".to_string())].into();
    let ios = seiji::config::Platform::Ios;
    assert_eq!(a.pool.acquire(&alice, ios, None, &lab).await.unwrap().node, "mac-b");

    // mac-b's certificate goes on the deny list: mac-a, its client, refuses to talk to it.
    let cert = std::fs::read_to_string(&b.pool.config.node().node_api.as_ref().unwrap().cert_file).unwrap();
    let leaf: rustls::pki_types::CertificateDer =
        rustls::pki_types::pem::PemObject::from_pem_slice(cert.as_bytes()).unwrap();
    let serial = ca::peer_identity(&leaf).unwrap().serial;
    a.pool.store.revoke_cert(&serial, "mac-b", now()).await.unwrap();
    tokio::time::sleep(DENY_LIST_REFRESH * 3).await;
    let err = a.pool.acquire(&alice, ios, None, &lab).await.unwrap_err();
    assert!(format!("{err:#}").contains("mac-b"), "{err:#}");
    assert_eq!(b.fake.created.load(std::sync::atomic::Ordering::SeqCst), 1, "no boot on the revoked node");
}
