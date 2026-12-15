//! Joining a cluster, against a control node in this process: join tokens, the enrollment
//! endpoint and its pinned root CA and control node, the node API accepting the new
//! certificate, the hosts a node may claim, approval and admission, renewal and removal.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;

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

/// The address of node `n` of a test: its own host, so no two nodes claim one.
fn at(n: u8) -> Vec<String> {
    vec![format!("10.9.0.{n}:4781")]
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

/// A client without a certificate that trusts `root`.
fn anonymous(root: &Path) -> reqwest::Client {
    reqwest::Client::builder()
        .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(root).unwrap()).unwrap())
        .build()
        .unwrap()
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
    assert_eq!(
        new.command,
        format!("sudo seiji node join https://127.0.0.1:0 --control control-a --ca {pin} --token -")
    );
    assert!(!new.command.contains(&new.token), "the token is never on the command line");
    let host = HostFacts { os: "linux test".into(), arch: "aarch64".into(), ..HostFacts::default() };
    let unused = || async { admin::join_tokens(store).await.unwrap().tokens[0].uses_left == 1 };

    // Another root's pin, or another node than the control node: refused at the TLS handshake,
    // so the token is never sent.
    let other_pin = ca::pin(&std::fs::read_to_string(&other_ca.root_cert).unwrap()).unwrap();
    assert!(join::enroll(&url, "control-a", &new.token, &other_pin, "mac-b", &at(2), &host).await.is_err());
    let err = join::enroll(&url, "control-b", &new.token, &pin, "mac-b", &at(2), &host).await.err().unwrap();
    assert!(format!("{err:#}").contains(r#"names node "control-a", not the control node "control-b""#), "{err:#}");
    assert!(unused().await, "the token was not used");

    // The right pin and control node: a certificate, the root, the catalog, the peers, and what
    // an active node needs to join the store.
    let e: Enrollment = join::enroll(&url, "control-a", &new.token, &pin, "mac-b", &at(2), &host).await.unwrap();
    assert_eq!((e.node_id.as_str(), e.role, e.state.as_str()), ("mac-b", Role::Device, "active"));
    assert_eq!(e.labels["site"], "lab");
    assert_eq!(e.root_ca_pem, std::fs::read_to_string(root).unwrap());
    assert!(e.key_pem.contains("PRIVATE KEY"));
    assert!(e.peers.iter().any(|p| p.id == "control-a" && p.role == Role::Control));
    assert_eq!(e.models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["iphone-16"]);
    let admission = e.admission.as_ref().expect("an active node gets its admission");
    assert!(admission.voter);
    assert_eq!(admission.raft_join.is_empty(), matches!(nodes.db, TestDb::Sqlite(_)));
    assert!(admission.users.iter().any(|u| u.name == "alice"));
    let row = store.nodes().await.unwrap().into_iter().find(|n| n.id == "mac-b").unwrap();
    assert_eq!(
        (row.state.as_str(), row.advertise.clone(), row.capabilities.host.os.as_str()),
        ("active", at(2), "linux test")
    );

    // Used once: the same token is refused; so is a token made up.
    let err = join::enroll(&url, "control-a", &new.token, &pin, "mac-c", &at(3), &host).await.err().unwrap();
    assert!(format!("{err:#}").contains("403 Forbidden: the join token is not valid"), "{err:#}");
    let guess = "sjn_000000000000_guess";
    let err = join::enroll(&url, "control-a", guess, &pin, "mac-c", &at(3), &host).await.err().unwrap();
    assert!(format!("{err:#}").contains("the join token is not valid"), "{err:#}");

    // The node API takes the new certificate.
    let b = node_files(dir.path(), root, "mac-b", &e.cert_pem, &e.key_pem);
    assert_eq!(Client::new(&b).unwrap().ping("control-a", &node_api).await.unwrap().peer, "mac-b");

    // Without a certificate only the enrollment endpoint answers: on its own listener, which
    // serves nothing else; the node API refuses the handshake, for every route.
    let anonymous = anonymous(root);
    let send = |method: reqwest::Method, url: String| anonymous.request(method, url).header(HEADER, VERSION).send();
    let res = send(reqwest::Method::POST, format!("{url}/node/v1/enroll")).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST, "the enrollment endpoint answers without a certificate");
    for (method, path) in [
        (reqwest::Method::GET, "/node/v1/ping"),
        (reqwest::Method::POST, "/node/v1/renew"),
        (reqwest::Method::GET, "/node/v1/admission"),
    ] {
        assert_eq!(send(method.clone(), format!("{url}{path}")).await.unwrap().status(), StatusCode::NOT_FOUND);
        assert!(send(method, format!("https://{node_api}{path}")).await.is_err(), "{path} without a certificate");
    }
    assert!(send(reqwest::Method::POST, format!("https://{node_api}/node/v1/enroll")).await.is_err());

    // Renewal over the node API: a later expiry, the same node.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let again = ca::node_request("mac-b").unwrap();
    let renew = RenewRequest { csr_pem: again.csr_pem };
    let renewed = Client::new(&b).unwrap().renew("control-a", &node_api, &renew).await.unwrap();
    assert!(renewed.not_after > e.not_after);
    let b2 = node_files(&dir.path().join("ca"), root, "mac-b", &renewed.cert_pem, &again.key_pem);
    assert_eq!(Client::new(&b2).unwrap().ping("control-a", &node_api).await.unwrap().peer, "mac-b");

    // The control node renews its own certificate, and its node API serves it without a restart.
    let api = config.node().node_api.clone().unwrap();
    let before = serial(&std::fs::read_to_string(&api.cert_file).unwrap());
    assert_eq!(served_serial(&b, &node_api).await, before);
    join::renew_now(&control.pool).await.unwrap();
    let after = serial(&std::fs::read_to_string(&api.cert_file).unwrap());
    assert_ne!(after, before);
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&api.key_file).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
    assert!(!api.key_file.with_file_name("control-a-key.pem.next").exists());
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
    while Client::new(&b).unwrap().ping("control-a", &node_api).await.is_ok()
        || Client::new(&b2).unwrap().ping("control-a", &node_api).await.is_ok()
    {
        assert!(Instant::now() < until, "a removed node still gets through");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let state = store.nodes().await.unwrap().into_iter().find(|n| n.id == "mac-b").map(|n| n.state).unwrap();
    assert_eq!(state, "removed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_needs_approval_waits_as_pending_without_store_access() {
    let dir = tempfile::tempdir().unwrap();
    let (control, ca_files) = control_node(dir.path());
    let nodes = start_nodes(vec![(control, FakeDevices::default())]).await;
    let control = &nodes.nodes[0];
    let store = &control.pool.store;
    let root = &ca_files.root_cert;
    let url = format!("https://127.0.0.1:{}", control.enroll.unwrap().port());
    let node_api = control.node_api.unwrap().to_string();
    store.add_user("alice", None, QUOTA, 3).await.unwrap();

    let out =
        nodes.cli(&["cluster", "token", "create", "--approve", "--replica", "--labels", "site=lab,gpu=no"]).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert!(lines[0].contains("role device, replica, labels gpu=no,site=lab, 1 use(s), needs approval"), "{out}");
    let words: Vec<&str> = lines[2].trim().split(' ').collect();
    assert_eq!(&words[..4], ["sudo", "seiji", "node", "join"], "{out}");
    assert_eq!(&words[words.len() - 2..], ["--token", "-"], "{out}");
    let pin = words[words.len() - 3];
    assert_eq!(pin, ca::pin(&std::fs::read_to_string(root).unwrap()).unwrap());
    let token = lines[3].strip_prefix("token (shown once): ").unwrap();
    assert!(!lines[2].contains(token), "{out}");
    let list = nodes.cli(&["cluster", "token", "list"]).unwrap();
    assert!(list.contains(seiji::store::join_token_id_of(token)) && !list.contains(token), "{list}");

    // Pending: a certificate, but nothing that lets the node join the store.
    let e = join::enroll(&url, "control-a", token, pin, "mac-c", &at(3), &HostFacts::default()).await.unwrap();
    assert_eq!(e.state, "pending");
    assert!(e.admission.is_none(), "a pending node gets no Raft join list, voter flag or users");
    let c = node_files(dir.path(), root, "mac-c", &e.cert_pem, &e.key_pem);
    let err = Client::new(&c).unwrap().admission("control-a", &node_api).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("409 Conflict") && text.contains(r#"node \"mac-c\" is pending"#), "{text}");
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(table.lines().any(|l| l.starts_with("mac-c") && l.contains(" pending ")), "{table}");
    let err = nodes.cli(&["cluster", "undrain", "mac-c"]).unwrap_err();
    assert!(err.contains("node mac-c is pending"), "{err}");

    // Approved: the node reads its admission over the node API.
    assert!(nodes.cli(&["cluster", "approve", "mac-c"]).unwrap().starts_with("node mac-c is approved"));
    let admission = Client::new(&c).unwrap().admission("control-a", &node_api).await.unwrap();
    assert!(!admission.voter, "the token made a replica");
    assert_eq!(admission.raft_join.is_empty(), matches!(nodes.db, TestDb::Sqlite(_)));
    assert!(admission.users.iter().any(|u| u.name == "alice"));
    let err = nodes.cli(&["cluster", "approve", "mac-c"]).unwrap_err();
    assert!(err.contains("node mac-c is active, not pending"), "{err}");

    // A revoked token lets no host join.
    let out = nodes.cli(&["cluster", "token", "create", "--uses", "3"]).unwrap();
    let token = out.lines().nth(3).unwrap().rsplit(' ').next().unwrap().to_string();
    assert!(nodes.cli(&["cluster", "token", "revoke", &token]).unwrap().contains("revoked"));
    let err = join::enroll(&url, "control-a", &token, pin, "mac-d", &at(4), &HostFacts::default()).await.err().unwrap();
    assert!(format!("{err:#}").contains("the join token is not valid"), "{err:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_enrollment_endpoint_checks_the_token_first_and_names_only_free_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let (control, ca_files) = control_node(dir.path());
    let nodes = start_nodes(vec![(control, FakeDevices::default())]).await;
    let control = &nodes.nodes[0];
    let (store, config) = (&control.pool.store, &control.pool.config);
    let root = &ca_files.root_cert;
    let pin = ca::pin(&std::fs::read_to_string(root).unwrap()).unwrap();
    let url = format!("https://127.0.0.1:{}", control.enroll.unwrap().port());
    let host = HostFacts::default();
    let new = admin::create_join_token(config, store, "test", &TokenRequest { uses: 5, ..TokenRequest::default() })
        .await
        .unwrap();
    let uses_left = || async { admin::join_tokens(store).await.unwrap().tokens[0].uses_left };

    // A bad token is refused before the request is even looked at.
    let body = json!({ "token": "sjn_000000000000_guess", "node_id": "x", "csr_pem": "not a CSR", "advertise": [] });
    let res = anonymous(root)
        .post(format!("{url}/node/v1/enroll"))
        .header(HEADER, VERSION)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // No wildcard, no host or name of another node, nor the enrollment endpoint's host.
    let enroll = |node: &'static str, advertise: Vec<String>| {
        let (url, token, pin, host) = (url.clone(), new.token.clone(), pin.clone(), host.clone());
        async move { join::enroll(&url, "control-a", &token, &pin, node, &advertise, &host).await }
    };
    let err = enroll("mac-w", vec!["*.example.com:4781".into()]).await.err().unwrap();
    assert!(format!("{err:#}").contains("400 Bad Request: advertise: \"*.example.com\""), "{err:#}");
    let err = enroll("mac-w", vec!["127.0.0.1:4781".into()]).await.err().unwrap();
    assert!(format!("{err:#}").contains("is the enrollment endpoint's host"), "{err:#}");
    enroll("mac-b", at(2)).await.unwrap();
    enroll("mac-x", vec!["mac-y:4781".into()]).await.unwrap();
    for (node, advertise) in [
        ("mac-d", at(2)),
        ("mac-d", vec!["CONTROL-A:4781".into()]),
        ("mac-d", vec!["mac-b:4781".into()]),
        ("mac-y", at(7)),
    ] {
        let err = enroll(node, advertise.clone()).await.err().unwrap();
        let text = format!("{err:#}");
        assert!(
            text.contains("409 Conflict") && text.contains("another node's id or one of its hosts"),
            "{advertise:?}: {text}"
        );
    }
    assert_eq!(uses_left().await, 3, "refusals leave the token's uses");

    // A failure of the node tells the caller nothing about it.
    std::fs::rename(&ca_files.enrollment_key, dir.path().join("moved-key.pem")).unwrap();
    let err = enroll("mac-f", at(6)).await.err().unwrap();
    let text = format!("{err:#}");
    assert!(text.contains("500 Internal Server Error: the node failed; its log says why"), "{text}");
    assert!(!text.contains("enrollment-ca-key"), "{text}");
    assert_eq!(uses_left().await, 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_renewal_that_stopped_between_its_files_is_finished_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let ca_files = ca::init(&dir.path().join("ca")).unwrap();
    let (api, _) = node_cert(&ca_files, &ca_files.root_cert, dir.path(), "mac-k", &["127.0.0.1"]);
    let next = api.key_file.with_file_name("mac-k-key.pem.next");
    let old_key = std::fs::read_to_string(&api.key_file).unwrap();

    // Stopped before the certificate: the new key goes, the old pair stays.
    std::fs::write(&next, ca::node_request("mac-k").unwrap().key_pem).unwrap();
    join::finish_key_swap(&api).unwrap();
    assert!(!next.exists());
    assert_eq!(std::fs::read_to_string(&api.key_file).unwrap(), old_key);
    Client::new(&api).unwrap();

    // Stopped after the certificate: its key takes the key file's place.
    let (newer, _) = node_cert(&ca_files, &ca_files.root_cert, &dir.path().join("ca"), "mac-k", &["127.0.0.1"]);
    std::fs::copy(&newer.cert_file, &api.cert_file).unwrap();
    std::fs::copy(&newer.key_file, &next).unwrap();
    assert!(Client::new(&api).is_err(), "the new certificate and the old key do not match");
    join::finish_key_swap(&api).unwrap();
    assert!(!next.exists());
    assert_eq!(std::fs::read_to_string(&api.key_file).unwrap(), std::fs::read_to_string(&newer.key_file).unwrap());
    Client::new(&api).unwrap();
}
