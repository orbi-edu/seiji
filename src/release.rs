//! Release manifests: `release-manifest.json`, the one file a node trusts for an update, and its
//! minisign signature (ed25519). The release workflow writes and signs it; `seiji release verify`
//! and the root updater check it against a pinned public key
//! ([cluster.md](../docs/design/cluster.md#releases)).

use std::collections::BTreeMap;
use std::fmt;

use anyhow::{Context, Result, anyhow, ensure};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};

/// The release public key this build pins: `release/signing.pub`, in minisign format.
const PINNED_KEY: &str = include_str!("../release/signing.pub");

/// The oldest database schema version this build can migrate from. Every migration since the
/// first release is kept, so it is 0. Raise it when a contract migration drops what an older
/// schema needs.
pub const SCHEMA_REQUIRES_AT_LEAST: i64 = 0;

/// `release-manifest.json`. Unknown fields are allowed, so a newer workflow can add one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// The release's version, the tag without `v`.
    pub version: String,
    /// The tag's commit, 40 hex digits; `seiji --version` reports its first 10.
    pub commit: String,
    pub channel: Channel,
    pub schema: Schema,
    /// The oldest version a node may run to update to this release.
    pub updates_from: String,
    /// Host requirements, for example `"xcode": ">=26.0"`.
    pub host: BTreeMap<String, String>,
    pub artifacts: Vec<Artifact>,
}

/// `stable` is a full release; `canary` is a prerelease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Canary,
}

impl fmt::Display for Channel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Channel::Stable => "stable",
            Channel::Canary => "canary",
        })
    }
}

/// The database schema versions a release works with: it migrates a database at
/// `requires_at_least` or later up to `expands_to`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub expands_to: i64,
    pub requires_at_least: i64,
}

impl Schema {
    /// The schema range of this build.
    pub fn current() -> Self {
        Self { expands_to: crate::store::SCHEMA_VERSION, requires_at_least: SCHEMA_REQUIRES_AT_LEAST }
    }
}

/// One file of the release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    /// `seiji`, `seiji-sim` or `seiji-tern-plugin`.
    pub name: String,
    /// A Rust target triple, or `any` for the Tern plugin.
    pub target: String,
    pub url: String,
    pub bytes: u64,
    /// Lowercase hex.
    pub sha256: String,
}

/// A manifest whose signature and fields passed [`verify`].
#[derive(Debug)]
pub struct Verified {
    pub manifest: Manifest,
    pub version: Version,
}

impl Verified {
    /// The artifact `name` for `target`, or an error that says the release has none.
    pub fn artifact(&self, name: &str, target: &str) -> Result<&Artifact> {
        self.manifest
            .artifacts
            .iter()
            .find(|a| a.name == name && a.target == target)
            .ok_or_else(|| anyhow!("release {} has no {name} for {target}", self.version))
    }
}

/// Reads a minisign public key: the contents of a `.pub` file (comment line, key line) or the
/// base64 key line alone.
pub fn parse_key(text: &str) -> Result<PublicKey> {
    let text = text.trim();
    ensure!(!text.contains("PLACEHOLDER"), "the key is the placeholder of release/signing.pub, not a release key");
    let key = if text.contains('\n') { PublicKey::decode(text) } else { PublicKey::from_base64(text) };
    key.map_err(|e| anyhow!("not a minisign public key: {e}"))
}

/// The release public key this build pins.
pub fn pinned_key() -> Result<PublicKey> {
    parse_key(PINNED_KEY).context("this build pins no release key; pass --key")
}

/// Checks `manifest` (the file's bytes) against its minisign `signature` (the `.minisig` file's
/// text) and `key`, then its fields: the version and `updates_from` are semantic versions, the
/// commit and the SHA-256s are hex, and the version is not older than `current`.
pub fn verify(manifest: &[u8], signature: &str, key: &PublicKey, current: Option<&Version>) -> Result<Verified> {
    let signature = Signature::decode(signature).map_err(|e| anyhow!("not a minisign signature: {e}"))?;
    key.verify(manifest, &signature, false).map_err(|e| match e {
        minisign_verify::Error::UnexpectedKeyId => anyhow!("the manifest is signed with another key"),
        minisign_verify::Error::InvalidSignature => {
            anyhow!("the signature does not match the manifest: the manifest was changed or the signature is forged")
        }
        e => anyhow!("bad signature: {e}"),
    })?;
    let manifest: Manifest = serde_json::from_slice(manifest).context("not a release manifest")?;
    let version = Version::parse(&manifest.version)
        .with_context(|| format!("version {:?} is not a semantic version", manifest.version))?;
    let updates_from = Version::parse(&manifest.updates_from)
        .with_context(|| format!("updates_from {:?} is not a semantic version", manifest.updates_from))?;
    ensure!(updates_from <= version, "updates_from {updates_from} is newer than the version {version}");
    ensure!(is_hex(&manifest.commit, 40), "commit {:?} is not 40 hex digits", manifest.commit);
    for a in &manifest.artifacts {
        ensure!(is_hex(&a.sha256, 64), "the sha256 of {} for {} is not 64 hex digits", a.name, a.target);
    }
    if let Some(current) = current {
        ensure!(version >= *current, "release {version} is older than the current version {current}");
    }
    Ok(Verified { manifest, version })
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
