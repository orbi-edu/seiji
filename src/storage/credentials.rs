//! A node's AWS credentials, looked for in the order of the AWS SDKs: the environment
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`); the profile
//! `AWS_PROFILE` (else `default`) of the shared files `~/.aws/credentials` and `~/.aws/config`
//! (`AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE`), with static keys or a
//! `credential_process`, which is how IAM Roles Anywhere hands them out; the container endpoint
//! (ECS, EKS Pod Identity); the instance metadata (EC2, IMDSv2). Credentials that expire are kept
//! until 5 minutes before they do.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusty_s3::Credentials;
use serde::Deserialize;
use tokio::sync::Mutex;

/// Temporary credentials are fetched again this long (seconds) before they expire.
const REFRESH_BEFORE: i64 = 300;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(60);
const METADATA_TIMEOUT: Duration = Duration::from_secs(2);
const INSTANCE_METADATA: &str = "http://169.254.169.254/latest";

/// Reads one environment variable.
type Env<'a> = &'a (dyn Fn(&str) -> Option<String> + Sync);

pub(super) enum Source {
    Fixed(Credentials),
    Chain(Mutex<Option<Held>>),
}

pub(super) struct Held {
    credentials: Credentials,
    expires: Option<Timestamp>,
}

impl Source {
    pub(super) fn chain() -> Self {
        Self::Chain(Mutex::new(None))
    }

    pub(super) fn fixed(key: &str, secret: &str) -> Self {
        Self::Fixed(Credentials::new(key, secret))
    }

    /// Credentials good for at least a few more minutes. When the chain fails, the held ones
    /// serve until they expire.
    pub(super) async fn get(&self) -> Result<Credentials> {
        let held = match self {
            Self::Fixed(c) => return Ok(c.clone()),
            Self::Chain(held) => held,
        };
        let mut held = held.lock().await;
        let now = Timestamp::now().as_second();
        if let Some(h) = &*held
            && h.expires.is_none_or(|t| t.as_second() - now > REFRESH_BEFORE)
        {
            return Ok(h.credentials.clone());
        }
        match resolve(&|k| std::env::var(k).ok().filter(|v| !v.is_empty())).await {
            Ok(h) => {
                let credentials = h.credentials.clone();
                *held = Some(h);
                Ok(credentials)
            }
            Err(e) => match &*held {
                Some(h) if h.expires.is_some_and(|t| t.as_second() > now) => {
                    tracing::warn!("renewing the storage credentials: {e:#}; the current ones still serve");
                    Ok(h.credentials.clone())
                }
                _ => Err(e),
            },
        }
    }
}

async fn resolve(env: Env<'_>) -> Result<Held> {
    if let (Some(key), Some(secret)) = (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
        return held(key, secret, env("AWS_SESSION_TOKEN"), None);
    }
    if let Some(h) = from_profile(env).await? {
        return Ok(h);
    }
    if let Some(h) = from_container(env).await? {
        return Ok(h);
    }
    if !env("AWS_EC2_METADATA_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        match from_instance().await {
            Ok(h) => return Ok(h),
            Err(e) => tracing::debug!("no instance credentials: {e:#}"),
        }
    }
    bail!(
        "no AWS credentials for storage: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, give the profile a credential_process (IAM Roles Anywhere) in ~/.aws/config, or run where the container or instance gives credentials"
    )
}

/// The profile `AWS_PROFILE` (else `default`): static keys in the credentials file, then in the
/// config file, then a `credential_process` of either.
async fn from_profile(env: Env<'_>) -> Result<Option<Held>> {
    let home = env("HOME");
    let read = |var: &str, rel: &str| {
        let path = env(var).map(PathBuf::from).or_else(|| home.as_ref().map(|h| PathBuf::from(h).join(rel)));
        path.and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()
    };
    let profile = env("AWS_PROFILE").unwrap_or_else(|| "default".into());
    let credentials = section(&read("AWS_SHARED_CREDENTIALS_FILE", ".aws/credentials"), &profile);
    let config_text = read("AWS_CONFIG_FILE", ".aws/config");
    let mut config = section(&config_text, &format!("profile {profile}"));
    if config.is_empty() && profile == "default" {
        config = section(&config_text, "default");
    }
    for s in [&credentials, &config] {
        if let (Some(key), Some(secret)) = (s.get("aws_access_key_id"), s.get("aws_secret_access_key")) {
            return held(key.clone(), secret.clone(), s.get("aws_session_token").cloned(), None).map(Some);
        }
    }
    match credentials.get("credential_process").or(config.get("credential_process")) {
        Some(command) => {
            run_process(command).await.map(Some).with_context(|| format!("credential_process of AWS profile {profile}"))
        }
        None => Ok(None),
    }
}

/// The `key = value` lines of the INI section `[name]`, keys in lowercase.
fn section(text: &str, name: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = header.split_whitespace().collect::<Vec<_>>().join(" ") == name;
        } else if inside && let Some((k, v)) = line.split_once('=') {
            out.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    out
}

/// Runs `command` with `sh -c`, as the daemon account, and reads the credentials it prints
/// (the `credential_process` JSON, `Version` 1).
async fn run_process(command: &str) -> Result<Held> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Printed {
        version: i64,
        access_key_id: String,
        secret_access_key: String,
        session_token: Option<String>,
        expiration: Option<String>,
    }
    let run = tokio::process::Command::new("/bin/sh").arg("-c").arg(command).kill_on_drop(true).output();
    let out = tokio::time::timeout(PROCESS_TIMEOUT, run).await.context("timed out")?.context("starting it")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("it exited with {}: {}", out.status, crate::exec::tail(stderr.trim(), 300));
    }
    let printed: Printed = serde_json::from_slice(&out.stdout).context("its output is not credential_process JSON")?;
    if printed.version != 1 {
        bail!("its output has Version {}, not 1", printed.version);
    }
    held(printed.access_key_id, printed.secret_access_key, printed.session_token, printed.expiration.as_deref())
}

/// The JSON of the container endpoint and of the instance metadata.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Metadata {
    access_key_id: String,
    secret_access_key: String,
    token: Option<String>,
    expiration: Option<String>,
}

fn metadata_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().no_proxy().timeout(METADATA_TIMEOUT).build()?)
}

/// Whether the credentials of `AWS_CONTAINER_CREDENTIALS_FULL_URI` may come from `url`, as the
/// AWS SDKs allow: https to any host; http only to a loopback address or the container
/// endpoints of ECS (169.254.170.2) and EKS (169.254.170.23, fd00:ec2::23).
fn container_url_allowed(url: &str) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let Ok(url) = reqwest::Url::parse(url) else { return false };
    let Some(host) = url.host_str() else { return false };
    match url.scheme() {
        "https" => true,
        "http" if host == "localhost" => true,
        "http" => host.trim_matches(['[', ']']).parse::<IpAddr>().is_ok_and(|ip| {
            ip.is_loopback()
                || ip == IpAddr::V4(Ipv4Addr::new(169, 254, 170, 2))
                || ip == IpAddr::V4(Ipv4Addr::new(169, 254, 170, 23))
                || ip == IpAddr::V6(Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23))
        }),
        _ => false,
    }
}

async fn from_container(env: Env<'_>) -> Result<Option<Held>> {
    let url = match (env("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"), env("AWS_CONTAINER_CREDENTIALS_FULL_URI")) {
        (Some(rel), _) => format!("http://169.254.170.2{rel}"),
        (None, Some(full)) if container_url_allowed(&full) => full,
        (None, Some(_)) => bail!(
            "AWS_CONTAINER_CREDENTIALS_FULL_URI must be https, or http to a loopback address, 169.254.170.2, 169.254.170.23 or fd00:ec2::23"
        ),
        _ => return Ok(None),
    };
    let token = match env("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        Some(file) => {
            Some(std::fs::read_to_string(&file).with_context(|| format!("reading {file}"))?.trim().to_string())
        }
        None => env("AWS_CONTAINER_AUTHORIZATION_TOKEN"),
    };
    let mut req = metadata_client()?.get(&url);
    if let Some(token) = token {
        req = req.header(reqwest::header::AUTHORIZATION, token);
    }
    let body = req.send().await?.error_for_status()?.bytes().await.context("reading the container credentials")?;
    let m: Metadata = serde_json::from_slice(&body).context("the container credentials are not JSON")?;
    held(m.access_key_id, m.secret_access_key, m.token, m.expiration.as_deref()).map(Some)
}

/// The instance role's credentials through IMDSv2.
async fn from_instance() -> Result<Held> {
    let http = metadata_client()?;
    let token = http
        .put(format!("{INSTANCE_METADATA}/api/token"))
        .header("x-aws-ec2-metadata-token-ttl-seconds", "21600")
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let get = |path: &str| {
        http.get(format!("{INSTANCE_METADATA}/meta-data/iam/security-credentials/{path}"))
            .header("x-aws-ec2-metadata-token", &token)
            .send()
    };
    let roles = get("").await?.error_for_status()?.text().await?;
    let role = roles.lines().next().filter(|r| !r.is_empty()).context("the instance has no IAM role")?;
    let body = get(role).await?.error_for_status()?.bytes().await?;
    let m: Metadata = serde_json::from_slice(&body).context("the instance credentials are not JSON")?;
    held(m.access_key_id, m.secret_access_key, m.token, m.expiration.as_deref())
}

fn held(key: String, secret: String, token: Option<String>, expiration: Option<&str>) -> Result<Held> {
    let expires = expiration
        .map(|e| e.parse::<Timestamp>().with_context(|| format!("expiration {e:?} is not an RFC 3339 time")))
        .transpose()?;
    let credentials = match token.filter(|t| !t.is_empty()) {
        Some(token) => Credentials::new_with_token(key, secret, token),
        None => Credentials::new(key, secret),
    };
    Ok(Held { credentials, expires })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(vars: &[(&str, String)]) -> impl Fn(&str) -> Option<String> + Sync + use<> {
        let vars: HashMap<String, String> = vars.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        move |k| vars.get(k).cloned()
    }

    #[test]
    fn a_section_is_read_with_its_keys_in_lowercase() {
        let text = "# comment\n[default]\nregion = x\n[profile  ci]\nAWS_ACCESS_KEY_ID = AK\n; note\nempty =\n[other]\nk = v\n";
        let ci = section(text, "profile ci");
        assert_eq!(ci.get("aws_access_key_id").map(String::as_str), Some("AK"));
        assert_eq!(ci.get("empty").map(String::as_str), Some(""));
        assert!(!ci.contains_key("k") && !ci.contains_key("region"));
        assert!(section(text, "missing").is_empty());
    }

    #[tokio::test]
    async fn the_container_endpoint_is_https_or_a_known_local_address() {
        for ok in [
            "https://creds.example.com/v1",
            "http://127.0.0.1:8080/creds",
            "http://localhost/creds",
            "http://169.254.170.2/v2/credentials/x",
            "http://169.254.170.23/v1/credentials",
            "http://[fd00:ec2::23]/v1/credentials",
            "http://[::1]/creds",
        ] {
            assert!(container_url_allowed(ok), "{ok}");
        }
        for refused in ["http://creds.example.com/v1", "http://10.0.0.5/creds", "ftp://127.0.0.1/x", "nope"] {
            assert!(!container_url_allowed(refused), "{refused}");
        }
        let env = env_of(&[("AWS_CONTAINER_CREDENTIALS_FULL_URI", "http://169.254.169.254/latest".into())]);
        let e = format!("{:#}", from_container(&env).await.err().unwrap());
        assert!(e.contains("AWS_CONTAINER_CREDENTIALS_FULL_URI must be https"), "{e}");
    }

    #[tokio::test]
    async fn the_environment_comes_before_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials");
        std::fs::write(&file, "[default]\naws_access_key_id = FILE\naws_secret_access_key = s\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let both = env_of(&[
            ("AWS_SHARED_CREDENTIALS_FILE", path.clone()),
            ("AWS_ACCESS_KEY_ID", "ENV".into()),
            ("AWS_SECRET_ACCESS_KEY", "s".into()),
            ("AWS_SESSION_TOKEN", "t".into()),
        ]);
        let h = resolve(&both).await.unwrap();
        assert_eq!((h.credentials.key(), h.credentials.token()), ("ENV", Some("t")));
        let h =
            resolve(&env_of(&[("AWS_SHARED_CREDENTIALS_FILE", path), ("AWS_EC2_METADATA_DISABLED", "true".into())]))
                .await
                .unwrap();
        assert_eq!((h.credentials.key(), h.credentials.token(), h.expires), ("FILE", None, None));
    }

    #[tokio::test]
    async fn a_profile_runs_its_credential_process() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let printed = r#"{"Version":1,"AccessKeyId":"ASIA","SecretAccessKey":"s","SessionToken":"t","Expiration":"2030-01-02T03:04:05Z"}"#;
        std::fs::write(&config, format!("[profile ra]\ncredential_process = printf '%s' '{printed}'\n")).unwrap();
        let env = env_of(&[
            ("AWS_CONFIG_FILE", config.to_string_lossy().into_owned()),
            ("AWS_SHARED_CREDENTIALS_FILE", dir.path().join("none").to_string_lossy().into_owned()),
            ("AWS_PROFILE", "ra".into()),
        ]);
        let h = from_profile(&env).await.unwrap().unwrap();
        assert_eq!((h.credentials.key(), h.credentials.secret(), h.credentials.token()), ("ASIA", "s", Some("t")));
        assert_eq!(h.expires.unwrap().to_string(), "2030-01-02T03:04:05Z");

        std::fs::write(&config, "[profile ra]\ncredential_process = echo nope >&2; exit 3\n").unwrap();
        let e = format!("{:#}", from_profile(&env).await.err().unwrap());
        assert!(e.contains("credential_process of AWS profile ra") && e.contains("nope"), "{e}");
    }
}
