//! Builds, run files and backups of the store in an S3 bucket (the `storage` section of
//! `seiji.json`): object keys, uploads and downloads that stream, deletes. Requests go out as
//! SigV4-signed URLs (`rusty-s3`) over the daemon's `reqwest` client; the credentials come from
//! the environment ([`credentials`]).

mod credentials;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryStreamExt};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_LENGTH, RANGE};
use rusty_s3::{Bucket, S3Action, UrlStyle};
use tokio::io::AsyncWriteExt;

use crate::config;

/// How long a signed URL is good for. S3 checks it when a request starts, so a long upload is
/// fine.
const SIGNED_FOR: Duration = Duration::from_secs(15 * 60);
/// Tries of one upload; a 4xx answer is not tried again.
const PUT_TRIES: u32 = 3;

/// The environment variables the credentials chain reads. A device command never gets them
/// (`Runner`), nor any other `AWS_*` variable of the daemon.
pub const CREDENTIAL_VARIABLES: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_EC2_METADATA_DISABLED",
];

/// The bucket of `config`, as `rusty-s3` addresses it.
pub(crate) fn bucket(config: &config::Storage) -> Result<Bucket> {
    let endpoint = match &config.endpoint {
        Some(e) => e.parse()?,
        None => format!("https://s3.{}.amazonaws.com", config.region).parse()?,
    };
    let style = if config.path_style { UrlStyle::Path } else { UrlStyle::VirtualHost };
    Ok(Bucket::new(endpoint, style, config.bucket.clone(), config.region.clone())?)
}

/// The node's way into the bucket.
pub struct Storage {
    bucket: Bucket,
    prefix: String,
    /// Reads and deletes: 60 s without a byte ends a request.
    http: reqwest::Client,
    /// Uploads: no read timeout, which would also cap the streamed body; each upload gets its
    /// own timeout from its size ([`put_timeout`]).
    put_http: reqwest::Client,
    credentials: credentials::Source,
}

/// How long an upload of `len` bytes may take: a minute, plus the time at 1 MiB/s.
pub(crate) fn put_timeout(len: u64) -> Duration {
    Duration::from_secs(60 + len / (1 << 20))
}

/// An object being read.
pub struct Object {
    response: reqwest::Response,
}

impl Object {
    /// The bytes of this answer (the whole object, or the range asked for).
    pub fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    pub fn into_stream(self) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
        self.response.bytes_stream().map_err(|e| std::io::Error::other(e.without_url()))
    }

    pub async fn bytes(self) -> Result<Bytes> {
        self.response.bytes().await.map_err(|e| e.without_url().into())
    }
}

impl Storage {
    /// The bucket of `config`, with credentials from the AWS chain: the environment, the shared
    /// config files (static keys or `credential_process`), the container, the instance.
    pub fn new(config: &config::Storage) -> Result<Self> {
        Self::build(config, credentials::Source::chain())
    }

    /// The bucket of `config` with fixed keys, for a test's S3-compatible server.
    pub fn with_keys(config: &config::Storage, key: &str, secret: &str) -> Result<Self> {
        Self::build(config, credentials::Source::fixed(key, secret))
    }

    fn build(config: &config::Storage, credentials: credentials::Source) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(60))
            .build()?;
        let put_http = reqwest::Client::builder().connect_timeout(Duration::from_secs(10)).build()?;
        Ok(Self { bucket: bucket(config)?, prefix: config.prefix.clone(), http, put_http, credentials })
    }

    /// The key of a build: `<prefix>apps/<user id>/<app id>/<file name>`.
    pub fn app_key(&self, user_id: i64, app_id: &str, filename: &str) -> String {
        format!("{}apps/{user_id}/{app_id}/{filename}", self.prefix)
    }

    /// The key prefix of a run's files: `<prefix>runs/<user id>/<run id>/`.
    pub fn run_prefix(&self, user_id: i64, run_id: &str) -> String {
        format!("{}runs/{user_id}/{run_id}/", self.prefix)
    }

    /// The key of a backup of the store that node `node` takes at `at` (UTC):
    /// `<prefix>backups/<yyyy>/<mm>/<dd>/<hh>-<node>.sqlite.gz` for the hourly one (`tag`
    /// `None`), and `<prefix>backups/<yyyy>/<mm>/<dd>/<hh><mm><ss>-<node>-<tag>.sqlite.gz` for one
    /// taken on request, whose `tag` keeps apart two backups of one node in one second.
    pub fn backup_key(&self, at: i64, node: &str, tag: Option<&str>) -> String {
        let t = time::OffsetDateTime::from_unix_timestamp(at).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let (date, hour) = (format!("{:04}/{:02}/{:02}", t.year(), t.month() as u8, t.day()), t.hour());
        let time = match tag {
            None => format!("{hour:02}-{node}"),
            Some(tag) => format!("{hour:02}{:02}{:02}-{node}-{tag}", t.minute(), t.second()),
        };
        format!("{}backups/{date}/{time}.sqlite.gz", self.prefix)
    }

    /// Uploads the file at `path` as `key`, streaming it. Tries again after a lost connection or
    /// a 5xx, up to [`PUT_TRIES`] times.
    pub async fn put_file(&self, key: &str, path: &Path) -> Result<()> {
        let mut tries = 0;
        loop {
            tries += 1;
            match self.put_once(key, path).await {
                Ok(()) => return Ok(()),
                Err((e, again)) if !again || tries >= PUT_TRIES => return Err(e),
                Err((e, _)) => {
                    tracing::debug!(key, "upload failed, trying again: {e:#}");
                    tokio::time::sleep(Duration::from_secs(1 << (tries - 1))).await;
                }
            }
        }
    }

    /// One upload; on failure, whether another try may help.
    async fn put_once(&self, key: &str, path: &Path) -> Result<(), (anyhow::Error, bool)> {
        let credentials = self.credentials.get().await.map_err(|e| (e, true))?;
        let url = self.bucket.put_object(Some(&credentials), key).sign(SIGNED_FOR);
        let file = tokio::fs::File::open(path).await.with_context(|| format!("opening {}", path.display()));
        let file = file.map_err(|e| (e, false))?;
        let len = file.metadata().await.map_err(|e| (e.into(), false))?.len();
        let body = reqwest::Body::wrap_stream(tokio_util::io::ReaderStream::new(file));
        let sent = self.put_http.put(url).header(CONTENT_LENGTH, len).timeout(put_timeout(len)).body(body).send().await;
        let resp =
            sent.map_err(|e| (anyhow::Error::new(e.without_url()).context(format!("writing {key} to storage")), true))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        let again = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
        Err((refused(resp, "writing", key).await, again))
    }

    /// Reads `key`, or only its last `tail` bytes; `None` when there is no such object.
    pub async fn get(&self, key: &str, tail: Option<u64>) -> Result<Option<Object>> {
        let credentials = self.credentials.get().await?;
        let url = self.bucket.get_object(Some(&credentials), key).sign(SIGNED_FOR);
        let mut req = self.http.get(url);
        if let Some(n) = tail.filter(|n| *n > 0) {
            req = req.header(RANGE, format!("bytes=-{n}"));
        }
        let resp =
            req.send().await.map_err(|e| e.without_url()).with_context(|| format!("reading {key} from storage"))?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(None),
            s if s.is_success() => Ok(Some(Object { response: resp })),
            _ => Err(refused(resp, "reading", key).await),
        }
    }

    /// Writes the object `key` to the new file `dest`, streaming it. Returns its size.
    pub async fn download(&self, key: &str, dest: &Path) -> Result<u64> {
        let object = self.get(key, None).await?.with_context(|| format!("{key} is missing from storage"))?;
        let mut file = tokio::fs::File::create(dest).await.with_context(|| format!("creating {}", dest.display()))?;
        let mut stream = object.into_stream();
        let mut size = 0;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.with_context(|| format!("reading {key} from storage"))?;
            size += chunk.len() as u64;
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(size)
    }

    /// Deletes `key`. An object that is not there is no error.
    pub async fn delete(&self, key: &str) -> Result<()> {
        let credentials = self.credentials.get().await?;
        let url = self.bucket.delete_object(Some(&credentials), key).sign(SIGNED_FOR);
        let sent = self.http.delete(url).send().await.map_err(|e| e.without_url());
        let resp = sent.with_context(|| format!("deleting {key} from storage"))?;
        if resp.status().is_success() || resp.status() == StatusCode::NOT_FOUND {
            return Ok(());
        }
        Err(refused(resp, "deleting", key).await)
    }
}

// Every reqwest error here drops its URL (`without_url`): a signed URL carries the access key
// id, the signature and, with temporary credentials, the session token.

/// The error of an S3 answer that is not a success: its status and the `<Code>` of its body.
async fn refused(resp: reqwest::Response, doing: &str, key: &str) -> anyhow::Error {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let code = body.split_once("<Code>").and_then(|(_, rest)| rest.split_once("</Code>")).map(|(code, _)| code);
    match code {
        Some(code) => anyhow::anyhow!("storage answered {status} ({code}) to {doing} {key}"),
        None => anyhow::anyhow!("storage answered {status} to {doing} {key}"),
    }
}

/// Fails unless `rel` is a clean relative path, so that a manifest's path never leaves the
/// directory it is joined to.
pub(crate) fn check_relative(rel: &str) -> Result<()> {
    if crate::evidence::clean_relative(rel).as_deref() != Some(rel) {
        bail!("the manifest lists a path that is not clean: {rel:?}");
    }
    Ok(())
}
