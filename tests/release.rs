//! `seiji release verify` and `seiji::release::verify` against a manifest signed with the
//! `minisign` CLI. The keys under `tests/fixtures/release/` are throwaway test keys; their secret
//! halves were deleted after signing.

use std::process::Command;

use seiji::release::{self, Channel};

const MANIFEST: &str = include_str!("fixtures/release/release-manifest.json");
const SIGNATURE: &str = include_str!("fixtures/release/release-manifest.json.minisig");
const KEY: &str = include_str!("fixtures/release/key.pub");
const OTHER_KEY: &str = include_str!("fixtures/release/other.pub");

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/release/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn version(v: &str) -> semver::Version {
    semver::Version::parse(v).unwrap()
}

fn error(r: anyhow::Result<release::Verified>) -> String {
    format!("{:#}", r.expect_err("verify must refuse"))
}

#[test]
fn accepts_the_signed_manifest() {
    let key = release::parse_key(KEY).unwrap();
    let verified = release::verify(MANIFEST.as_bytes(), SIGNATURE, &key, Some(&version("0.6.0"))).unwrap();
    assert_eq!(verified.version, version("0.6.0"));
    assert_eq!(verified.manifest.channel, Channel::Stable);
    assert_eq!(verified.manifest.commit, "51731b3c9d0e4f6a8b2c1d3e5f708192a3b4c5d6");
    assert_eq!(verified.manifest.schema.expands_to, 3);
    assert_eq!(verified.manifest.host["xcode"], ">=26.0");
    let seiji = verified.artifact("seiji", "x86_64-unknown-linux-gnu").unwrap();
    assert_eq!(seiji.bytes, 21877410);
    assert!(verified.artifact("seiji-sim", "aarch64-apple-darwin").is_ok());
    // The base64 key line alone is the same key.
    let line = KEY.lines().nth(1).unwrap();
    assert!(release::verify(MANIFEST.as_bytes(), SIGNATURE, &release::parse_key(line).unwrap(), None).is_ok());
}

#[test]
fn refuses_a_changed_manifest() {
    let key = release::parse_key(KEY).unwrap();
    let changed = MANIFEST.replace("\"bytes\": 23398672", "\"bytes\": 23398673");
    assert_ne!(changed, MANIFEST);
    let e = error(release::verify(changed.as_bytes(), SIGNATURE, &key, None));
    assert!(e.contains("does not match the manifest"), "{e}");
}

#[test]
fn refuses_a_wrong_key() {
    let key = release::parse_key(OTHER_KEY).unwrap();
    let e = error(release::verify(MANIFEST.as_bytes(), SIGNATURE, &key, None));
    assert!(e.contains("signed with another key"), "{e}");
}

#[test]
fn refuses_an_older_version_than_the_current_one() {
    let key = release::parse_key(KEY).unwrap();
    let e = error(release::verify(MANIFEST.as_bytes(), SIGNATURE, &key, Some(&version("0.6.1"))));
    assert!(e.contains("release 0.6.0 is older than the current version 0.6.1"), "{e}");
    assert!(release::verify(MANIFEST.as_bytes(), SIGNATURE, &key, Some(&version("0.6.0-rc.1"))).is_ok());
}

#[test]
fn refuses_a_missing_target() {
    let key = release::parse_key(KEY).unwrap();
    let verified = release::verify(MANIFEST.as_bytes(), SIGNATURE, &key, None).unwrap();
    let e = verified.artifact("seiji", "aarch64-unknown-linux-gnu").unwrap_err().to_string();
    assert_eq!(e, "release 0.6.0 has no seiji for aarch64-unknown-linux-gnu");
}

#[test]
fn refuses_the_placeholder_key() {
    let e = release::parse_key("untrusted comment: PLACEHOLDER\nPLACEHOLDER\n").unwrap_err().to_string();
    assert!(e.contains("placeholder"), "{e}");
}

fn seiji(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_seiji")).args(args).output().unwrap()
}

#[test]
fn the_cli_prints_the_verified_release() {
    let out = seiji(&[
        "release",
        "verify",
        &fixture("release-manifest.json"),
        &fixture("release-manifest.json.minisig"),
        "--key",
        &fixture("key.pub"),
        "--current",
        "0.5.2",
        "--target",
        "aarch64-apple-darwin",
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "verified seiji 0.6.0 (stable, commit 51731b3c9d0e4f6a8b2c1d3e5f708192a3b4c5d6)");
    assert_eq!(lines.len(), 3, "{stdout}");
    assert!(lines[1].starts_with("seiji https://github.com/example/seiji/releases/download/v0.6.0/"));
    assert!(lines[2].starts_with("seiji-sim "));
}

#[test]
fn the_cli_refuses_a_changed_manifest_and_an_older_release() {
    let dir = tempfile::tempdir().unwrap();
    let changed = dir.path().join("release-manifest.json");
    std::fs::write(&changed, MANIFEST.replace("stable", "canary")).unwrap();
    let out = seiji(&[
        "release",
        "verify",
        changed.to_str().unwrap(),
        &fixture("release-manifest.json.minisig"),
        "--key",
        KEY.lines().nth(1).unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match the manifest"));

    let manifest = fixture("release-manifest.json");
    let sig = fixture("release-manifest.json.minisig");
    let key = fixture("key.pub");
    let out = seiji(&["release", "verify", &manifest, &sig, "--key", &key, "--current", "1.0.0"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("older than the current version 1.0.0"));
}

#[test]
fn the_cli_prints_the_schema_range() {
    let out = seiji(&["release", "schema"]);
    assert!(out.status.success());
    let schema: release::Schema = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(schema, release::Schema::current());
    assert_eq!(schema.expands_to, seiji::store::SCHEMA_VERSION);
}
