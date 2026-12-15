//! Joining a cluster. On a control node with `cluster.enrollment`: the enrollment endpoint
//! (`POST /node/v1/enroll`, on its own listener, server-only TLS: a joining host has no
//! certificate yet, so the join token is its credential) and certificate renewal
//! (`POST /node/v1/renew`, on the mutual-TLS node API: the node's current certificate is its
//! credential). On every node with `cluster.nodeApi`: the renewal of its own certificate, and
//! `GET /node/v1/admission`, what an approved node needs to join the store. For `seiji node
//! join`: [`enroll`], the client that pins the cluster's root CA and the control node, and
//! [`read_token`].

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
use crate::cluster::{ACTIVE, DRAINING, HostFacts, LOST, PENDING, REMOVED};
use crate::config::{Config, NodeApi, Role, StoreKind, address_host, valid_address, valid_node_id};
use crate::node_api::{self, HEADER, Peer, ServerIdentity, VERSION};
use crate::pool::Pool;
use crate::store::{Enroll, Store, failed_check, now};

/// A node renews its certificate when less than this is left (10 days).
pub const RENEW_BEFORE: Duration = Duration::from_secs(10 * 86400);
/// How often `seiji serve` looks at its certificate's expiry.
pub const RENEW_CHECK: Duration = Duration::from_secs(3600);
/// A host that has not finished its TLS handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// At most this many enrollment requests run at once; the next ones get `503`.
const ENROLL_CONCURRENCY: usize = 16;
/// An enrollment request that takes longer gets `503`.
const ENROLL_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest enrollment request body.
const ENROLL_BODY_LIMIT: usize = 64 * 1024;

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
    /// The certificate request of the host's store key. Signed only for a node that joins
    /// `active`; a pending node sends it again with its admission request.
    #[serde(default)]
    pub store_csr_pem: String,
}

/// The answer to an enrollment: what the host needs to write its files and config. A `pending`
/// node gets no `voter`, `raft_join`, `users` or store certificate: they let it join the store,
/// so it asks for them at `POST /node/v1/admission` ([`Admission`]) once an admin approved it.
#[derive(Serialize, Deserialize)]
pub struct Enrollment {
    pub node_id: String,
    pub role: Role,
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
    /// The other nodes that are not removed, and where their node API answers.
    pub peers: Vec<EnrollPeer>,
    /// The model catalog.
    pub models: Vec<ModelEntry>,
    /// What an `active` node needs to join the store; `None` while it is `pending`.
    pub admission: Option<Admission>,
    /// The private key of the certificate. [`enroll`] fills it in on the host; it never leaves
    /// the host and is never sent.
    #[serde(skip)]
    pub key_pem: String,
    /// The host's store key, for its store certificates. Like `key_pem`, never sent.
    #[serde(skip)]
    pub store_key_pem: String,
}

/// What an approved node needs to join the store: `POST /node/v1/admission`, and part of an
/// enrollment that needs no approval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Admission {
    /// Join Raft as a voter; else as a read-only replica (`rqlited -raft-non-voter`).
    pub voter: bool,
    /// The Raft addresses of the store's voters, leader first, for `rqlited -join`; empty when
    /// the store is a SQLite file.
    pub raft_join: Vec<String>,
    /// The users, for the tenant accounts the host provisions.
    pub users: Vec<TenantUser>,
    /// The node's store certificate (`store.certFile`, `rqlited`'s), then the store CA's; valid
    /// [`ca::STORE_DAYS`]. Empty when the request had no store key.
    #[serde(default)]
    pub store_cert_pem: String,
    /// The store CA (`store.caFile`): the only issuer `rqlited` trusts.
    #[serde(default)]
    pub store_ca_pem: String,
}

/// The body of `POST /node/v1/admission`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionRequest {
    /// The certificate request of the node's store key.
    pub store_csr_pem: String,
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

/// A failure of this node, not of the request: logged in full, answered with a generic text,
/// since the caller of the enrollment endpoint is not yet authenticated.
fn failed(e: anyhow::Error) -> Refusal {
    tracing::error!("enrollment: {e:#}");
    refuse(StatusCode::INTERNAL_SERVER_ERROR, "the node failed; its log says why")
}

// ---- the control node ----

/// Starts the enrollment endpoint when the config has `cluster.enrollment`; `None` without it.
/// Its listener is not the node API's: server-only TLS with this node's certificate, then the
/// root, so that the joining host can check the chain against its pin. It serves only
/// `POST /node/v1/enroll`. It reads the certificate files again every `refresh`. Returns the
/// bound address. First it records this node's own certificate in `node_certs` (a node that
/// holds the enrollment CA signed it itself, at `seiji cluster init`), so that `seiji cluster
/// remove` revokes it like any other.
pub async fn start(pool: &Arc<Pool>, refresh: Duration, shutdown: CancellationToken) -> Result<Option<SocketAddr>> {
    let node = pool.config.node();
    let (Some(enrollment), Some(api)) = (node.enrollment.clone(), node.node_api.clone()) else { return Ok(None) };
    let own =
        std::fs::read_to_string(&api.cert_file).with_context(|| format!("reading {}", api.cert_file.display()))?;
    let serial = ca::peer_identity(&CertificateDer::from(pem_first(&own)?))?.serial;
    pool.store.record_cert(&node.node_id, &serial, ca::not_after(&own)?, now()).await?;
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
    let slots = Arc::new(tokio::sync::Semaphore::new(ENROLL_CONCURRENCY));
    let app = Router::new()
        .route("/node/v1/enroll", post(enroll_route))
        .layer(axum::extract::DefaultBodyLimit::max(ENROLL_BODY_LIMIT))
        .layer(axum::middleware::from_fn_with_state(slots, limit))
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

/// At most [`ENROLL_CONCURRENCY`] requests at once, each for at most [`ENROLL_TIMEOUT`]: the
/// callers of the enrollment endpoint are not authenticated yet.
async fn limit(
    State(slots): State<Arc<tokio::sync::Semaphore>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Ok(_slot) = slots.try_acquire_owned() else {
        return answer::<()>(Err(refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "the enrollment endpoint is busy; try again",
        )));
    };
    match tokio::time::timeout(ENROLL_TIMEOUT, next.run(req)).await {
        Ok(res) => res,
        Err(_) => answer::<()>(Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "the enrollment took too long; try again"))),
    }
}

async fn enroll_route(State(pool): State<Arc<Pool>>, body: axum::body::Bytes) -> Response {
    answer(enroll_node(&pool, &body).await)
}

/// Checks the token with one read before any other work, then the request; signs the
/// certificate, reads what the answer needs, then consumes the token and writes the node in
/// one store request: a refusal or a failure before that write leaves the token as it was.
async fn enroll_node(pool: &Pool, body: &[u8]) -> Result<Enrollment, Refusal> {
    let bad = |m: String| refuse(StatusCode::BAD_REQUEST, m);
    let token_refused =
        || refuse(StatusCode::FORBIDDEN, "the join token is not valid: unknown, wrong, expired, used up or revoked");
    let req: EnrollRequest = serde_json::from_slice(body).map_err(|e| bad(format!("invalid body: {e}")))?;
    let store = &pool.store;
    if !store.join_token_usable(&req.token, now()).await.map_err(failed)? {
        tracing::info!(node = %req.node_id, "enrollment refused: the join token is not valid");
        return Err(token_refused());
    }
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
    if let Some(host) = hosts.iter().find(|h| !ca::valid_host(h)) {
        return Err(bad(format!("advertise: {host:?} must be an IP address or a DNS name, without a wildcard")));
    }
    let url = pool.config.enrollment_url().unwrap_or_default();
    if let Some(host) = hosts.iter().find(|h| crate::config::url_host(&url).is_some_and(|u| u.eq_ignore_ascii_case(h)))
    {
        return Err(refuse(StatusCode::CONFLICT, format!("advertise: {host:?} is the enrollment endpoint's host")));
    }
    let (cert, root_ca_pem) = {
        let node = pool.config.node();
        let (enrollment, api) =
            node.enrollment.as_ref().zip(node.node_api.as_ref()).context("no enrollment CA").map_err(failed)?;
        let root = std::fs::read_to_string(&api.ca_file)
            .with_context(|| format!("reading {}", api.ca_file.display()))
            .map_err(failed)?;
        (sign(enrollment, &req.csr_pem, &req.node_id, &hosts)?, root)
    };

    let peers = store.nodes().await.map_err(failed)?;
    let peers = peers
        .into_iter()
        .filter(|n| n.state != REMOVED && n.id != req.node_id)
        .map(|n| EnrollPeer { role: n.capabilities.role, id: n.id, advertise: n.advertise })
        .collect();
    let models = crate::admin::models(store).await.map_err(|e| failed(anyhow!("{e}")))?.models;
    let mut admission = admission_for(store, false).await?;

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
                Some("join_token_valid") => token_refused(),
                Some("node_id_free") => refuse(
                    StatusCode::CONFLICT,
                    format!(
                        "node id {:?} is taken by a node of the cluster; pick another, or remove that node first",
                        req.node_id
                    ),
                ),
                Some("hosts_free") => refuse(
                    StatusCode::CONFLICT,
                    "a host of advertise, or the node id, is another node's id or one of its hosts",
                ),
                _ => failed(e),
            });
        }
    };
    let state = if joined.approval_required { PENDING } else { ACTIVE };
    tracing::info!(node = %req.node_id, serial = %cert.serial, state, "enrolled a node");
    admission.voter = joined.voter;
    // Only an active node reaches the store: a pending one gets its store certificate with its
    // admission, after an admin approved it.
    if !joined.approval_required {
        with_store_cert(pool, &mut admission, &req.node_id, &req.store_csr_pem, &req.advertise)?;
    }
    Ok(Enrollment {
        node_id: req.node_id,
        role: joined.role,
        labels: joined.labels,
        state: state.to_string(),
        cert_pem: cert.chain_pem,
        not_after: cert.not_after,
        root_ca_pem,
        peers,
        models,
        admission: (!joined.approval_required).then_some(admission),
        key_pem: String::new(),
        store_key_pem: String::new(),
    })
}

/// Signs a store certificate for `node_id`, for the key of `csr_pem`, naming the hosts of
/// `advertise`, with the store CA of `cluster.enrollment` (read at each call). Returns it with
/// the store CA's certificate. A request that cannot be signed is the caller's fault (`400`).
fn sign_store_cert(
    pool: &Pool,
    node_id: &str,
    csr_pem: &str,
    advertise: &[String],
) -> Result<(ca::NodeCert, String), Refusal> {
    let enrollment = pool.config.node().enrollment.as_ref();
    let enrollment =
        enrollment.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "this node does not sign store certificates"))?;
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    let ca_pem = read(&enrollment.store_ca_cert_file).map_err(failed)?;
    let key = read(&enrollment.store_ca_key_file).map_err(failed)?;
    let hosts: Vec<String> = advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
    let cert = ca::sign_store(&ca_pem, &key, csr_pem, node_id, &hosts, ca::STORE_DAYS)
        .map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("cannot sign the store certificate request: {e:#}")))?;
    Ok((cert, ca_pem))
}

/// Puts a store certificate for `csr_pem` into `admission`; nothing when `csr_pem` is empty.
fn with_store_cert(
    pool: &Pool,
    admission: &mut Admission,
    node_id: &str,
    csr_pem: &str,
    advertise: &[String],
) -> Result<(), Refusal> {
    if !csr_pem.is_empty() {
        let (cert, ca_pem) = sign_store_cert(pool, node_id, csr_pem, advertise)?;
        tracing::info!(node = %node_id, serial = %cert.serial, "issued a store certificate");
        admission.store_cert_pem = cert.chain_pem;
        admission.store_ca_pem = ca_pem;
    }
    Ok(())
}

/// The Raft join list and the users, for a node that may join the store as `voter` or not.
async fn admission_for(store: &Store, voter: bool) -> Result<Admission, Refusal> {
    let mut raft_join = Vec::new();
    if let Some(mut raft) = store.raft_nodes().await.map_err(failed)? {
        raft.sort_by_key(|n| !n.leader);
        raft_join = raft.into_iter().filter(|n| n.voter).map(|n| n.addr).collect();
    }
    let users = store.users().await.map_err(failed)?;
    let users = users.into_iter().map(|u| TenantUser { name: u.name, os_user: u.os_user }).collect();
    Ok(Admission { voter, raft_join, users, store_cert_pem: String::new(), store_ca_pem: String::new() })
}

/// The state of the calling node, when it may join the store: `active` or `draining`. A
/// `pending` node gets `409` until an admin approves it; any other gets `403`. Read at each call,
/// so an approval or a removal counts at once. Also the voter flag; a node that never enrolled
/// with a join token counts as a read-only replica.
async fn store_admitted(pool: &Pool, node: &str) -> Result<bool, Refusal> {
    match pool.store.node_admission(node).await.map_err(failed)? {
        Some((state, voter)) if state == ACTIVE || state == DRAINING => Ok(voter.unwrap_or(false)),
        Some((state, _)) if state == PENDING => Err(refuse(
            StatusCode::CONFLICT,
            format!("node {node:?} is pending: an admin must run `seiji cluster approve {node}`"),
        )),
        Some((state, _)) => Err(refuse(StatusCode::FORBIDDEN, format!("node {node:?} is {state}"))),
        None => Err(refuse(StatusCode::FORBIDDEN, format!("node {node:?} is not in the cluster"))),
    }
}

/// The advertise addresses of node `node`'s row.
async fn advertise_of(pool: &Pool, node: &str) -> Result<Vec<String>, Refusal> {
    let nodes = pool.store.nodes().await.map_err(failed)?;
    let row = nodes.into_iter().find(|n| n.id == node);
    Ok(row.ok_or_else(|| refuse(StatusCode::FORBIDDEN, format!("node {node:?} is not enrolled")))?.advertise)
}

/// `POST /node/v1/admission` on the node API: for the calling node, once it is `active` (or
/// `draining`, [`store_admitted`]), its voter flag, the Raft join list, the users and a store
/// certificate for the key of the request.
pub(crate) async fn admission(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    body: axum::body::Bytes,
) -> Response {
    let admitted = async {
        let req: AdmissionRequest =
            serde_json::from_slice(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("invalid body: {e}")))?;
        let voter = store_admitted(&pool, &peer.node).await?;
        let mut admission = admission_for(&pool.store, voter).await?;
        let advertise = advertise_of(&pool, &peer.node).await?;
        with_store_cert(&pool, &mut admission, &peer.node, &req.store_csr_pem, &advertise)?;
        Ok(admission)
    };
    answer(admitted.await)
}

/// `POST /node/v1/store-cert` on the node API: a new store certificate for the calling node,
/// while it is `active`, `draining` or `lost` (a node that comes back needs the store to
/// rejoin), so a node that is removed or pending loses the store within [`ca::STORE_DAYS`]. The
/// names are the node id and the hosts of its row. When the store does not answer (the
/// certificates of a cluster that was down too long expired, so Raft has no quorum), it decides
/// from [`ADMITTED`], the nodes as this node last read them.
pub(crate) async fn store_cert(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    body: axum::body::Bytes,
) -> Response {
    let issued = async {
        let req: RenewRequest =
            serde_json::from_slice(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, format!("invalid body: {e}")))?;
        let nodes = admitted_nodes(&pool).await?;
        let node = &peer.node;
        let row = nodes.into_iter().find(|n| n.id == *node);
        let row = match row {
            Some(r) if r.state == ACTIVE || r.state == DRAINING || r.state == LOST => r,
            Some(r) if r.state == PENDING => {
                return Err(refuse(
                    StatusCode::CONFLICT,
                    format!("node {node:?} is pending: an admin must run `seiji cluster approve {node}`"),
                ));
            }
            Some(r) => return Err(refuse(StatusCode::FORBIDDEN, format!("node {node:?} is {}", r.state))),
            None => return Err(refuse(StatusCode::FORBIDDEN, format!("node {node:?} is not in the cluster"))),
        };
        let (cert, _) = sign_store_cert(&pool, node, &req.csr_pem, &row.advertise)?;
        tracing::info!(node = %node, serial = %cert.serial, "renewed a store certificate");
        Ok(Renewed { cert_pem: cert.chain_pem, not_after: cert.not_after })
    };
    answer(issued.await)
}

/// Beside the store CA's certificate, on a node that signs store certificates: every node's id,
/// state and addresses as this node last read them from the store, for when the store does not
/// answer.
pub const ADMITTED: &str = "admitted.json";

/// A node as [`ADMITTED`] keeps it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownNode {
    pub id: String,
    pub state: String,
    pub advertise: Vec<String>,
}

fn admitted_file(config: &Config) -> Option<std::path::PathBuf> {
    Some(config.node().enrollment.as_ref()?.store_ca_cert_file.with_file_name(ADMITTED))
}

/// The nodes from the store, written to [`ADMITTED`] on the way; from that file when the store
/// does not answer.
async fn admitted_nodes(pool: &Pool) -> Result<Vec<KnownNode>, Refusal> {
    let file = admitted_file(&pool.config);
    match pool.store.nodes().await {
        Ok(rows) => {
            let nodes: Vec<KnownNode> =
                rows.into_iter().map(|n| KnownNode { id: n.id, state: n.state, advertise: n.advertise }).collect();
            if let Some(file) = &file
                && let Err(e) = serde_json::to_string(&nodes)
                    .map_err(anyhow::Error::from)
                    .and_then(|t| write_atomic(file, &t, 0o644))
            {
                tracing::warn!("writing {}: {e:#}", file.display());
            }
            Ok(nodes)
        }
        Err(e) => {
            let cached = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok());
            match cached.and_then(|text| serde_json::from_str(&text).ok()) {
                Some(nodes) => {
                    tracing::warn!("the store does not answer ({e:#}); deciding from the nodes as last read");
                    Ok(nodes)
                }
                None => Err(failed(e)),
            }
        }
    }
}

/// `seiji cluster store-cert`: signs a store certificate for `node_id` with this node's store CA,
/// without the store, for `days`, for the key of `csr_pem`. It names the hosts of `advertise`, or,
/// without them, those of the node's addresses in [`ADMITTED`]. The way out of a cluster whose
/// store certificates all expired.
pub fn offline_store_cert(
    config: &Config,
    node_id: &str,
    csr_pem: &str,
    days: i64,
    advertise: &[String],
) -> Result<ca::NodeCert> {
    let e = config.node().enrollment.as_ref().context("this node holds no store CA (no cluster.enrollment)")?;
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    let advertise = if advertise.is_empty() {
        let file = admitted_file(config).context("no store CA")?;
        let nodes: Vec<KnownNode> =
            serde_json::from_str(&read(&file)?).with_context(|| format!("reading {}", file.display()))?;
        let node = nodes.into_iter().find(|n| n.id == node_id);
        node.with_context(|| format!("{} does not know node {node_id:?}: give --advertise", file.display()))?.advertise
    } else {
        advertise.to_vec()
    };
    if let Some(bad) = advertise.iter().find(|a| !valid_address(a)) {
        bail!("--advertise {bad:?} is not host:port");
    }
    let hosts: Vec<String> = advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
    ca::sign_store(&read(&e.store_ca_cert_file)?, &read(&e.store_ca_key_file)?, csr_pem, node_id, &hosts, days)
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
        issue_renewal(&pool, &peer.node, &peer.serial, &req.csr_pem, &row.advertise).await
    };
    answer(renewed.await)
}

/// Signs a renewed certificate for `node_id`, naming the hosts of `advertise`, and records it.
/// `presented` is the serial of the certificate the node renews with.
async fn issue_renewal(
    pool: &Pool,
    node_id: &str,
    presented: &str,
    csr_pem: &str,
    advertise: &[String],
) -> Result<Renewed, Refusal> {
    let enrollment = pool.config.node().enrollment.as_ref();
    let enrollment =
        enrollment.ok_or_else(|| refuse(StatusCode::NOT_FOUND, "this node does not sign node certificates"))?;
    let hosts: Vec<String> = advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
    let cert = sign(enrollment, csr_pem, node_id, &hosts)?;
    if let Err(e) = pool.store.renew_cert(node_id, presented, &cert.serial, cert.not_after, now(), advertise).await {
        return Err(match failed_check(&e) {
            Some("node_enrolled") => {
                refuse(StatusCode::FORBIDDEN, format!("node {node_id:?} is not enrolled or removed"))
            }
            Some("cert_not_revoked") => {
                refuse(StatusCode::FORBIDDEN, "the certificate this node renews with is revoked")
            }
            Some("hosts_free") => {
                refuse(StatusCode::CONFLICT, "a host of the node's advertise is another node's id or one of its hosts")
            }
            _ => failed(e),
        });
    }
    tracing::info!(node = %node_id, serial = %cert.serial, "renewed a node certificate");
    Ok(Renewed { cert_pem: cert.chain_pem, not_after: cert.not_after })
}

// ---- every node: renewing its own certificates ----

/// Beside `store.certFile`: the nodes that sign store certificates, as this node last saw them.
pub const ENROLLERS: &str = "enrollers.json";

/// Renews this node's certificate when less than [`RENEW_BEFORE`] is left, and its store
/// certificate when less than [`ca::STORE_RENEW_DAYS`] are left, checking at start and every
/// [`RENEW_CHECK`], until `shutdown`. A node that signs store certificates also writes
/// [`ADMITTED`] at each check. Without `cluster.nodeApi` it does nothing.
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
            if pool.config.node().enrollment.is_some()
                && let Err((_, e)) = admitted_nodes(&pool).await
            {
                tracing::warn!("reading the nodes for {ADMITTED}: {e}");
            }
            let signers = enrolling_peers(&pool).await.ok();
            match renew_store_if_due(&pool.config, signers).await {
                Ok(Some(not_after)) => {
                    tracing::info!(not_after, "renewed this node's store certificate");
                    if let Err(e) = pool.store.reload_identity() {
                        tracing::warn!("the store's client keeps the old store certificate: {e:#}");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("renewing this node's store certificate: {e:#}; trying again in an hour"),
            }
        }
    });
}

/// The active and draining nodes other than this one that sign certificates
/// (`capabilities.enrollment`).
async fn enrolling_peers(pool: &Pool) -> Result<Vec<EnrollPeer>> {
    let me = &pool.config.node().node_id;
    let nodes = pool.store.nodes().await?;
    Ok(nodes
        .into_iter()
        .filter(|n| n.id != *me && (n.state == ACTIVE || n.state == DRAINING) && n.capabilities.enrollment)
        .map(|n| EnrollPeer { id: n.id, role: n.capabilities.role, advertise: n.advertise })
        .collect())
}

/// Renews this node's store certificate (`store.certFile`, for the key `store.keyFile`, which
/// stays) when less than [`ca::STORE_RENEW_DAYS`] are left; `None` when it did not, or when the
/// node has no store certificate. A node that holds the store CA signs its own; any other asks
/// `signers` over the node API, which answer only while it is `active`, `draining` or `lost`.
/// Without `signers`, or with none (at start, before the store opens, when the certificate may
/// have expired), it reads them from [`ENROLLERS`]; with some it writes that file. The new
/// certificate must chain to `store.caFile`, be for `store.keyFile` and name this node, or it is
/// refused and the old one stays. It is put in place through a new file and a rename; `rqlited`
/// reloads it, and the caller reloads the store's client.
pub async fn renew_store_if_due(config: &Config, signers: Option<Vec<EnrollPeer>>) -> Result<Option<i64>> {
    let node = config.node();
    let (Some(api), StoreKind::Rqlite, Some(cert_file), Some(key_file)) =
        (node.node_api.as_ref(), config.store.kind, &config.store.cert_file, &config.store.key_file)
    else {
        return Ok(None);
    };
    let read = |p: &Path| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()));
    if read(cert_file).and_then(|pem| ca::not_after(&pem)).is_ok_and(|t| t - now() >= ca::STORE_RENEW_DAYS * 86400) {
        return Ok(None);
    }
    let csr_pem = ca::request_for(&read(key_file)?, &node.node_id)?;
    let enrollers = cert_file.with_file_name(ENROLLERS);
    let renewed = if let Some(e) = &node.enrollment {
        let hosts: Vec<String> = node.advertise.iter().filter_map(|a| address_host(a)).map(str::to_string).collect();
        let cert = ca::sign_store(
            &read(&e.store_ca_cert_file)?,
            &read(&e.store_ca_key_file)?,
            &csr_pem,
            &node.node_id,
            &hosts,
            ca::STORE_DAYS,
        )?;
        Renewed { cert_pem: cert.chain_pem, not_after: cert.not_after }
    } else {
        let from_store = signers.as_ref().is_some_and(|s| !s.is_empty());
        let signers = match signers {
            Some(s) if !s.is_empty() => s,
            _ => {
                serde_json::from_str(&read(&enrollers)?).with_context(|| format!("reading {}", enrollers.display()))?
            }
        };
        let client = node_api::Client::new(api)?;
        let request = RenewRequest { csr_pem };
        let mut errors = Vec::new();
        let mut renewed = None;
        'peers: for peer in &signers {
            for addr in &peer.advertise {
                match client.store_cert(&peer.id, addr, &request).await {
                    Ok(r) => {
                        renewed = Some(r);
                        break 'peers;
                    }
                    Err(e) => errors.push(format!("{e:#}")),
                }
            }
        }
        let renewed = renewed.with_context(|| {
            if errors.is_empty() { "no node signs store certificates".to_string() } else { errors.join("; ") }
        })?;
        if from_store && !signers.is_empty() {
            write_atomic(&enrollers, &serde_json::to_string(&signers)?, 0o644)?;
        }
        renewed
    };
    let store_ca = config.store.ca_file.as_ref().context("store.caFile is not set")?;
    ca::check_store_cert(&renewed.cert_pem, &read(store_ca)?, &read(key_file)?, &node.node_id)
        .context("refused the renewed store certificate; the old one stays")?;
    write_atomic(cert_file, &renewed.cert_pem, 0o644)?;
    Ok(Some(renewed.not_after))
}

/// Renews this node's certificate now, with a new key: a node that holds the enrollment CA signs
/// it itself; any other asks the active nodes that hold it, over the node API, with its current
/// certificate. Writes the new key to `<keyFile>.next` (mode `600`), then `certFile` (mode `644`),
/// then renames the key over `keyFile`, each step atomic: a crash leaves either the old pair, or
/// the new certificate with its key in `.next`, which [`finish_key_swap`] puts in place at the
/// next start. The node API and the enrollment listener take the files at their next read.
/// (The store uses the store certificate instead: [`renew_store_if_due`].) Returns the new
/// certificate's expiry.
pub async fn renew_now(pool: &Pool) -> Result<i64> {
    let node = pool.config.node();
    let api = node.node_api.as_ref().context("this node has no cluster.nodeApi, so no certificate to renew")?;
    finish_key_swap(api)?;
    let request = ca::node_request(&node.node_id)?;
    let renewed = if node.enrollment.is_some() {
        let current = node_api::read_certs(&api.cert_file)?;
        let presented = ca::peer_identity(&current[0])?.serial;
        issue_renewal(pool, &node.node_id, &presented, &request.csr_pem, &node.advertise)
            .await
            .map_err(|(_, m)| anyhow!(m))?
    } else {
        renew_from_peers(pool, &request.csr_pem).await?
    };
    let leaf = CertificateDer::from(pem_first(&renewed.cert_pem)?);
    if ca::peer_identity(&leaf)?.node_id != node.node_id {
        bail!("the renewed certificate names another node");
    }
    let next = next_key(&api.key_file)?;
    write_atomic(&next, &request.key_pem, 0o600)?;
    write_atomic(&api.cert_file, &renewed.cert_pem, 0o644)?;
    std::fs::rename(&next, &api.key_file).with_context(|| format!("replacing {}", api.key_file.display()))?;
    Ok(renewed.not_after)
}

/// Where a renewal writes the new key before the certificate: `<keyFile>.next`.
fn next_key(key_file: &Path) -> Result<std::path::PathBuf> {
    let name = key_file.file_name().context("cluster.nodeApi.keyFile names no file")?.to_string_lossy();
    Ok(key_file.with_file_name(format!("{name}.next")))
}

/// Finishes a renewal that stopped between its certificate and its key: when `<keyFile>.next`
/// is there and belongs to `certFile`, it becomes `keyFile`; otherwise (the renewal stopped
/// before the certificate) it is deleted and the old pair stays. `seiji serve` runs it before
/// the node API starts.
pub fn finish_key_swap(api: &NodeApi) -> Result<()> {
    let next = next_key(&api.key_file)?;
    if next.symlink_metadata().is_err() {
        return Ok(());
    }
    if node_api::pair_matches(&api.cert_file, &next) {
        std::fs::rename(&next, &api.key_file).with_context(|| format!("replacing {}", api.key_file.display()))?;
        tracing::info!("finished a renewal: {} holds the key of the new certificate", api.key_file.display());
    } else {
        std::fs::remove_file(&next).with_context(|| format!("deleting {}", next.display()))?;
    }
    Ok(())
}

async fn renew_from_peers(pool: &Pool, csr_pem: &str) -> Result<Renewed> {
    let me = &pool.config.node().node_id;
    let client = pool.peers.client(&pool.config)?;
    let request = RenewRequest { csr_pem: csr_pem.to_string() };
    let mut errors = Vec::new();
    for peer in pool.store.nodes().await? {
        if peer.id == *me || peer.state != ACTIVE || !peer.capabilities.enrollment {
            continue;
        }
        for addr in &peer.advertise {
            match client.renew(&peer.id, addr, &request).await {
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

/// The join token for `seiji node join --token <arg>`: `-` reads it from stdin (on a terminal,
/// a prompt without echo); any other value is a regular file (not a symlink) that only its owner
/// may read or write, owned by root, by this account or by the account that ran sudo
/// (`SUDO_UID`), read from the handle it was checked on. A token itself as the argument is
/// refused: a command line is visible to every account of the host.
pub fn read_token(arg: &str) -> Result<String> {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    if arg == "-" {
        return crate::client::read_token();
    }
    if arg.starts_with(crate::store::JOIN_TOKEN_PREFIX) {
        bail!("never put a join token on the command line: give --token - and paste it, or a file of mode 600");
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(arg)
        .with_context(|| format!("opening the join token file {arg} (a symlink is refused)"))?;
    let meta = file.metadata().with_context(|| format!("reading the join token file {arg}"))?;
    if !meta.is_file() {
        bail!("the join token file {arg} is not a regular file");
    }
    let me = unsafe { libc::geteuid() };
    let sudo = std::env::var("SUDO_UID").ok().and_then(|u| u.parse::<u32>().ok());
    if meta.uid() != 0 && meta.uid() != me && Some(meta.uid()) != sudo {
        bail!("the join token file {arg} belongs to uid {}: it must be root's or yours", meta.uid());
    }
    if meta.mode() & 0o077 != 0 {
        bail!("the join token file {arg} has mode {:o}; make it 600", meta.mode() & 0o777);
    }
    let mut token = String::new();
    file.take(64 * 1024).read_to_string(&mut token).with_context(|| format!("reading the join token file {arg}"))?;
    let token = token.trim();
    if token.is_empty() {
        bail!("the join token file {arg} is empty");
    }
    Ok(token.to_string())
}

// ---- the joining host ----

/// Enrolls this host at the enrollment endpoint `url` (`https://host:port`) of the control node
/// `control` with a join token. Makes a key pair (the key stays here), then sends the token,
/// `node_id` (empty: from the host name, see [`node_id_from`]), the certificate request, `host`
/// and `advertise`. The TLS connection is accepted only when the server's chain leads to the
/// root CA whose SHA-256 is `ca_pin` (`sha256:<hex>`), whatever other CAs would say, and its
/// certificate is node `control`'s: the token goes to no other server, another node of the
/// cluster included. Returns the answer with the key in [`Enrollment::key_pem`].
pub async fn enroll(
    url: &str,
    control: &str,
    token: &str,
    ca_pin: &str,
    node_id: &str,
    advertise: &[String],
    host: &HostFacts,
) -> Result<Enrollment> {
    let pin = parse_pin(ca_pin)?;
    if !valid_node_id(control) {
        bail!("--control {control:?} is not a node id");
    }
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
    // The store key: its certificate comes only with the node's admission.
    let store = ca::node_request(&node_id)?;
    let body = EnrollRequest {
        token: token.to_string(),
        node_id: node_id.clone(),
        csr_pem: request.csr_pem,
        host: host.clone(),
        advertise: advertise.to_vec(),
        store_csr_pem: store.csr_pem,
    };
    let res = pinned_client(&pin, control)?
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
    enrollment.store_key_pem = store.key_pem;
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
pub fn hostname() -> Result<String> {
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

/// A client that trusts only a server chain that holds the certificate `pin` names, with a
/// certificate of node `control`.
fn pinned_client(pin: &str, control: &str) -> Result<reqwest::Client> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = PinnedRoot { pin: pin.to_string(), control: control.to_string(), provider: provider.clone() };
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
/// as any TLS client checks it; and the certificate must be the control node's.
#[derive(Debug)]
struct PinnedRoot {
    pin: String,
    control: String,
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
        let verified = chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)?;
        let named = ca::peer_identity(end_entity).map(|id| id.node_id).unwrap_or_default();
        if named != self.control {
            tracing::warn!("enrollment: the server's certificate is node {named:?}'s, not {:?}'s", self.control);
            return Err(rustls::Error::General(format!(
                "the server's certificate names node {named:?}, not the control node {:?}",
                self.control
            )));
        }
        Ok(verified)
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

    #[test]
    fn a_join_token_comes_from_stdin_or_a_private_file_never_the_command_line() {
        let err = read_token("sjn_0123456789ab_secret").unwrap_err().to_string();
        assert!(err.contains("never put a join token on the command line"), "{err}");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, "sjn_0123456789ab_secret\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = read_token(file.to_str().unwrap()).unwrap_err().to_string();
        assert!(err.contains("has mode 644; make it 600"), "{err}");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token(file.to_str().unwrap()).unwrap(), "sjn_0123456789ab_secret");

        // Not through a symlink, and only a regular file.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let err = format!("{:#}", read_token(link.to_str().unwrap()).unwrap_err());
        assert!(err.contains("a symlink is refused"), "{err}");
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        let err = format!("{:#}", read_token(sub.to_str().unwrap()).unwrap_err());
        assert!(err.contains("not a regular file"), "{err}");
    }
}
