//! An S3-compatible server for the storage tests: the one at `SEIJI_TEST_S3_URL` (with the keys
//! `SEIJI_TEST_S3_ACCESS_KEY` and `SEIJI_TEST_S3_SECRET_KEY`, `minioadmin` by default), else a
//! `minio` from `PATH` on free loopback ports, one per test. Without either, a test skips.

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use serde_json::{Value, json};

use seiji::config;
use seiji::storage::Storage;

const REGION: &str = "us-east-1";

pub fn access_key() -> String {
    std::env::var("SEIJI_TEST_S3_ACCESS_KEY").unwrap_or_else(|_| "minioadmin".into())
}

pub fn secret_key() -> String {
    std::env::var("SEIJI_TEST_S3_SECRET_KEY").unwrap_or_else(|_| "minioadmin".into())
}

/// `section`'s bucket with the test server's keys, as a node of the harness uses it.
pub fn storage(section: &config::Storage) -> Storage {
    Storage::with_keys(section, &access_key(), &secret_key()).unwrap()
}

pub struct S3 {
    pub url: String,
    minio: Option<Minio>,
}

struct Minio {
    child: Child,
    _dir: tempfile::TempDir,
}

impl Drop for Minio {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl S3 {
    /// The test's server, or `None` (with a note on stderr) when there is none.
    pub async fn start() -> Option<S3> {
        if let Ok(url) = std::env::var("SEIJI_TEST_S3_URL") {
            let s3 = S3 { url: url.trim_end_matches('/').to_string(), minio: None };
            // Any answer will do: the server need not be MinIO.
            assert!(reqwest::get(&s3.url).await.is_ok(), "SEIJI_TEST_S3_URL={url} does not answer");
            return Some(s3);
        }
        if !Command::new("minio").arg("--version").output().is_ok_and(|o| o.status.success()) {
            eprintln!("skipped: no S3-compatible server; set SEIJI_TEST_S3_URL or put minio on PATH");
            return None;
        }
        // A free port can be taken before minio binds it; then minio exits and we try again.
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (api, console) = (free_port(), free_port());
            let log = std::fs::File::create(dir.path().join("minio.log")).unwrap();
            let child = Command::new("minio")
                .arg("server")
                .arg(dir.path().join("data"))
                .args(["--address", &format!("127.0.0.1:{api}"), "--console-address", &format!("127.0.0.1:{console}")])
                .env("MINIO_ROOT_USER", access_key())
                .env("MINIO_ROOT_PASSWORD", secret_key())
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .expect("starting minio");
            let mut s3 = S3 { url: format!("http://127.0.0.1:{api}"), minio: Some(Minio { child, _dir: dir }) };
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                if s3.minio.as_mut().unwrap().child.try_wait().unwrap().is_some() {
                    break;
                }
                if s3.live().await {
                    return Some(s3);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        panic!("minio did not start");
    }

    /// Whether the `minio` this test started serves.
    async fn live(&self) -> bool {
        let res = reqwest::get(format!("{}/minio/health/live", self.url)).await;
        res.is_ok_and(|r| r.status().is_success())
    }

    /// The `storage` section of a bucket with a new name, which does not exist yet.
    pub fn section(&self) -> Value {
        let bucket = format!("seiji-test-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        json!({ "bucket": bucket, "region": REGION, "endpoint": self.url, "pathStyle": true })
    }

    /// Creates the bucket of `section`.
    pub async fn create(&self, section: &Value) {
        let bucket = Bucket::new(
            self.url.parse().unwrap(),
            UrlStyle::Path,
            section["bucket"].as_str().unwrap().to_string(),
            REGION,
        )
        .unwrap();
        let credentials = Credentials::new(access_key(), secret_key());
        let create = bucket.create_bucket(&credentials);
        let url = create.sign(Duration::from_secs(60));
        // In `us-east-1` the request has no body (no location constraint).
        let res = reqwest::Client::new().put(url).body(Vec::new()).send().await.unwrap();
        assert!(res.status().is_success(), "creating the bucket: {}", res.text().await.unwrap());
    }

    /// The `storage` section of a new, empty bucket.
    pub async fn bucket(&self) -> Value {
        let section = self.section();
        self.create(&section).await;
        section
    }
}

/// The client of `section`'s bucket, for what a test does behind the nodes' backs.
pub fn client(section: &Value) -> Storage {
    storage(&serde_json::from_value(section.clone()).unwrap())
}

/// Whether the bucket of `section` has `key`.
pub async fn has(section: &Value, key: &str) -> bool {
    client(section).get(key, None).await.unwrap().is_some()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// The `storage` section of a server that takes connections and never answers: a bucket that
/// hangs.
pub async fn silent() -> Value {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            held.push(socket);
        }
    });
    json!({ "bucket": "silent", "region": REGION, "endpoint": url, "pathStyle": true })
}
