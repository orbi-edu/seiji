//! Joining a cluster. On a control node with `cluster.enrollment`: the enrollment endpoint
//! (`POST /node/v1/enroll`, on its own listener, server-only TLS: a joining host has no
//! certificate yet, so the join token is its credential) and certificate renewal
//! (`POST /node/v1/renew`, on the mutual-TLS node API: the node's current certificate is its
//! credential). On every node with `cluster.nodeApi`: the renewal of its own certificate. For
//! `seiji node join`: [`enroll`], the client that pins the cluster's root CA.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use axum::Router;
use axum::extract::{ConnectInfo, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::serve::Listener;
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::admin::ModelEntry;
use crate::ca;
use crate::cluster::{ACTIVE, HostFacts, REMOVED};
use crate::config::{NodeApi, Role, address_host, valid_address, valid_node_id};
use crate::node_api::{self, HEADER, Peer, ServerIdentity, VERSION};
use crate::pool::Pool;
use crate::store::{Enroll, failed_check, now};

/// A node renews its certificate when less than this is left (10 days).
pub const RENEW_BEFORE: Duration = Duration::from_secs(10 * 86400);
/// How often `seiji serve` looks at its certificate's expiry.
pub const RENEW_CHECK: Duration = Duration::from_secs(3600);
/// A host that has not finished its TLS handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The body of `POST /node/v1/enroll`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollRequest {
    /// The join token, `sjn_<id>_<secret>`.
    pub token: String,
    pub node_id: String,
    /// The certificate request of the key the host made (`ca::node_request`).
    pub csr_pem: String,
    #[serde(default)]
    pub host: HostFacts,
    /// `host:port` addresses other nodes reach the new node's node API on, in order. The
    /// certificate names their hosts.
    pub advertise: Vec<String>,
}

/// The answer to an enrollment: what the host needs to write its files and config and to join
/// the store.
#[derive(Serialize, Deserialize)]
pub struct Enrollment {
    pub node_id: String,
    pub role: Role,
    /// Join Raft as a voter; else as a read-only replica (`rqlited -raft-non-voter`).
    pub voter: bool,
    pub labels: BTreeMap<String, String>,
    /// `pending` (an admin must run `seiji cluster approve`) or `active`.
    pub state: String,
    /// The node's certificate, then the enrollment CA's: `cluster.nodeApi.certFile`.
    pub cert_pem: String,
    /// The certificate's expiry, unix seconds.
    pub not_after: i64,
    /// The cluster's root CA: `cluster.nodeApi.caFile`. Its SHA-256 is the pin of the join
    /// command.
    pub root_ca_pem: String,
    /// The Raft addresses of the store's voters, leader first, for `rqlited -join`; empty when
    /// the store is a SQLite file.
    pub raft_join: Vec<String>,
    /// The other nodes that are not removed, and where their node API answers.
    pub peers: Vec<EnrollPeer>,
    /// The model catalog.
    pub models: Vec<ModelEntry>,
    /// The users, for the tenant accounts the host provisions.
    pub users: Vec<TenantUser>,
    /// The private key of the certificate. [`enroll`] fills it in on the host; it never leaves
    /// the host and is never sent.
    #[serde(skip)]
    pub key_pem: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollPeer {
    pub id: String,
    pub role: Role,
    pub advertise: Vec<String>,
}

/// A user, as a joining host needs it: the name and its tenant account (`os_user` isolation).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantUser {
    pub name: String,
    pub os_user: Option<String>,
}

/// The body of `POST /node/v1/renew`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewRequest {
    pub csr_pem: String,
}

/// The answer to a renewal.
#[derive(Debug, Serialize, Deserialize)]
pub struct Renewed {
    /// The node's new certificate, then the enrollment CA's.
    pub cert_pem: String,
    pub not_after: i64,
}

type Refusal = (StatusCode, String);

fn refuse(status: StatusCode, message: impl Into<String>) -> Refusal {
    (status, message.into())
}

fn answer<T: Serialize>(result: Result<T, Refusal>) -> Response {
    match result {
        Ok(v) => axum::Json(v).into_response(),
        Err((status, error)) => (status, axum::Json(serde_json::json!({ "error": error }))).into_response(),
    }
}

fn failed(e: anyhow::Error) -> Refusal {
    tracing::error!("enrollment: {e:#}");
    refuse(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
}

// ---- the control node ----

/// Starts the enrollment endpoint when the config has `cluster.enrollment`; `None` without it.
/// Its listener is not the node API's: server-only TLS with this node's certificate, then the
/// root, so that the joining host can check the chain against its pin. It serves only
/// `POST /node/v1/enroll`. It reads the certificate files again every `refresh`. Returns the
/// bound address.
pub async fn start(pool: &Arc<Pool>, refresh: Duration, shutdown: CancellationToken) -> Result<Option<SocketAddr>> {
    let node = pool.config.node();
    let (Some(enrollment), Some(api)) = (node.enrollment.clone(), node.node_api.clone()) else { return Ok(None) };
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let identity = ServerIdentity::load(&api.cert_file, &api.key_file, Some(&api.ca_file), provider.clone())?;
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(identity.clone());
    let tls = TlsAcceptor::from(Arc::new(config));
    let tcp = TcpListener::bind(&enrollment.listen)
        .await
        .with_context(|| format!("binding the enrollment endpoint on {}", enrollment.listen))?;
    let addr = tcp.local_addr()?;

    let stop = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(refresh);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => identity.reload_logged("enrollment"),
                _ = stop.cancelled() => return,
            }
        }
    });

    let (conns_tx, conns) = mpsc::channel(64);
    tokio::spawn(accept_loop(tcp, tls, conns_tx, shutdown.clone()));
    let app = Router::new()
        .route("/node/v1/enroll", post(enroll_route))
        .layer(axum::middleware::from_fn(node_api::check_version))
        .with_state(pool.clone());
    tokio::spawn(async move {
        let serve = axum::serve(EnrollListener { conns }, app.into_make_service());
        if let Err(e) = serve.with_graceful_shutdown(shutdown.cancelled_owned()).await {
            tracing::error!("enrollment: {e:#}");
        }
    });
    Ok(Some(addr))
}

/// Accepts TCP connections and runs each TLS handshake on its own task.
async fn accept_loop(
    tcp: TcpListener,
    tls: TlsAcceptor,
    conns: mpsc::Sender<TlsStream<TcpStream>>,
    shutdown: CancellationToken,
) {
    loop {
        let (stream, addr) = tokio::select! {
            accepted = tcp.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!("enrollment: accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = conns.closed() => return,
            _ = shutdown.cancelled() => return,
        };
        let (tls, conns) = (tls.clone(), conns.clone());
        tokio::spawn(async move {
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                Ok(Ok(io)) => {
                    let _ = conns.send(io).await;
                }
                Ok(Err(e)) => tracing::info!("enrollment: refused {addr}: {e}"),
                Err(_) => tracing::info!("enrollment: refused {addr}: no TLS handshake in {HANDSHAKE_TIMEOUT:?}"),
            }
        });
    }
}

/// The TLS connections of [`accept_loop`], for `axum::serve`.
struct EnrollListener {
    conns: mpsc::Receiver<TlsStream<TcpStream>>,
}

impl Listener for EnrollListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.conns.recv().await {
            Some(io) => {
                let addr = io.get_ref().0.peer_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
                (io, addr)
            }
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Err(std::io::Error::other("the enrollment listener hands over accepted connections only"))
    }
}

async fn enroll_route(State(pool): State<Arc<Pool>>, body: axum::body::Bytes) -> Response {
    answer(enroll_node(&pool, &body).await)
}

/// Checks the request, signs the certificate, reads what the answer needs, then consumes the
/// token and writes the node in one store request: a refusal or a failure before that write
/// leaves the token as it was.
async fn enroll_node(pool: &Pool, body: &[u8]) -> Result<Enrollment, Refusal> {
    let bad = |m: String| refuse(StatusCode::BAD_REQUEST, m);
    let req: EnrollRequest = serde_json::from_slice(body).map_err(|e| bad(format!("invalid body: {e}")))?;
    if !valid_node_id(&req.node_id) {
        return Err(bad(format!("node id {:?} must be 1-63 chars of [a-z0-9-], not starting with -", req.node_id)));
    }
    if req.advertise.is_empty() {
        return Err(bad("advertise at least one host:port that other nodes reach the node API on".into()));
    }
    if let Some(addr) = req.advertise.iter().find(|a| !valid_address(a)) {
        return Err(bad(format!("advertise: {addr:?} is not host:port")));
    }
    let hosts: Vec<String> = req.advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
    let (cert, root_ca_pem) = {
        let node = pool.config.node();
        let (enrollment, api) =
            node.enrollment.as_ref().zip(node.node_api.as_ref()).context("no enrollment CA").map_err(failed)?;
        let root = std::fs::read_to_string(&api.ca_file)
            .with_context(|| format!("reading {}", api.ca_file.display()))
            .map_err(failed)?;
        (sign(enrollment, &req.csr_pem, &req.node_id, &hosts)?, root)
    };

    let store = &pool.store;
    let mut raft_join = Vec::new();
    if let Some(mut raft) = store.raft_nodes().await.map_err(failed)? {
        raft.sort_by_key(|n| !n.leader);
        raft_join = raft.into_iter().filter(|n| n.voter).map(|n| n.addr).collect();
    }
    let peers = store.nodes().await.map_err(failed)?;
    let peers = peers
        .into_iter()
        .filter(|n| n.state != REMOVED && n.id != req.node_id)
        .map(|n| EnrollPeer { role: n.capabilities.role, id: n.id, advertise: n.advertise })
        .collect();
    let models = crate::admin::models(store).await.map_err(|e| failed(anyhow!("{e}")))?.models;
    let users = store.users().await.map_err(failed)?;
    let users = users.into_iter().map(|u| TenantUser { name: u.name, os_user: u.os_user }).collect();

    let at = now();
    let enroll = Enroll {
        token: &req.token,
        node_id: &req.node_id,
        advertise: &req.advertise,
        host: &req.host,
        serial: &cert.serial,
        not_after: cert.not_after,
        at,
    };
    let joined = match store.enroll(&enroll).await {
        Ok(joined) => joined,
        Err(e) => {
            return Err(match failed_check(&e) {
                Some("join_token_valid") => {
                    tracing::info!(node = %req.node_id, "enrollment refused: the join token is not valid");
                    refuse(
                        StatusCode::FORBIDDEN,
                        "the join token is not valid: unknown, wrong, expired, used up or revoked",
                    )
                }
                Some("node_id_free") => refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "node id {:?} is taken by a node of the cluster; pick another, or remove that node first",
                        req.node_id
                    ),
                ),
                _ => failed(e),
            });
        }
    };
    let state = if joined.approval_required { crate::cluster::PENDING } else { ACTIVE };
    tracing::info!(node = %req.node_id, serial = %cert.serial, state, "enrolled a node");
    Ok(Enrollment {
        node_id: req.node_id,
        role: joined.role,
        voter: joined.voter,
        labels: joined.labels,
        state: state.to_string(),
        cert_pem: cert.chain_pem,
        not_after: cert.not_after,
        root_ca_pem,
        raft_join,
        peers,
        models,
        users,
        key_pem: String::new(),
    })
}

/// Signs a node certificate with the enrollment CA, whose files are read at each call, so a
/// replaced enrollment CA takes effect without a restart. A request that cannot be signed is
/// the caller's fault (`400`).
fn sign(
    enrollment: &crate::config::Enrollment,
    csr_pem: &str,
    node_id: &str,
    hosts: &[String],
) -> Result<ca::NodeCert, Refusal> {
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    let cert = read(&enrollment.ca_cert_file).map_err(failed)?;
    let key = read(&enrollment.ca_key_file).map_err(failed)?;
    ca::sign_node(&cert, &key, csr_pem, node_id, hosts)
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("cannot sign the certificate request: {e:#}")))
}

/// `POST /node/v1/renew` on the node API: a new certificate for the calling node, whose id is
/// the one its verified certificate names. The names of the new certificate are the node's id
/// and the hosts of its row's `advertise`.
pub(crate) async fn renew(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    body: axum::body::Bytes,
) -> Response {
    let renewed = async {
        let req: RenewRequest =
            serde_json::from_slice(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("invalid body: {e}")))?;
        let nodes = pool.store.nodes().await.map_err(failed)?;
        let row = nodes.into_iter().find(|n| n.id == peer.node);
        let row = row.ok_or_else(|| refuse(StatusCode::FORBIDDEN, format!("node {:?} is not enrolled", peer.node)))?;
        let hosts: Vec<String> = row.advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
        issue_renewal(&pool, &peer.node, &peer.serial, &req.csr_pem, &hosts).await
    };
    answer(renewed.await)
}

/// Signs a renewed certificate for `node_id` and records it. `presented` is the serial of the
/// certificate the node renews with.
async fn issue_renewal(
    pool: &Pool,
    node_id: &str,
    presented: &str,
    csr_pem: &str,
    hosts: &[String],
) -> Result<Renewed, Refusal> {
    let enrollment = pool.config.node().enrollment.as_ref();
    let enrollment =
        enrollment.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "this node does not sign node certificates"))?;
    let cert = sign(enrollment, csr_pem, node_id, hosts)?;
    if let Err(e) = pool.store.renew_cert(node_id, presented, &cert.serial, cert.not_after, now()).await {
        return Err(match failed_check(&e) {
            Some("node_enrolled") => {
                refuse(StatusCode::FORBIDDEN, format!("node {node_id:?} is not enrolled or removed"))
            }
            Some("cert_not_revoked") => {
                refuse(StatusCode::FORBIDDEN, "the certificate this node renews with is revoked")
            }
            _ => failed(e),
        });
    }
    tracing::info!(node = %node_id, serial = %cert.serial, "renewed a node certificate");
    Ok(Renewed { cert_pem: cert.chain_pem, not_after: cert.not_after })
}

// ---- every node: renewing its own certificate ----

/// Renews this node's certificate when less than [`RENEW_BEFORE`] is left, checking at start
/// and every [`RENEW_CHECK`], until `shutdown`. Without `cluster.nodeApi` it does nothing.
pub fn start_renewal(pool: &Arc<Pool>, shutdown: CancellationToken) {
    let Some(api) = pool.config.node().node_api.clone() else { return };
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(RENEW_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = shutdown.cancelled() => return,
            }
            let left = std::fs::read_to_string(&api.cert_file)
                .with_context(|| format!("reading {}", api.cert_file.display()))
                .and_then(|pem| ca::not_after(&pem));
            match left {
                Ok(not_after) if not_after - now() >= RENEW_BEFORE.as_secs() as i64 => {}
                Ok(_) => match renew_now(&pool).await {
                    Ok(not_after) => tracing::info!(not_after, "renewed this node's certificate"),
                    Err(e) => tracing::warn!("renewing this node's certificate: {e:#}; trying again in an hour"),
                },
                Err(e) => tracing::warn!("reading this node's certificate: {e:#}"),
            }
        }
    });
}

/// Renews this node's certificate now, with a new key: a node that holds the enrollment CA signs
/// it itself; any other asks the active nodes that hold it, over the node API, with its current
/// certificate. Writes `cluster.nodeApi.keyFile` (mode `600`) then `certFile` (mode `644`), each
/// atomically; the node API and the enrollment listener take them at their next read of the
/// files. Returns the new certificate's expiry.
pub async fn renew_now(pool: &Pool) -> Result<i64> {
    let node = pool.config.node();
    let api = node.node_api.as_ref().context("this node has no cluster.nodeApi, so no certificate to renew")?;
    let request = ca::node_request(&node.node_id)?;
    let renewed = if node.enrollment.is_some() {
        let current = node_api::read_certs(&api.cert_file)?;
        let presented = ca::peer_identity(&current[0])?.serial;
        let hosts: Vec<String> = node.advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
        issue_renewal(pool, &node.node_id, &presented, &request.csr_pem, &hosts).await.map_err(|(_, m)| anyhow!(m))?
    } else {
        renew_from_peers(pool, api, &request.csr_pem).await?
    };
    let leaf = CertificateDer::from(pem_first(&renewed.cert_pem)?);
    if ca::peer_identity(&leaf)?.node_id != node.node_id {
        bail!("the renewed certificate names another node");
    }
    write_atomic(&api.key_file, &request.key_pem, 0o600)?;
    write_atomic(&api.cert_file, &renewed.cert_pem, 0o644)?;
    Ok(renewed.not_after)
}

async fn renew_from_peers(pool: &Pool, api: &NodeApi, csr_pem: &str) -> Result<Renewed> {
    let me = &pool.config.node().node_id;
    let client = node_api::Client::new(api)?;
    let request = RenewRequest { csr_pem: csr_pem.to_string() };
    let mut errors = Vec::new();
    for peer in pool.store.nodes().await? {
        if peer.id == *me || peer.state != ACTIVE || !peer.capabilities.enrollment {
            continue;
        }
        for addr in &peer.advertise {
            match client.renew(addr, &request).await {
                Ok(renewed) => return Ok(renewed),
                Err(e) => errors.push(format!("{e:#}")),
            }
        }
    }
    if errors.is_empty() {
        bail!("no active node holds the enrollment CA");
    }
    bail!("no node renewed the certificate: {}", errors.join("; "))
}

fn pem_first(pem: &str) -> Result<Vec<u8>> {
    use rustls::pki_types::pem::PemObject;
    let cert = CertificateDer::pem_slice_iter(pem.as_bytes()).next().context("no certificate in the answer")?;
    Ok(cert.context("reading the certificate")?.to_vec())
}

/// Replaces `path` with `text` through a new file in the same directory and a rename, so a
/// reader sees the old file or the new one. The new file has `mode`, whatever the umask.
fn write_atomic(path: &Path, text: &str, mode: u32) -> Result<()> {
    use std::io::Write;
    let name = path.file_name().context("a file path")?.to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.new"));
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    file.write_all(text.as_bytes()).with_context(|| format!("writing {}", tmp.display()))?;
    file.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

// ---- the joining host ----

/// Enrolls this host at the enrollment endpoint `url` (`https://host:port`) with a join token.
/// Makes a key pair (the key stays here), then sends the token, `node_id` (empty: from the host
/// name, see [`node_id_from`]), the certificate request, `host` and `advertise`. The TLS
/// connection is accepted only when the server's chain leads to the root CA whose SHA-256 is
/// `ca_pin` (`sha256:<hex>`), whatever other CAs would say, so the token goes to no other server.
/// Returns the answer with the key in [`Enrollment::key_pem`].
pub async fn enroll(
    url: &str,
    token: &str,
    ca_pin: &str,
    node_id: &str,
    advertise: &[String],
    host: &HostFacts,
) -> Result<Enrollment> {
    let pin = parse_pin(ca_pin)?;
    let node_id = match node_id {
        "" => node_id_from(&hostname()?).context("the host name gives no valid node id; give one")?,
        id if valid_node_id(id) => id.to_string(),
        id => bail!("node id {id:?} must be 1-63 chars of [a-z0-9-], not starting with -"),
    };
    let url = url.trim_end_matches('/');
    if !url.starts_with("https://") {
        bail!("the enrollment URL must start with https://");
    }
    let request = ca::node_request(&node_id)?;
    let body = EnrollRequest {
        token: token.to_string(),
        node_id: node_id.clone(),
        csr_pem: request.csr_pem,
        host: host.clone(),
        advertise: advertise.to_vec(),
    };
    let res = pinned_client(&pin)?
        .post(format!("{url}/node/v1/enroll"))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&body)?)
        .send()
        .await
        .with_context(|| format!("enrolling at {url}"))?;
    if res.headers().get(HEADER).is_none_or(|v| v != VERSION) {
        bail!("{url} does not speak node API version {VERSION}");
    }
    let status = res.status();
    let text = res.bytes().await.with_context(|| format!("reading the answer of {url}"))?;
    if !status.is_success() {
        let error = serde_json::from_slice::<serde_json::Value>(&text).ok();
        let error = error.as_ref().and_then(|v| v["error"].as_str()).map(str::to_string);
        bail!(
            "{url} refused the enrollment: {status}: {}",
            error.unwrap_or_else(|| String::from_utf8_lossy(&text).into())
        );
    }
    let mut enrollment: Enrollment =
        serde_json::from_slice(&text).with_context(|| format!("reading the answer of {url}"))?;
    if ca::pin(&enrollment.root_ca_pem)? != pin {
        bail!("{url} answered with a root CA that is not the pinned one");
    }
    let leaf = CertificateDer::from(pem_first(&enrollment.cert_pem)?);
    if enrollment.node_id != node_id || ca::peer_identity(&leaf)?.node_id != node_id {
        bail!("{url} answered with a certificate for another node");
    }
    enrollment.key_pem = request.key_pem;
    Ok(enrollment)
}

/// `sha256:<64 hex>` as [`ca::pin`] writes it.
fn parse_pin(pin: &str) -> Result<String> {
    let hex = pin.strip_prefix("sha256:").context("--ca must be sha256:<hex of the root CA's SHA-256>")?;
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("--ca must be sha256: and 64 hex digits");
    }
    Ok(format!("sha256:{}", hex.to_ascii_lowercase()))
}

/// This host's name.
fn hostname() -> Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length; gethostname writes at most that much.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        bail!("reading the host name: {}", std::io::Error::last_os_error());
    }
    let name = std::ffi::CStr::from_bytes_until_nul(&buf).context("the host name is too long")?;
    Ok(name.to_string_lossy().into_owned())
}

/// The node id a host name gives: its first label, lowercase, every other character than
/// `[a-z0-9]` as `-`, without leading or trailing `-`, at most 63 characters.
pub fn node_id_from(hostname: &str) -> Option<String> {
    let label = hostname.split('.').next().unwrap_or_default().to_ascii_lowercase();
    let id: String =
        label.chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() { c } else { '-' }).take(63).collect();
    let id = id.trim_matches('-');
    valid_node_id(id).then(|| id.to_string())
}

/// A client that trusts only a server chain that holds the certificate `pin` names.
fn pinned_client(pin: &str) -> Result<reqwest::Client> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = PinnedRoot { pin: pin.to_string(), provider: provider.clone() };
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(HEADER, reqwest::header::HeaderValue::from_static(VERSION));
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        .default_headers(headers)
        .user_agent(crate::USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .build()
        .context("building the enrollment client")
}

/// The check of the enrollment server: one of the certificates it sends must be the pinned
/// root; the chain is then checked against that root alone, with the name of the URL's host,
/// as any TLS client checks it.
#[derive(Debug)]
struct PinnedRoot {
    pin: String,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedRoot {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let Some(root) = intermediates.iter().find(|c| ca::pin_der(c) == self.pin) else {
            tracing::warn!("enrollment: the server's certificates do not hold the pinned root CA");
            return Err(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer));
        };
        let mut roots = RootCertStore::empty();
        roots.add(root.clone().into_owned())?;
        let chain = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), self.provider.clone())
            .build()
            .map_err(|e| rustls::Error::General(format!("the pinned root CA: {e}")))?;
        chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_name_gives_a_node_id() {
        assert_eq!(node_id_from("Mac-Mini.local").as_deref(), Some("mac-mini"));
        assert_eq!(node_id_from("build_box_2").as_deref(), Some("build-box-2"));
        assert_eq!(node_id_from("-x-").as_deref(), Some("x"));
        assert_eq!(node_id_from(&"a".repeat(80)).unwrap().len(), 63);
        assert_eq!(node_id_from(".."), None);
    }

    #[test]
    fn a_pin_is_sha256_and_64_hex_digits() {
        let hex = "AB".repeat(32);
        assert_eq!(parse_pin(&format!("sha256:{hex}")).unwrap(), format!("sha256:{}", hex.to_lowercase()));
        assert!(parse_pin(&hex).is_err());
        assert!(parse_pin("sha256:abc").is_err());
    }
}
