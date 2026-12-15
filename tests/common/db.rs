//! The store a test runs on: the SQLite file, or a throwaway `rqlited` on free ports.
//!
//! `SEIJI_TEST_STORE=rqlite` puts every test that calls `setup` on rqlite, one `rqlited` per test;
//! without it they use SQLite. `tests/store.rs` runs on both, on rqlite only when `rqlited` is on
//! `PATH`. [`Rqlited::front`] puts a fake follower between Seiji and the node, which answers
//! chosen requests with rqlite's forwarding error.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use seiji::config::{self, StoreKind};
use seiji::store::Store;

/// Whether tests may run on rqlite. Without `rqlited` on `PATH` it prints a note and says no,
/// unless `SEIJI_TEST_STORE=rqlite` asks for rqlite: then it fails the test.
pub fn rqlite_available() -> bool {
    let found = Command::new("rqlited").arg("-version").output().is_ok_and(|o| o.status.success());
    if !found {
        assert!(!rqlite_asked(), "SEIJI_TEST_STORE=rqlite, but rqlited is not on PATH");
        eprintln!("skipped on rqlite: rqlited is not on PATH");
    }
    found
}

fn rqlite_asked() -> bool {
    match std::env::var("SEIJI_TEST_STORE").as_deref() {
        Err(_) | Ok("" | "sqlite") => false,
        Ok("rqlite") => true,
        Ok(other) => panic!("SEIJI_TEST_STORE must be sqlite or rqlite, not {other:?}"),
    }
}

pub enum TestDb {
    Sqlite(PathBuf),
    Rqlite(Box<Rqlited>),
}

impl TestDb {
    /// What `SEIJI_TEST_STORE` names: the SQLite file at `path` (the default), or a new rqlite.
    pub async fn from_env(path: PathBuf) -> TestDb {
        // Without rqlited, `rqlite_available` fails the test when rqlite is asked for.
        if rqlite_asked() && rqlite_available() { TestDb::rqlite().await } else { TestDb::Sqlite(path) }
    }

    /// A new, empty rqlite on one `rqlited`.
    pub async fn rqlite() -> TestDb {
        TestDb::Rqlite(Box::new(Rqlited::start("n1", None).await))
    }

    /// The config's `store` section; `None` for the default SQLite file.
    pub fn store_config(&self) -> Option<Value> {
        match self {
            TestDb::Sqlite(_) => None,
            TestDb::Rqlite(r) => Some(json!({ "kind": "rqlite", "url": r.store_url() })),
        }
    }

    pub async fn open(&self) -> Store {
        match self {
            TestDb::Sqlite(path) => Store::open_sqlite(path).await.unwrap(),
            TestDb::Rqlite(r) => Store::open_rqlite(&r.store_config()).await.unwrap(),
        }
    }

    /// Runs one write statement with `params` (a JSON array) behind the store's back.
    pub async fn exec(&self, sql: &str, params: Value) {
        match self {
            TestDb::Sqlite(path) => {
                let conn = rusqlite::Connection::open(path).unwrap();
                conn.execute(sql, rusqlite::params_from_iter(sqlite_params(params))).unwrap();
            }
            TestDb::Rqlite(r) => {
                r.execute(vec![statement(sql, params)]).await;
            }
        }
    }

    /// Runs `;`-separated statements without parameters in one transaction.
    pub async fn exec_batch(&self, sql: &str) {
        match self {
            TestDb::Sqlite(path) => rusqlite::Connection::open(path).unwrap().execute_batch(sql).unwrap(),
            TestDb::Rqlite(r) => {
                let stmts = sql.split(';').map(str::trim).filter(|s| !s.is_empty()).map(|s| json!([s])).collect();
                r.execute(stmts).await;
            }
        }
    }

    /// The integer in the first column of the first row.
    pub async fn query_i64(&self, sql: &str, params: Value) -> i64 {
        match self {
            TestDb::Sqlite(path) => {
                let conn = rusqlite::Connection::open(path).unwrap();
                conn.query_row(sql, rusqlite::params_from_iter(sqlite_params(params)), |r| r.get(0)).unwrap()
            }
            TestDb::Rqlite(r) => {
                let res = r.post("/db/query?level=strong", &json!([statement(sql, params)])).await;
                res["results"][0]["values"][0][0].as_i64().unwrap_or_else(|| panic!("no integer: {res}"))
            }
        }
    }
}

fn statement(sql: &str, params: Value) -> Value {
    let mut stmt = vec![json!(sql)];
    stmt.extend(params.as_array().expect("params are a JSON array").iter().cloned());
    Value::Array(stmt)
}

fn sqlite_params(params: Value) -> Vec<rusqlite::types::Value> {
    use rusqlite::types::Value as V;
    let params = params.as_array().expect("params are a JSON array").clone();
    params
        .into_iter()
        .map(|p| match p {
            Value::Null => V::Null,
            Value::Number(n) if n.is_i64() => V::Integer(n.as_i64().unwrap()),
            Value::Number(n) => V::Real(n.as_f64().unwrap()),
            Value::String(s) => V::Text(s),
            Value::Bool(b) => V::Integer(b.into()),
            other => panic!("unsupported parameter {other}"),
        })
        .collect()
}

/// TLS files for an `rqlited` that serves HTTPS and asks clients for a certificate: one CA, the
/// server's certificate and key, and a client's.
#[derive(Clone)]
pub struct Tls {
    pub ca: PathBuf,
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
}

/// One `rqlited` in a temp dir, killed on drop.
pub struct Rqlited {
    child: Child,
    /// `host:port` of the HTTP API and of Raft.
    pub http: String,
    pub raft: String,
    tls: Option<Tls>,
    client: reqwest::Client,
    dir: tempfile::TempDir,
    /// The fake follower that Seiji talks to instead, once [`Rqlited::front`] started it.
    front: Option<Front>,
}

/// One kind of request that the [`Front`] fails, as a follower does when its forwarding to a dead
/// leader fails: `200` with a top-level `error`.
pub struct Fault {
    /// The start of the request's path, e.g. `/db/execute`.
    pub path: &'static str,
    /// Text that the request's body contains.
    pub body: &'static str,
    /// Whether the request reaches `rqlited` first and applies, as when the leader committed it
    /// and died before it answered.
    pub applied: bool,
    /// How many matching requests fail.
    pub times: usize,
}

/// The faults a [`Front`] has still to answer. A request takes the first matching fault.
#[derive(Clone, Default)]
pub struct Faults(Arc<Mutex<Vec<Fault>>>);

impl Faults {
    pub fn add(&self, fault: Fault) {
        self.0.lock().unwrap().push(fault);
    }

    /// How many failures the faults have still to give.
    pub fn left(&self) -> usize {
        self.0.lock().unwrap().iter().map(|f| f.times).sum()
    }

    /// Takes one failure for a request to `path` with `body`; `Some(applied)` when one matches.
    fn take(&self, path: &str, body: &[u8]) -> Option<bool> {
        let body = String::from_utf8_lossy(body);
        let mut faults = self.0.lock().unwrap();
        let fault = faults.iter_mut().find(|f| f.times > 0 && path.starts_with(f.path) && body.contains(f.body))?;
        fault.times -= 1;
        Some(fault.applied)
    }
}

/// An HTTP server that passes requests on to one `rqlited`, except those a [`Fault`] fails.
struct Front {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

async fn front_answer(
    axum::extract::State((faults, target, client)): axum::extract::State<(Faults, String, reqwest::Client)>,
    req: axum::extract::Request,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    let fault = faults.take(parts.uri.path(), &body);
    let failed = || {
        let error = json!({ "error": "fake follower: forwarding to the leader failed: connection refused" });
        (axum::http::StatusCode::OK, axum::Json(error)).into_response()
    };
    if fault == Some(false) {
        return failed();
    }
    let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
    let mut sent = client.request(parts.method, format!("{target}{path}")).body(body);
    if let Some(kind) = parts.headers.get(axum::http::header::CONTENT_TYPE) {
        sent = sent.header(axum::http::header::CONTENT_TYPE, kind);
    }
    let res = sent.send().await.unwrap();
    let status = axum::http::StatusCode::from_u16(res.status().as_u16()).unwrap();
    let answer = res.bytes().await.unwrap();
    if fault == Some(true) {
        return failed();
    }
    (status, answer).into_response()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

impl Rqlited {
    /// Starts node `id`, as a new cluster or joining the one at `join` (a Raft address).
    pub async fn start(id: &str, join: Option<&str>) -> Rqlited {
        Self::start_with(id, join, None, true).await
    }

    /// Like [`Rqlited::start`]; with `tls`, the HTTP API is HTTPS with client certificates; with
    /// `fk`, foreign keys are on (`-fk`).
    pub async fn start_with(id: &str, join: Option<&str>, tls: Option<Tls>, fk: bool) -> Rqlited {
        let mut client = reqwest::Client::builder().timeout(Duration::from_secs(10));
        if let Some(tls) = &tls {
            let ca = reqwest::Certificate::from_pem(&std::fs::read(&tls.ca).unwrap()).unwrap();
            let mut pem = std::fs::read(&tls.client_cert).unwrap();
            pem.push(b'\n');
            pem.extend(std::fs::read(&tls.client_key).unwrap());
            client = client.tls_certs_only([ca]).identity(reqwest::Identity::from_pem(&pem).unwrap());
        }
        let client = client.build().unwrap();
        // A free port can be taken before rqlited binds it; then rqlited exits and we try again.
        for _ in 0..5 {
            let dir = tempfile::tempdir().unwrap();
            let (http, raft) = (format!("127.0.0.1:{}", free_port()), format!("127.0.0.1:{}", free_port()));
            let mut cmd = Command::new("rqlited");
            cmd.args(["-node-id", id, "-http-addr", &http, "-raft-addr", &raft]);
            if fk {
                cmd.arg("-fk");
            }
            if let Some(join) = join {
                cmd.args(["-join", join]);
            }
            if let Some(tls) = &tls {
                let path = |p: &Path| p.to_str().unwrap().to_owned();
                cmd.args(["-http-cert", &path(&tls.server_cert), "-http-key", &path(&tls.server_key)]);
                cmd.args(["-http-ca-cert", &path(&tls.ca), "-http-verify-client"]);
            }
            let log = std::fs::File::create(dir.path().join("rqlited.log")).unwrap();
            cmd.arg(dir.path().join("data")).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log);
            let child = cmd.spawn().expect("starting rqlited");
            let mut node = Rqlited { child, http, raft, tls: tls.clone(), client: client.clone(), dir, front: None };
            if node.ready().await {
                return node;
            }
        }
        panic!("rqlited did not start");
    }

    /// Waits until the node serves and knows a leader; `false` when it exited first. Another
    /// test's `rqlited` can hold the port this one failed to bind, so the node that answers must
    /// keep its data in this node's temp dir.
    async fn ready(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if self.child.try_wait().unwrap().is_some() {
                return false;
            }
            let res = self.client.get(format!("{}/readyz", self.url())).send().await;
            if res.is_ok_and(|r| r.status().is_success()) && self.serves_this_dir().await {
                return self.child.try_wait().unwrap().is_none();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("rqlited {} is not ready after 30 s:\n{}", self.http, self.log());
    }

    /// Whether the node at this node's address reports its data dir under this node's temp dir.
    async fn serves_this_dir(&self) -> bool {
        let Ok(res) = self.client.get(format!("{}/status", self.url())).send().await else { return false };
        let status: Value = res.json().await.unwrap_or_default();
        status["store"]["dir"].as_str().is_some_and(|dir| Path::new(dir).starts_with(self.dir.path()))
    }

    pub fn url(&self) -> String {
        let scheme = if self.tls.is_some() { "https" } else { "http" };
        format!("{scheme}://{}", self.http)
    }

    /// The URL Seiji talks to: the [`Front`] once it runs, else the node.
    pub fn store_url(&self) -> String {
        self.front.as_ref().map_or_else(|| self.url(), |f| f.url.clone())
    }

    /// Starts a fake follower in front of this node (plain HTTP; not with `tls`) and returns its
    /// faults. From now on [`Rqlited::store_config`] names it; the tests' own statements still go
    /// to the node.
    pub async fn front(&mut self) -> Faults {
        assert!(self.tls.is_none(), "the front speaks plain HTTP");
        let faults = Faults::default();
        let app =
            axum::Router::new().fallback(front_answer).with_state((faults.clone(), self.url(), reqwest::Client::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        self.front = Some(Front { url, task });
        faults
    }

    /// A `store` config section for this node, or for its [`Front`] once it runs.
    pub fn store_config(&self) -> config::Store {
        config::Store {
            kind: StoreKind::Rqlite,
            url: Some(self.store_url()),
            ca_file: self.tls.as_ref().map(|t| t.ca.clone()),
            cert_file: self.tls.as_ref().map(|t| t.client_cert.clone()),
            key_file: self.tls.as_ref().map(|t| t.client_key.clone()),
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("rqlited.log")).unwrap_or_default()
    }

    /// Stops the node at once, as a crash would.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    async fn post(&self, path: &str, body: &Value) -> Value {
        let res = self.client.post(format!("{}{path}", self.url())).json(body).send().await.unwrap();
        res.json().await.unwrap()
    }

    /// Runs `stmts` in one transaction; panics on any error.
    async fn execute(&self, stmts: Vec<Value>) {
        let res = self.post("/db/execute?transaction", &Value::Array(stmts)).await;
        let results = res["results"].as_array().unwrap_or_else(|| panic!("rqlite: {res}"));
        assert!(results.iter().all(|r| r.get("error").is_none()), "rqlite: {res}");
    }
}

impl Drop for Rqlited {
    fn drop(&mut self) {
        if let Some(front) = &self.front {
            front.task.abort();
        }
        self.kill();
    }
}
