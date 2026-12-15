//! The cluster CA: an offline root, an enrollment CA under it that signs node certificates, and
//! the identity a node certificate carries (node id and serial).

use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName, DnType,
    ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, SanType, SerialNumber,
};
use rustls::pki_types::CertificateDer;
use time::{Duration, OffsetDateTime};

use crate::config::valid_node_id;

/// The root CA's certificate: the only issuer a node trusts (`cluster.nodeApi.caFile`).
pub const ROOT_CERT: &str = "root-ca.pem";
/// The root CA's key. It signs only the enrollment CA; keep it offline.
pub const ROOT_KEY: &str = "root-ca-key.pem";
/// The enrollment CA's certificate, under the root. It goes into every node's chain.
pub const ENROLLMENT_CERT: &str = "enrollment-ca.pem";
/// The enrollment CA's key: it signs node certificates, on the node that enrolls the others.
pub const ENROLLMENT_KEY: &str = "enrollment-ca-key.pem";
/// The store CA's certificate: a root of its own, apart from the cluster root, and the only
/// issuer `rqlited` and the store's client trust (`store.caFile`). So a node certificate opens no
/// store, and a store certificate opens no node API.
pub const STORE_CERT: &str = "store-ca.pem";
/// The store CA's key: it signs store certificates, next to the enrollment CA.
pub const STORE_KEY: &str = "store-ca-key.pem";

const ROOT_DAYS: i64 = 3650;
const ENROLLMENT_DAYS: i64 = 730;
/// How long a node certificate is valid. The node renews it before it expires.
pub const NODE_DAYS: i64 = 30;
/// How long a store certificate is valid, and how many days before its end a node renews it.
/// Only an `active`, `draining` or `lost` node gets a new one, so a removed node loses the store
/// within [`STORE_DAYS`]; the margin lets a cluster that was down for a few days, or a signer
/// that was away, come back before the certificates end.
pub const STORE_DAYS: i64 = 7;
pub const STORE_RENEW_DAYS: i64 = 4;
const _: () = assert!(STORE_RENEW_DAYS < STORE_DAYS, "renew a store certificate before it ends");

/// The files `seiji cluster ca init` wrote.
#[derive(Debug)]
pub struct CaFiles {
    pub root_cert: PathBuf,
    pub root_key: PathBuf,
    pub enrollment_cert: PathBuf,
    pub enrollment_key: PathBuf,
    pub store_cert: PathBuf,
    pub store_key: PathBuf,
}

/// Makes a new cluster CA in `dir`: a root (CA, path length 1, 10 years) with an enrollment CA
/// under it (node certificates; CA, path length 0, 2 years), and the store CA (store
/// certificates; its own root, path length 0, 10 years). Keys get mode `600`, certificates
/// `644`; `dir` is created with mode `700` when it is missing. Refuses to start when any of the
/// six files exists, and never overwrites one.
pub fn init(dir: &Path) -> Result<CaFiles> {
    let files = CaFiles {
        root_cert: dir.join(ROOT_CERT),
        root_key: dir.join(ROOT_KEY),
        enrollment_cert: dir.join(ENROLLMENT_CERT),
        enrollment_key: dir.join(ENROLLMENT_KEY),
        store_cert: dir.join(STORE_CERT),
        store_key: dir.join(STORE_KEY),
    };
    let all = [
        &files.root_cert,
        &files.root_key,
        &files.enrollment_cert,
        &files.enrollment_key,
        &files.store_cert,
        &files.store_key,
    ];
    if let Some(found) = all.iter().find(|p| p.symlink_metadata().is_ok()) {
        bail!("{} exists; seiji cluster ca init never overwrites a CA", found.display());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;

    let now = OffsetDateTime::now_utc();
    let root_key = KeyPair::generate()?;
    let mut root = ca_params("Seiji cluster root CA", 1, now, ROOT_DAYS);
    root.use_authority_key_identifier_extension = false;
    let root_cert = root.self_signed(&root_key)?;
    let enrollment_key = KeyPair::generate()?;
    let enrollment = ca_params("Seiji cluster enrollment CA", 0, now, ENROLLMENT_DAYS);
    let enrollment_cert = enrollment.signed_by(&enrollment_key, &Issuer::new(root, &root_key))?;
    let store_key = KeyPair::generate()?;
    let mut store = ca_params("Seiji cluster store CA", 0, now, ROOT_DAYS);
    store.use_authority_key_identifier_extension = false;
    let store_cert = store.self_signed(&store_key)?;

    write_new(&files.root_key, &root_key.serialize_pem(), 0o600)?;
    write_new(&files.root_cert, &root_cert.pem(), 0o644)?;
    write_new(&files.enrollment_key, &enrollment_key.serialize_pem(), 0o600)?;
    write_new(&files.enrollment_cert, &enrollment_cert.pem(), 0o644)?;
    write_new(&files.store_key, &store_key.serialize_pem(), 0o600)?;
    write_new(&files.store_cert, &store_cert.pem(), 0o644)?;
    Ok(files)
}

fn ca_params(name: &str, path_len: u8, now: OffsetDateTime, days: i64) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name = common_name(name);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(path_len));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.not_before = now - Duration::hours(1);
    params.not_after = now + Duration::days(days);
    params.serial_number = Some(random_serial());
    params.use_authority_key_identifier_extension = true;
    params
}

fn common_name(name: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, name);
    dn
}

/// 16 random bytes, positive and without a leading zero byte, so the serial keeps its length.
fn random_serial() -> SerialNumber {
    let mut bytes: [u8; 16] = rand::random();
    bytes[0] = (bytes[0] & 0x7f) | 0x40;
    SerialNumber::from_slice(&bytes)
}

/// Creates `path` with `mode`, whatever the umask; fails when it exists.
fn write_new(path: &Path, text: &str, mode: u32) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.set_permissions(std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting the mode of {}", path.display()))?;
    file.write_all(text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

/// A node's new key and its certificate request. The key never leaves the node.
pub struct NodeRequest {
    pub key_pem: String,
    pub csr_pem: String,
}

/// Makes a key pair for `node_id` and a certificate request for it.
pub fn node_request(node_id: &str) -> Result<NodeRequest> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new(vec![node_id.to_owned()]).context("the node id as a DNS name")?;
    params.distinguished_name = common_name(node_id);
    let csr = params.serialize_request(&key)?;
    Ok(NodeRequest { key_pem: key.serialize_pem(), csr_pem: csr.pem()? })
}

/// A certificate request for `node_id` with the key `key_pem` the node already has: the store
/// key, which stays the same across store certificates.
pub fn request_for(key_pem: &str, node_id: &str) -> Result<String> {
    let key = KeyPair::from_pem(key_pem).context("reading the key")?;
    let mut params = CertificateParams::new(vec![node_id.to_owned()]).context("the node id as a DNS name")?;
    params.distinguished_name = common_name(node_id);
    Ok(params.serialize_request(&key)?.pem()?)
}

/// A node certificate the enrollment CA signed.
#[derive(Debug)]
pub struct NodeCert {
    /// The node's certificate, then the enrollment CA's: `cluster.nodeApi.certFile`.
    pub chain_pem: String,
    /// The serial as [`peer_identity`] reads it, for the deny list.
    pub serial: String,
    /// Unix seconds.
    pub not_after: i64,
}

/// Signs a node certificate for `node_id` with the enrollment CA, for the public key of
/// `csr_pem` (its signature is checked). Only the key comes from the request: the CA sets the
/// rest. CN and a DNS name are the node id; `hosts` (names or IP addresses, without a port, for
/// example the hosts of `cluster.advertise`) become more names. Client and server
/// authentication, [`NODE_DAYS`] days, a random serial.
pub fn sign_node(
    enrollment_cert_pem: &str,
    enrollment_key_pem: &str,
    csr_pem: &str,
    node_id: &str,
    hosts: &[String],
) -> Result<NodeCert> {
    sign_leaf(enrollment_cert_pem, enrollment_key_pem, csr_pem, node_id, hosts, Duration::days(NODE_DAYS))
}

/// Signs a store certificate for `node_id` with the store CA: as [`sign_node`], for `days`
/// ([`STORE_DAYS`] unless an operator asks otherwise). `rqlited` and the store's client trust
/// only the store CA, so only a node that holds a store certificate reaches the store.
pub fn sign_store(
    store_cert_pem: &str,
    store_key_pem: &str,
    csr_pem: &str,
    node_id: &str,
    hosts: &[String],
    days: i64,
) -> Result<NodeCert> {
    if !(1..=NODE_DAYS).contains(&days) {
        bail!("a store certificate lasts 1 to {NODE_DAYS} days");
    }
    sign_leaf(store_cert_pem, store_key_pem, csr_pem, node_id, hosts, Duration::days(days))
}

/// Checks a store certificate before a node puts it in place: its chain leads to the store CA
/// `store_ca_pem` (for client authentication, now), its key is the one in `key_pem`, and it names
/// `node_id`. A certificate that fails any of these is refused, and the old one stays.
pub fn check_store_cert(chain_pem: &str, store_ca_pem: &str, key_pem: &str, node_id: &str) -> Result<()> {
    use rustls::pki_types::pem::PemObject;
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain_pem.as_bytes())
        .collect::<Result<_, _>>()
        .context("reading the store certificate")?;
    let leaf = certs.first().context("no certificate in the store certificate")?;
    if peer_identity(leaf)?.node_id != node_id {
        bail!("the store certificate names another node than {node_id:?}");
    }
    let (_, x) = x509_parser::parse_x509_certificate(leaf).context("parsing the store certificate")?;
    let key = KeyPair::from_pem(key_pem).context("reading the store key")?;
    if x.public_key().subject_public_key.data.as_ref() != key.public_key_raw() {
        bail!("the store certificate is not for this node's store key");
    }
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.add(first_cert(store_ca_pem).context("reading the store CA")?)?;
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots.into(), provider)
        .build()
        .context("the store CA")?;
    verifier
        .verify_client_cert(leaf, &certs[1..], rustls::pki_types::UnixTime::now())
        .map_err(|e| anyhow::anyhow!("the store certificate does not chain to the store CA: {e}"))?;
    Ok(())
}

fn sign_leaf(
    issuer_cert_pem: &str,
    issuer_key_pem: &str,
    csr_pem: &str,
    node_id: &str,
    hosts: &[String],
    lifetime: Duration,
) -> Result<NodeCert> {
    if !valid_node_id(node_id) {
        bail!("node id {node_id:?} must be 1-63 chars of [a-z0-9-], not starting with -");
    }
    let key = KeyPair::from_pem(issuer_key_pem).context("reading the CA's key")?;
    let issuer = Issuer::from_ca_cert_pem(issuer_cert_pem, key).context("reading the CA's certificate")?;
    let csr = CertificateSigningRequestParams::from_pem(csr_pem).context("reading the certificate request")?;

    let mut params = CertificateParams::default();
    params.distinguished_name = common_name(node_id);
    params.subject_alt_names.push(SanType::DnsName(node_id.try_into()?));
    for host in hosts {
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if !valid_host(host) {
            bail!("host {host:?} must be an IP address or a DNS name of [a-zA-Z0-9.-], without a wildcard");
        }
        let san = match host.parse::<IpAddr>() {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(host.try_into().with_context(|| format!("host {host:?} as a DNS name"))?),
        };
        if !params.subject_alt_names.contains(&san) {
            params.subject_alt_names.push(san);
        }
    }
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth, ExtendedKeyUsagePurpose::ClientAuth];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + lifetime;
    params.serial_number = Some(random_serial());
    params.use_authority_key_identifier_extension = true;
    let cert = params.signed_by(&csr.public_key, &issuer)?;

    let serial = peer_identity(cert.der())?.serial;
    let mut chain_pem = cert.pem();
    chain_pem.push_str(issuer_cert_pem.trim_start());
    if !chain_pem.ends_with('\n') {
        chain_pem.push('\n');
    }
    Ok(NodeCert { chain_pem, serial, not_after: params.not_after.unix_timestamp() })
}

/// A host a node certificate may name: an IP address, or a DNS name of letters, digits, `-`
/// and `.`, with no empty label and no wildcard.
pub fn valid_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || (!host.is_empty()
            && host.len() <= 253
            && host
                .split('.')
                .all(|l| !l.is_empty() && l.len() <= 63 && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')))
}

/// Who a node certificate names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// The certificate's CN.
    pub node_id: String,
    /// The serial in lowercase hex, without leading zero bytes.
    pub serial: String,
}

/// Reads the node id and serial of a node certificate. It checks nothing else: call it on a
/// certificate that TLS has verified against the cluster root.
pub fn peer_identity(cert: &CertificateDer<'_>) -> Result<PeerIdentity> {
    let (_, cert) = x509_parser::parse_x509_certificate(cert).context("parsing a node certificate")?;
    let node_id = cert
        .subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .filter(|id| valid_node_id(id))
        .context("the certificate names no node id")?
        .to_owned();
    let raw = cert.raw_serial();
    let serial = hex::encode(&raw[raw.iter().position(|b| *b != 0).unwrap_or(raw.len())..]);
    Ok(PeerIdentity { node_id, serial })
}

/// The first certificate of a PEM text.
pub fn first_cert(pem: &str) -> Result<CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    let mut certs = CertificateDer::pem_slice_iter(pem.as_bytes());
    certs.next().context("no certificate in the PEM text")?.context("reading a PEM certificate")
}

/// The pin of a CA certificate in a join command: `sha256:` and the lowercase hex SHA-256 of its
/// DER. Of the first certificate in `cert_pem`.
pub fn pin(cert_pem: &str) -> Result<String> {
    Ok(pin_der(&first_cert(cert_pem)?))
}

/// [`pin`] of a DER certificate.
pub fn pin_der(der: &[u8]) -> String {
    use sha2::Digest;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(der)))
}

/// When the first certificate in `cert_pem` expires, in unix seconds.
pub fn not_after(cert_pem: &str) -> Result<i64> {
    let der = first_cert(cert_pem)?;
    let (_, cert) = x509_parser::parse_x509_certificate(&der).context("parsing a certificate")?;
    Ok(cert.validity().not_after.timestamp())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use rustls::pki_types::pem::PemObject;
    use x509_parser::extensions::GeneralName;

    use super::*;

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn init_writes_private_keys_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca");
        let files = init(&ca).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&ca), 0o700);
        assert_eq!(mode(&files.root_key), 0o600);
        assert_eq!(mode(&files.enrollment_key), 0o600);
        assert_eq!(mode(&files.store_key), 0o600);
        assert_eq!(mode(&files.root_cert), 0o644);
        assert_eq!(mode(&files.store_cert), 0o644);
        let root = read(&files.root_cert);

        let err = init(&ca).unwrap_err().to_string();
        assert!(err.contains("root-ca.pem exists"), "{err}");
        assert_eq!(read(&files.root_cert), root);

        // One file left over is enough to refuse, and nothing new is written.
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join(ENROLLMENT_KEY), "keep").unwrap();
        let err = init(&other).unwrap_err().to_string();
        assert!(err.contains("enrollment-ca-key.pem exists"), "{err}");
        assert_eq!(read(&other.join(ENROLLMENT_KEY)), "keep");
        assert!(!other.join(ROOT_CERT).exists());
    }

    #[test]
    fn ca_certificates_have_the_right_constraints() {
        let dir = tempfile::tempdir().unwrap();
        let files = init(dir.path()).unwrap();
        let der = |p: &Path| CertificateDer::from_pem_file(p).unwrap();
        let (root_der, enrollment_der) = (der(&files.root_cert), der(&files.enrollment_cert));
        let (_, root) = x509_parser::parse_x509_certificate(&root_der).unwrap();
        let (_, enrollment) = x509_parser::parse_x509_certificate(&enrollment_der).unwrap();
        let path_len = |c: &x509_parser::certificate::X509Certificate| {
            let bc = c.basic_constraints().unwrap().unwrap().value;
            assert!(bc.ca);
            bc.path_len_constraint
        };
        assert_eq!(path_len(&root), Some(1));
        assert_eq!(path_len(&enrollment), Some(0));
        assert_eq!(enrollment.issuer(), root.subject());
        let years = |c: &x509_parser::certificate::X509Certificate| {
            (c.validity().not_after.timestamp() - c.validity().not_before.timestamp()) / (365 * 86400)
        };
        assert_eq!(years(&root), 10);
        assert_eq!(years(&enrollment), 2);
        // The store CA is a root of its own: no node certificate chains to it.
        let store_der = der(&files.store_cert);
        let (_, store) = x509_parser::parse_x509_certificate(&store_der).unwrap();
        assert_eq!(path_len(&store), Some(0));
        assert_eq!(store.issuer(), store.subject());
        assert_ne!(store.subject(), root.subject());
    }

    #[test]
    fn store_certificates_last_a_week_and_are_checked_before_use() {
        let dir = tempfile::tempdir().unwrap();
        let files = init(dir.path()).unwrap();
        let (ca, ca_key) = (read(&files.store_cert), read(&files.store_key));
        let key = node_request("mac-a").unwrap().key_pem;
        let csr = request_for(&key, "mac-a").unwrap();
        let cert = sign_store(&ca, &ca_key, &csr, "mac-a", &["10.0.0.7".into()], STORE_DAYS).unwrap();
        let leaf = first_cert(&cert.chain_pem).unwrap();
        assert_eq!(peer_identity(&leaf).unwrap().node_id, "mac-a");
        let (_, x) = x509_parser::parse_x509_certificate(&leaf).unwrap();
        let days = (x.validity().not_after.timestamp() - x.validity().not_before.timestamp()) / 86400;
        assert_eq!(days, STORE_DAYS, "7 days, plus the 5 minutes of clock slack");
        assert!(sign_store(&ca, &ca_key, &csr, "mac-a", &[], 0).is_err());

        check_store_cert(&cert.chain_pem, &ca, &key, "mac-a").unwrap();
        let err = check_store_cert(&cert.chain_pem, &ca, &key, "mac-b").unwrap_err().to_string();
        assert!(err.contains("another node"), "{err}");
        let other_key = node_request("mac-a").unwrap().key_pem;
        let err = check_store_cert(&cert.chain_pem, &ca, &other_key, "mac-a").unwrap_err().to_string();
        assert!(err.contains("store key"), "{err}");
        // A certificate of another store CA, or of the enrollment CA, does not chain.
        let other = init(&dir.path().join("other")).unwrap();
        let foreign = sign_store(&read(&other.store_cert), &read(&other.store_key), &csr, "mac-a", &[], 7).unwrap();
        assert!(check_store_cert(&foreign.chain_pem, &ca, &key, "mac-a").is_err());
        let node = sign_node(&read(&files.enrollment_cert), &read(&files.enrollment_key), &csr, "mac-a", &[]).unwrap();
        assert!(check_store_cert(&node.chain_pem, &ca, &key, "mac-a").is_err());
    }

    #[test]
    fn node_certificates_name_the_node_and_its_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let files = init(dir.path()).unwrap();
        let req = node_request("mac-a").unwrap();
        let hosts = ["100.64.0.7".into(), "mac-a.example.internal".into(), "[::1]".into()];
        let cert =
            sign_node(&read(&files.enrollment_cert), &read(&files.enrollment_key), &req.csr_pem, "mac-a", &hosts)
                .unwrap();

        let chain: Vec<_> = CertificateDer::pem_slice_iter(cert.chain_pem.as_bytes()).map(|c| c.unwrap()).collect();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[1], CertificateDer::from_pem_file(&files.enrollment_cert).unwrap());
        let id = PeerIdentity { node_id: "mac-a".into(), serial: cert.serial.clone() };
        assert_eq!(peer_identity(&chain[0]).unwrap(), id);

        let (_, x) = x509_parser::parse_x509_certificate(&chain[0]).unwrap();
        assert!(!x.is_ca());
        let names: Vec<String> = x
            .subject_alternative_name()
            .unwrap()
            .unwrap()
            .value
            .general_names
            .iter()
            .map(|n| match n {
                GeneralName::DNSName(d) => d.to_string(),
                GeneralName::IPAddress(ip) => match <[u8; 4]>::try_from(*ip) {
                    Ok(v4) => IpAddr::from(v4).to_string(),
                    Err(_) => IpAddr::from(<[u8; 16]>::try_from(*ip).unwrap()).to_string(),
                },
                other => panic!("unexpected name {other:?}"),
            })
            .collect();
        assert_eq!(names, ["mac-a", "100.64.0.7", "mac-a.example.internal", "::1"]);
        let eku = x.extended_key_usage().unwrap().unwrap().value;
        assert!(eku.server_auth && eku.client_auth);
        let days = (x.validity().not_after.timestamp() - x.validity().not_before.timestamp()) / 86400;
        assert_eq!(days, NODE_DAYS);
        assert_eq!(x.validity().not_after.timestamp(), cert.not_after);
        assert_eq!(x.raw_serial().len(), 16);

        let again =
            sign_node(&read(&files.enrollment_cert), &read(&files.enrollment_key), &req.csr_pem, "mac-a", &[]).unwrap();
        assert_ne!(again.serial, cert.serial, "serials are random");
        assert!(
            sign_node(&read(&files.enrollment_cert), &read(&files.enrollment_key), &req.csr_pem, "Mac A", &[]).is_err()
        );
    }
}
