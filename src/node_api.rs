//! The node API: `/node/v1/…` between the nodes of a cluster, on its own listener. Mutual TLS
//! with the cluster CA: a peer needs a certificate that chains to the root (`cluster.nodeApi.caFile`)
//! and whose serial is not on the deny list (`revoked_certs`). Every request and response carries
//! `Seiji-Node-Api: 1`.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::serve::{IncomingStream, Listener};
use axum::{Json, Router};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ServerConfig, WebPkiClientVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;
use tokio_util::sync::CancellationToken;

use crate::ca;
use crate::config::NodeApi;
use crate::pool::Pool;
use crate::store::Store;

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
}

/// Starts the node API when the config has `cluster.nodeApi`; `None` without it. The deny list
/// is read before the listener opens, then every `deny_list_refresh`. It stops with `shutdown`.
/// Returns the bound address.
pub async fn start(
    pool: &Arc<Pool>,
    deny_list_refresh: Duration,
    shutdown: CancellationToken,
) -> Result<Option<SocketAddr>> {
    let Some(api) = pool.config.node().node_api.clone() else { return Ok(None) };
    let deny = DenyList::default();
    deny.refresh(&pool.store).await.context("reading the deny list")?;
    let tls = TlsAcceptor::from(server_config(&api, deny.clone())?);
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
    Router::new().route("/node/v1/ping", get(ping)).layer(axum::middleware::from_fn(check_version)).with_state(pool)
}

async fn ping(State(pool): State<Arc<Pool>>, ConnectInfo(peer): ConnectInfo<Peer>) -> Json<Ping> {
    Json(Ping { node: pool.config.node().node_id.clone(), version: env!("CARGO_PKG_VERSION").into(), peer: peer.node })
}

/// Refuses a request without `Seiji-Node-Api: 1` with `400`, and puts the header on every
/// response.
async fn check_version(req: Request, next: Next) -> Response {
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
fn server_config(api: &NodeApi, deny: DenyList) -> Result<Arc<ServerConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    for cert in read_certs(&api.ca_file)? {
        roots.add(cert).with_context(|| format!("reading {}", api.ca_file.display()))?;
    }
    let chain = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .with_context(|| format!("no CA certificate in {}", api.ca_file.display()))?;
    let certs = read_certs(&api.cert_file)?;
    let key =
        PrivateKeyDer::from_pem_file(&api.key_file).with_context(|| format!("reading {}", api.key_file.display()))?;
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(DenyListVerifier { chain, deny }))
        .with_single_cert(certs, key)
        .context("cluster.nodeApi.certFile and keyFile do not match")?;
    Ok(Arc::new(config))
}

fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let certs = CertificateDer::pem_file_iter(path)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .with_context(|| format!("reading {}", path.display()))?;
    if certs.is_empty() {
        bail!("no certificate in {}", path.display());
    }
    Ok(certs)
}

/// A node API client: this node's certificate as its identity, only the cluster root trusted,
/// the version header on every request.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
}

impl Client {
    pub fn new(api: &NodeApi) -> Result<Self> {
        let read = |p: &Path| std::fs::read(p).with_context(|| format!("reading {}", p.display()));
        let roots = reqwest::Certificate::from_pem_bundle(&read(&api.ca_file)?)
            .with_context(|| format!("loading the CA certificates in {}", api.ca_file.display()))?;
        let mut pem = read(&api.cert_file)?;
        pem.push(b'\n');
        pem.extend(read(&api.key_file)?);
        let identity = reqwest::Identity::from_pem(&pem)
            .context("loading cluster.nodeApi.certFile and cluster.nodeApi.keyFile")?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_static(VERSION));
        let http = reqwest::Client::builder()
            .tls_certs_only(roots)
            .identity(identity)
            .https_only(true)
            .default_headers(headers)
            .user_agent(crate::USER_AGENT)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
            .context("building the node API client")?;
        Ok(Self { http })
    }

    /// `GET /node/v1/ping` on the node at `addr` (`host:port`, one of its `cluster.advertise`).
    pub async fn ping(&self, addr: &str) -> Result<Ping> {
        let res = self
            .http
            .get(format!("https://{addr}/node/v1/ping"))
            .send()
            .await
            .with_context(|| format!("node API at {addr}"))?;
        if res.headers().get(HEADER).is_none_or(|v| v != VERSION) {
            bail!("node API at {addr}: the answer does not speak node API version {VERSION}");
        }
        let status = res.status();
        if !status.is_success() {
            bail!("node API at {addr}: {status}: {}", res.text().await.unwrap_or_default());
        }
        let body = res.bytes().await.with_context(|| format!("node API at {addr}: reading the ping"))?;
        serde_json::from_slice(&body).with_context(|| format!("node API at {addr}: reading the ping"))
    }
}
