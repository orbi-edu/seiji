//! The node API: `/node/v1/…` between the nodes of a cluster, on its own listener. Mutual TLS
//! with the cluster CA: a peer needs a certificate that chains to the root (`cluster.nodeApi.caFile`)
//! and whose serial is not on the deny list (`revoked_certs`). Every request and response carries
//! `Seiji-Node-Api: 1`. Besides `ping`, a node asks a lease's home node to admit and boot it
//! (`POST /node/v1/leases/{id}/boot`) and to run each request on it (`POST /node/v1/leases/{id}/call`).

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Path as UrlPath, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::{IncomingStream, Listener};
use axum::{Json, Router};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert, ServerConfig, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::ca;
use crate::cluster::{ACTIVE, DRAINING, NodeRow};
use crate::config::{Config, NodeApi, Platform};
use crate::mcp::LeaseTool;
use crate::pool::{Pool, valid_lease_id};
use crate::store::{NodeRefused, Store, node_refused};

/// The header every node API request and response carries, with [`VERSION`].
pub const HEADER: &str = "seiji-node-api";
/// The node API version this node speaks.
pub const VERSION: &str = "1";
/// How often `seiji serve` reads the deny list again.
pub const DENY_LIST_REFRESH: Duration = Duration::from_secs(5);
/// A peer that has not finished its TLS handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The node at the other end of a node API connection, from its verified certificate. Handlers
/// take it as `ConnectInfo<Peer>`.
#[derive(Debug, Clone)]
pub struct Peer {
    pub node: String,
    pub serial: String,
    pub addr: SocketAddr,
}

/// `GET /node/v1/ping`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ping {
    /// The answering node's id.
    pub node: String,
    /// The answering node's Seiji version.
    pub version: String,
    /// The caller's node id, as the answering node read it from the caller's certificate.
    pub peer: String,
    /// The answering node's clock, unix seconds, for `seiji doctor --cluster`; 0 from a node
    /// that does not send it.
    #[serde(default)]
    pub time: i64,
}

/// The body of `POST /node/v1/leases/{id}/boot`: admit lease `id` for the user on this node, as
/// `acquire_device` does, and boot its device.
#[derive(Debug, Serialize, Deserialize)]
pub struct BootRequest {
    pub user_id: i64,
    pub platform: Platform,
    pub model: String,
}

/// The body of `POST /node/v1/leases/{id}/call`: one request on lease `id`, for a user. The home
/// node reads the user again and runs today's checks, the owner check included.
#[derive(Debug, Serialize, Deserialize)]
pub struct LeaseCall {
    pub user_id: i64,
    pub op: LeaseOp,
}

/// A request on a lease that runs on its home node.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LeaseOp {
    /// An MCP lease tool; answers its `CallToolResult`.
    Tool { call: Box<LeaseTool> },
    /// `POST /v1/leases/{id}/viewer`; answers a `ViewerLink`.
    Viewer { control: bool },
    /// `POST /v1/admin/leases/{id}/viewer`, with the admin as the user; answers a `ViewerLink`.
    AdminViewer { control: bool },
    /// `GET /v1/leases/{id}/screenshot.jpg`; answers the JPEG in base64.
    Screenshot,
}

/// What the home node answers to a boot or a lease call.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer<T> {
    Ok(T),
    /// The request failed with `message`. `node_refused`: the node, not the user, refused an
    /// admission, so placement tries the next node.
    Err {
        message: String,
        node_refused: bool,
    },
}

impl<T> Answer<T> {
    fn of(result: Result<T>) -> Self {
        match result {
            Ok(v) => Answer::Ok(v),
            Err(e) => Answer::Err { message: format!("{e:#}"), node_refused: node_refused(&e) },
        }
    }

    pub fn into_result(self) -> Result<T> {
        match self {
            Answer::Ok(v) => Ok(v),
            Answer::Err { message, node_refused: true } => Err(anyhow!(NodeRefused(message))),
            Answer::Err { message, node_refused: false } => Err(anyhow!(message)),
        }
    }
}

/// Starts the node API when the config has `cluster.nodeApi`; `None` without it. The deny list
/// (the one this node's [`Peers`] check servers against) is read before the listener opens,
/// then every `deny_list_refresh`. It stops with `shutdown`. Returns the bound address.
pub async fn start(
    pool: &Arc<Pool>,
    deny_list_refresh: Duration,
    shutdown: CancellationToken,
) -> Result<Option<SocketAddr>> {
    let Some(api) = pool.config.node().node_api.clone() else { return Ok(None) };
    crate::join::finish_key_swap(&api)?;
    let deny = pool.peers.deny.clone();
    deny.refresh(&pool.store).await.context("reading the deny list")?;
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let identity = ServerIdentity::load(&api.cert_file, &api.key_file, None, provider.clone())?;
    let tls = TlsAcceptor::from(server_config(&api, deny.clone(), identity.clone(), provider)?);
    let tcp =
        TcpListener::bind(&api.listen).await.with_context(|| format!("binding the node API on {}", api.listen))?;
    let addr = tcp.local_addr()?;

    let store = pool.store.clone();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(deny_list_refresh);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(e) = deny.refresh(&store).await {
                        tracing::warn!("node API: reading the deny list: {e:#}; the last list stays");
                    }
                    identity.reload_logged("node API");
                }
                _ = stop.cancelled() => return,
            }
        }
    });

    let (conns_tx, conns) = mpsc::channel(64);
    tokio::spawn(accept_loop(tcp, tls, conns_tx, shutdown.clone()));
    let app = router(pool.clone()).into_make_service_with_connect_info::<Peer>();
    tokio::spawn(async move {
        if let Err(e) =
            axum::serve(NodeListener { conns }, app).with_graceful_shutdown(shutdown.cancelled_owned()).await
        {
            tracing::error!("node API: {e:#}");
        }
    });
    Ok(Some(addr))
}

fn router(pool: Arc<Pool>) -> Router {
    // The lease routes act for users: only for an `active` or `draining` caller whose
    // certificate is not revoked.
    let leases = Router::new()
        .route("/node/v1/leases/{id}/boot", post(boot))
        .route("/node/v1/leases/{id}/call", post(call))
        .route_layer(axum::middleware::from_fn_with_state(pool.clone(), admitted_peer));
    Router::new()
        .route("/node/v1/ping", get(ping))
        .route("/node/v1/renew", post(crate::join::renew))
        .route("/node/v1/admission", post(crate::join::admission))
        // It checks the caller's state itself: a `lost` node may renew, to rejoin.
        .route("/node/v1/store-cert", post(crate::join::store_cert))
        .merge(leases)
        .layer(axum::middleware::from_fn(check_version))
        .with_state(pool)
}

async fn ping(State(pool): State<Arc<Pool>>, ConnectInfo(peer): ConnectInfo<Peer>) -> Json<Ping> {
    Json(Ping {
        node: pool.config.node().node_id.clone(),
        version: env!("CARGO_PKG_VERSION").into(),
        peer: peer.node,
        time: crate::store::now(),
    })
}

/// Lets only a peer whose node row is `active` or `draining` reach the lease routes: a node that
/// waits for approval (`pending`), a `removed` node and a node without a row act for no user,
/// whatever certificate they hold. Reads the row at each request, so an approval or a removal
/// counts at once. A connection whose certificate went on the deny list after its handshake is
/// refused too, even when the node id is in use again (a node that joined anew).
async fn admitted_peer(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    req: Request,
    next: Next,
) -> Response {
    if pool.peers.deny.contains(&peer.serial) {
        tracing::info!(peer = %peer.node, serial = %peer.serial, "node API: refused a revoked certificate");
        return (StatusCode::FORBIDDEN, format!("the certificate {} of node {:?} is revoked", peer.serial, peer.node))
            .into_response();
    }
    match pool.store.node_state(&peer.node).await {
        Ok(Some(state)) if state == ACTIVE || state == DRAINING => next.run(req).await,
        Ok(state) => {
            let state = state.unwrap_or_else(|| "not in the cluster".into());
            tracing::info!(peer = %peer.node, %state, "node API: refused a lease request");
            let message = format!("node {:?} is {state}; only an active or draining node may act on leases", peer.node);
            (StatusCode::FORBIDDEN, message).into_response()
        }
        Err(e) => (StatusCode::SERVICE_UNAVAILABLE, format!("reading the state of node {:?}: {e:#}", peer.node))
            .into_response(),
    }
}

/// `POST /node/v1/leases/{id}/boot`. The boot runs on its own task: it finishes even when the
/// asking node goes away. When the connection closes before the answer (axum then drops this
/// handler), nobody gets the lease: [`UnansweredBoot`] ends it unbilled once the boot is done.
async fn boot(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(req): Json<BootRequest>,
) -> Response {
    if !valid_lease_id(&id) {
        return (StatusCode::BAD_REQUEST, format!("{id:?} is not a lease id")).into_response();
    }
    tracing::info!(lease = %id, peer = %peer.node, user_id = req.user_id, model = %req.model, "boot for a peer");
    let booting = pool.clone();
    let mut guard =
        UnansweredBoot { pool, task: Some(tokio::spawn(async move { booting.boot_for_peer(id, req).await })) };
    let task = guard.task.as_mut().expect("the boot task");
    let result = task.await.unwrap_or_else(|e| Err(anyhow!("the boot stopped: {e}")));
    guard.task = None;
    Json(Answer::of(result)).into_response()
}

/// The boot task of a [`boot`] handler, until the handler has its result. Dropped with the task
/// still in it (the asking node closed the connection), it ends the lease the boot makes,
/// unbilled as `boot_failed`, and deletes its device: the asking node never learns of it.
struct UnansweredBoot {
    pool: Arc<Pool>,
    task: Option<tokio::task::JoinHandle<Result<crate::pool::LeaseView>>>,
}

impl Drop for UnansweredBoot {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        let pool = self.pool.clone();
        runtime.spawn(async move {
            let Ok(Ok(lease)) = task.await else { return };
            tracing::warn!(lease = %lease.lease_id, "the asking node left before the boot's answer; ending the lease");
            if let Err(e) = pool.end_unanswered(&lease.lease_id).await {
                tracing::warn!(lease = %lease.lease_id, "ending a lease whose boot nobody heard: {e:#}");
            }
        });
    }
}

/// `POST /node/v1/leases/{id}/call`. Like a boot, the request runs on its own task.
async fn call(
    State(pool): State<Arc<Pool>>,
    ConnectInfo(peer): ConnectInfo<Peer>,
    UrlPath(id): UrlPath<String>,
    Json(call): Json<LeaseCall>,
) -> Response {
    if !valid_lease_id(&id) {
        return (StatusCode::BAD_REQUEST, format!("{id:?} is not a lease id")).into_response();
    }
    tracing::debug!(lease = %id, peer = %peer.node, user_id = call.user_id, "lease call for a peer");
    let task = tokio::spawn(async move { pool.call_for_peer(&id, call).await });
    Json(Answer::of(task.await.unwrap_or_else(|e| Err(anyhow!("the request stopped: {e}"))))).into_response()
}

/// Refuses a request without `Seiji-Node-Api: 1` with `400`, and puts the header on every
/// response.
pub(crate) async fn check_version(req: Request, next: Next) -> Response {
    let mut res = match req.headers().get(HEADER) {
        Some(v) if v == VERSION => next.run(req).await,
        Some(v) => (
            StatusCode::BAD_REQUEST,
            format!(
                "node API version {:?} is not supported; this node speaks version {VERSION}",
                v.to_str().unwrap_or("?")
            ),
        )
            .into_response(),
        None => (StatusCode::BAD_REQUEST, format!("missing the {HEADER} header; this node speaks version {VERSION}"))
            .into_response(),
    };
    res.headers_mut().insert(HEADER, HeaderValue::from_static(VERSION));
    res
}

/// Accepts TCP connections and runs each TLS handshake on its own task, so a slow peer holds
/// up no other. Verified connections go to [`NodeListener`].
async fn accept_loop(
    tcp: TcpListener,
    tls: TlsAcceptor,
    conns: mpsc::Sender<(TlsStream<TcpStream>, Peer)>,
    shutdown: CancellationToken,
) {
    loop {
        let (stream, addr) = tokio::select! {
            accepted = tcp.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!("node API: accept: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = conns.closed() => return,
            _ = shutdown.cancelled() => return,
        };
        let (tls, conns) = (tls.clone(), conns.clone());
        tokio::spawn(async move {
            let io = match tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(stream)).await {
                Ok(Ok(io)) => io,
                Ok(Err(e)) => return tracing::info!("node API: refused {addr}: {e}"),
                Err(_) => return tracing::info!("node API: refused {addr}: no TLS handshake in {HANDSHAKE_TIMEOUT:?}"),
            };
            let Some(cert) = io.get_ref().1.peer_certificates().and_then(|c| c.first()) else { return };
            match ca::peer_identity(cert) {
                Ok(id) => {
                    let peer = Peer { node: id.node_id, serial: id.serial, addr };
                    let _ = conns.send((io, peer)).await;
                }
                Err(e) => tracing::info!("node API: refused {addr}: {e:#}"),
            }
        });
    }
}

/// The verified connections of [`accept_loop`], for `axum::serve`. Its address type is the peer.
struct NodeListener {
    conns: mpsc::Receiver<(TlsStream<TcpStream>, Peer)>,
}

impl Listener for NodeListener {
    type Io = TlsStream<TcpStream>;
    type Addr = Peer;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.conns.recv().await {
            Some(conn) => conn,
            // The accept loop stopped at shutdown; axum stops asking.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Peer> {
        Err(std::io::Error::other("a node API listener has peers, not a local address of its own"))
    }
}

impl Connected<IncomingStream<'_, NodeListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, NodeListener>) -> Self {
        stream.remote_addr().clone()
    }
}

/// The serials of `revoked_certs`, as the node last read them.
#[derive(Debug, Clone, Default)]
struct DenyList(Arc<RwLock<HashSet<String>>>);

impl DenyList {
    fn contains(&self, serial: &str) -> bool {
        self.0.read().unwrap_or_else(|e| e.into_inner()).contains(serial)
    }

    /// How many serials the list holds. The deny list only grows, so a new size means a new
    /// revocation.
    fn len(&self) -> usize {
        self.0.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    async fn refresh(&self, store: &Store) -> Result<()> {
        let serials = store.revoked_certs().await?.into_iter().map(|r| r.serial).collect();
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = serials;
        Ok(())
    }
}

/// The client certificate check: the chain to the root (webpki), then the deny list, at every
/// handshake.
#[derive(Debug)]
struct DenyListVerifier {
    chain: Arc<dyn ClientCertVerifier>,
    deny: DenyList,
}

impl ClientCertVerifier for DenyListVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.chain.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let verified = self.chain.verify_client_cert(end_entity, intermediates, now)?;
        let id = ca::peer_identity(end_entity)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))?;
        if self.deny.contains(&id.serial) {
            tracing::info!("node API: refused node {:?}: certificate {} is revoked", id.node_id, id.serial);
            return Err(rustls::Error::InvalidCertificate(CertificateError::Revoked));
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chain.supported_verify_schemes()
    }
}

/// TLS 1.3 with this node's certificate; client certificates required, chained to the root.
fn server_config(
    api: &NodeApi,
    deny: DenyList,
    identity: Arc<ServerIdentity>,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<ServerConfig>> {
    let mut roots = RootCertStore::empty();
    for cert in read_certs(&api.ca_file)? {
        roots.add(cert).with_context(|| format!("reading {}", api.ca_file.display()))?;
    }
    let chain = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .with_context(|| format!("no CA certificate in {}", api.ca_file.display()))?;
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(DenyListVerifier { chain, deny }))
        .with_cert_resolver(identity);
    Ok(Arc::new(config))
}

pub(crate) fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("reading {}", path.display()))?;
    if certs.is_empty() {
        bail!("no certificate in {}", path.display());
    }
    Ok(certs)
}

/// The certificate a TLS server of this node shows: `cluster.nodeApi.certFile` and `keyFile`,
/// read again when either file changes, so a renewed certificate is served without a restart.
/// A pair that does not match (one file written, the other not yet) keeps the last good one.
#[derive(Debug)]
pub(crate) struct ServerIdentity {
    files: IdentityFiles,
    current: RwLock<(Stamp, Arc<CertifiedKey>)>,
}

#[derive(Debug)]
struct IdentityFiles {
    cert: PathBuf,
    key: PathBuf,
    /// More certificates sent after the chain: the enrollment listener sends the root.
    extra: Option<PathBuf>,
    provider: Arc<CryptoProvider>,
}

/// When and how large each file of a [`ServerIdentity`] was when it was read.
type Stamp = Vec<Option<(SystemTime, u64)>>;

fn stamp_of<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> Stamp {
    files.into_iter().map(|f| std::fs::metadata(f).ok().and_then(|m| Some((m.modified().ok()?, m.len())))).collect()
}

/// Whether the key in `key` belongs to the certificate in `cert`.
pub(crate) fn pair_matches(cert: &Path, key: &Path) -> bool {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    IdentityFiles { cert: cert.to_path_buf(), key: key.to_path_buf(), extra: None, provider }.read().is_ok()
}

impl IdentityFiles {
    fn stamp(&self) -> Stamp {
        stamp_of([&self.cert, &self.key].into_iter().chain(self.extra.as_ref()))
    }

    fn read(&self) -> Result<Arc<CertifiedKey>> {
        let mut certs = read_certs(&self.cert)?;
        if let Some(extra) = &self.extra {
            certs.extend(read_certs(extra)?);
        }
        let key = PrivateKeyDer::from_pem_file(&self.key).with_context(|| format!("reading {}", self.key.display()))?;
        let key = CertifiedKey::from_der(certs, key, &self.provider)
            .with_context(|| format!("{} and {} do not match", self.cert.display(), self.key.display()))?;
        Ok(Arc::new(key))
    }
}

impl ServerIdentity {
    pub(crate) fn load(
        cert: &Path,
        key: &Path,
        extra: Option<&Path>,
        provider: Arc<CryptoProvider>,
    ) -> Result<Arc<Self>> {
        let files = IdentityFiles {
            cert: cert.to_path_buf(),
            key: key.to_path_buf(),
            extra: extra.map(Path::to_path_buf),
            provider,
        };
        let current = RwLock::new((files.stamp(), files.read()?));
        Ok(Arc::new(Self { files, current }))
    }

    /// Reads the files again when they changed since the last good read. Returns true when it
    /// took a new certificate.
    pub(crate) fn reload(&self) -> Result<bool> {
        let stamp = self.files.stamp();
        if self.current.read().unwrap_or_else(|e| e.into_inner()).0 == stamp {
            return Ok(false);
        }
        let key = self.files.read()?;
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = (stamp, key);
        Ok(true)
    }

    /// [`ServerIdentity::reload`], with a log line for a new certificate or a failure.
    pub(crate) fn reload_logged(&self, what: &str) {
        match self.reload() {
            Ok(true) => tracing::info!("{what}: serving the certificate in {}", self.files.cert.display()),
            Ok(false) => {}
            Err(e) => tracing::warn!("{what}: reading the certificate again: {e:#}; the last one stays"),
        }
    }
}

impl ResolvesServerCert for ServerIdentity {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current.read().unwrap_or_else(|e| e.into_inner()).1.clone())
    }
}

/// A node API client: this node's certificate as its identity, only the cluster root trusted,
/// the version header on every request. Each connection is to one node, named by the caller:
/// the peer's certificate must chain to the root, name the host dialed, name that node (its CN)
/// and not be on the deny list, so another node of the cluster cannot answer for it.
#[derive(Clone)]
pub struct Client {
    tls: Arc<ClientTls>,
    by_node: Arc<StdMutex<HashMap<String, reqwest::Client>>>,
}

struct ClientTls {
    provider: Arc<CryptoProvider>,
    roots: Arc<RootCertStore>,
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    deny: DenyList,
}

impl Client {
    /// A client with `api`'s identity and an empty deny list.
    pub fn new(api: &NodeApi) -> Result<Self> {
        Self::with_deny_list(api, DenyList::default())
    }

    fn with_deny_list(api: &NodeApi, deny: DenyList) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for cert in read_certs(&api.ca_file)? {
            roots.add(cert).with_context(|| format!("reading {}", api.ca_file.display()))?;
        }
        let certs = read_certs(&api.cert_file)?;
        let key = PrivateKeyDer::from_pem_file(&api.key_file)
            .with_context(|| format!("reading {}", api.key_file.display()))?;
        CertifiedKey::from_der(certs.clone(), key.clone_key(), &provider)
            .context("cluster.nodeApi.certFile and cluster.nodeApi.keyFile do not match")?;
        let tls = ClientTls { provider, roots: Arc::new(roots), certs, key, deny };
        Ok(Self { tls: Arc::new(tls), by_node: Arc::default() })
    }

    /// The HTTP client for connections to node `node`, made at the first call.
    fn http(&self, node: &str) -> Result<reqwest::Client> {
        let mut by_node = self.by_node.lock().expect("client mutex");
        if let Some(http) = by_node.get(node) {
            return Ok(http.clone());
        }
        let t = &self.tls;
        let chain = WebPkiServerVerifier::builder_with_provider(t.roots.clone(), t.provider.clone())
            .build()
            .context("the cluster root CA")?;
        let verifier = PeerVerifier { node: node.to_string(), chain, deny: t.deny.clone() };
        let tls = rustls::ClientConfig::builder_with_provider(t.provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(t.certs.clone(), t.key.clone_key())
            .context("cluster.nodeApi.certFile and cluster.nodeApi.keyFile")?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_static(VERSION));
        // No overall timeout: a lease call lasts as long as its run. Each call sets its own.
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .https_only(true)
            .default_headers(headers)
            .user_agent(crate::USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .tcp_keepalive(Duration::from_secs(30))
            .build()
            .context("building the node API client")?;
        by_node.insert(node.to_string(), http.clone());
        Ok(http)
    }

    /// `GET /node/v1/ping` on `node` at `addr` (`host:port`, one of its `cluster.advertise`).
    pub async fn ping(&self, node: &str, addr: &str) -> Result<Ping> {
        let res = self
            .http(node)?
            .get(format!("https://{addr}/node/v1/ping"))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("node API of {node} at {addr}"))?;
        let body = answer_body(res, addr).await?;
        serde_json::from_slice(&body).with_context(|| format!("node API at {addr}: reading the ping"))
    }

    /// `POST /node/v1/renew` on `node` at `addr`, a node that holds the enrollment CA: a new
    /// certificate for this node, for the key of `req`.
    pub async fn renew(&self, node: &str, addr: &str, req: &crate::join::RenewRequest) -> Result<crate::join::Renewed> {
        let res = self
            .http(node)?
            .post(format!("https://{addr}/node/v1/renew"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(req)?)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("node API of {node} at {addr}"))?;
        let body = answer_body(res, addr).await?;
        serde_json::from_slice(&body).with_context(|| format!("node API at {addr}: reading the renewal"))
    }

    /// `POST /node/v1/admission` on `node` at `addr`: what this node needs to join the store,
    /// with a store certificate for the key of `req`, once it is approved.
    pub async fn admission(
        &self,
        node: &str,
        addr: &str,
        req: &crate::join::AdmissionRequest,
    ) -> Result<crate::join::Admission> {
        let res = self
            .http(node)?
            .post(format!("https://{addr}/node/v1/admission"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(req)?)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("node API of {node} at {addr}"))?;
        let body = answer_body(res, addr).await?;
        serde_json::from_slice(&body).with_context(|| format!("node API at {addr}: reading the admission"))
    }

    /// `POST /node/v1/store-cert` on `node` at `addr`, a node that holds the store CA: a new
    /// store certificate for this node, for the key of `req`, while this node is `active` or
    /// `draining`.
    pub async fn store_cert(
        &self,
        node: &str,
        addr: &str,
        req: &crate::join::RenewRequest,
    ) -> Result<crate::join::Renewed> {
        let res = self
            .http(node)?
            .post(format!("https://{addr}/node/v1/store-cert"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(req)?)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .with_context(|| format!("node API of {node} at {addr}"))?;
        let body = answer_body(res, addr).await?;
        serde_json::from_slice(&body).with_context(|| format!("node API at {addr}: reading the store certificate"))
    }
}

/// The server check of a [`Client`] connection to one node: the chain to the root and the host
/// name (webpki), then the node id the certificate names, then the deny list.
#[derive(Debug)]
struct PeerVerifier {
    node: String,
    chain: Arc<WebPkiServerVerifier>,
    deny: DenyList,
}

impl ServerCertVerifier for PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let verified = self.chain.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)?;
        let id = ca::peer_identity(end_entity)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure))?;
        if id.node_id != self.node {
            return Err(rustls::Error::General(format!(
                "the certificate names node {:?}, not node {:?}",
                id.node_id, self.node
            )));
        }
        if self.deny.contains(&id.serial) {
            return Err(rustls::Error::InvalidCertificate(CertificateError::Revoked));
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.chain.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.chain.supported_verify_schemes()
    }
}

/// The body of a node API answer: refused without the version header or with an error status.
async fn answer_body(res: reqwest::Response, addr: &str) -> Result<bytes::Bytes> {
    if res.headers().get(HEADER).is_none_or(|v| v != VERSION) {
        bail!("node API at {addr}: the answer does not speak node API version {VERSION}");
    }
    let status = res.status();
    if !status.is_success() {
        bail!("node API at {addr}: {status}: {}", res.text().await.unwrap_or_default());
    }
    res.bytes().await.with_context(|| format!("node API at {addr}: reading the answer"))
}

/// A call to a peer that got no answer. `sent`: the peer may have run the request (the answer
/// was lost); otherwise no address took it.
#[derive(Debug)]
pub struct PeerError {
    pub sent: bool,
    pub error: anyhow::Error,
}

/// This node's way to its peers: the node API client, the address that answered last for each
/// peer, tried first next time, and the deny list that the node API reads ([`start`]). The
/// client is made again when this node's certificate files change (a renewal) and when the
/// deny list grows, so no open connection outlives the revocation of a peer's certificate.
#[derive(Default)]
pub struct Peers {
    client: StdMutex<Option<(Stamp, usize, Client)>>,
    last: StdMutex<HashMap<String, String>>,
    deny: DenyList,
}

impl Peers {
    /// The client with this node's current certificate.
    pub(crate) fn client(&self, config: &Config) -> Result<Client> {
        let api = config.node().node_api.as_ref().context("this node has no cluster.nodeApi to reach other nodes")?;
        let (stamp, revoked) = (stamp_of([&api.cert_file, &api.key_file]), self.deny.len());
        let mut cached = self.client.lock().expect("peers mutex");
        if let Some((made, seen, client)) = cached.as_ref()
            && *made == stamp
            && *seen == revoked
        {
            return Ok(client.clone());
        }
        let client = Client::with_deny_list(api, self.deny.clone())?;
        *cached = Some((stamp, revoked, client.clone()));
        Ok(client)
    }

    /// Posts `body` as JSON to `path` on `node` and reads its [`Answer`]. Dials the node's
    /// addresses in [`dial_order`], the last one that answered first, and goes to the next one
    /// only when an address takes no connection: a request that reached the node is never sent
    /// twice. The node's certificate must name the host dialed.
    pub async fn post<B: Serialize, T: DeserializeOwned>(
        &self,
        config: &Config,
        node: &NodeRow,
        path: &str,
        body: &B,
        timeout: Duration,
    ) -> Result<Answer<T>, PeerError> {
        let unsent = |error| PeerError { sent: false, error };
        let http = self.client(config).and_then(|c| c.http(&node.id)).map_err(unsent)?;
        let body = serde_json::to_vec(body).map_err(|e| unsent(e.into()))?;
        let site = |labels: &std::collections::BTreeMap<String, String>| labels.get("site").cloned();
        let same_site = match (site(&config.node().labels), site(&node.capabilities.labels)) {
            (Some(mine), Some(theirs)) => Some(mine == theirs),
            _ => None,
        };
        let mut addrs = dial_order(&node.advertise, same_site);
        if let Some(last) = self.last.lock().expect("peers mutex").get(&node.id)
            && let Some(i) = addrs.iter().position(|a| a == last)
        {
            let last = addrs.remove(i);
            addrs.insert(0, last);
        }
        let mut failures = Vec::new();
        for addr in addrs {
            let sent = http
                .post(format!("https://{addr}{path}"))
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone())
                .timeout(timeout)
                .send()
                .await;
            let res = match sent {
                Ok(res) => res,
                Err(e) if e.is_connect() => {
                    failures.push(format!("{addr}: {:#}", anyhow::Error::from(e)));
                    continue;
                }
                Err(e) => {
                    let error = anyhow::Error::from(e).context(format!("node {} at {addr} did not answer", node.id));
                    return Err(PeerError { sent: true, error });
                }
            };
            self.last.lock().expect("peers mutex").insert(node.id.clone(), addr.clone());
            // An error status or another version: the node did not run the request.
            if !res.status().is_success() || res.headers().get(HEADER).is_none_or(|v| v != VERSION) {
                return Err(unsent(answer_body(res, &addr).await.err().unwrap_or_else(|| anyhow!("no answer"))));
            }
            let answer = match res.bytes().await {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .with_context(|| format!("node {} at {addr}: reading the answer", node.id)),
                Err(e) => {
                    Err(anyhow::Error::from(e).context(format!("node {} at {addr}: reading the answer", node.id)))
                }
            };
            return answer.map_err(|error| PeerError { sent: true, error });
        }
        if failures.is_empty() {
            return Err(unsent(anyhow!("node {} advertises no address", node.id)));
        }
        Err(unsent(anyhow!("node {} answers on none of its addresses ({})", node.id, failures.join("; "))))
    }
}

/// The order to dial a peer's `advertise` addresses in. Without a `site` label on both nodes:
/// the peer's own order. A peer in the same site: its site-local addresses first (private and
/// link-local IPs, `.local` and `.lan` names), so nodes on one LAN talk on the LAN. A peer in
/// another site: those last, since a LAN address rarely reaches another site. The peer's order
/// holds within each group.
pub fn dial_order(advertise: &[String], same_site: Option<bool>) -> Vec<String> {
    let Some(same_site) = same_site else { return advertise.to_vec() };
    let (local, other): (Vec<String>, Vec<String>) = advertise.iter().cloned().partition(|a| site_local(a));
    if same_site { [local, other].concat() } else { [other, local].concat() }
}

/// Whether `addr` (`host:port`) reaches only its own site.
fn site_local(addr: &str) -> bool {
    let host = addr.rsplit_once(':').map_or(addr, |(host, _)| host);
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_link_local(),
        // fc00::/7 (unique local) and fe80::/10 (link-local).
        Ok(IpAddr::V6(ip)) => ip.segments()[0] & 0xfe00 == 0xfc00 || ip.segments()[0] & 0xffc0 == 0xfe80,
        Err(_) => {
            let host = host.to_ascii_lowercase();
            host.ends_with(".local") || host.ends_with(".lan")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_in_the_same_site_is_dialed_on_the_lan_first_and_one_elsewhere_last() {
        let advertise: Vec<String> =
            ["192.168.1.20:4781", "100.101.102.103:4781", "mac-a.lan:4781", "[fd7a::1]:4781", "mesh.example:4781"]
                .map(String::from)
                .into();
        assert_eq!(dial_order(&advertise, None), advertise);
        assert_eq!(
            dial_order(&advertise, Some(true)),
            ["192.168.1.20:4781", "mac-a.lan:4781", "[fd7a::1]:4781", "100.101.102.103:4781", "mesh.example:4781"]
        );
        assert_eq!(
            dial_order(&advertise, Some(false)),
            ["100.101.102.103:4781", "mesh.example:4781", "192.168.1.20:4781", "mac-a.lan:4781", "[fd7a::1]:4781"]
        );
    }
}
