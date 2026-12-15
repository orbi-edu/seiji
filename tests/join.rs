//! Joining a cluster, against a control node in this process: join tokens, the enrollment
//! endpoint and its pinned root CA, the node API accepting the new certificate, approval,
//! renewal and removal.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::StatusCode;

use common::*;
use seiji::admin::{self, TokenRequest};
use seiji::ca;
use seiji::cluster::{CatalogModel, HostFacts, ModelSpec};
use seiji::config::{IosModel, NodeApi, Role};
use seiji::join::{self, Enrollment, RenewRequest};
use seiji::node_api::{Client, HEADER, VERSION};

/// Writes an enrolled node's key and certificate into `dir` and returns its node API files.
fn node_files(dir: &Path, root: &Path, node: &str, cert_pem: &str, key_pem: &str) -> NodeApi {
    let (cert_file, key_file) = (dir.join(format!("{node}.pem")), dir.join(format!("{node}-key.pem")));
    std::fs::write(&cert_file, cert_pem).unwrap();
    std::fs::write(&key_file, key_pem).unwrap();
    NodeApi { listen: "127.0.0.1:0".into(), ca_file: root.to_path_buf(), cert_file, key_file }
}

fn serial(cert_pem: &str) -> String {
    use rustls::pki_types::{CertificateDer, pem::PemObject};
    ca::peer_identity(&CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap()).unwrap().serial
}

fn advertise() -> Vec<String> {
    vec!["127.0.0.1:4781".into()]
}

/// The serial of the certificate the node API at `addr` shows, asked with `api`'s identity.
async fn served_serial(api: &NodeApi, addr: &str) -> String {
    let mut pem = std::fs::read(&api.cert_file).unwrap();
    pem.extend(std::fs::read(&api.key_file).unwrap());
    let client = reqwest::Client::builder()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(&api.ca_file).unwrap()).unwrap())
        .identity(reqwest::Identity::from_pem(&pem).unwrap())
        .tls_info(true)
        .build()
        .unwrap();
    let res = client.get(format!("https://{addr}/node/v1/ping")).header(HEADER, VERSION).send().await.unwrap();
    let info = res.extensions().get::<reqwest::tls::TlsInfo>().unwrap();
    let der = rustls::pki_types::CertificateDer::from(info.peer_certificate().unwrap().to_vec());
    ca::peer_identity(&der).unwrap().serial
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_joins_with_a_token_and_the_pinned_root_and_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let (control, ca_files) = control_node(dir.path());
    let other_ca = ca::init(&dir.path().join("other-ca")).unwrap();
    let nodes = start_nodes(vec![(control, FakeDevices::default())]).await;
    let control = &nodes.nodes[0];
    let (store, config) = (&control.pool.store, &control.pool.config);
    let root = &ca_files.root_cert;
    let pin = ca::pin(&std::fs::read_to_string(root).unwrap()).unwrap();
    let url = format!("https://127.0.0.1:{}", control.enroll.unwrap().port());
    let node_api = control.node_api.unwrap().to_string();
    store.add_user("alice", None, QUOTA, 3).await.unwrap();
    let iphone = IosModel { device_type: "iPhone-16".into(), runtime: "iOS-18".into() };
    store.set_models(&[CatalogModel { name: "iphone-16".into(), spec: ModelSpec::Ios(iphone) }]).await.unwrap();

    let req = TokenRequest { labels: [("site".into(), "lab".into())].into(), ..TokenRequest::default() };
    let new = admin::create_join_token(config, store, "test", &req).await.unwrap();
    assert_eq!(new.command, format!("sudo seiji node join https://127.0.0.1:0 --token {} --ca {pin}", new.token));
    let host = HostFacts { os: "linux test".into(), arch: "aarch64".into(), ..HostFacts::default() };

    // Another root's pin: refused at the TLS handshake, so the token is never sent.
    let other_pin = ca::pin(&std::fs::read_to_string(&other_ca.root_cert).unwrap()).unwrap();
    assert!(join::enroll(&url, &new.token, &other_pin, "mac-b", &advertise(), &host).await.is_err());
    assert_eq!(admin::join_tokens(store).await.unwrap().tokens[0].uses_left, 1, "the token was not used");

    // The right pin: a certificate, the root, the catalog, the users and the peers.
    let e: Enrollment = join::enroll(&url, &new.token, &pin, "mac-b", &advertise(), &host).await.unwrap();
    assert_eq!((e.node_id.as_str(), e.role, e.voter, e.state.as_str()), ("mac-b", Role::Device, true, "active"));
    assert_eq!(e.labels["site"], "lab");
    assert_eq!(e.root_ca_pem, std::fs::read_to_string(root).unwrap());
    assert!(e.key_pem.contains("PRIVATE KEY"));
    assert_eq!(e.raft_join.is_empty(), matches!(nodes.db, TestDb::Sqlite(_)));
    assert!(e.peers.iter().any(|p| p.id == "control-a" && p.role == Role::Control));
    assert_eq!(e.models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["iphone-16"]);
    assert!(e.users.iter().any(|u| u.name == "alice"));
    let row = store.nodes().await.unwrap().into_iter().find(|n| n.id == "mac-b").unwrap();
    assert_eq!(
        (row.state.as_str(), row.advertise.clone(), row.capabilities.host.os.as_str()),
        ("active", advertise(), "linux test")
    );

    // Used once: the same token is refused; so is a token made up.
    let err = join::enroll(&url, &new.token, &pin, "mac-c", &advertise(), &host).await.err().unwrap();
    assert!(format!("{err:#}").contains("403 Forbidden: the join token is not valid"), "{err:#}");
    let err = join::enroll(&url, "sjn_000000000000_guess", &pin, "mac-c", &advertise(), &host).await.err().unwrap();
    assert!(format!("{err:#}").contains("the join token is not valid"), "{err:#}");

    // The node API takes the new certificate.
    let b = node_files(dir.path(), root, "mac-b", &e.cert_pem, &e.key_pem);
    assert_eq!(Client::new(&b).unwrap().ping(&node_api).await.unwrap().peer, "mac-b");

    // Without a certificate only the enrollment endpoint answers: on its own listener, which
    // serves nothing else; the node API refuses the handshake, for every route.
    let anonymous = reqwest::Client::builder()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(root).unwrap()).unwrap())
        .build()
        .unwrap();
    let send = |method: reqwest::Method, url: String| anonymous.request(method, url).header(HEADER, VERSION).send();
    let res = send(reqwest::Method::POST, format!("{url}/node/v1/enroll")).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "the enrollment endpoint answers without a certificate");
    for (method, path) in [(reqwest::Method::GET, "/node/v1/ping"), (reqwest::Method::POST, "/node/v1/renew")] {
        assert_eq!(send(method.clone(), format!("{url}{path}")).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert!(send(method, format!("https://{node_api}{path}")).await.is_err(), "{path} without a certificate");
    }
    assert!(send(reqwest::Method::POST, format!("https://{node_api}/node/v1/enroll")).await.is_err());

    // Renewal over the node API: a later expiry, the same node.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let again = ca::node_request("mac-b").unwrap();
    let renewed = Client::new(&b).unwrap().renew(&node_api, &RenewRequest { csr_pem: again.csr_pem }).await.unwrap();
    assert!(renewed.not_after > e.not_after);
    let b2 = node_files(&dir.path().join("ca"), root, "mac-b", &renewed.cert_pem, &again.key_pem);
    assert_eq!(Client::new(&b2).unwrap().ping(&node_api).await.unwrap().peer, "mac-b");

    // The control node renews its own certificate, and its node API serves it without a restart.
    let api = config.node().node_api.clone().unwrap();
    let before = serial(&std::fs::read_to_string(&api.cert_file).unwrap());
    assert_eq!(served_serial(&b, &node_api).await, before);
    join::renew_now(&control.pool).await.unwrap();
    let after = serial(&std::fs::read_to_string(&api.cert_file).unwrap());
    assert_ne!(after, before);
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&api.key_file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    let until = Instant::now() + DENY_LIST_REFRESH * 20;
    while served_serial(&b, &node_api).await != after {
        assert!(Instant::now() < until, "the node API still serves the old certificate");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Removal revokes both certificates of mac-b: its next handshakes fail.
    let out = nodes.cli(&["cluster", "remove", "mac-b"]).unwrap();
    assert!(out.starts_with("node mac-b removed: 2 certificate(s) revoked"), "{out}");
    let revoked: Vec<String> = store.revoked_certs().await.unwrap().into_iter().map(|r| r.serial).collect();
    assert!(revoked.contains(&serial(&e.cert_pem)) && revoked.contains(&serial(&renewed.cert_pem)), "{revoked:?}");
    let until = Instant::now() + DENY_LIST_REFRESH * 20;
    while Client::new(&b).unwrap().ping(&node_api).await.is_ok()
        || Client::new(&b2).unwrap().ping(&node_api).await.is_ok()
    {
        assert!(Instant::now() < until, "a removed node still gets through");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let state = |id: &'static str| async move {
        store.nodes().await.unwrap().into_iter().find(|n| n.id == id).map(|n| n.state).unwrap()
    };
    assert_eq!(state("mac-b").await, "removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_needs_approval_waits_as_pending() {
    let dir = tempfile::tempdir().unwrap();
    let (control, ca_files) = control_node(dir.path());
    let nodes = start_nodes(vec![(control, FakeDevices::default())]).await;
    let control = &nodes.nodes[0];
    let store = &control.pool.store;
    let url = format!("https://127.0.0.1:{}", control.enroll.unwrap().port());

    let out =
        nodes.cli(&["cluster", "token", "create", "--approve", "--replica", "--labels", "site=lab,gpu=no"]).unwrap();
    let mut lines = out.lines();
    let summary = lines.next().unwrap();
    assert!(summary.contains("role device, replica, labels gpu=no,site=lab, 1 use(s), needs approval"), "{out}");
    let command = lines.nth(1).unwrap().trim();
    let words: Vec<&str> = command.split(' ').collect();
    assert_eq!(&words[..4], ["sudo", "seiji", "node", "join"], "{out}");
    let (token, pin) = (words[words.len() - 3], words[words.len() - 1]);
    assert_eq!(pin, ca::pin(&std::fs::read_to_string(&ca_files.root_cert).unwrap()).unwrap());
    let list = nodes.cli(&["cluster", "token", "list"]).unwrap();
    assert!(list.contains(seiji::store::join_token_id_of(token)) && !list.contains(token), "{list}");

    let e = join::enroll(&url, token, pin, "mac-c", &advertise(), &HostFacts::default()).await.unwrap();
    assert_eq!((e.state.as_str(), e.voter), ("pending", false));
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(table.lines().any(|l| l.starts_with("mac-c") && l.contains(" pending ")), "{table}");
    let err = nodes.cli(&["cluster", "undrain", "mac-c"]).unwrap_err();
    assert!(err.contains("node mac-c is pending"), "{err}");

    assert!(nodes.cli(&["cluster", "approve", "mac-c"]).unwrap().starts_with("node mac-c is approved"));
    assert_eq!(store.nodes().await.unwrap().into_iter().find(|n| n.id == "mac-c").unwrap().state, "active");
    let err = nodes.cli(&["cluster", "approve", "mac-c"]).unwrap_err();
    assert!(err.contains("node mac-c is active, not pending"), "{err}");

    // A revoked token lets no host join.
    let out = nodes.cli(&["cluster", "token", "create", "--uses", "3"]).unwrap();
    let token = out.lines().nth(2).unwrap().split(' ').rev().nth(2).unwrap().to_string();
    assert!(nodes.cli(&["cluster", "token", "revoke", &token]).unwrap().contains("revoked"));
    let err = join::enroll(&url, &token, pin, "mac-d", &advertise(), &HostFacts::default()).await.err().unwrap();
    assert!(format!("{err:#}").contains("the join token is not valid"), "{err:#}");
}
