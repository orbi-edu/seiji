//! Joining a cluster, against a control node in this process: join tokens, the enrollment
//! endpoint and its pinned root CA and control node, the node API accepting the new
//! certificate, the hosts a node may claim, approval and admission, renewal and removal; and the
//! root commands of the hosts (`cluster init`, `node join`, `node leave`, `doctor --cluster`)
//! with fake services and accounts.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use common::*;
use seiji::admin::{self, TokenRequest};
use seiji::ca;
use seiji::cluster::{CatalogModel, HostFacts, ModelSpec};
use seiji::config::{Config, IosModel, NodeApi, Role};
use seiji::host::{self, HostOps, InitArgs, JoinArgs, Layout, LeaveArgs, Level, Network, RqlitePlan, Service};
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
    let ask = join::AdmissionRequest { store_csr_pem: ca::request_for(&e.store_key_pem, "mac-c").unwrap() };
    let err = Client::new(&c).unwrap().admission("control-a", &node_api, &ask).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("409 Conflict") && text.contains(r#"node \"mac-c\" is pending"#), "{text}");
    let table = nodes.cli(&["cluster", "nodes"]).unwrap();
    assert!(table.lines().any(|l| l.starts_with("mac-c") && l.contains(" pending ")), "{table}");
    let err = nodes.cli(&["cluster", "undrain", "mac-c"]).unwrap_err();
    assert!(err.contains("node mac-c is pending"), "{err}");

    // Approved: the node reads its admission over the node API.
    assert!(nodes.cli(&["cluster", "approve", "mac-c"]).unwrap().starts_with("node mac-c is approved"));
    let admission = Client::new(&c).unwrap().admission("control-a", &node_api, &ask).await.unwrap();
    assert!(!admission.voter, "the token made a replica");
    assert_eq!(admission.raft_join.is_empty(), matches!(nodes.db, TestDb::Sqlite(_)));
    assert!(admission.users.iter().any(|u| u.name == "alice"));
    let store_leaf = ca::first_cert(&admission.store_cert_pem).unwrap();
    assert_eq!(ca::peer_identity(&store_leaf).unwrap().node_id, "mac-c", "a store certificate, with the admission");
    assert!(!admission.store_ca_pem.is_empty());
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

// ---- the root commands: cluster init, node join, node leave, doctor --cluster ----

/// The host of a test node: its services, `rqlited` and accounts. The daemon runs in this
/// process (as the harness's nodes do); `rqlited` only with `SEIJI_TEST_STORE=rqlite`, else the
/// nodes share the SQLite file of one data directory; `seiji` children run as this account.
struct FakeOps {
    addresses: Vec<String>,
    base: std::path::PathBuf,
    said: Mutex<Vec<String>>,
    calls: Mutex<Vec<String>>,
    rqlited: Mutex<Vec<(std::process::Child, tempfile::TempDir)>>,
    daemon: Mutex<Option<(Arc<seiji::pool::Pool>, String, CancellationToken)>>,
}

impl FakeOps {
    fn new(base: &Path, addresses: &[&str]) -> Arc<Self> {
        Arc::new(FakeOps {
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            base: base.to_path_buf(),
            said: Mutex::default(),
            calls: Mutex::default(),
            rqlited: Mutex::default(),
            daemon: Mutex::default(),
        })
    }
    fn said(&self) -> Vec<String> {
        self.said.lock().unwrap().clone()
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn call(&self, what: &str) {
        self.calls.lock().unwrap().push(what.to_string());
    }
    /// The running daemon's pool and HTTP URL.
    fn daemon(&self) -> (Arc<seiji::pool::Pool>, String) {
        let daemon = self.daemon.lock().unwrap();
        let (pool, url, _) = daemon.as_ref().expect("the daemon runs");
        (pool.clone(), url.clone())
    }
}

impl Drop for FakeOps {
    fn drop(&mut self) {
        if let Some((_, _, stop)) = self.daemon.lock().unwrap().take() {
            stop.cancel();
        }
        for (mut child, _) in self.rqlited.lock().unwrap().drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn on_rqlite() -> bool {
    std::env::var("SEIJI_TEST_STORE").as_deref() == Ok("rqlite")
}

#[async_trait::async_trait]
impl HostOps for FakeOps {
    fn say(&self, line: &str) {
        self.said.lock().unwrap().push(line.to_string());
    }
    async fn discover(&self, _network: Network) -> anyhow::Result<Vec<String>> {
        Ok(self.addresses.clone())
    }
    fn daemon_owner(&self) -> anyhow::Result<Option<(u32, u32)>> {
        Ok(None)
    }
    async fn start_rqlited(&self, plan: &RqlitePlan) -> anyhow::Result<bool> {
        self.call("rqlited");
        if !on_rqlite() {
            return Ok(false);
        }
        let dir = tempfile::tempdir()?;
        let mut plan = plan.clone();
        plan.data_dir = dir.path().join("data");
        let log = std::fs::File::create(dir.path().join("rqlited.log"))?;
        let child = std::process::Command::new("rqlited")
            .args(plan.args())
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let log = dir.path().join("rqlited.log");
        self.rqlited.lock().unwrap().push((child, dir));
        let mut pem = std::fs::read(&plan.files.store_cert)?;
        pem.extend(std::fs::read(&plan.files.store_key)?);
        let client = reqwest::Client::builder()
            .tls_certs_only(reqwest::Certificate::from_pem_bundle(&std::fs::read(&plan.files.store_ca)?)?)
            .identity(reqwest::Identity::from_pem(&pem)?)
            .build()?;
        let url = plan.store_section()["url"].as_str().unwrap().to_string();
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let res = client.get(format!("{url}/readyz")).send().await;
            if res.is_ok_and(|r| r.status().is_success()) {
                return Ok(true);
            }
            if Instant::now() > until {
                anyhow::bail!("rqlited is not ready:\n{}", std::fs::read_to_string(&log).unwrap_or_default());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    async fn start_daemon(&self, config: &Path, _writable: &[std::path::PathBuf]) -> anyhow::Result<()> {
        self.call("daemon");
        let config: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(config)?)?;
        let stop = CancellationToken::new();
        let node = start_node(&config, &self.base, FakeDevices::default(), stop.clone(), None).await;
        *self.daemon.lock().unwrap() = Some((node.pool, node.url, stop));
        Ok(())
    }
    async fn stop(&self, service: Service) -> anyhow::Result<()> {
        self.call(&format!("stop {service:?}"));
        match service {
            Service::Daemon => {
                let daemon = self.daemon.lock().unwrap().take();
                if let Some((pool, _, stop)) = daemon {
                    stop.cancel();
                    pool.release_all("server_shutdown").await;
                }
            }
            Service::Rqlited => {
                for (mut child, _) in self.rqlited.lock().unwrap().drain(..) {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        Ok(())
    }
    fn provision(&self, os_user: &str) -> anyhow::Result<()> {
        self.call(&format!("provision {os_user}"));
        Ok(())
    }
    async fn as_daemon(&self, args: &[String]) -> anyhow::Result<String> {
        let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_seiji")).args(args).output().await?;
        if !out.status.success() {
            anyhow::bail!("seiji {}: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// A node's directories under `base/<name>` (root's, in a real host) and free loopback ports.
fn layout(base: &Path, name: &str) -> Layout {
    use std::os::unix::fs::DirBuilderExt;
    let etc = base.join(name);
    std::fs::DirBuilder::new().mode(0o700).create(&etc).unwrap();
    let free = free_port;
    Layout {
        config_file: etc.join("seiji.json"),
        cluster_dir: etc.join("cluster"),
        ca_dir: etc.join("ca"),
        data_dir: base.join("data"),
        bind: "127.0.0.1".into(),
        node_api_port: free(),
        enrollment_port: free(),
        rqlite_port: free(),
        raft_port: free(),
        poll: Duration::from_millis(100),
        heartbeat_wait: Duration::from_secs(30),
    }
}

/// The node API files that `node join` wrote for the node of `layout`.
fn node_files_of(layout: &Layout) -> NodeApi {
    let dir = &layout.cluster_dir;
    NodeApi {
        listen: String::new(),
        ca_file: dir.join("root-ca.pem"),
        cert_file: dir.join("node.pem"),
        key_file: dir.join("node-key.pem"),
    }
}

/// `seiji cluster init --role control` on `base/control`, node `control-a` at 127.0.0.1.
async fn init_control(base: &Path) -> (Arc<FakeOps>, Layout) {
    let ops = FakeOps::new(base, &["127.0.0.1"]);
    let layout = layout(base, "control");
    let args = InitArgs {
        role: Role::Control,
        node_id: Some("control-a".into()),
        network: Network::Auto,
        advertise: vec![],
        labels: Default::default(),
        admin: "admin".into(),
        ca: None,
        import: None,
        show_token: true,
    };
    host::init(&*ops, &layout, &args).await.unwrap();
    (ops, layout)
}

/// The config of a device host before it joins: one iOS model, two slots, the shared data.
fn device_host(layout: &Layout) {
    let config = json!({
        "dataDir": layout.data_dir,
        "seats": 10,
        "capacity": { "ios": 2, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "ios": { "models": { "iphone-16": { "deviceType": "iPhone-16", "runtime": "iOS-18" } }, "defaultModel": "iphone-16" }
    });
    std::fs::write(&layout.config_file, config.to_string()).unwrap();
}

fn cli(config: &Path, args: &[&str]) -> Result<String, String> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
        .args(args)
        .arg("--config")
        .arg(config)
        .output()
        .unwrap();
    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    if out.status.success() { Ok(text(out.stdout)) } else { Err(text(out.stderr)) }
}

/// `seiji cluster token create` on the control node: the join's arguments for node `node` at
/// `advertise`.
fn join_args(control: &Layout, flags: &[&str], node: &str, advertise: String) -> JoinArgs {
    let mut args = vec!["cluster", "token", "create"];
    args.extend(flags);
    let out = cli(&control.config_file, &args).unwrap();
    let lines: Vec<&str> = out.lines().collect();
    let words: Vec<&str> = lines[2].split_whitespace().collect();
    JoinArgs {
        url: words[4].into(),
        control: words[6].into(),
        token: lines[3].strip_prefix("token (shown once): ").unwrap().into(),
        ca_pin: words[8].into(),
        node_id: Some(node.into()),
        network: Network::Lan,
        advertise: vec![advertise],
        labels: [("site".to_string(), "lab".to_string())].into(),
    }
}

fn admin_token(ops: &FakeOps) -> String {
    ops.said().iter().find_map(|l| l.strip_prefix("token (shown once): ")).expect("the admin token").to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cluster_starts_with_init_and_a_host_joins_it_after_approval() {
    let dir = tempfile::tempdir().unwrap();
    let (control, lc) = init_control(dir.path()).await;
    let said = control.said();
    let admin = admin_token(&control);
    assert!(said.iter().any(|l| l.starts_with("ok   this node control-a: active")), "{said:#?}");
    let config = Config::load(&lc.config_file).unwrap();
    assert!(config.node().enrollment.is_some() && config.admin_users == ["admin"]);
    assert_eq!(config.store.kind == seiji::config::StoreKind::Rqlite, on_rqlite());
    // The root key stays in root's CA directory; the enrollment key is only the daemon's.
    assert!(lc.ca_dir.join(ca::ROOT_KEY).exists() && !lc.ca_dir.join(ca::ENROLLMENT_KEY).exists());
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&lc.cluster_dir), mode(&lc.cluster_dir.join("node-key.pem"))), (0o700, 0o600));
    let (pool, url) = control.daemon();
    let store = &pool.store;
    assert!(store.cert_expiries().await.unwrap().iter().any(|(id, _)| id == "control-a"), "its own certificate");

    // A token that needs approval: the host enrolls, then waits; nothing joins the store.
    let mac = FakeOps::new(dir.path(), &[]);
    let lm = layout(dir.path(), "mac-b");
    device_host(&lm);
    let args = join_args(&lc, &["--approve"], "mac-b", format!("localhost:{}", lm.node_api_port));
    let joining = {
        let (mac, lm) = (mac.clone(), lm.clone());
        tokio::spawn(async move { host::join(&*mac, &lm, &args).await })
    };
    let until = Instant::now() + Duration::from_secs(30);
    while !mac.said().iter().any(|l| l.contains("waits as pending")) {
        assert!(Instant::now() < until && !joining.is_finished(), "{:#?}", mac.said());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(store.node_state("mac-b").await.unwrap().as_deref(), Some("pending"));
    assert!(mac.calls().is_empty(), "a pending node starts nothing: {:?}", mac.calls());
    assert!(!lm.config_file.exists() || !std::fs::read_to_string(&lm.config_file).unwrap().contains("cluster"));
    // Its node certificate opens no store: rqlited trusts only the store CA, and a pending node
    // gets no store certificate.
    let b = node_files_of(&lm);
    let control_api = Config::load(&lc.config_file).unwrap().node().advertise[0].clone();
    let csr =
        ca::request_for(&std::fs::read_to_string(lm.cluster_dir.join("store-key.pem")).unwrap(), "mac-b").unwrap();
    let renew = RenewRequest { csr_pem: csr };
    let err = Client::new(&b).unwrap().store_cert("control-a", &control_api, &renew).await.unwrap_err();
    assert!(format!("{err:#}").contains(r#"409 Conflict: {"error":"node \"mac-b\" is pending"#), "{err:#}");
    if on_rqlite() {
        let control = Config::load(&lc.config_file).unwrap();
        let mut pem = std::fs::read(&b.cert_file).unwrap();
        pem.extend(std::fs::read(&b.key_file).unwrap());
        let with_node_cert = reqwest::Client::builder()
            .tls_certs_only(
                reqwest::Certificate::from_pem_bundle(&std::fs::read(control.store.ca_file.unwrap()).unwrap()).unwrap(),
            )
            .identity(reqwest::Identity::from_pem(&pem).unwrap())
            .build()
            .unwrap();
        let url = control.store.url.unwrap();
        let res = with_node_cert.post(format!("{url}/db/execute")).body(r#"[["DELETE FROM users"]]"#).send().await;
        assert!(res.is_err(), "rqlited took a node certificate: {:?}", res.map(|r| r.status()));
    }

    // Approved: it goes on, and the node runs, beats and takes a lease.
    cli(&lc.config_file, &["cluster", "approve", "mac-b"]).unwrap();
    joining.await.unwrap().unwrap();
    assert_eq!(mac.calls(), ["rqlited", "daemon"]);
    let row = store.nodes().await.unwrap().into_iter().find(|n| n.id == "mac-b").unwrap();
    assert_eq!(row.state, "active");
    assert_eq!(row.capabilities.labels.get("site").map(String::as_str), Some("lab"));
    assert!(row.started_at > 0, "the node wrote its heartbeat");
    assert_eq!(row.capabilities.platforms["ios"].models, ["iphone-16"]);
    let joined = Config::load(&lm.config_file).unwrap();
    assert_eq!(joined.node().advertise, [format!("localhost:{}", lm.node_api_port)]);
    assert!(joined.node().enrollment.is_none());
    // Active: it renews its store certificate over the node API.
    let renewed = Client::new(&b).unwrap().store_cert("control-a", &control_api, &renew).await.unwrap();
    assert_eq!(ca::peer_identity(&ca::first_cert(&renewed.cert_pem).unwrap()).unwrap().node_id, "mac-b");
    assert!(renewed.not_after - seiji::store::now() <= ca::STORE_DAYS * 86400);
    if let Some(raft) = store.raft_nodes().await.unwrap() {
        let voters: Vec<&str> = raft.iter().filter(|n| n.voter).map(|n| n.id.as_str()).collect();
        assert_eq!(voters.len(), 2, "rqlited joined as a voter, with the node id: {raft:?}");
        assert!(voters.contains(&"mac-b") && voters.contains(&"control-a"), "{raft:?}");
    }
    // The joined node filled the catalog; the control node reads it at its next beat.
    pool.refresh_catalog().await.unwrap();
    let agent = client_at(&url, &admin).await;
    let lease = ok_json(&call(&agent, "acquire_device", json!({ "platform": "ios" })).await);
    assert_eq!(lease["node"].as_str(), Some("mac-b"), "{lease}");
    let released = call(&agent, "release_device", json!({ "lease_id": lease["lease_id"] })).await;
    assert!(!is_err(&released), "{}", text(&released));
}

#[test]
fn a_join_token_on_the_command_line_is_refused() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
        .args(["node", "join", "https://127.0.0.1:4782", "--control", "control-a"])
        .args(["--ca", &format!("sha256:{}", "ab".repeat(32)), "--token", "sjn_0123456789ab_secret"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.contains("never put a join token on the command line"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_leaves_is_removed_and_its_certificate_stops_working() {
    let dir = tempfile::tempdir().unwrap();
    let (control, lc) = init_control(dir.path()).await;
    let admin = admin_token(&control);
    let (pool, url) = control.daemon();
    let mac = FakeOps::new(dir.path(), &[]);
    let lm = layout(dir.path(), "mac-b");
    device_host(&lm);
    let args = join_args(&lc, &[], "mac-b", format!("localhost:{}", lm.node_api_port));
    host::join(&*mac, &lm, &args).await.unwrap();
    assert!(mac.said().iter().any(|l| l.starts_with("peer control-a answers at 127.0.0.1:")), "{:#?}", mac.said());
    pool.refresh_catalog().await.unwrap();
    let agent = client_at(&url, &admin).await;
    let lease = ok_json(&call(&agent, "acquire_device", json!({ "platform": "ios" })).await);
    let lease_id = lease["lease_id"].as_str().unwrap().to_string();

    // The node's files, kept aside to try them after the leave.
    let saved = dir.path().join("saved");
    std::fs::create_dir(&saved).unwrap();
    for f in ["root-ca.pem", "node.pem", "node-key.pem"] {
        std::fs::copy(lm.cluster_dir.join(f), saved.join(f)).unwrap();
    }
    let old = NodeApi {
        listen: String::new(),
        ca_file: saved.join("root-ca.pem"),
        cert_file: saved.join("node.pem"),
        key_file: saved.join("node-key.pem"),
    };
    let control_api = Config::load(&lc.config_file).unwrap().node().advertise[0].clone();
    Client::new(&old).unwrap().ping("control-a", &control_api).await.unwrap();

    // A lease holds it: the leave waits, then stops without --force.
    let wait = LeaveArgs { timeout: Duration::from_millis(500), force: false, keep_data: false };
    let err = host::leave(&*mac, &lm, &wait).await.unwrap_err();
    assert!(format!("{err:#}").contains("still holds leases after"), "{err:#}");
    assert_eq!(pool.store.node_state("mac-b").await.unwrap().as_deref(), Some("draining"));
    assert!(pool.store.lease(&lease_id).await.unwrap().unwrap().end_reason.is_none());

    // --force ends it, and the node is removed: its certificate goes on the deny list.
    host::leave(&*mac, &lm, &LeaveArgs { force: true, ..wait }).await.unwrap();
    let ended = pool.store.lease(&lease_id).await.unwrap().unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("server_shutdown"));
    assert_eq!(pool.store.node_state("mac-b").await.unwrap().as_deref(), Some("removed"));
    assert!(mac.calls().ends_with(&["stop Daemon".into(), "stop Rqlited".into()]), "{:?}", mac.calls());
    assert!(!lm.cluster_dir.exists());
    if let Some(raft) = pool.store.raft_nodes().await.unwrap() {
        assert!(raft.iter().all(|n| n.id != "mac-b"), "the node left Raft: {raft:?}");
    }
    let left = Config::load(&lm.config_file).unwrap();
    assert!(left.cluster.is_none() && left.store.kind == seiji::config::StoreKind::Sqlite);
    let until = Instant::now() + DENY_LIST_REFRESH * 20;
    while Client::new(&old).unwrap().ping("control-a", &control_api).await.is_ok() {
        assert!(Instant::now() < until, "a node that left still gets through");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // And it gets no store certificate any more.
    let csr = ca::request_for(&ca::node_request("mac-b").unwrap().key_pem, "mac-b").unwrap();
    let refused =
        Client::new(&old).unwrap().store_cert("control-a", &control_api, &RenewRequest { csr_pem: csr }).await;
    assert!(refused.is_err(), "a removed node renewed its store certificate");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn doctor_cluster_reports_a_missing_peer_and_an_expiring_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let (control, lc) = init_control(dir.path()).await;
    let (pool, _) = control.daemon();
    let store = &pool.store;
    let config = Config::load(&lc.config_file).unwrap();
    let healthy = host::doctor_cluster(&config, store, Duration::ZERO).await.unwrap();
    assert!(healthy.iter().all(|c| c.level == Level::Ok), "{healthy:#?}");

    // A node nobody can reach, whose certificate expires in two hours.
    let beat = seiji::cluster::Beat {
        id: "ghost".into(),
        advertise: vec!["127.0.0.1:1".into()],
        public_url: String::new(),
        capabilities: Default::default(),
        commit: "0123456789abcdef".into(),
        started_at: 1,
    };
    store.heartbeat(&beat).await.unwrap();
    store.record_cert("ghost", "abc123", seiji::store::now() + 2 * 3600 + 60, seiji::store::now()).await.unwrap();
    let checks = host::doctor_cluster(&config, store, Duration::ZERO).await.unwrap();
    let has = |level: Level, text: &str| checks.iter().any(|c| c.level == level && c.text.contains(text));
    assert!(has(Level::Fail, "peer ghost (active) answers on none of its addresses"), "{checks:#?}");
    assert!(has(Level::Warn, "node ghost: its newest certificate expires in 2h"), "{checks:#?}");
    assert!(has(Level::Warn, "version skew"), "{checks:#?}");
    assert!(has(Level::Ok, "this node control-a: active"), "{checks:#?}");

    // The CLI prints the same and fails.
    let err = cli(&lc.config_file, &["doctor", "--cluster"]).unwrap_err();
    assert!(err.contains("cluster check(s) failed"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signer_issues_store_certificates_without_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let (control, lc) = init_control(dir.path()).await;
    let mac = FakeOps::new(dir.path(), &[]);
    let lm = layout(dir.path(), "mac-b");
    device_host(&lm);
    let args = join_args(&lc, &[], "mac-b", format!("localhost:{}", lm.node_api_port));
    host::join(&*mac, &lm, &args).await.unwrap();
    let b = node_files_of(&lm);
    let control_api = Config::load(&lc.config_file).unwrap().node().advertise[0].clone();
    let store_key = std::fs::read_to_string(lm.cluster_dir.join("store-key.pem")).unwrap();
    let store_ca = std::fs::read_to_string(lc.cluster_dir.join("store-ca.pem")).unwrap();
    let renew = RenewRequest { csr_pem: ca::request_for(&store_key, "mac-b").unwrap() };

    // A renewal while the store answers leaves the signer its list of the nodes.
    Client::new(&b).unwrap().store_cert("control-a", &control_api, &renew).await.unwrap();
    assert!(lc.cluster_dir.join(join::ADMITTED).exists());

    // The way out of an expired cluster: the command signs from a request, without the store.
    let csr = dir.path().join("mac-b.csr");
    std::fs::write(&csr, &renew.csr_pem).unwrap();
    let printed = cli(&lc.config_file, &["cluster", "store-cert", "mac-b", "--csr", csr.to_str().unwrap()]).unwrap();
    ca::check_store_cert(&printed, &store_ca, &store_key, "mac-b").unwrap();
    let short =
        cli(&lc.config_file, &["cluster", "store-cert", "mac-b", "--csr", csr.to_str().unwrap(), "--days", "2"])
            .unwrap();
    assert!(ca::not_after(&short).unwrap() - seiji::store::now() <= 2 * 86400);
    let err = cli(&lc.config_file, &["cluster", "store-cert", "ghost", "--csr", csr.to_str().unwrap()]).unwrap_err();
    assert!(err.contains("does not know node \"ghost\": give --advertise"), "{err}");

    // With the store down (no Raft quorum), the signer decides from that list.
    if on_rqlite() {
        control.stop(Service::Rqlited).await.unwrap();
        let renewed = Client::new(&b).unwrap().store_cert("control-a", &control_api, &renew).await.unwrap();
        ca::check_store_cert(&renewed.cert_pem, &store_ca, &store_key, "mac-b").unwrap();
    }
}

/// On rqlite only: the import needs an `rqlited`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn init_on_a_single_host_imports_its_database_under_the_new_node_id() {
    if !on_rqlite() {
        eprintln!("skipped: the import of `cluster init --role device` needs SEIJI_TEST_STORE=rqlite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ops = FakeOps::new(dir.path(), &["127.0.0.1"]);
    let layout = layout(dir.path(), "mac-a");
    device_host(&layout);
    // The single host's database: a user and a build of node `local`.
    let single = seiji::store::Store::open_sqlite(&layout.data_dir.join("seiji.db")).await.unwrap();
    let (alice, token) = single.add_user("alice", None, QUOTA, 10).await.unwrap();
    let app = seiji::store::App {
        id: "a_0123456789ab".into(),
        user_id: alice.id,
        filename: "Demo.zip".into(),
        path: "apps/1/Demo.zip".into(),
        size: 4,
        node_id: "local".into(),
        object_key: None,
    };
    single.insert_app(&app).await.unwrap();
    drop(single);

    let args = InitArgs {
        role: Role::Device,
        node_id: Some("mac-a".into()),
        network: Network::Auto,
        advertise: vec![],
        labels: Default::default(),
        admin: "admin".into(),
        ca: None,
        import: None,
        show_token: true,
    };
    host::init(&*ops, &layout, &args).await.unwrap();
    let said = ops.said();
    assert!(said.iter().any(|l| l.contains("its leases and builds are node mac-a's")), "{said:#?}");
    assert!(!said.iter().any(|l| l.starts_with("token (shown once)")), "no new admin: {said:#?}");
    assert_eq!(ops.calls()[..2], ["stop Daemon", "rqlited"]);
    let (pool, _) = ops.daemon();
    assert_eq!(pool.store.user_by_token(&token).await.unwrap().map(|u| u.name).as_deref(), Some("alice"));
    let builds = pool.store.claim_expired_apps("mac-a", i64::MAX, false).await.unwrap();
    assert_eq!(builds.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["a_0123456789ab"]);
    assert!(Config::load(&layout.config_file).unwrap().node().enrollment.is_some(), "the device node enrolls");
}

/// A control node's volume in `dir/volume` for `seiji cluster run-control`, as the image runs
/// it: the CA files of a secret (no root key), free loopback ports, a base config with
/// `admin_users` that listens on the HTTP port it returns, and the arguments of node `control-c`.
fn control_volume(dir: &Path, admin_users: &[&str]) -> (Layout, seiji::container::RunArgs, u16) {
    let secrets = dir.join("secrets");
    ca::init(&secrets).unwrap();
    std::fs::remove_file(secrets.join(ca::ROOT_KEY)).unwrap();
    let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut layout = seiji::container::layout(&dir.join("volume/etc/seiji.json"));
    layout.bind = "127.0.0.1".into();
    (layout.node_api_port, layout.enrollment_port, layout.rqlite_port, layout.raft_port) =
        (free(), free(), free(), free());
    layout.heartbeat_wait = Duration::from_secs(30);
    let http = free();
    let base = dir.join("base.json");
    let base_config = json!({
        "listen": { "host": "127.0.0.1", "port": http },
        "dataDir": layout.data_dir,
        "seats": 3,
        "capacity": { "ios": 0, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "adminUsers": admin_users,
    });
    std::fs::write(&base, base_config.to_string()).unwrap();
    let args = seiji::container::RunArgs {
        node_id: Some("control-c".into()),
        advertise: vec![format!("127.0.0.1:{}", layout.node_api_port)],
        ca_dir: secrets,
        base_config: Some(base),
        admin: "admin".into(),
        restore: None,
        sha256: None,
        import: None,
    };
    (layout, args, http)
}

/// Runs `seiji cluster run-control` on `layout` until the token is cancelled.
fn start_control(
    layout: &Layout,
    args: seiji::container::RunArgs,
) -> (tokio::task::JoinHandle<anyhow::Result<()>>, CancellationToken) {
    use seiji::container::{self, ContainerOps};
    let (layout, stop) = (layout.clone(), CancellationToken::new());
    let ops = ContainerOps::new(env!("CARGO_BIN_EXE_seiji").into(), "rqlited".into());
    let cancel = stop.clone();
    let run = tokio::spawn(async move { container::run(&ops, &layout, &args, cancel.cancelled_owned()).await });
    (run, stop)
}

async fn wait_healthy(http: u16) {
    let until = Instant::now() + Duration::from_secs(90);
    while reqwest::get(format!("http://127.0.0.1:{http}/healthz")).await.is_err() {
        assert!(Instant::now() < until, "no /healthz");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `seiji cluster run-control`, as the image runs it: the first start on an empty volume starts a
/// cluster from the CA files of a secret (no root key), keeps the keys in the secret and serves;
/// a later start on the same volume is the same node, with its data, and refuses another id.
/// With `--restore`, a start whose rqlite is gone loads a backup into a new rqlite, and then
/// runs; a start with `--restore` on Raft state is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_starts_a_control_node_on_an_empty_volume_and_keeps_it() {
    use seiji::container::RunArgs;
    if !db::rqlite_available() {
        eprintln!("skipped: run-control needs rqlited on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (layout, args, http) = control_volume(dir.path(), &[]);
    let (secrets, config_file) = (args.ca_dir.clone(), layout.config_file.clone());
    assert_eq!(layout.data_dir, dir.path().join("volume/state"));
    let start = |args: RunArgs| start_control(&layout, args);
    let healthy = || wait_healthy(http);

    let (run, stop) = start(args.clone());
    healthy().await;
    let config = Config::load(&config_file).unwrap();
    let enrollment = config.node().enrollment.clone().unwrap();
    assert_eq!((config.node().node_id.as_str(), config.seats), ("control-c", 3));
    assert_eq!(config.store.kind, seiji::config::StoreKind::Rqlite);
    // The enrollment CA and the keys are read from the secret; only the root and the store CA's
    // certificate are copied to the volume.
    assert_eq!(enrollment.ca_cert_file, secrets.join(ca::ENROLLMENT_CERT));
    assert_eq!(enrollment.ca_key_file, secrets.join(ca::ENROLLMENT_KEY));
    assert_eq!(enrollment.store_ca_key_file, secrets.join(ca::STORE_KEY));
    assert!(!layout.cluster_dir.join(ca::ENROLLMENT_KEY).exists() && !layout.cluster_dir.join(ca::STORE_KEY).exists());
    assert!(!layout.ca_dir.exists(), "no CA of its own");
    let users = cli(&config_file, &["user", "list"]).unwrap();
    assert!(users.contains("admin"), "{users}");
    cli(&config_file, &["user", "add", "marker"]).unwrap();
    stop.cancel();
    run.await.unwrap().unwrap();

    // Another id on this volume is refused before anything starts.
    let mut other = args.clone();
    other.node_id = Some("control-d".into());
    let err = start(other).0.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("this volume is node control-c"), "{err}");

    let (run, stop) = start(args.clone());
    healthy().await;
    let users = cli(&config_file, &["user", "list"]).unwrap();
    assert!(users.contains("marker"), "the data survives: {users}");
    let nodes = cli(&config_file, &["cluster", "nodes"]).unwrap();
    assert!(nodes.contains("control-c") && nodes.lines().count() == 2, "one node: {nodes}");
    // A backup on the volume, then a user it does not have.
    let backup = dir.path().join("volume/backup.sqlite.gz");
    let config = Config::load(&config_file).unwrap();
    seiji::store::Store::open(&config).await.unwrap().write_backup(&backup).await.unwrap();
    let (_, sha) = seiji::evidence::sha256_file(&backup).unwrap();
    cli(&config_file, &["user", "add", "late"]).unwrap();
    stop.cancel();
    run.await.unwrap().unwrap();

    // The store is gone: the next start loads the backup into a new rqlite, then runs.
    let rqlite = layout.data_dir.join("rqlite");
    std::fs::rename(&rqlite, dir.path().join("rqlite.before-restore")).unwrap();
    let restore = RunArgs { restore: Some(backup.to_string_lossy().into()), sha256: Some(sha), ..args.clone() };
    let (run, stop) = start(restore.clone());
    healthy().await;
    let users = cli(&config_file, &["user", "list"]).unwrap();
    assert!(users.contains("marker") && !users.contains("late"), "the backup's users: {users}");
    assert!(
        !std::fs::read_dir(layout.data_dir.join("run"))
            .unwrap()
            .any(|e| { e.unwrap().file_name().to_string_lossy().starts_with("seiji-restore-") })
    );
    stop.cancel();
    run.await.unwrap().unwrap();
    // Left set, it is refused on the new Raft state; without it, the node runs.
    let err = start(restore).0.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("has Raft state"), "{err}");
    let (run, stop) = start(args);
    healthy().await;
    stop.cancel();
    run.await.unwrap().unwrap();
}

/// `seiji cluster run-control --import`: the first start loads a single host's `seiji.db` from
/// the volume instead of adding the first admin. Its users keep their tokens, its leases and
/// builds go to the node id it joins with (the control node's recovery leaves its active lease
/// alone), and a later start that still sets the import is refused. A first start whose import
/// fails leaves the volume as before it, so the next start imports; so does one killed during
/// its import, whose marker makes the next start undo it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_container_first_start_imports_a_single_hosts_database() {
    use seiji::config::Platform;
    use seiji::container::RunArgs;
    use seiji::host::Import;
    use seiji::store::{Lease, LeaseStatus, Store};
    if !db::rqlite_available() {
        eprintln!("skipped: run-control needs rqlited on PATH");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (layout, args, http) = control_volume(dir.path(), &["alice"]);
    let config_file = layout.config_file.clone();
    // The single host's database, copied onto the volume: a user, an ended lease, a lease the
    // host left active (it did not stop cleanly), and a build.
    let file = dir.path().join("volume/import/seiji.db");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let single = Store::open_sqlite(&file).await.unwrap();
    let (alice, token) = single.add_user("alice", None, QUOTA, 10).await.unwrap();
    let t = seiji::store::now() - 600;
    let lease = |id: &str, driver_port: u16| Lease {
        id: id.into(),
        user_id: alice.id,
        platform: Platform::Ios,
        model: "m".into(),
        device_id: None,
        driver_port,
        console_port: None,
        status: LeaseStatus::Booting,
        started_at: t,
        last_activity_at: t,
        ended_at: None,
        end_reason: None,
        node_id: "local".into(),
    };
    single.admit(&lease("l_done", 1), 10).await.unwrap();
    assert!(single.end_lease("l_done", "released", t + 120, true).await.unwrap());
    single.admit(&lease("l_held", 2), 10).await.unwrap();
    let app = seiji::store::App {
        id: "a_0123456789ab".into(),
        user_id: alice.id,
        filename: "Demo.zip".into(),
        path: "apps/1/Demo.zip".into(),
        size: 4,
        node_id: "local".into(),
        object_key: None,
    };
    single.insert_app(&app).await.unwrap();
    drop(single);
    let import = |file: &Path| RunArgs {
        import: Some(Import { file: file.to_path_buf(), node_id: "mac-1".into() }),
        ..args.clone()
    };

    // A file with a users table that is not a whole Seiji database: the import fails, and the
    // volume is as before the first start.
    let broken = dir.path().join("volume/import/broken.db");
    rusqlite::Connection::open(&broken).unwrap().execute("CREATE TABLE users (x INTEGER)", []).unwrap();
    let err = format!("{:#}", start_control(&layout, import(&broken)).0.await.unwrap().unwrap_err());
    assert!(err.contains("the volume is as before it"), "{err}");
    let config: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config_file).unwrap()).unwrap();
    assert!(config.get("cluster").is_none() && config.get("store").is_none(), "{config}");
    assert!(!layout.cluster_dir.exists() && !layout.data_dir.join("rqlite").exists());

    // A first start killed during its import (a runtime's stop timeout) leaves its config with
    // `cluster` and `store`, the node's files, rqlite's state and the import's marker. A start
    // without the import is refused; with it, the start undoes the unfinished import and imports.
    let mut killed = config.clone();
    killed["cluster"] = json!({ "nodeId": "control-c", "role": "control", "advertise": args.advertise.clone() });
    killed["store"] = json!({ "kind": "rqlite", "url": "https://127.0.0.1:1" });
    std::fs::write(&config_file, killed.to_string()).unwrap();
    std::fs::create_dir_all(&layout.cluster_dir).unwrap();
    std::fs::write(layout.cluster_dir.join("node.pem"), "").unwrap();
    std::fs::create_dir_all(layout.data_dir.join("rqlite")).unwrap();
    std::fs::write(layout.data_dir.join("rqlite/raft.db"), "").unwrap();
    std::fs::write(config_file.with_file_name("import-unfinished"), "").unwrap();
    let err = start_control(&layout, args.clone()).0.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("stopped before it finished"), "{err}");

    let (run, stop) = start_control(&layout, import(&file));
    wait_healthy(http).await;
    let config = Config::load(&config_file).unwrap();
    assert_eq!((config.node().node_id.as_str(), config.admin_users.clone()), ("control-c", vec!["alice".to_string()]));
    let store = Store::open(&config).await.unwrap();
    let names: Vec<String> = store.users().await.unwrap().into_iter().map(|u| u.name).collect();
    assert_eq!(names, ["alice"], "no first admin");
    let me =
        reqwest::Client::new().get(format!("http://127.0.0.1:{http}/v1/me")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(me.status(), StatusCode::OK, "the imported token works");
    let held = |node: &'static str| {
        let store = &store;
        async move { store.active_leases_on(node).await.unwrap().into_iter().map(|l| l.id).collect::<Vec<_>>() }
    };
    assert_eq!(held("mac-1").await, ["l_held"], "the single host's active lease waits for its node");
    assert!(held("local").await.is_empty() && held("control-c").await.is_empty());
    // Over the leases' own span, so a month's end between them changes nothing.
    assert_eq!(store.used_seconds(alice.id, t, t + 120, t + 120).await.unwrap(), 120 + 120, "the ledger came along");
    stop.cancel();
    run.await.unwrap().unwrap();

    // Left set, a later start is refused; without it, the node runs on the imported store.
    let err = start_control(&layout, import(&file)).0.await.unwrap().unwrap_err().to_string();
    assert!(err.contains("only at the first start"), "{err}");
    let (run, stop) = start_control(&layout, args);
    wait_healthy(http).await;
    let builds = store.claim_expired_apps("mac-1", i64::MAX, false).await.unwrap();
    assert_eq!(builds.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["a_0123456789ab"]);
    stop.cancel();
    run.await.unwrap().unwrap();
}
