//! A fake S3 for the storage and backup tests: an in-process HTTP server that keeps objects in
//! memory, one per test. It answers the requests Seiji makes (create a bucket, put, get with an
//! optional `Range: bytes=-N`, delete) the way S3 does, and checks no signature: the tests check
//! Seiji, not S3.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use seiji::config;
use seiji::storage::Storage;

const REGION: &str = "us-east-1";
const KEY_ID: &str = "test-access-key";
const SECRET: &str = "test-secret-key";

pub fn access_key() -> String {
    KEY_ID.into()
}

pub fn secret_key() -> String {
    SECRET.into()
}

/// `section`'s bucket with the test keys, as a node of the harness uses it.
pub fn storage(section: &config::Storage) -> Storage {
    Storage::with_keys(section, KEY_ID, SECRET).unwrap()
}

/// Buckets by name; objects by their key as it appears in the request path.
type Buckets = Arc<Mutex<HashMap<String, HashMap<String, Bytes>>>>;

pub struct S3 {
    pub url: String,
}

impl S3 {
    /// Starts the fake on a loopback port. It stops with the test's runtime.
    pub async fn start() -> S3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer).with_state(Buckets::default());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        S3 { url }
    }

    /// The `storage` section of a bucket with a new name, which does not exist yet.
    pub fn section(&self) -> Value {
        let bucket = format!("seiji-test-{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        json!({ "bucket": bucket, "region": REGION, "endpoint": self.url, "pathStyle": true })
    }

    /// Creates the bucket of `section`.
    pub async fn create(&self, section: &Value) {
        let url = format!("{}/{}", self.url, section["bucket"].as_str().unwrap());
        let res = reqwest::Client::new().put(url).send().await.unwrap();
        assert!(res.status().is_success(), "creating the bucket: {}", res.status());
    }

    /// The `storage` section of a new, empty bucket.
    pub async fn bucket(&self) -> Value {
        let section = self.section();
        self.create(&section).await;
        section
    }
}

/// One request, path style: `/<bucket>` creates the bucket, `/<bucket>/<key>` is an object.
async fn answer(State(buckets): State<Buckets>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path().trim_start_matches('/').to_string();
    let (bucket, key) = match path.split_once('/') {
        Some((bucket, key)) if !key.is_empty() => (bucket.to_string(), Some(key.to_string())),
        _ => (path.trim_end_matches('/').to_string(), None),
    };
    let Some(key) = key else {
        if parts.method != Method::PUT {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }
        buckets.lock().unwrap().entry(bucket).or_default();
        return StatusCode::OK.into_response();
    };
    // Read a body before taking the lock: the client streams it.
    let body = if parts.method == Method::PUT {
        match axum::body::to_bytes(body, usize::MAX).await {
            Ok(bytes) => Some(bytes),
            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
        }
    } else {
        None
    };
    let mut buckets = buckets.lock().unwrap();
    let Some(objects) = buckets.get_mut(&bucket) else {
        return error(StatusCode::NOT_FOUND, "NoSuchBucket");
    };
    match parts.method {
        // S3 refuses a key longer than 1024 bytes, every time.
        Method::PUT if key.len() > 1024 => error(StatusCode::BAD_REQUEST, "KeyTooLongError"),
        Method::PUT => {
            objects.insert(key, body.unwrap());
            StatusCode::OK.into_response()
        }
        Method::GET => match objects.get(&key) {
            Some(bytes) => object(bytes, &parts.headers),
            None => error(StatusCode::NOT_FOUND, "NoSuchKey"),
        },
        Method::DELETE => {
            objects.remove(&key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// An object's bytes, or its last N with `Range: bytes=-N`.
fn object(bytes: &Bytes, headers: &HeaderMap) -> Response {
    let tail = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes=-"))
        .and_then(|n| n.parse::<usize>().ok());
    match tail {
        Some(n) => {
            let start = bytes.len().saturating_sub(n);
            let range = format!("bytes {start}-{}/{}", bytes.len().saturating_sub(1), bytes.len());
            (StatusCode::PARTIAL_CONTENT, [(header::CONTENT_RANGE, range)], Body::from(bytes.slice(start..)))
                .into_response()
        }
        None => (StatusCode::OK, Body::from(bytes.clone())).into_response(),
    }
}

fn error(status: StatusCode, code: &str) -> Response {
    let xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code></Error>");
    (status, [(header::CONTENT_TYPE, "application/xml")], xml).into_response()
}

/// The client of `section`'s bucket, for what a test does behind the nodes' backs.
pub fn client(section: &Value) -> Storage {
    storage(&serde_json::from_value(section.clone()).unwrap())
}

/// Whether the bucket of `section` has `key`.
pub async fn has(section: &Value, key: &str) -> bool {
    client(section).get(key, None).await.unwrap().is_some()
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
