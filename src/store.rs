//! Persistence: users, leases (the usage ledger), uploaded apps, runs, nodes and the model catalog,
//! in a SQLite file or in rqlite. Both backends run the same statements.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use crate::cluster::{Beat, CatalogModel, HostFacts, ModelSpec, NodeRow};
use crate::config::{self, Config, Platform, Quota, Role, StoreKind};
use crate::rollout::{NewRollout, Rollout};

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).expect("clock before 1970").as_secs() as i64
}

/// `[start, end)` of the UTC calendar month containing `ts`, in unix seconds.
pub fn month_window(ts: i64) -> (i64, i64) {
    let dt = time::OffsetDateTime::from_unix_timestamp(ts).expect("valid timestamp");
    let start = time::Date::from_calendar_date(dt.year(), dt.month(), 1).expect("valid date");
    let (ny, nm) = if dt.month() == time::Month::December {
        (dt.year() + 1, time::Month::January)
    } else {
        (dt.year(), dt.month().next())
    };
    let end = time::Date::from_calendar_date(ny, nm, 1).expect("valid date");
    (start.midnight().assume_utc().unix_timestamp(), end.midnight().assume_utc().unix_timestamp())
}

/// Parses `YYYY-MM` into its month window.
pub fn parse_month(s: &str) -> Result<(i64, i64)> {
    let (y, m) = s.split_once('-').context("month must be YYYY-MM")?;
    let month = time::Month::try_from(m.parse::<u8>()?)?;
    let date = time::Date::from_calendar_date(y.parse()?, month, 1)?;
    Ok(month_window(date.midnight().assume_utc().unix_timestamp()))
}

/// `YYYY-MM` of the UTC month containing `ts`.
pub fn month_label(ts: i64) -> String {
    let dt = time::OffsetDateTime::from_unix_timestamp(ts).expect("valid timestamp");
    format!("{:04}-{:02}", dt.year(), dt.month() as u8)
}

pub fn hash_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

pub fn new_token() -> String {
    use base64::Engine;
    let bytes: [u8; 32] = rand::random();
    format!("sj_{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub name: String,
    /// The tenant account the user's devices run under (`os_user` isolation only).
    pub os_user: Option<String>,
    pub quota: Quota,
    pub disabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseStatus {
    Booting,
    Ready,
    Ended,
}

impl LeaseStatus {
    fn as_str(self) -> &'static str {
        match self {
            LeaseStatus::Booting => "booting",
            LeaseStatus::Ready => "ready",
            LeaseStatus::Ended => "ended",
        }
    }
    fn parse(s: &str) -> Self {
        match s {
            "booting" => LeaseStatus::Booting,
            "ready" => LeaseStatus::Ready,
            _ => LeaseStatus::Ended,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Lease {
    pub id: String,
    pub user_id: i64,
    pub platform: Platform,
    pub model: String,
    pub device_id: Option<String>,
    pub driver_port: u16,
    pub console_port: Option<u16>,
    pub status: LeaseStatus,
    pub started_at: i64,
    pub last_activity_at: i64,
    pub ended_at: Option<i64>,
    pub end_reason: Option<String>,
    /// The node that runs the lease's device (`cluster.nodeId`).
    pub node_id: String,
}

/// A build. Its file is at `path` on node `node_id` until storage has it as `object_key`.
#[derive(Debug, Clone)]
pub struct App {
    pub id: String,
    pub user_id: i64,
    pub filename: String,
    pub path: String,
    pub size: i64,
    /// The node that received the build.
    pub node_id: String,
    /// Its key in the bucket (`storage`); `None` while only `node_id`'s disk has it.
    pub object_key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UsageRow {
    pub user: User,
    pub used_seconds: i64,
    pub leases: i64,
}

/// A row of the deny list `revoked_certs`.
#[derive(Debug, Clone)]
pub struct RevokedCert {
    pub serial: String,
    pub node_id: String,
    pub revoked_at: i64,
}

/// A row of `backups`: one backup of the store in the bucket, or the claim of one.
#[derive(Debug, Clone)]
pub struct BackupRow {
    /// `hourly-<unix hour>` for the hourly backup, a UUID for `seiji cluster backup now`.
    pub id: String,
    /// The node that took it, or takes it.
    pub node_id: String,
    pub object_key: String,
    pub claimed_at: i64,
    /// Bytes of the compressed file, once uploaded.
    pub size: Option<i64>,
    /// SHA-256 of the compressed file, once uploaded.
    pub sha256: Option<String>,
    pub done_at: Option<i64>,
    /// Why it failed.
    pub error: Option<String>,
}

const BACKUP_COLS: &str = "id, node_id, object_key, claimed_at, size, sha256, done_at, error";

fn backup_row(r: &Row) -> Result<BackupRow> {
    Ok(BackupRow {
        id: text_at(r, 0)?,
        node_id: text_at(r, 1)?,
        object_key: text_at(r, 2)?,
        claimed_at: i64_at(r, 3)?,
        size: opt_i64_at(r, 4)?,
        sha256: opt_text_at(r, 5)?,
        done_at: opt_i64_at(r, 6)?,
        error: opt_text_at(r, 7)?,
    })
}

/// The start of every join token: `sjn_<id>_<secret>`.
pub const JOIN_TOKEN_PREFIX: &str = "sjn_";

/// A new join token's id: 12 lowercase hex characters.
pub fn join_token_id() -> String {
    hex::encode(rand::random::<[u8; 6]>())
}

/// The id of a join token (`sjn_<id>_<secret>`), or the id itself.
pub fn join_token_id_of(token_or_id: &str) -> &str {
    match token_or_id.strip_prefix(JOIN_TOKEN_PREFIX).and_then(|t| t.split_once('_')) {
        Some((id, _)) => id,
        None => token_or_id,
    }
}

/// A row of `join_tokens`, without its secret: what a host that joins with it becomes.
#[derive(Debug, Clone)]
pub struct JoinToken {
    pub id: String,
    pub role: Role,
    /// The node joins Raft as a voter; else as a read-only replica.
    pub voter: bool,
    pub labels: BTreeMap<String, String>,
    pub uses_left: i64,
    pub expires_at: i64,
    /// The node starts `pending` and takes no lease until an admin approves it.
    pub approval_required: bool,
    /// The admin user who made it, or `local` for the CLI on the store's host.
    pub created_by: String,
    pub created_at: i64,
}

/// What [`Store::enroll`] writes.
pub struct Enroll<'a> {
    pub token: &'a str,
    pub node_id: &'a str,
    pub advertise: &'a [String],
    pub host: &'a HostFacts,
    /// The serial of the node's new certificate.
    pub serial: &'a str,
    pub not_after: i64,
    pub at: i64,
}

/// What the join token of an enrollment said.
#[derive(Debug, Clone)]
pub struct Joined {
    pub role: Role,
    pub voter: bool,
    pub labels: BTreeMap<String, String>,
    /// The node is `pending` until approved.
    pub approval_required: bool,
}

pub struct Store {
    db: Backend,
}

// ---- request API ----

/// One SQL statement with positional parameters (`?1`, `?2`, …).
pub(crate) struct Stmt {
    sql: String,
    params: Vec<Value>,
}

impl Stmt {
    fn new(sql: impl Into<String>, params: Vec<Value>) -> Self {
        Self { sql: sql.into(), params }
    }
}

/// rqlite's form of a statement: `[sql, param, …]`.
impl serde::Serialize for Stmt {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = s.serialize_seq(Some(1 + self.params.len()))?;
        seq.serialize_element(&self.sql)?;
        for p in &self.params {
            seq.serialize_element(p)?;
        }
        seq.end()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl serde::Serialize for Value {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Value::Null => s.serialize_none(),
            Value::Integer(v) => s.serialize_i64(*v),
            Value::Real(v) => s.serialize_f64(*v),
            Value::Text(v) => s.serialize_str(v),
            // A JSON array of byte values, which rqlite binds as a BLOB.
            Value::Blob(v) => s.serialize_bytes(v),
        }
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Integer(v)
    }
}

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Integer(v as i64)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::Text(v.to_owned())
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::Text(v)
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Value::Null, Into::into)
    }
}

/// Result rows of one statement; columns by index.
#[derive(Debug, Default)]
pub(crate) struct Rows {
    rows: Vec<Vec<Value>>,
}

/// Outcome of one statement in an `execute` request.
#[derive(Debug)]
pub(crate) struct Exec {
    rows_affected: u64,
    #[allow(dead_code)] // read by later steps; kept to match the shared request API
    last_insert_id: i64,
    /// Rows of a `RETURNING` clause.
    returning: Rows,
}

type Row = [Value];

fn i64_at(r: &Row, i: usize) -> Result<i64> {
    match r.get(i) {
        Some(Value::Integer(v)) => Ok(*v),
        other => bail!("column {i}: expected an integer, got {other:?}"),
    }
}

fn opt_i64_at(r: &Row, i: usize) -> Result<Option<i64>> {
    match r.get(i) {
        Some(Value::Null) => Ok(None),
        _ => i64_at(r, i).map(Some),
    }
}

fn text_at(r: &Row, i: usize) -> Result<String> {
    match r.get(i) {
        Some(Value::Text(v)) => Ok(v.clone()),
        other => bail!("column {i}: expected text, got {other:?}"),
    }
}

fn opt_text_at(r: &Row, i: usize) -> Result<Option<String>> {
    match r.get(i) {
        Some(Value::Null) => Ok(None),
        _ => text_at(r, i).map(Some),
    }
}

/// A named `CHECK` assertion failed, so its request rolled back.
#[derive(Debug)]
pub(crate) struct CheckFailed(String);

impl std::fmt::Display for CheckFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "assertion {} failed", self.0)
    }
}

impl std::error::Error for CheckFailed {}

/// The name of the assertion that refused `err`'s request, if an assertion did.
pub(crate) fn failed_check(err: &anyhow::Error) -> Option<&str> {
    err.downcast_ref::<CheckFailed>().map(|c| c.0.as_str())
}

/// An admission that the node refused, not the user: the node is not active, is full, or has no
/// free console port. Placement tries the next node after it. Shows as its message.
#[derive(Debug)]
pub struct NodeRefused(pub String);

impl std::fmt::Display for NodeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NodeRefused {}

/// Whether the node, not the user, refused the admission `err` reports.
pub fn node_refused(err: &anyhow::Error) -> bool {
    err.downcast_ref::<NodeRefused>().is_some()
}

/// The constraint in the error text of a failed named `CHECK`; both backends report it so.
fn check_name(msg: &str) -> Option<&str> {
    msg.strip_prefix("CHECK constraint failed: ")
}

/// Statements that abort their request with the constraint `name` unless `cond` is true. `cond`
/// is a `SELECT` of one column; no row counts as false.
fn assertion(name: &str, cond: &str, params: Vec<Value>) -> Vec<Stmt> {
    vec![
        Stmt::new(format!("CREATE TEMP TABLE _assert (ok INTEGER NOT NULL, CONSTRAINT {name} CHECK (ok))"), vec![]),
        Stmt::new(format!("INSERT INTO _assert (ok) VALUES (COALESCE(({cond}), 0))"), params),
        Stmt::new("DROP TABLE _assert", vec![]),
    ]
}

/// The SQLite backend: one connection behind a mutex, used only on blocking threads, and the
/// database file's path, for a backup on a connection of its own.
struct Sqlite {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
}

impl rusqlite::ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::{ToSqlOutput, ValueRef};
        Ok(ToSqlOutput::Borrowed(match self {
            Value::Null => ValueRef::Null,
            Value::Integer(v) => ValueRef::Integer(*v),
            Value::Real(v) => ValueRef::Real(*v),
            Value::Text(v) => ValueRef::Text(v.as_bytes()),
            Value::Blob(v) => ValueRef::Blob(v),
        }))
    }
}

fn read_rows(mut rows: rusqlite::Rows<'_>) -> rusqlite::Result<Rows> {
    use rusqlite::types::ValueRef;
    let n = rows.as_ref().map_or(0, |s| s.column_count());
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let mut row = Vec::with_capacity(n);
        for i in 0..n {
            row.push(match r.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => Value::Integer(v),
                ValueRef::Real(v) => Value::Real(v),
                ValueRef::Text(v) => Value::Text(String::from_utf8_lossy(v).into_owned()),
                ValueRef::Blob(v) => Value::Blob(v.to_vec()),
            });
        }
        out.push(row);
    }
    Ok(Rows { rows: out })
}

fn run_stmt(conn: &Connection, stmt: &Stmt) -> rusqlite::Result<Exec> {
    let mut prepared = conn.prepare(&stmt.sql)?;
    let params = rusqlite::params_from_iter(stmt.params.iter());
    let returning = if prepared.column_count() > 0 {
        read_rows(prepared.query(params)?)?
    } else {
        prepared.execute(params)?;
        Rows::default()
    };
    Ok(Exec { rows_affected: conn.changes(), last_insert_id: conn.last_insert_rowid(), returning })
}

impl Sqlite {
    async fn with_conn<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T> {
        let conn = self.conn.clone();
        let out = tokio::task::spawn_blocking(move || f(&mut conn.lock().expect("store mutex poisoned")))
            .await
            .context("store thread failed")??;
        Ok(out)
    }

    async fn query(&self, stmt: Stmt) -> Result<Rows> {
        self.with_conn(move |conn| {
            let mut prepared = conn.prepare(&stmt.sql)?;
            read_rows(prepared.query(rusqlite::params_from_iter(stmt.params.iter()))?)
        })
        .await
    }

    /// Runs `stmts` in order. With `transaction` they run in one IMMEDIATE transaction that rolls
    /// back on the first error. A failed named `CHECK` becomes a [`CheckFailed`].
    async fn execute(&self, stmts: Vec<Stmt>, transaction: bool) -> Result<Vec<Exec>> {
        self.with_conn(move |conn| {
            if transaction {
                let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let out = stmts.iter().map(|s| run_stmt(&tx, s)).collect::<rusqlite::Result<_>>()?;
                tx.commit()?;
                Ok(out)
            } else {
                stmts.iter().map(|s| run_stmt(conn, s)).collect()
            }
        })
        .await
        .map_err(|e| {
            let check = match e.downcast_ref::<rusqlite::Error>() {
                Some(rusqlite::Error::SqliteFailure(_, Some(msg))) => check_name(msg).map(str::to_owned),
                _ => None,
            };
            check.map_or(e, |name| anyhow!(CheckFailed(name)))
        })
    }
}

/// The rqlite backend: the HTTP API of one `rqlited`, which hands every request to the Raft
/// leader.
///
/// Reads use `level=weak`: the leader answers from its own copy once it has checked that it
/// still leads, so a read can miss a write only while the leadership moves. That is enough:
/// Seiji decides inside writes (named assertions in the write's transaction), never on a read.
/// After a write whose outcome is unknown ([`OutcomeUnknown`]), a `level=strong` read tells
/// whether it applied.
struct Rqlite {
    /// Made again by [`Rqlite::reload`] after the node's certificate was renewed.
    http: std::sync::RwLock<reqwest::Client>,
    /// Where the client's TLS files are, to read them again.
    cfg: config::Store,
    /// The base URL, without a trailing `/`.
    url: String,
}

/// What a request is, which decides how [`Rqlite::post`] takes a failed attempt. It sends a
/// request again for up to [`RQLITE_RETRY_FOR`].
#[derive(Clone, Copy, PartialEq, Debug)]
enum Retry {
    /// A read: again after any failure but a final one.
    Read,
    /// A write that must apply once: again only when rqlite provably did not run it. That is
    /// when the connection was never made, or when the node answered `503` `leader not found`,
    /// which it does before it hands the request to Raft. Any other failure but a final one may
    /// come after the write applied: an [`OutcomeUnknown`].
    Write,
    /// A write that has the same effect when it applies twice: again like a read. It is still an
    /// [`OutcomeUnknown`] when time runs out after an attempt that may have applied it.
    Idempotent,
}

/// Long enough for a Raft election.
const RQLITE_RETRY_FOR: Duration = Duration::from_secs(5);

/// The longest an rqlite backup may take to download.
const BACKUP_TIMEOUT: Duration = Duration::from_secs(600);

/// The longest `/db/load` may take: the upload of the whole file, then rqlite loading it.
const LOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// How current a read must be: rqlite's read consistency level.
#[derive(Clone, Copy)]
enum Level {
    /// The asked node's own copy.
    None,
    /// The leader's copy, once it has checked that it still leads.
    Weak,
    /// Through the Raft log, so it sees every write that applied.
    Strong,
}

/// rqlite may have applied a write without confirming it: the leader committed it and died
/// before it answered, or the answer was lost. A strong read tells whether it applied.
#[derive(Debug)]
struct OutcomeUnknown(String);

impl std::fmt::Display for OutcomeUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (the write may have applied)", self.0)
    }
}

impl std::error::Error for OutcomeUnknown {}

fn outcome_unknown(err: &anyhow::Error) -> bool {
    err.downcast_ref::<OutcomeUnknown>().is_some()
}

/// What one attempt of a request brought back.
enum Attempt {
    /// No connection was made, so rqlite never saw the request. Holds the message.
    NotSent(String),
    /// The request went out, but no whole answer came back (a timeout, a reset).
    NoAnswer(String),
    Answer(reqwest::StatusCode, bytes::Bytes),
}

/// Why an attempt failed.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Failure {
    /// rqlite did not run the request, or it is a read: it may go again.
    Again,
    /// rqlite may have run the write.
    Unknown,
    /// Another attempt would fail the same way: rqlite refused the request (`4xx`), or a read
    /// failed with an error status other than `503`.
    Final,
}

/// One attempt of a `retry` request to the rqlite at `url`: the statements' results, or why it
/// failed and the message. An [`Retry::Idempotent`] attempt is taken as a write.
fn take_attempt(
    url: &str,
    retry: Retry,
    attempt: Attempt,
) -> std::result::Result<Vec<RqliteResult>, (Failure, String)> {
    let read = retry == Retry::Read;
    // rqlite got the request: a read may go again, a write may have applied.
    let doubt = if read { Failure::Again } else { Failure::Unknown };
    let (status, body) = match attempt {
        Attempt::NotSent(msg) => return Err((Failure::Again, msg)),
        Attempt::NoAnswer(msg) => return Err((doubt, msg)),
        Attempt::Answer(status, body) => (status, body),
    };
    if status.is_success() {
        return match serde_json::from_slice::<RqliteAnswer>(&body) {
            // The node failed the whole request, for example when it forwarded the request to a
            // leader that committed it and died before it answered.
            Ok(RqliteAnswer { error: Some(e), .. }) => Err((doubt, format!("rqlite at {url}: {e}"))),
            Ok(answer) => Ok(answer.results),
            Err(e) => Err((doubt, format!("reading rqlite's answer from {url}: {e}"))),
        };
    }
    let text = String::from_utf8_lossy(&body);
    let failure = if status == reqwest::StatusCode::SERVICE_UNAVAILABLE && (read || text.contains("leader not found")) {
        Failure::Again
    } else if read || status.is_client_error() {
        Failure::Final
    } else {
        Failure::Unknown
    };
    Err((failure, format!("rqlite at {url} answered {status}: {}", text.trim())))
}

#[derive(serde::Deserialize)]
struct RqliteAnswer {
    #[serde(default)]
    results: Vec<RqliteResult>,
    error: Option<String>,
}

/// One statement's result, in rqlite's default (non-associative) form.
#[derive(serde::Deserialize)]
struct RqliteResult {
    /// Present when the statement yields rows: a query, or a write with `RETURNING`.
    columns: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    values: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    rows_affected: u64,
    #[serde(default)]
    last_insert_id: i64,
    error: Option<String>,
}

impl RqliteResult {
    /// The statement's error as the SQLite backend reports it: a failed named `CHECK` becomes a
    /// [`CheckFailed`], any other error keeps SQLite's text.
    fn check(&mut self) -> Result<()> {
        match self.error.take() {
            None => Ok(()),
            Some(msg) => Err(match check_name(&msg) {
                Some(name) => anyhow!(CheckFailed(name.to_owned())),
                None => anyhow!(msg),
            }),
        }
    }

    fn rows(self) -> Result<Rows> {
        let real: Vec<bool> = self.types.iter().map(|t| real_affinity(t)).collect();
        let rows = self
            .values
            .into_iter()
            .map(|row| row.into_iter().enumerate().map(|(i, v)| from_json(v, real.get(i) == Some(&true))).collect())
            .collect::<Result<_>>()?;
        Ok(Rows { rows })
    }
}

/// Whether SQLite gives a column of declared type `decl` REAL affinity. Such a column holds a
/// whole number as a REAL, which JSON writes like an INTEGER.
fn real_affinity(decl: &str) -> bool {
    let decl = decl.to_ascii_uppercase();
    let has = |s: &str| decl.contains(s);
    !["INT", "CHAR", "CLOB", "TEXT", "BLOB"].into_iter().any(has) && ["REAL", "FLOA", "DOUB"].into_iter().any(has)
}

/// One value of an rqlite answer (asked with `blob_array`, so a BLOB is an array of bytes).
fn from_json(v: serde_json::Value, real: bool) -> Result<Value> {
    use serde_json::Value as Json;
    Ok(match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Integer(b.into()),
        Json::Number(n) => match n.as_i64() {
            Some(i) if !real => Value::Integer(i),
            _ => Value::Real(n.as_f64().context("rqlite returned a number out of range")?),
        },
        Json::String(s) => Value::Text(s),
        Json::Array(bytes) => Value::Blob(
            bytes
                .iter()
                .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                .collect::<Option<_>>()
                .context("rqlite returned a blob that is not bytes")?,
        ),
        Json::Object(_) => bail!("rqlite returned an object as a value"),
    })
}

impl Rqlite {
    fn connect(cfg: &config::Store) -> Result<Self> {
        let url = cfg.url.as_deref().context("store.url is required when store.kind is \"rqlite\"")?;
        Ok(Self {
            http: std::sync::RwLock::new(Self::client(cfg)?),
            cfg: cfg.clone(),
            url: url.trim_end_matches('/').to_owned(),
        })
    }

    /// An HTTP client with the TLS files of `cfg`, read now.
    fn client(cfg: &config::Store) -> Result<reqwest::Client> {
        let read = |p: &Path| std::fs::read(p).with_context(|| format!("reading {}", p.display()));
        let mut http =
            reqwest::Client::builder().connect_timeout(Duration::from_secs(5)).timeout(Duration::from_secs(30));
        if let Some(ca) = &cfg.ca_file {
            let certs = reqwest::Certificate::from_pem_bundle(&read(ca)?)
                .with_context(|| format!("loading the CA certificates in {}", ca.display()))?;
            http = http.tls_certs_only(certs);
        }
        if let (Some(cert), Some(key)) = (&cfg.cert_file, &cfg.key_file) {
            let mut pem = read(cert)?;
            pem.push(b'\n');
            pem.extend(read(key)?);
            let identity = reqwest::Identity::from_pem(&pem).context("loading store.certFile and store.keyFile")?;
            http = http.identity(identity);
        }
        http.build().context("building the rqlite client")
    }

    /// The current HTTP client.
    fn http(&self) -> reqwest::Client {
        self.http.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Reads the TLS files again, for the requests from now on. On an error the old client stays.
    fn reload(&self) -> Result<()> {
        let client = Self::client(&self.cfg)?;
        *self.http.write().unwrap_or_else(|e| e.into_inner()) = client;
        Ok(())
    }

    async fn query(&self, stmt: Stmt, level: Level) -> Result<Rows> {
        let path = match level {
            Level::None => "/db/query?level=none&blob_array",
            Level::Weak => "/db/query?level=weak&blob_array",
            Level::Strong => "/db/query?level=strong&blob_array",
        };
        let body = serde_json::to_vec(&[&stmt])?;
        let mut results = self.post(path, "application/json", body, Retry::Read).await?;
        let mut result = results.pop().filter(|_| results.is_empty()).context("rqlite returned no single result")?;
        result.check()?;
        result.rows()
    }

    /// Runs `stmts` in order and returns the first statement error. With `transaction` they are
    /// one Raft entry: all apply or none. Without it, rqlite still runs the statements after a
    /// failed one, so the store sends one statement per request without a transaction. `retry`
    /// is [`Retry::Write`] or [`Retry::Idempotent`].
    async fn execute(&self, stmts: Vec<Stmt>, transaction: bool, retry: Retry) -> Result<Vec<Exec>> {
        let path = if transaction { "/db/execute?transaction&blob_array" } else { "/db/execute?blob_array" };
        let results = self.post(path, "application/json", serde_json::to_vec(&stmts)?, retry).await?;
        let mut out = Vec::with_capacity(stmts.len());
        for mut result in results {
            result.check()?;
            let (returns, rows_affected, last_insert_id) =
                (result.columns.is_some(), result.rows_affected, result.last_insert_id);
            let returning = result.rows()?;
            // rqlite leaves `rows_affected` out of a `RETURNING` result; there is one row per
            // changed row.
            let rows_affected = if returns { returning.rows.len() as u64 } else { rows_affected };
            out.push(Exec { rows_affected, last_insert_id, returning });
        }
        if out.len() != stmts.len() {
            bail!("rqlite returned {} results for {} statements", out.len(), stmts.len());
        }
        Ok(out)
    }

    /// Replaces rqlite's whole database with the SQLite database file `image` (`/db/load`),
    /// streamed from the file, for up to [`LOAD_TIMEOUT`].
    async fn load(&self, image: &Path) -> Result<()> {
        let body = |req: reqwest::RequestBuilder| -> Result<reqwest::RequestBuilder> {
            let file = std::fs::File::open(image).with_context(|| format!("opening {}", image.display()))?;
            let len = file.metadata().with_context(|| format!("reading {}", image.display()))?.len();
            let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
            Ok(req.header(reqwest::header::CONTENT_LENGTH, len).body(reqwest::Body::wrap_stream(stream)))
        };
        let results = self.send("/db/load", "application/octet-stream", body, Retry::Write, Some(LOAD_TIMEOUT)).await?;
        for mut result in results {
            result.check()?;
        }
        Ok(())
    }

    /// Sends `body` to `path`, again after a failure that `retry` allows, and returns the
    /// statements' results. A write whose failed attempts may have applied it fails with an
    /// [`OutcomeUnknown`].
    async fn post(
        &self,
        path: &str,
        content_type: &'static str,
        body: Vec<u8>,
        retry: Retry,
    ) -> Result<Vec<RqliteResult>> {
        let body = bytes::Bytes::from(body);
        self.send(path, content_type, |req| Ok(req.body(body.clone())), retry, None).await
    }

    /// Like [`Rqlite::post`], with the body that `body` puts on each attempt, and `timeout`
    /// instead of the client's.
    async fn send(
        &self,
        path: &str,
        content_type: &'static str,
        body: impl Fn(reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder>,
        retry: Retry,
        timeout: Option<Duration>,
    ) -> Result<Vec<RqliteResult>> {
        let url = format!("{}{path}", self.url);
        let deadline = Instant::now() + RQLITE_RETRY_FOR;
        let mut pause = Duration::from_millis(50);
        let mut in_doubt = false;
        loop {
            let mut req = body(self.http().post(&url).header(reqwest::header::CONTENT_TYPE, content_type))?;
            if let Some(timeout) = timeout {
                req = req.timeout(timeout);
            }
            let sent = req.send();
            let reaching = |e: reqwest::Error| format!("reaching rqlite at {}: {:#}", self.url, anyhow!(e));
            let attempt = match sent.await {
                Ok(res) => {
                    let status = res.status();
                    match res.bytes().await {
                        Ok(answer) => Attempt::Answer(status, answer),
                        Err(e) => Attempt::NoAnswer(reaching(e)),
                    }
                }
                Err(e) if e.is_connect() => Attempt::NotSent(reaching(e)),
                Err(e) => Attempt::NoAnswer(reaching(e)),
            };
            let (failure, msg) = match take_attempt(&self.url, retry, attempt) {
                Ok(results) => return Ok(results),
                Err(failed) => failed,
            };
            in_doubt |= failure == Failure::Unknown;
            let again = match failure {
                Failure::Again => true,
                Failure::Unknown => retry == Retry::Idempotent,
                Failure::Final => false,
            };
            if !again || Instant::now() + pause > deadline {
                return Err(if in_doubt { anyhow!(OutcomeUnknown(msg)) } else { anyhow!(msg) });
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_millis(500));
        }
    }

    /// Removes node `id` from the Raft cluster.
    async fn remove(&self, id: &str) -> Result<()> {
        let url = format!("{}/remove", self.url);
        let body = serde_json::to_vec(&serde_json::json!({ "id": id }))?;
        let sent = self.http().delete(&url).header(reqwest::header::CONTENT_TYPE, "application/json").body(body).send();
        let res = sent.await.with_context(|| format!("asking rqlite at {} to remove node {id:?}", self.url))?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            bail!("rqlite at {} did not remove node {id:?}: {status}: {}", self.url, text.trim());
        }
        Ok(())
    }

    /// The rqlite cluster's nodes as rqlite's `/nodes` reports them, non-voters included.
    async fn nodes(&self) -> Result<Vec<RaftNode>> {
        #[derive(serde::Deserialize)]
        struct Nodes {
            nodes: Vec<RaftNode>,
        }
        let url = format!("{}/nodes?nonvoters&ver=2", self.url);
        let answer = self.http().get(&url).send().await.and_then(|r| r.error_for_status());
        let answer = answer.with_context(|| format!("asking rqlite at {} for its nodes", self.url))?;
        let body = answer.bytes().await.context("reading rqlite's nodes")?;
        Ok(serde_json::from_slice::<Nodes>(&body).context("reading rqlite's nodes")?.nodes)
    }

    /// Writes this node's copy of the database (`noleader`), gzip-compressed, to the new file
    /// `dest`, as rqlite streams it, for up to [`BACKUP_TIMEOUT`].
    async fn backup(&self, dest: &Path) -> Result<()> {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        let url = format!("{}/db/backup?compress&noleader", self.url);
        let sent = self.http().get(&url).timeout(BACKUP_TIMEOUT).send().await;
        let res = sent.with_context(|| format!("asking rqlite at {} for a backup", self.url))?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text().await.unwrap_or_default();
            bail!("rqlite at {} refused the backup: {status}: {}", self.url, text.trim());
        }
        let mut file = tokio::fs::File::create(dest).await.with_context(|| format!("creating {}", dest.display()))?;
        let mut body = res.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.with_context(|| format!("reading the backup from rqlite at {}", self.url))?;
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        Ok(())
    }
}

/// One node of the rqlite cluster: its Raft id and address, and what the asked node knows of it.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct RaftNode {
    pub id: String,
    /// The Raft address.
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub voter: bool,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub leader: bool,
}

/// Where the statements run.
enum Backend {
    Sqlite(Sqlite),
    Rqlite(Rqlite),
}

impl Backend {
    async fn query(&self, stmt: Stmt) -> Result<Rows> {
        match self {
            Backend::Sqlite(db) => db.query(stmt).await,
            Backend::Rqlite(db) => db.query(stmt, Level::Weak).await,
        }
    }

    /// A read that sees every write that applied.
    async fn query_strong(&self, stmt: Stmt) -> Result<Rows> {
        match self {
            Backend::Sqlite(db) => db.query(stmt).await,
            Backend::Rqlite(db) => db.query(stmt, Level::Strong).await,
        }
    }

    async fn execute(&self, stmts: Vec<Stmt>, transaction: bool) -> Result<Vec<Exec>> {
        match self {
            Backend::Sqlite(db) => db.execute(stmts, transaction).await,
            Backend::Rqlite(db) => db.execute(stmts, transaction, Retry::Write).await,
        }
    }

    /// Like [`Backend::execute`], for statements that have the same effect when they apply twice.
    async fn execute_idempotent(&self, stmts: Vec<Stmt>, transaction: bool) -> Result<Vec<Exec>> {
        match self {
            Backend::Sqlite(db) => db.execute(stmts, transaction).await,
            Backend::Rqlite(db) => db.execute(stmts, transaction, Retry::Idempotent).await,
        }
    }
}

/// Refuses an rqlite that runs without foreign keys, which the SQLite backend always enforces.
/// Asks the local node (`level=none`): foreign keys are a setting of each `rqlited`.
async fn require_foreign_keys(db: &Rqlite) -> Result<()> {
    let rows = db.query(Stmt::new("PRAGMA foreign_keys", vec![]), Level::None).await;
    let on = first(rows.with_context(|| format!("opening rqlite at {}", db.url))?, |r| i64_at(r, 0))?;
    if on != Some(1) {
        bail!("rqlite at {} runs without foreign keys; start rqlited with -fk", db.url);
    }
    Ok(())
}

/// Fails unless the SQLite file `file` is a Seiji database: it has a `users` table.
pub fn require_seiji_database(file: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", file.display()))?;
    seiji_database(&conn, file)
}

fn seiji_database(conn: &Connection, file: &Path) -> Result<()> {
    let seiji: bool = conn
        .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'users')", [], |r| {
            r.get(0)
        })
        .with_context(|| format!("reading {}", file.display()))?;
    if !seiji {
        bail!("{} is not a Seiji database: it has no users table", file.display());
    }
    Ok(())
}

/// A consistent copy of the SQLite database `file`, with what its WAL holds, as the new file
/// `copy`.
fn sqlite_image(file: &Path, copy: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", file.display()))?;
    seiji_database(&conn, file)?;
    conn.execute("VACUUM INTO ?1", [copy.to_str().context("the scratch directory is not UTF-8")?])
        .with_context(|| format!("copying {}", file.display()))?;
    Ok(())
}

/// `seiji cluster import`: loads the SQLite database `file` into the empty rqlite that `cfg`
/// names, then brings its schema up to date. Refuses when rqlite holds any table or index. When
/// rqlite cannot say whether the load applied, this is an error; running it again tells, as it
/// refuses an rqlite that is no longer empty. The single host's leases and builds then belong to
/// node `node_id` (by default `cluster.nodeId`), whose disk holds their files, so its retention
/// finds them and its recovery ends what was active. The consistent copy that rqlite loads is
/// written into `scratch` and deleted after.
pub async fn import_sqlite(file: &Path, cfg: &config::Store, node_id: &str, scratch: &Path) -> Result<Store> {
    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let copy = scratch.join(format!("seiji-import-{}.db", uuid::Uuid::new_v4().simple()));
    let loaded = async {
        sqlite_image(file, &copy)?;
        let db = empty_rqlite(cfg, "import").await?;
        db.load(&copy).await.with_context(|| format!("loading {} into rqlite at {}", file.display(), db.url))?;
        anyhow::Ok(db)
    };
    let loaded = loaded.await;
    let _ = std::fs::remove_file(&copy);
    let store = Store { db: Backend::Rqlite(loaded?) };
    store.migrate().await?;
    if node_id != config::LOCAL_NODE {
        store
            .adopt_single_host(node_id)
            .await
            .with_context(|| format!("giving the imported rows to node {node_id}"))?;
    }
    Ok(store)
}

/// The rqlite that `cfg` names, with foreign keys on; refused when it holds any table or index.
/// `verb` is what the caller does with it.
async fn empty_rqlite(cfg: &config::Store, verb: &str) -> Result<Rqlite> {
    let db = Rqlite::connect(cfg)?;
    require_foreign_keys(&db).await?;
    let rows = db.query(Stmt::new("SELECT COUNT(*) FROM sqlite_master", vec![]), Level::Weak).await?;
    let objects = first(rows, |r| i64_at(r, 0))?.unwrap_or(0);
    if objects > 0 {
        bail!(
            "rqlite at {} is not empty: it holds {objects} tables and indexes; {verb} only into an empty rqlite",
            db.url
        );
    }
    Ok(db)
}

/// Fails unless the rqlite that `cfg` names is empty and runs with foreign keys: the check
/// [`restore_rqlite`] makes again right before it loads.
pub async fn require_empty_rqlite(cfg: &config::Store) -> Result<()> {
    empty_rqlite(cfg, "restore").await.map(drop)
}

/// Fails unless the SQLite file `image` is a whole Seiji database whose schema this build knows.
fn check_backup_image(image: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(image, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", image.display()))?;
    let has = |table: &str| -> rusqlite::Result<bool> {
        conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)", [table], |r| {
            r.get(0)
        })
    };
    let read = || format!("reading {}", image.display());
    if !has("users").with_context(read)? || !has("meta").with_context(read)? {
        bail!("{} is not a Seiji database: it has no users or meta table", image.display());
    }
    let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0)).with_context(read)?;
    if check != "ok" {
        bail!("{} is damaged: {check}", image.display());
    }
    let version: i64 =
        conn.query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0)).with_context(read)?;
    if version > SCHEMA_VERSION {
        bail!(
            "{} has schema version {version}, newer than this seiji's {SCHEMA_VERSION}: restore it with the seiji that took it",
            image.display()
        );
    }
    Ok(())
}

/// The nodes other than the single host's that the backup `image` names: in `nodes`, or as the
/// node of a lease or a build. A cluster's backup names its nodes.
fn cluster_nodes(image: &Path) -> Result<Vec<String>> {
    let read = || format!("reading {}", image.display());
    let conn = Connection::open_with_flags(image, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).with_context(read)?;
    let mut stmt = conn
        .prepare(
            "SELECT id FROM nodes WHERE id != ?1 UNION SELECT node_id FROM leases WHERE node_id != ?1
             UNION SELECT node_id FROM apps WHERE node_id != ?1 ORDER BY 1",
        )
        .with_context(read)?;
    let nodes = stmt.query_map([config::LOCAL_NODE], |r| r.get(0)).and_then(|rows| rows.collect());
    nodes.with_context(read)
}

/// Fails when the SQLite file `path` is there, or a `-wal`, `-shm` or `-journal` file beside
/// it: SQLite would replay an old WAL or journal into a restored file.
pub fn require_new_sqlite(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let file = PathBuf::from(name);
        if file.symlink_metadata().is_ok() {
            bail!(
                "{} exists; restore only into a new SQLite file, with no -wal, -shm or -journal file beside it",
                file.display()
            );
        }
    }
    Ok(())
}

/// `seiji cluster restore` into rqlite: loads the SQLite database `image` (an uncompressed
/// backup) into the empty rqlite that `cfg` names, then brings its schema up to date. Every row
/// stays as the backup has it.
pub async fn restore_rqlite(image: &Path, cfg: &config::Store) -> Result<Store> {
    check_backup_image(image)?;
    let db = empty_rqlite(cfg, "restore").await?;
    db.load(image).await.with_context(|| format!("loading the backup into rqlite at {}", db.url))?;
    let store = Store { db: Backend::Rqlite(db) };
    store.migrate().await?;
    Ok(store)
}

/// `seiji cluster restore` into SQLite: the database `image` (an uncompressed backup) becomes the
/// new file `path`, with its schema brought up to date. `path` and the `-wal`, `-shm` and
/// `-journal` files beside it must not exist. Only a single host's backup goes into SQLite: a
/// single host never ends the leases of a cluster's nodes, so they would stay active.
pub async fn restore_sqlite(image: &Path, path: &Path) -> Result<Store> {
    check_backup_image(image)?;
    let nodes = cluster_nodes(image)?;
    if !nodes.is_empty() {
        bail!(
            "the backup is a cluster's (nodes {}): restore it into an empty rqlite; a new SQLite file takes only a single host's backup, since a single host would never end the leases of those nodes",
            nodes.join(", ")
        );
    }
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // A copy beside `path`, then a hard link, which never replaces a file that is there.
    let copy = dir.join(format!(".seiji-restore-{}.db", uuid::Uuid::new_v4().simple()));
    let linked = std::fs::copy(image, &copy)
        .with_context(|| format!("writing {}", copy.display()))
        .and_then(|_| require_new_sqlite(path))
        .and_then(|_| std::fs::hard_link(&copy, path).with_context(|| format!("creating {}", path.display())));
    let _ = std::fs::remove_file(&copy);
    linked?;
    Store::open_sqlite(path).await
}

/// Compresses the file `src` into the new gzip file `dest`.
fn gzip(src: &Path, dest: &Path) -> Result<()> {
    let mut input = std::fs::File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let out = std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let mut gz = flate2::write::GzEncoder::new(std::io::BufWriter::new(out), flate2::Compression::default());
    std::io::copy(&mut input, &mut gz).with_context(|| format!("compressing {}", src.display()))?;
    let out = gz.finish()?.into_inner().map_err(|e| e.into_error())?;
    out.sync_all()?;
    Ok(())
}

/// The tables of the first release. Later changes are [`MIGRATIONS`].
const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS users (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  token_hash TEXT NOT NULL UNIQUE,
  os_user TEXT,
  monthly_minutes INTEGER NOT NULL,
  max_concurrent INTEGER NOT NULL,
  max_lease_minutes INTEGER NOT NULL,
  idle_minutes INTEGER NOT NULL,
  disabled INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL
)",
    "CREATE TABLE IF NOT EXISTS leases (
  id TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id),
  platform TEXT NOT NULL,
  model TEXT NOT NULL,
  device_id TEXT,
  driver_port INTEGER NOT NULL,
  console_port INTEGER,
  status TEXT NOT NULL,
  started_at INTEGER NOT NULL,
  last_activity_at INTEGER NOT NULL,
  ended_at INTEGER,
  end_reason TEXT,
  billable INTEGER NOT NULL DEFAULT 1
)",
    "CREATE INDEX IF NOT EXISTS leases_user ON leases(user_id, started_at)",
    "CREATE INDEX IF NOT EXISTS leases_active ON leases(status) WHERE status != 'ended'",
    "CREATE TABLE IF NOT EXISTS apps (
  id TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id),
  filename TEXT NOT NULL,
  path TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_at INTEGER NOT NULL
)",
    "CREATE TABLE IF NOT EXISTS runs (
  id TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id),
  lease_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  name TEXT,
  tags TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL,
  started_at INTEGER NOT NULL,
  ended_at INTEGER,
  bytes INTEGER NOT NULL DEFAULT 0,
  summary TEXT
)",
    "CREATE INDEX IF NOT EXISTS runs_user ON runs(user_id, started_at)",
    "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL)",
    // A database from before `meta` has the columns of the first migrations or not. They were
    // added in this order, so their count is its version.
    "INSERT OR IGNORE INTO meta (key, value) VALUES ('schema_version',
       (SELECT COUNT(*) FROM pragma_table_info('users') WHERE name IN ('monthly_unlimited', 'max_builds')))",
];

/// Schema changes after the first release, in order: migration `i` raises `schema_version` from
/// `i` to `i + 1`. Append only; never edit a migration that has shipped.
const MIGRATIONS: &[&[&str]] = &[
    &["ALTER TABLE users ADD COLUMN monthly_unlimited INTEGER NOT NULL DEFAULT 0"],
    &["ALTER TABLE users ADD COLUMN max_builds INTEGER"],
    // Two active leases never share a port, even when admission's lock does not cover them both.
    &[
        "CREATE UNIQUE INDEX leases_driver_port ON leases(driver_port) WHERE status != 'ended'",
        "CREATE UNIQUE INDEX leases_console_port ON leases(console_port) WHERE status != 'ended'",
    ],
    // Nodes and the model catalog. Leases gain their home node; ports are unique per node.
    &[
        "ALTER TABLE leases ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local'",
        "DROP INDEX leases_driver_port",
        "DROP INDEX leases_console_port",
        "CREATE UNIQUE INDEX leases_driver_port ON leases(node_id, driver_port) WHERE status != 'ended'",
        "CREATE UNIQUE INDEX leases_console_port ON leases(node_id, console_port) WHERE status != 'ended'",
        "CREATE INDEX leases_active_node ON leases(node_id) WHERE status != 'ended'",
        "CREATE TABLE nodes (
  id TEXT PRIMARY KEY,
  advertise TEXT NOT NULL,
  public_url TEXT NOT NULL,
  capabilities TEXT NOT NULL,
  commit_sha TEXT NOT NULL,
  state TEXT NOT NULL,
  heartbeat_at INTEGER NOT NULL,
  started_at INTEGER NOT NULL
)",
        "CREATE TABLE models (name TEXT PRIMARY KEY, platform TEXT NOT NULL, spec TEXT NOT NULL)",
    ],
    // The deny list: node certificates no node accepts any more, by serial.
    &["CREATE TABLE revoked_certs (serial TEXT PRIMARY KEY, node_id TEXT NOT NULL, revoked_at INTEGER NOT NULL)"],
    // Enrollment: join tokens (only the secret's SHA-256) and every certificate issued to a node,
    // so that removing a node revokes them all.
    &[
        "CREATE TABLE join_tokens (
  id TEXT PRIMARY KEY,
  secret_hash TEXT NOT NULL,
  role TEXT NOT NULL,
  voter INTEGER NOT NULL,
  labels TEXT NOT NULL,
  uses_left INTEGER NOT NULL,
  expires_at INTEGER NOT NULL,
  approval_required INTEGER NOT NULL,
  created_by TEXT NOT NULL,
  created_at INTEGER NOT NULL
)",
        "CREATE TABLE node_certs (serial TEXT PRIMARY KEY, node_id TEXT NOT NULL, not_after INTEGER NOT NULL, issued_at INTEGER NOT NULL)",
        "CREATE INDEX node_certs_node ON node_certs(node_id)",
        // Whether an enrolled node joins Raft as a voter, from its join token; NULL for a node
        // that never enrolled with one.
        "ALTER TABLE nodes ADD COLUMN voter INTEGER",
    ],
    // Retention claims, and the node whose disk holds each build.
    &[
        "ALTER TABLE apps ADD COLUMN node_id TEXT NOT NULL DEFAULT 'local'",
        "ALTER TABLE apps ADD COLUMN deleting_by TEXT",
        "ALTER TABLE apps ADD COLUMN deleting_at INTEGER",
        "ALTER TABLE runs ADD COLUMN deleting_by TEXT",
        "ALTER TABLE runs ADD COLUMN deleting_at INTEGER",
    ],
    // The rollout of a release over the nodes: whose turn it is.
    &["CREATE TABLE rollout (
  version TEXT PRIMARY KEY,
  commit_sha TEXT NOT NULL,
  state TEXT NOT NULL,
  node_order TEXT NOT NULL,
  canaries INTEGER NOT NULL,
  soak_seconds INTEGER NOT NULL,
  drain_seconds INTEGER NOT NULL,
  health_seconds INTEGER NOT NULL,
  position INTEGER NOT NULL DEFAULT 0,
  current TEXT,
  drained INTEGER NOT NULL DEFAULT 0,
  asked_at INTEGER,
  restart_at INTEGER,
  healthy_at INTEGER,
  created_at INTEGER NOT NULL,
  since INTEGER NOT NULL,
  reason TEXT
)"],
    // The place of builds and run files in the bucket (`storage`).
    &["ALTER TABLE apps ADD COLUMN object_key TEXT", "ALTER TABLE runs ADD COLUMN object_key TEXT"],
    // Backups of the store in the bucket: who takes each one, and what it uploaded.
    &["CREATE TABLE backups (
  id TEXT PRIMARY KEY,
  node_id TEXT NOT NULL,
  object_key TEXT NOT NULL,
  claimed_at INTEGER NOT NULL,
  size INTEGER,
  sha256 TEXT,
  done_at INTEGER,
  error TEXT
)"],
];

/// The schema version this build migrates a database to: the number of [`MIGRATIONS`].
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// The statement that adds `lease` to the ledger.
fn insert_lease(lease: &Lease) -> Stmt {
    Stmt::new(
        "INSERT INTO leases (id, user_id, platform, model, device_id, driver_port, console_port, status, started_at, last_activity_at, node_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        vec![
            lease.id.clone().into(),
            lease.user_id.into(),
            lease.platform.as_str().into(),
            lease.model.clone().into(),
            lease.device_id.clone().into(),
            (lease.driver_port as i64).into(),
            lease.console_port.map(|p| p as i64).into(),
            lease.status.as_str().into(),
            lease.started_at.into(),
            lease.last_activity_at.into(),
            lease.node_id.clone().into(),
        ],
    )
}

/// The statement that records a certificate issued to `node_id`.
fn insert_node_cert(node_id: &str, serial: &str, not_after: i64, at: i64) -> Stmt {
    Stmt::new(
        "INSERT INTO node_certs (serial, node_id, not_after, issued_at) VALUES (?1, ?2, ?3, ?4)",
        vec![serial.into(), node_id.into(), not_after.into(), at.into()],
    )
}

/// Statements that refuse (assertion `hosts_free`) node `node_id` with the hosts of `advertise`
/// when another node that is not `removed` is named like one of those hosts or like `node_id`,
/// or advertises such a host: its certificate would then name another node's host. Hosts
/// compare without case, as in `advertise` (an IPv6 address in brackets).
fn hosts_free(node_id: &str, advertise: &[String]) -> Result<Vec<Stmt>> {
    let hosts = advertise.iter().filter_map(|a| a.rsplit_once(':')).map(|(h, _)| h.to_ascii_lowercase());
    let hosts: Vec<String> = hosts.chain([node_id.to_ascii_lowercase()]).collect();
    Ok(assertion(
        "hosts_free",
        "SELECT NOT EXISTS (
           SELECT 1 FROM nodes n, json_each(?2) h
           WHERE n.id != ?1 AND n.state != 'removed' AND (
             lower(n.id) = h.value
             OR EXISTS (SELECT 1 FROM json_each(n.advertise) a
                        WHERE lower(substr(a.value, 1, length(h.value))) = h.value
                          AND substr(a.value, length(h.value) + 1, 1) = ':'
                          AND instr(substr(a.value, length(h.value) + 2), ':') = 0)))",
        vec![node_id.into(), serde_json::to_string(&hosts)?.into()],
    ))
}

fn role_of(s: &str) -> Result<Role> {
    match s {
        "device" => Ok(Role::Device),
        "control" => Ok(Role::Control),
        other => bail!("unknown node role {other:?}"),
    }
}

/// The statement that adds `model` to the catalog.
fn insert_model(model: &CatalogModel) -> Stmt {
    Stmt::new(
        "INSERT INTO models (name, platform, spec) VALUES (?1, ?2, ?3)",
        vec![model.name.clone().into(), model.spec.platform().as_str().into(), model.spec.to_json().into()],
    )
}

const USER_COLS: &str = "id, name, os_user, monthly_minutes, monthly_unlimited, max_concurrent, max_lease_minutes, idle_minutes, disabled, max_builds";
const LEASE_COLS: &str = "id, user_id, platform, model, device_id, driver_port, console_port, status, started_at, last_activity_at, ended_at, end_reason, node_id";
const NODE_COLS: &str =
    "id, advertise, public_url, capabilities, commit_sha, state, heartbeat_at, started_at, unixepoch() - heartbeat_at";

fn user_row(r: &Row) -> Result<User> {
    Ok(User {
        id: i64_at(r, 0)?,
        name: text_at(r, 1)?,
        os_user: opt_text_at(r, 2)?,
        quota: Quota {
            monthly_minutes: i64_at(r, 3)?,
            monthly_unlimited: i64_at(r, 4)? != 0,
            max_concurrent: i64_at(r, 5)?,
            max_lease_minutes: i64_at(r, 6)?,
            idle_minutes: i64_at(r, 7)?,
            max_builds: opt_i64_at(r, 9)?,
        },
        disabled: i64_at(r, 8)? != 0,
    })
}

fn lease_row(r: &Row) -> Result<Lease> {
    Ok(Lease {
        id: text_at(r, 0)?,
        user_id: i64_at(r, 1)?,
        platform: Platform::parse(&text_at(r, 2)?).unwrap_or(Platform::Ios),
        model: text_at(r, 3)?,
        device_id: opt_text_at(r, 4)?,
        driver_port: i64_at(r, 5)? as u16,
        console_port: opt_i64_at(r, 6)?.map(|p| p as u16),
        status: LeaseStatus::parse(&text_at(r, 7)?),
        started_at: i64_at(r, 8)?,
        last_activity_at: i64_at(r, 9)?,
        ended_at: opt_i64_at(r, 10)?,
        end_reason: opt_text_at(r, 11)?,
        node_id: text_at(r, 12)?,
    })
}

fn node_row(r: &Row) -> Result<NodeRow> {
    let id = text_at(r, 0)?;
    Ok(NodeRow {
        advertise: serde_json::from_str(&text_at(r, 1)?).with_context(|| format!("node {id:?}: advertise"))?,
        public_url: text_at(r, 2)?,
        capabilities: serde_json::from_str(&text_at(r, 3)?).with_context(|| format!("node {id:?}: capabilities"))?,
        commit: text_at(r, 4)?,
        state: text_at(r, 5)?,
        heartbeat_at: i64_at(r, 6)?,
        started_at: i64_at(r, 7)?,
        heartbeat_age: i64_at(r, 8)?,
        id,
    })
}

const ROLLOUT_COLS: &str = "version, commit_sha, state, node_order, canaries, soak_seconds, drain_seconds, health_seconds, position, current, asked_at, restart_at, healthy_at, created_at, since, reason";

fn rollout_row(r: &Row) -> Result<Rollout> {
    let version = text_at(r, 0)?;
    Ok(Rollout {
        commit: text_at(r, 1)?,
        state: text_at(r, 2)?,
        order: serde_json::from_str(&text_at(r, 3)?).with_context(|| format!("rollout {version}: node_order"))?,
        canaries: i64_at(r, 4)?,
        soak_seconds: i64_at(r, 5)?,
        drain_seconds: i64_at(r, 6)?,
        health_seconds: i64_at(r, 7)?,
        position: i64_at(r, 8)?,
        current: opt_text_at(r, 9)?,
        asked_at: opt_i64_at(r, 10)?,
        restart_at: opt_i64_at(r, 11)?,
        healthy_at: opt_i64_at(r, 12)?,
        created_at: i64_at(r, 13)?,
        since: i64_at(r, 14)?,
        reason: opt_text_at(r, 15)?,
        version,
    })
}

/// The node id at a rollout's position in its order.
const AT_POSITION: &str = "json_extract(rollout.node_order, '$[' || rollout.position || ']')";
/// The state after the turn at `position` passes on: `done` after the last node.
const NEXT_STATE: &str = "CASE WHEN position + 1 >= json_array_length(node_order) THEN 'done' ELSE state END";
/// Clears the turn's columns.
const NO_TURN: &str = "current = NULL, drained = 0, asked_at = NULL, restart_at = NULL, healthy_at = NULL";
/// The soak time of the turn at `position`: a canary's `soak_seconds`, else none.
const SOAK: &str = "CASE WHEN position < canaries THEN soak_seconds ELSE 0 END";
/// A turn that any node ends at `?1`, clearing it: no word from the node's updater for
/// `drain_seconds` + `health_seconds` before it was told it may restart; not passed on long
/// after it was healthy (twice `health_seconds` plus the soak); or the node in turn is removed.
/// A turn whose restart is under way is never cleared: only the node's next heartbeat ends it.
const HELD_TOO_LONG: &str = "current IS NOT NULL AND (
    (restart_at IS NULL AND healthy_at IS NULL AND asked_at < ?1 - drain_seconds - health_seconds)
    OR (healthy_at IS NOT NULL AND healthy_at < ?1 - 2 * health_seconds
        - CASE WHEN position < canaries THEN soak_seconds ELSE 0 END)
    OR NOT EXISTS (SELECT 1 FROM nodes WHERE id = rollout.current AND state != 'removed'))";

fn model_row(r: &Row) -> Result<CatalogModel> {
    let name = text_at(r, 0)?;
    let spec = ModelSpec::from_json(Platform::parse(&text_at(r, 1)?)?, &text_at(r, 2)?)
        .with_context(|| format!("catalog model {name:?}"))?;
    Ok(CatalogModel { name, spec })
}

const APP_COLS: &str = "id, user_id, filename, path, size, node_id, object_key";

fn app_row(r: &Row) -> Result<App> {
    Ok(App {
        id: text_at(r, 0)?,
        user_id: i64_at(r, 1)?,
        filename: text_at(r, 2)?,
        path: text_at(r, 3)?,
        size: i64_at(r, 4)?,
        node_id: text_at(r, 5)?,
        object_key: opt_text_at(r, 6)?,
    })
}

fn decode<T>(rows: Rows, f: fn(&Row) -> Result<T>) -> Result<Vec<T>> {
    rows.rows.iter().map(|r| f(r)).collect()
}

fn first<T>(rows: Rows, f: fn(&Row) -> Result<T>) -> Result<Option<T>> {
    rows.rows.first().map(|r| f(r)).transpose()
}

/// Billable seconds of all leases of `user_id` that overlap `[from, to)`, clipped to the window.
/// Active leases count up to `now`.
const USAGE_SQL: &str = "SELECT COALESCE(SUM(MAX(0, MIN(COALESCE(ended_at, ?3), ?2) - MAX(started_at, ?1))), 0) AS used_seconds, COUNT(*) AS leases
     FROM leases WHERE user_id = ?4 AND billable = 1 AND started_at < ?2 AND COALESCE(ended_at, ?3) > ?1";

impl Store {
    /// Opens the store that `config.store` names: the SQLite file in `dataDir`, or rqlite.
    pub async fn open(config: &Config) -> Result<Self> {
        match config.store.kind {
            StoreKind::Sqlite => Self::open_sqlite(&config.db_path()).await,
            StoreKind::Rqlite => Self::open_rqlite(&config.store).await,
        }
    }

    pub async fn open_sqlite(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { db: Backend::Sqlite(Sqlite { conn: Arc::new(Mutex::new(conn)), path: path.to_owned() }) };
        store.migrate().await?;
        Ok(store)
    }

    /// Opens rqlite at `cfg.url`. Its `rqlited` must run with `-fk`.
    pub async fn open_rqlite(cfg: &config::Store) -> Result<Self> {
        let db = Rqlite::connect(cfg)?;
        require_foreign_keys(&db).await?;
        let store = Self { db: Backend::Rqlite(db) };
        store.migrate().await?;
        Ok(store)
    }

    /// Creates the first release's tables when they are missing, then applies the migrations the
    /// database lacks. Each migration is one request that asserts the version it starts from, so
    /// two processes that open the database at once apply it once, and a request sent again after
    /// it applied changes nothing.
    async fn migrate(&self) -> Result<()> {
        self.db.execute_idempotent(SCHEMA.iter().map(|sql| Stmt::new(*sql, vec![])).collect(), true).await?;
        let rows = self.query("SELECT value FROM meta WHERE key = 'schema_version'", vec![]).await?;
        let version = first(rows, |r| i64_at(r, 0))?.context("schema_version missing")?;
        for (from, migration) in (0_i64..).zip(MIGRATIONS).skip(version.max(0) as usize) {
            let mut stmts = assertion(
                "schema_version",
                "SELECT value = ?1 FROM meta WHERE key = 'schema_version'",
                vec![from.into()],
            );
            stmts.extend(migration.iter().map(|sql| Stmt::new(*sql, vec![])));
            stmts.push(Stmt::new("UPDATE meta SET value = ?1 WHERE key = 'schema_version'", vec![(from + 1).into()]));
            match self.db.execute_idempotent(stmts, true).await {
                Ok(_) => {}
                // The migration applied already: another process ran it, or an earlier attempt.
                Err(e) if failed_check(&e) == Some("schema_version") => {}
                Err(e) => return Err(e.context(format!("migrating the schema to version {}", from + 1))),
            }
        }
        Ok(())
    }

    async fn query(&self, sql: impl Into<String>, params: Vec<Value>) -> Result<Rows> {
        self.db.query(Stmt::new(sql, params)).await
    }

    /// Runs one write statement on its own.
    async fn execute_one(&self, sql: impl Into<String>, params: Vec<Value>) -> Result<Exec> {
        let mut out = self.db.execute(vec![Stmt::new(sql, params)], false).await?;
        Ok(out.pop().expect("one result per statement"))
    }

    /// Runs one write statement on its own that has the same effect when it applies twice, so
    /// rqlite sends it again even after a failure that may have applied it.
    async fn execute_idempotent(&self, sql: impl Into<String>, params: Vec<Value>) -> Result<Exec> {
        let mut out = self.db.execute_idempotent(vec![Stmt::new(sql, params)], false).await?;
        Ok(out.pop().expect("one result per statement"))
    }

    /// After `err` left a write in doubt ([`OutcomeUnknown`]): the first row of the strong read
    /// `sql`, which finds a row only when the write applied. Any other error, no row, and a
    /// failed read are errors.
    async fn applied<T>(
        &self,
        err: anyhow::Error,
        sql: impl Into<String>,
        params: Vec<Value>,
        row: fn(&Row) -> Result<T>,
    ) -> Result<T> {
        let Some(OutcomeUnknown(detail)) = err.downcast_ref::<OutcomeUnknown>() else { return Err(err) };
        let detail = detail.clone();
        match self.db.query_strong(Stmt::new(sql, params)).await.and_then(|rows| first(rows, row)) {
            Ok(Some(found)) => Ok(found),
            Ok(None) => Err(anyhow!("{detail}; the write did not apply")),
            Err(read) => Err(err.context(format!("reading whether the write applied failed: {read:#}"))),
        }
    }

    // ---- users ----

    /// Creates a user and returns its plaintext token (shown once). Enforces the seat limit.
    pub async fn add_user(
        &self,
        name: &str,
        os_user: Option<&str>,
        quota: Quota,
        seats: i64,
    ) -> Result<(User, String)> {
        let mut stmts = assertion("seats_left", "SELECT COUNT(*) < ?1 FROM users", vec![seats.into()]);
        let token = new_token();
        stmts.push(Stmt::new(
            format!(
                "INSERT INTO users (name, token_hash, os_user, monthly_minutes, monthly_unlimited, max_concurrent, max_lease_minutes, idle_minutes, max_builds, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) RETURNING {USER_COLS}"
            ),
            vec![
                name.into(),
                hash_token(&token).into(),
                os_user.into(),
                quota.monthly_minutes.into(),
                quota.monthly_unlimited.into(),
                quota.max_concurrent.into(),
                quota.max_lease_minutes.into(),
                quota.idle_minutes.into(),
                quota.max_builds.into(),
                now().into(),
            ],
        ));
        let mut out = match self.db.execute(stmts, true).await {
            Ok(out) => out,
            Err(e) if failed_check(&e) == Some("seats_left") => {
                bail!("all {seats} seats are taken; raise `seats` in the config or remove a user")
            }
            Err(e) => {
                // The token is new: its hash finds a user only when this request added it.
                let sql = format!("SELECT {USER_COLS} FROM users WHERE token_hash = ?1");
                let user = self.applied(e, sql, vec![hash_token(&token).into()], user_row).await;
                return user.map(|user| (user, token)).with_context(|| format!("adding user {name:?}"));
            }
        };
        let user = first(out.pop().expect("one result").returning, user_row)?.context("inserted user missing")?;
        Ok((user, token))
    }

    pub async fn user_by_token(&self, token: &str) -> Result<Option<User>> {
        let rows =
            self.query(format!("SELECT {USER_COLS} FROM users WHERE token_hash = ?1"), vec![hash_token(token).into()]);
        first(rows.await?, user_row)
    }

    pub async fn user_by_name(&self, name: &str) -> Result<Option<User>> {
        first(self.query(format!("SELECT {USER_COLS} FROM users WHERE name = ?1"), vec![name.into()]).await?, user_row)
    }

    pub async fn user_by_id(&self, id: i64) -> Result<Option<User>> {
        first(self.query(format!("SELECT {USER_COLS} FROM users WHERE id = ?1"), vec![id.into()]).await?, user_row)
    }

    pub async fn users(&self) -> Result<Vec<User>> {
        decode(self.query(format!("SELECT {USER_COLS} FROM users ORDER BY name"), vec![]).await?, user_row)
    }

    pub async fn set_quota(&self, name: &str, quota: Quota) -> Result<()> {
        let n = self
            .execute_idempotent(
                "UPDATE users SET monthly_minutes = ?2, monthly_unlimited = ?3, max_concurrent = ?4, max_lease_minutes = ?5, idle_minutes = ?6, max_builds = ?7 WHERE name = ?1",
                vec![
                    name.into(),
                    quota.monthly_minutes.into(),
                    quota.monthly_unlimited.into(),
                    quota.max_concurrent.into(),
                    quota.max_lease_minutes.into(),
                    quota.idle_minutes.into(),
                    quota.max_builds.into(),
                ],
            )
            .await?
            .rows_affected;
        if n == 0 {
            bail!("no user {name:?}");
        }
        Ok(())
    }

    /// Updates only the admin-editable limits (budget, unlimited flag, concurrency, builds).
    pub async fn set_admin_limits(
        &self,
        id: i64,
        monthly_minutes: i64,
        monthly_unlimited: bool,
        max_concurrent: i64,
        max_builds: Option<i64>,
    ) -> Result<bool> {
        let n = self
            .execute_idempotent(
                "UPDATE users SET monthly_minutes = ?2, monthly_unlimited = ?3, max_concurrent = ?4, max_builds = ?5 WHERE id = ?1",
                vec![id.into(), monthly_minutes.into(), monthly_unlimited.into(), max_concurrent.into(), max_builds.into()],
            )
            .await?
            .rows_affected;
        Ok(n > 0)
    }

    pub async fn set_disabled(&self, name: &str, disabled: bool) -> Result<()> {
        let n = self
            .execute_idempotent("UPDATE users SET disabled = ?2 WHERE name = ?1", vec![name.into(), disabled.into()])
            .await?
            .rows_affected;
        if n == 0 {
            bail!("no user {name:?}");
        }
        Ok(())
    }

    pub async fn rotate_token(&self, name: &str) -> Result<String> {
        let token = new_token();
        let params = || vec![name.into(), hash_token(&token).into()];
        let n = match self.execute_one("UPDATE users SET token_hash = ?2 WHERE name = ?1", params()).await {
            Ok(out) => out.rows_affected,
            // The token is new: the user has its hash only when this update applied.
            Err(e) => {
                self.applied(e, "SELECT 1 FROM users WHERE name = ?1 AND token_hash = ?2", params(), |_| Ok(()))
                    .await?;
                1
            }
        };
        if n == 0 {
            bail!("no user {name:?}");
        }
        Ok(token)
    }

    /// Deletes a user and its history; returns its id. Refuses while the user holds devices.
    /// When rqlite cannot say whether the request applied, this is an error; if it did apply, a
    /// second call says `no user`, and the user's `apps` and `runs` dirs stay.
    pub async fn remove_user(&self, name: &str) -> Result<i64> {
        const ACTIVE: &str = "FROM leases WHERE user_id = (SELECT id FROM users WHERE name = ?1) AND status != 'ended'";
        let by_name = || vec![Value::from(name)];
        let mut stmts = assertion("user_exists", "SELECT EXISTS (SELECT 1 FROM users WHERE name = ?1)", by_name());
        stmts.extend(assertion("user_idle", &format!("SELECT NOT EXISTS (SELECT 1 {ACTIVE})"), by_name()));
        for table in ["apps", "runs", "leases"] {
            stmts.push(Stmt::new(
                format!("DELETE FROM {table} WHERE user_id = (SELECT id FROM users WHERE name = ?1)"),
                by_name(),
            ));
        }
        stmts.push(Stmt::new("DELETE FROM users WHERE name = ?1 RETURNING id", by_name()));
        match self.db.execute(stmts, true).await {
            Ok(mut out) => {
                first(out.pop().expect("one result").returning, |r| i64_at(r, 0))?.context("removed user missing")
            }
            Err(e) => match failed_check(&e) {
                Some("user_exists") => bail!("no user {name:?}"),
                Some("user_idle") => {
                    let active = self.count(format!("SELECT COUNT(*) {ACTIVE}"), by_name()).await?;
                    bail!("{name:?} holds {active} device(s); disable the user and wait for them to be released")
                }
                _ => Err(e),
            },
        }
    }

    async fn count(&self, sql: impl Into<String>, params: Vec<Value>) -> Result<i64> {
        i64_at(self.query(sql, params).await?.rows.first().context("count returned no row")?, 0)
    }

    // ---- usage ----

    async fn usage_of(&self, user_id: i64, from: i64, to: i64, now: i64) -> Result<(i64, i64)> {
        let rows = self.query(USAGE_SQL, vec![from.into(), to.into(), now.into(), user_id.into()]).await?;
        let r = &rows.rows[0];
        Ok((i64_at(r, 0)?, i64_at(r, 1)?))
    }

    pub async fn used_seconds(&self, user_id: i64, from: i64, to: i64, now: i64) -> Result<i64> {
        Ok(self.usage_of(user_id, from, to, now).await?.0)
    }

    pub async fn usage(&self, from: i64, to: i64, now: i64) -> Result<Vec<UsageRow>> {
        let mut out = Vec::new();
        for user in self.users().await? {
            let (used_seconds, leases) = self.usage_of(user.id, from, to, now).await?;
            out.push(UsageRow { user, used_seconds, leases });
        }
        Ok(out)
    }

    // ---- leases ----

    /// Admits `lease` as `booting` in one request. The request asserts, in this order: the owner
    /// exists and is not disabled; has budget left this month, unless unlimited; holds fewer
    /// leases than `maxConcurrent`; the lease's node is not draining or lost; the platform has
    /// fewer active leases on that node than `capacity`; an Android lease has a console port.
    /// Then it inserts the lease. Returns the owner as it is after admission.
    ///
    /// On an error the lease is not active: when rqlite cannot say whether the request applied,
    /// or reading the owner back fails, `admit` ends the lease unbilled as `boot_failed` (a no-op
    /// when it was never stored) and asks the agent to try again. Going on with a lease whose
    /// admission is in doubt would boot during a leader change, when the boot's own writes are
    /// likely to fail too; ending it bills nothing and frees the slot.
    pub async fn admit(&self, lease: &Lease, capacity: i64) -> Result<User> {
        let (uid, t) = (lease.user_id, lease.started_at);
        let (from, to) = month_window(t);
        let mut stmts = assertion("user_exists", "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1)", vec![uid.into()]);
        stmts.extend(assertion("user_enabled", "SELECT disabled = 0 FROM users WHERE id = ?1", vec![uid.into()]));
        stmts.extend(assertion(
            "budget_left",
            // `used_seconds / 60 < minutes` is `used_seconds < minutes * 60` without overflow.
            &format!(
                "SELECT monthly_unlimited OR (SELECT used_seconds FROM ({USAGE_SQL})) / 60 < monthly_minutes FROM users WHERE id = ?4"
            ),
            vec![from.into(), to.into(), t.into(), uid.into()],
        ));
        stmts.extend(assertion(
            "concurrency_left",
            "SELECT (SELECT COUNT(*) FROM leases WHERE user_id = ?1 AND status != 'ended') < max_concurrent FROM users WHERE id = ?1",
            vec![uid.into()],
        ));
        stmts.extend(assertion(
            "node_active",
            "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE id = ?1 AND state != 'active')",
            vec![lease.node_id.clone().into()],
        ));
        stmts.extend(assertion(
            "capacity_left",
            "SELECT COUNT(*) < ?2 FROM leases WHERE platform = ?1 AND node_id = ?3 AND status != 'ended'",
            vec![lease.platform.as_str().into(), capacity.into(), lease.node_id.clone().into()],
        ));
        if lease.platform == Platform::Android {
            stmts.extend(assertion(
                "console_port_found",
                "SELECT ?1 IS NOT NULL",
                vec![lease.console_port.map(i64::from).into()],
            ));
        }
        stmts.push(insert_lease(lease));
        match self.db.execute(stmts, true).await {
            Ok(_) => {}
            Err(e) if outcome_unknown(&e) => return Err(self.undo_admission(lease, e).await),
            Err(e) => return Err(self.admission_refused(e, lease, capacity).await),
        }
        match self.user_by_id(uid).await {
            Ok(Some(user)) => Ok(user),
            Ok(None) => Err(self.undo_admission(lease, anyhow!("user no longer exists")).await),
            Err(e) => Err(self.undo_admission(lease, e).await),
        }
    }

    /// Ends `lease`, whose admission `err` broke, unbilled as `boot_failed`: no device backs it.
    async fn undo_admission(&self, lease: &Lease, err: anyhow::Error) -> anyhow::Error {
        match self.end_lease(&lease.id, "boot_failed", now(), false).await {
            Ok(_) => err.context("the store failed during admission (not billed); try again"),
            Err(end) => {
                tracing::warn!(lease = %lease.id, "ending a lease whose admission failed: {end:#}");
                err.context(format!("the store failed during admission and lease {} may still be active", lease.id))
            }
        }
    }

    /// The message for an admission that `err` refused. Reads the store again only for the
    /// numbers in the message. A refusal by the node is a [`NodeRefused`].
    async fn admission_refused(&self, err: anyhow::Error, lease: &Lease, capacity: i64) -> anyhow::Error {
        let Some(check) = failed_check(&err).map(str::to_owned) else { return err };
        let node = |message: String| anyhow!(NodeRefused(message));
        match check.as_str() {
            "user_exists" => return anyhow!("user no longer exists"),
            "console_port_found" => return node("no free emulator console port in android.consolePortRange".into()),
            "node_active" => {
                let rows = self.query("SELECT state FROM nodes WHERE id = ?1", vec![lease.node_id.clone().into()]);
                let state = match rows.await.and_then(|rows| first(rows, |r| text_at(r, 0))) {
                    Ok(state) => state.unwrap_or_default(),
                    Err(e) => return e,
                };
                return node(format!(
                    "this host (node {:?}) is {state} and takes no new leases; try again later",
                    lease.node_id
                ));
            }
            "capacity_left" => {
                let platform = lease.platform.as_str();
                let sql = "SELECT COUNT(*) FROM leases WHERE platform = ?1 AND node_id = ?2 AND status != 'ended'";
                return match self.count(sql, vec![platform.into(), lease.node_id.clone().into()]).await {
                    Ok(in_use) => {
                        node(format!("host is full: {in_use}/{capacity} {platform} devices in use; try again later"))
                    }
                    Err(e) => e,
                };
            }
            _ => {}
        }
        let message = async {
            let user = self.user_by_id(lease.user_id).await?.context("user no longer exists")?;
            Ok(match check.as_str() {
                "user_enabled" => anyhow!("user {:?} is disabled", user.name),
                "budget_left" => {
                    let t = lease.started_at;
                    let (from, to) = month_window(t);
                    let used = self.used_seconds(user.id, from, to, t).await?;
                    anyhow!(
                        "monthly budget exhausted: {:.1} of {} device-minutes used in {}",
                        used as f64 / 60.0,
                        user.quota.monthly_minutes,
                        month_label(t)
                    )
                }
                "concurrency_left" => {
                    let sql = "SELECT COUNT(*) FROM leases WHERE user_id = ?1 AND status != 'ended'";
                    let mine = self.count(sql, vec![user.id.into()]).await?;
                    anyhow!(
                        "you already hold {mine} device(s), your limit is {}; release one first",
                        user.quota.max_concurrent
                    )
                }
                _ => err,
            })
        };
        message.await.unwrap_or_else(|e: anyhow::Error| e)
    }

    /// The idle clock starts when the device is usable, not at admission.
    pub async fn mark_ready(&self, id: &str, device_id: &str, at: i64) -> Result<()> {
        self.execute_idempotent(
            "UPDATE leases SET status = 'ready', device_id = ?2, last_activity_at = ?3 WHERE id = ?1 AND status = 'booting'",
            vec![id.into(), device_id.into(), at.into()],
        )
        .await?;
        Ok(())
    }

    pub async fn set_device_id(&self, id: &str, device_id: &str) -> Result<()> {
        self.execute_idempotent("UPDATE leases SET device_id = ?2 WHERE id = ?1", vec![id.into(), device_id.into()])
            .await?;
        Ok(())
    }

    pub async fn touch_lease(&self, id: &str, at: i64) -> Result<()> {
        self.execute_idempotent(
            "UPDATE leases SET last_activity_at = ?2 WHERE id = ?1 AND status != 'ended'",
            vec![id.into(), at.into()],
        )
        .await?;
        Ok(())
    }

    /// Ends a lease. Returns false if it had already ended. A lease that never booted is not billed.
    ///
    /// When rqlite cannot say whether the update applied, a strong read of the lease decides:
    /// ended with this reason, time and billing is this call's end, so the caller deletes the
    /// device; ended otherwise is another's. Still active means the update did not apply, and it
    /// goes again (at most three times in all).
    pub async fn end_lease(&self, id: &str, reason: &str, at: i64, billable: bool) -> Result<bool> {
        let params = || vec![id.into(), at.into(), reason.into(), billable.into()];
        let mut tries = 3;
        loop {
            let update = self.execute_one(
                "UPDATE leases SET status = 'ended', ended_at = ?2, end_reason = ?3, billable = ?4 WHERE id = ?1 AND status != 'ended' RETURNING id",
                params(),
            );
            let err = match update.await {
                Ok(out) => return Ok(!out.returning.rows.is_empty()),
                Err(e) if outcome_unknown(&e) => e,
                Err(e) => return Err(e),
            };
            let ended = self.db.query_strong(Stmt::new(
                "SELECT status = 'ended', end_reason IS ?3 AND ended_at IS ?2 AND billable = ?4 FROM leases WHERE id = ?1",
                params(),
            ));
            match ended.await.and_then(|rows| first(rows, |r| Ok((i64_at(r, 0)? != 0, i64_at(r, 1)? != 0)))) {
                Ok(None) => return Ok(false),
                Ok(Some((true, ours))) => return Ok(ours),
                Ok(Some((false, _))) if tries > 1 => tries -= 1,
                Ok(Some((false, _))) => return Err(err),
                Err(read) => return Err(err.context(format!("reading whether the lease ended failed: {read:#}"))),
            }
        }
    }

    /// Ends lease `id`, unbilled as `boot_failed`, for a node that asked `node_id` to boot it and
    /// got no answer. The lease may not exist yet: the home node's admission may still be on its
    /// way. Then the ended row goes in first, and that admission later fails on the lease id, so
    /// the lease never boots. Running it twice changes nothing.
    pub async fn end_unanswered_boot(
        &self,
        id: &str,
        user_id: i64,
        platform: Platform,
        model: &str,
        node_id: &str,
        at: i64,
    ) -> Result<()> {
        self.execute_idempotent(
            "INSERT INTO leases (id, user_id, platform, model, driver_port, status, started_at, last_activity_at, ended_at, end_reason, billable, node_id)
             VALUES (?1, ?2, ?3, ?4, 0, 'ended', ?5, ?5, ?5, 'boot_failed', 0, ?6)
             ON CONFLICT (id) DO UPDATE SET status = 'ended', ended_at = ?5, end_reason = 'boot_failed', billable = 0
               WHERE leases.status != 'ended'",
            vec![id.into(), user_id.into(), platform.as_str().into(), model.into(), at.into(), node_id.into()],
        )
        .await?;
        Ok(())
    }

    pub async fn lease(&self, id: &str) -> Result<Option<Lease>> {
        first(self.query(format!("SELECT {LEASE_COLS} FROM leases WHERE id = ?1"), vec![id.into()]).await?, lease_row)
    }

    pub async fn active_leases(&self) -> Result<Vec<Lease>> {
        let rows =
            self.query(format!("SELECT {LEASE_COLS} FROM leases WHERE status != 'ended' ORDER BY started_at"), vec![]);
        decode(rows.await?, lease_row)
    }

    /// The active leases whose device runs on `node_id`.
    pub async fn active_leases_on(&self, node_id: &str) -> Result<Vec<Lease>> {
        let rows = self.query(
            format!("SELECT {LEASE_COLS} FROM leases WHERE status != 'ended' AND node_id = ?1 ORDER BY started_at"),
            vec![node_id.into()],
        );
        decode(rows.await?, lease_row)
    }

    /// The active leases of every `lost` node.
    pub async fn active_leases_of_lost_nodes(&self) -> Result<Vec<Lease>> {
        let rows = self.query(
            format!(
                "SELECT {LEASE_COLS} FROM leases WHERE status != 'ended'
                   AND node_id IN (SELECT id FROM nodes WHERE state = 'lost') ORDER BY started_at"
            ),
            vec![],
        );
        decode(rows.await?, lease_row)
    }

    // ---- nodes ----

    /// Writes the node's row. A new row starts `active`; an existing row keeps its state, so a
    /// drain outlives the node's heartbeats. `heartbeat_at` comes from the database clock.
    pub async fn heartbeat(&self, beat: &Beat) -> Result<()> {
        self.execute_idempotent(
            "INSERT INTO nodes (id, advertise, public_url, capabilities, commit_sha, state, heartbeat_at, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'active', unixepoch(), ?6)
             ON CONFLICT (id) DO UPDATE SET advertise = excluded.advertise, public_url = excluded.public_url,
               capabilities = excluded.capabilities, commit_sha = excluded.commit_sha,
               heartbeat_at = excluded.heartbeat_at, started_at = excluded.started_at",
            vec![
                beat.id.clone().into(),
                serde_json::to_string(&beat.advertise)?.into(),
                beat.public_url.clone().into(),
                serde_json::to_string(&beat.capabilities)?.into(),
                beat.commit.clone().into(),
                beat.started_at.into(),
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn nodes(&self) -> Result<Vec<NodeRow>> {
        decode(self.query(format!("SELECT {NODE_COLS} FROM nodes ORDER BY id"), vec![]).await?, node_row)
    }

    /// The state of node `id`, or `None` without a row.
    pub async fn node_state(&self, id: &str) -> Result<Option<String>> {
        first(self.query("SELECT state FROM nodes WHERE id = ?1", vec![id.into()]).await?, |r| text_at(r, 0))
    }

    /// The state of node `id` and whether it joins Raft as a voter (`None` when it never enrolled
    /// with a join token); `None` without a row.
    pub async fn node_admission(&self, id: &str) -> Result<Option<(String, Option<bool>)>> {
        let rows = self.query("SELECT state, voter FROM nodes WHERE id = ?1", vec![id.into()]).await?;
        first(rows, |r| Ok((text_at(r, 0)?, opt_i64_at(r, 1)?.map(|v| v != 0))))
    }

    /// Drains a node or undrains it: sets the state of an `active` or `draining` node. Returns
    /// false when there is no such node, or when it is `pending` or `removed`.
    pub async fn set_node_state(&self, id: &str, state: &str) -> Result<bool> {
        let out = self
            .execute_idempotent(
                "UPDATE nodes SET state = ?2 WHERE id = ?1 AND state IN ('active', 'draining')",
                vec![id.into(), state.into()],
            )
            .await?;
        Ok(out.rows_affected > 0)
    }

    /// Marks `lost` every `active` or `draining` node whose heartbeat is older than `lost_after`
    /// seconds by the database clock, and returns them. When several nodes run it at once, each
    /// node is marked by one of them. Sent again after an unknown outcome, it returns only the
    /// nodes it marked itself.
    pub async fn mark_lost_nodes(&self, lost_after: i64) -> Result<Vec<String>> {
        let out = self.execute_idempotent(
            "UPDATE nodes SET state = 'lost'
             WHERE state IN ('active', 'draining') AND heartbeat_at < unixepoch() - ?1 RETURNING id",
            vec![lost_after.into()],
        );
        decode(out.await?.returning, |r| text_at(r, 0))
    }

    /// Makes a `lost` node `active` again. Returns false when it was not `lost`: an operator's
    /// state stays.
    pub async fn rejoin(&self, id: &str) -> Result<bool> {
        let out = self
            .execute_idempotent("UPDATE nodes SET state = 'active' WHERE id = ?1 AND state = 'lost'", vec![id.into()]);
        Ok(out.await?.rows_affected > 0)
    }

    /// Gives the single host's leases and builds (`node_id` `local`) to node `node_id`, and drops
    /// the single host's `nodes` row, in one request. For an imported single host that becomes a
    /// cluster node. Running it twice changes nothing more.
    async fn adopt_single_host(&self, node_id: &str) -> Result<()> {
        let local = config::LOCAL_NODE;
        let stmts = vec![
            Stmt::new("UPDATE leases SET node_id = ?1 WHERE node_id = ?2", vec![node_id.into(), local.into()]),
            Stmt::new("UPDATE apps SET node_id = ?1 WHERE node_id = ?2", vec![node_id.into(), local.into()]),
            Stmt::new("DELETE FROM nodes WHERE id = ?1", vec![local.into()]),
        ];
        self.db.execute_idempotent(stmts, true).await?;
        Ok(())
    }

    /// Lets a `pending` node take leases. Returns false when there is no pending node `id`.
    pub async fn approve_node(&self, id: &str) -> Result<bool> {
        let out = self
            .execute_idempotent(
                "UPDATE nodes SET state = 'active' WHERE id = ?1 AND state = 'pending'",
                vec![id.into()],
            )
            .await?;
        Ok(out.rows_affected > 0)
    }

    /// Removes a node that holds no active lease, in one request: its state becomes `removed`
    /// and every certificate issued to it (`node_certs`) goes on the deny list. Refused with the
    /// assertion `node_found` or `node_idle`. Returns how many serials it newly revoked.
    pub async fn remove_node(&self, id: &str, at: i64) -> Result<u64> {
        let mut stmts = assertion("node_found", "SELECT EXISTS (SELECT 1 FROM nodes WHERE id = ?1)", vec![id.into()]);
        stmts.extend(assertion(
            "node_idle",
            "SELECT NOT EXISTS (SELECT 1 FROM leases WHERE node_id = ?1 AND status != 'ended')",
            vec![id.into()],
        ));
        stmts.push(Stmt::new("UPDATE nodes SET state = 'removed' WHERE id = ?1", vec![id.into()]));
        stmts.push(Stmt::new(
            "INSERT INTO revoked_certs (serial, node_id, revoked_at)
             SELECT serial, node_id, ?2 FROM node_certs WHERE node_id = ?1 ON CONFLICT (serial) DO NOTHING",
            vec![id.into(), at.into()],
        ));
        let out = self.db.execute_idempotent(stmts, true).await?;
        Ok(out.last().map_or(0, |e| e.rows_affected))
    }

    // ---- join tokens and node certificates ----

    /// Stores a join token; the answer is the token, `sjn_<id>_<secret>`, to show once. Only the
    /// secret's SHA-256 is stored. `token.id` comes from [`join_token_id`].
    pub async fn create_join_token(&self, token: &JoinToken) -> Result<String> {
        use base64::Engine;
        let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
        self.execute_one(
            "INSERT INTO join_tokens (id, secret_hash, role, voter, labels, uses_left, expires_at, approval_required, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            vec![
                token.id.clone().into(),
                hash_token(&secret).into(),
                token.role.as_str().into(),
                token.voter.into(),
                serde_json::to_string(&token.labels)?.into(),
                token.uses_left.into(),
                token.expires_at.into(),
                token.approval_required.into(),
                token.created_by.clone().into(),
                token.created_at.into(),
            ],
        )
        .await?;
        Ok(format!("{JOIN_TOKEN_PREFIX}{}_{secret}", token.id))
    }

    /// Every join token, used up and expired ones too, oldest first. No secrets.
    pub async fn join_tokens(&self) -> Result<Vec<JoinToken>> {
        let sql = "SELECT id, role, voter, labels, uses_left, expires_at, approval_required, created_by, created_at
                   FROM join_tokens ORDER BY created_at, rowid";
        decode(self.query(sql, vec![]).await?, |r| {
            Ok(JoinToken {
                id: text_at(r, 0)?,
                role: role_of(&text_at(r, 1)?)?,
                voter: i64_at(r, 2)? != 0,
                labels: serde_json::from_str(&text_at(r, 3)?).context("join token labels")?,
                uses_left: i64_at(r, 4)?,
                expires_at: i64_at(r, 5)?,
                approval_required: i64_at(r, 6)? != 0,
                created_by: text_at(r, 7)?,
                created_at: i64_at(r, 8)?,
            })
        })
    }

    /// Deletes a join token, so no host can join with it any more. Returns false when there is
    /// no such token.
    pub async fn revoke_join_token(&self, id: &str) -> Result<bool> {
        let out = self.execute_idempotent("DELETE FROM join_tokens WHERE id = ?1", vec![id.into()]).await?;
        Ok(out.rows_affected > 0)
    }

    /// Whether `token` exists, matches, is not expired and has a use left at `at`: the cheap
    /// check before an enrollment does any work. It takes nothing; [`Store::enroll`] checks again
    /// as it takes the use.
    pub async fn join_token_usable(&self, token: &str, at: i64) -> Result<bool> {
        let (id, secret) = token.strip_prefix(JOIN_TOKEN_PREFIX).and_then(|t| t.split_once('_')).unwrap_or_default();
        let rows = self.query(
            "SELECT EXISTS (SELECT 1 FROM join_tokens WHERE id = ?1 AND secret_hash = ?2 AND uses_left > 0 AND expires_at > ?3)",
            vec![id.into(), hash_token(secret).into(), at.into()],
        );
        Ok(first(rows.await?, |r| i64_at(r, 0))? == Some(1))
    }

    /// Enrolls a node, in one request: takes one use of the join token (it must exist, match,
    /// not be expired and have a use left: assertion `join_token_valid`), checks that no node
    /// that is not `removed` has the id (`node_id_free`) or the hosts ([`hosts_free`]), writes
    /// the node's row (`pending` when the token asks for approval, else `active`, with the
    /// token's voter flag) and records its certificate's serial.
    pub async fn enroll(&self, e: &Enroll<'_>) -> Result<Joined> {
        let (id, secret) = e.token.strip_prefix(JOIN_TOKEN_PREFIX).and_then(|t| t.split_once('_')).unwrap_or_default();
        let mut stmts = assertion(
            "join_token_valid",
            "SELECT EXISTS (SELECT 1 FROM join_tokens WHERE id = ?1 AND secret_hash = ?2 AND uses_left > 0 AND expires_at > ?3)",
            vec![id.into(), hash_token(secret).into(), e.at.into()],
        );
        stmts.extend(assertion(
            "node_id_free",
            "SELECT NOT EXISTS (SELECT 1 FROM nodes WHERE id = ?1 AND state != 'removed')",
            vec![e.node_id.into()],
        ));
        stmts.extend(hosts_free(e.node_id, e.advertise)?);
        let take = stmts.len();
        stmts.push(Stmt::new(
            "UPDATE join_tokens SET uses_left = uses_left - 1 WHERE id = ?1 RETURNING role, voter, labels, approval_required",
            vec![id.into()],
        ));
        stmts.push(Stmt::new(
            "INSERT INTO nodes (id, advertise, public_url, capabilities, commit_sha, state, heartbeat_at, started_at, voter)
             SELECT ?1, ?2, '', json_object('role', role, 'labels', json(labels), 'host', json(?3)), '',
               CASE WHEN approval_required THEN 'pending' ELSE 'active' END, unixepoch(), 0, voter
             FROM join_tokens WHERE id = ?4
             ON CONFLICT (id) DO UPDATE SET advertise = excluded.advertise, public_url = excluded.public_url,
               capabilities = excluded.capabilities, commit_sha = excluded.commit_sha, state = excluded.state,
               heartbeat_at = excluded.heartbeat_at, started_at = excluded.started_at, voter = excluded.voter",
            vec![
                e.node_id.into(),
                serde_json::to_string(e.advertise)?.into(),
                serde_json::to_string(e.host)?.into(),
                id.into(),
            ],
        ));
        stmts.push(insert_node_cert(e.node_id, e.serial, e.not_after, e.at));
        let joined = |r: &Row| {
            Ok(Joined {
                role: role_of(&text_at(r, 0)?)?,
                voter: i64_at(r, 1)? != 0,
                labels: serde_json::from_str(&text_at(r, 2)?).context("join token labels")?,
                approval_required: i64_at(r, 3)? != 0,
            })
        };
        match self.db.execute(stmts, true).await {
            Ok(out) => first(out.into_iter().nth(take).context("no answer for the join token")?.returning, joined)?
                .context("the join token is gone"),
            // When rqlite cannot say whether the request applied, the certificate's row tells.
            Err(err) => {
                let sql = "SELECT t.role, t.voter, t.labels, t.approval_required FROM node_certs c, join_tokens t
                           WHERE c.serial = ?1 AND t.id = ?2";
                self.applied(err, sql, vec![e.serial.into(), id.into()], joined).await
            }
        }
    }

    /// Records a renewed certificate of `node_id` for the hosts of `advertise`, in one request:
    /// the node must be enrolled and not `removed` (assertion `node_enrolled`), the certificate
    /// it renews with (`presented`) must not be on the deny list (`cert_not_revoked`), and no
    /// other node may have those hosts ([`hosts_free`]).
    pub async fn renew_cert(
        &self,
        node_id: &str,
        presented: &str,
        serial: &str,
        not_after: i64,
        at: i64,
        advertise: &[String],
    ) -> Result<()> {
        let mut stmts = assertion(
            "node_enrolled",
            "SELECT EXISTS (SELECT 1 FROM nodes WHERE id = ?1 AND state != 'removed')",
            vec![node_id.into()],
        );
        stmts.extend(assertion(
            "cert_not_revoked",
            "SELECT NOT EXISTS (SELECT 1 FROM revoked_certs WHERE serial = ?1)",
            vec![presented.into()],
        ));
        stmts.extend(hosts_free(node_id, advertise)?);
        stmts.push(insert_node_cert(node_id, serial, not_after, at));
        match self.db.execute(stmts, true).await {
            Ok(_) => Ok(()),
            Err(err) => {
                let sql = "SELECT 1 FROM node_certs WHERE serial = ?1";
                self.applied(err, sql, vec![serial.into()], |_| Ok(())).await
            }
        }
    }

    /// Records a certificate of `node_id` that no enrollment or renewal recorded: the first
    /// certificate of a node that signs its own (`seiji cluster init`), so that `cluster remove`
    /// revokes it too. A serial already recorded is left as it is.
    pub async fn record_cert(&self, node_id: &str, serial: &str, not_after: i64, at: i64) -> Result<()> {
        self.execute_idempotent(
            "INSERT INTO node_certs (serial, node_id, not_after, issued_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (serial) DO NOTHING",
            vec![serial.into(), node_id.into(), not_after.into(), at.into()],
        )
        .await?;
        Ok(())
    }

    /// The newest expiry among the certificates issued to each node that are not on the deny
    /// list: `(node id, not_after)`, by node id.
    pub async fn cert_expiries(&self) -> Result<Vec<(String, i64)>> {
        let rows = self.query(
            "SELECT node_id, MAX(not_after) FROM node_certs
             WHERE serial NOT IN (SELECT serial FROM revoked_certs) GROUP BY node_id ORDER BY node_id",
            vec![],
        );
        decode(rows.await?, |r| Ok((text_at(r, 0)?, i64_at(r, 1)?)))
    }

    /// The database clock, `unixepoch()`, as the node that answers the read sees it.
    pub async fn clock(&self) -> Result<i64> {
        first(self.query("SELECT unixepoch()", vec![]).await?, |r| i64_at(r, 0))?.context("no time")
    }

    /// Reads `store.certFile` and `keyFile` again, for the requests from now on: after the node's
    /// certificate was renewed. Nothing to do on the SQLite file.
    pub fn reload_identity(&self) -> Result<()> {
        match &self.db {
            Backend::Sqlite(_) => Ok(()),
            Backend::Rqlite(db) => db.reload(),
        }
    }

    pub async fn schema_version(&self) -> Result<i64> {
        let rows = self.query("SELECT value FROM meta WHERE key = 'schema_version'", vec![]).await?;
        first(rows, |r| i64_at(r, 0))?.context("schema_version missing")
    }

    // ---- the deny list ----

    /// Puts a node certificate's serial (lowercase hex, as `ca::peer_identity` reads it) on the
    /// deny list. Returns false when it was there already.
    pub async fn revoke_cert(&self, serial: &str, node_id: &str, at: i64) -> Result<bool> {
        let out = self
            .execute_one(
                "INSERT INTO revoked_certs (serial, node_id, revoked_at) VALUES (?1, ?2, ?3) ON CONFLICT (serial) DO NOTHING",
                vec![serial.into(), node_id.into(), at.into()],
            )
            .await?;
        Ok(out.rows_affected > 0)
    }

    pub async fn revoked_certs(&self) -> Result<Vec<RevokedCert>> {
        let rows = self.query("SELECT serial, node_id, revoked_at FROM revoked_certs ORDER BY revoked_at", vec![]);
        decode(rows.await?, |r| {
            Ok(RevokedCert { serial: text_at(r, 0)?, node_id: text_at(r, 1)?, revoked_at: i64_at(r, 2)? })
        })
    }

    /// The rqlite cluster's nodes, leader and voters; `None` on the SQLite file.
    pub async fn raft_nodes(&self) -> Result<Option<Vec<RaftNode>>> {
        match &self.db {
            Backend::Sqlite(_) => Ok(None),
            Backend::Rqlite(db) => db.nodes().await.map(Some),
        }
    }

    /// Removes the rqlite node `id` from the Raft cluster (`DELETE /remove`). Returns false on
    /// the SQLite file.
    pub async fn remove_raft_node(&self, id: &str) -> Result<bool> {
        match &self.db {
            Backend::Sqlite(_) => Ok(false),
            Backend::Rqlite(db) => db.remove(id).await.map(|()| true),
        }
    }

    // ---- model catalog ----

    pub async fn models(&self) -> Result<Vec<CatalogModel>> {
        decode(self.query("SELECT name, platform, spec FROM models ORDER BY name", vec![]).await?, model_row)
    }

    /// Fills the catalog with `models` when it is empty. Returns false when it was not empty.
    /// When rqlite cannot say whether the request applied, this is an error; `seiji serve` then
    /// stops, and the next start finds the catalog filled or empty.
    pub async fn seed_models(&self, models: &[CatalogModel]) -> Result<bool> {
        if models.is_empty() {
            return Ok(false);
        }
        let mut stmts = assertion("models_empty", "SELECT NOT EXISTS (SELECT 1 FROM models)", vec![]);
        stmts.extend(models.iter().map(insert_model));
        match self.db.execute(stmts, true).await {
            Ok(_) => Ok(true),
            Err(e) if failed_check(&e) == Some("models_empty") => Ok(false),
            Err(e) => Err(e.context("filling the model catalog")),
        }
    }

    /// Adds `models` to the catalog, replacing the models of those names, in one request. The
    /// catalog's other models stay.
    pub async fn set_models(&self, models: &[CatalogModel]) -> Result<()> {
        if models.is_empty() {
            return Ok(());
        }
        let upsert = |m: &CatalogModel| {
            let mut stmt = insert_model(m);
            stmt.sql.push_str(" ON CONFLICT (name) DO UPDATE SET platform = excluded.platform, spec = excluded.spec");
            stmt
        };
        let stmts = models.iter().map(upsert).collect();
        self.db.execute_idempotent(stmts, true).await.context("writing the model catalog")?;
        Ok(())
    }

    /// Removes a model from the catalog. Returns false when there is no such model.
    pub async fn remove_model(&self, name: &str) -> Result<bool> {
        match self.execute_one("DELETE FROM models WHERE name = ?1", vec![name.into()]).await {
            Ok(out) => Ok(out.rows_affected > 0),
            // When rqlite cannot say whether the delete applied, a model that is gone counts as
            // removed.
            Err(e) => {
                let gone = "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM models WHERE name = ?1)";
                self.applied(e, gone, vec![name.into()], |_| Ok(true)).await
            }
        }
    }

    // ---- apps ----

    pub async fn count_apps(&self, user_id: i64) -> Result<i64> {
        let rows = self.query("SELECT COUNT(*) FROM apps WHERE user_id = ?1", vec![user_id.into()]).await?;
        i64_at(&rows.rows[0], 0)
    }

    /// Adds a build that `app.node_id` received.
    pub async fn insert_app(&self, app: &App) -> Result<()> {
        let inserted = self.execute_one(
            "INSERT INTO apps (id, user_id, filename, path, size, created_at, node_id, object_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            vec![
                app.id.clone().into(),
                app.user_id.into(),
                app.filename.clone().into(),
                app.path.clone().into(),
                app.size.into(),
                now().into(),
                app.node_id.clone().into(),
                app.object_key.clone().into(),
            ],
        );
        if let Err(e) = inserted.await {
            // The id is new: a row has it only when this insert applied.
            self.applied(e, "SELECT 1 FROM apps WHERE id = ?1", vec![app.id.clone().into()], |_| Ok(())).await?;
        }
        Ok(())
    }

    pub async fn app(&self, id: &str, user_id: i64) -> Result<Option<App>> {
        let rows = self.query(
            format!("SELECT {APP_COLS} FROM apps WHERE id = ?1 AND user_id = ?2"),
            vec![id.into(), user_id.into()],
        );
        first(rows.await?, app_row)
    }

    /// Removes and returns the user's app `id`; `None` when the user has no such app. When rqlite
    /// cannot say whether the delete applied, this is an error; if it did apply, the build's file
    /// or object stays.
    pub async fn take_app(&self, id: &str, user_id: i64) -> Result<Option<App>> {
        let out = self.execute_one(
            format!("DELETE FROM apps WHERE id = ?1 AND user_id = ?2 RETURNING {APP_COLS}"),
            vec![id.into(), user_id.into()],
        );
        first(out.await?.returning, app_row)
    }

    /// Claims for node `node_id` the builds that arrived before `before`, and returns them: those
    /// on its disk, and with `stored` (the node reaches the bucket) those in storage. A build
    /// claimed by a node within the last 10 minutes is left to that claim; an older claim is
    /// taken over. Deleting the claimed rows is [`Store::delete_claimed_apps`].
    pub async fn claim_expired_apps(&self, node_id: &str, before: i64, stored: bool) -> Result<Vec<App>> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE apps SET deleting_by = ?1, deleting_at = unixepoch()
                 WHERE created_at < ?2 AND CASE WHEN object_key IS NULL THEN node_id = ?1 ELSE ?3 END
                   AND (deleting_by IS NULL OR deleting_at < unixepoch() - 600)
                 RETURNING {APP_COLS}"
            ),
            vec![node_id.into(), before.into(), stored.into()],
        );
        decode(out.await?.returning, app_row)
    }

    /// Deletes the builds `ids` that node `node_id` claimed.
    pub async fn delete_claimed_apps(&self, node_id: &str, ids: &[&str]) -> Result<()> {
        if !ids.is_empty() {
            self.execute_idempotent(
                "DELETE FROM apps WHERE deleting_by = ?1 AND id IN (SELECT value FROM json_each(?2))",
                vec![node_id.into(), serde_json::to_string(ids)?.into()],
            )
            .await?;
        }
        Ok(())
    }

    /// The builds that node `node_id` received and storage does not have yet, except those a
    /// retention pass claimed.
    pub async fn pending_apps(&self, node_id: &str) -> Result<Vec<App>> {
        let rows = self.query(
            format!(
                "SELECT {APP_COLS} FROM apps WHERE node_id = ?1 AND object_key IS NULL AND deleting_by IS NULL
                 ORDER BY created_at"
            ),
            vec![node_id.into()],
        );
        decode(rows.await?, app_row)
    }

    /// Records that storage has build `id` as `key`, unless a retention pass claimed it or its row
    /// is gone; `false` then. Sent again, it finds its own key and says `true`.
    pub async fn set_app_object_key(&self, id: &str, key: &str) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE apps SET object_key = ?2
             WHERE id = ?1 AND (object_key IS NULL OR object_key = ?2) AND deleting_by IS NULL RETURNING id",
            vec![id.into(), key.into()],
        );
        Ok(!out.await?.returning.rows.is_empty())
    }

    // ---- runs ----

    pub async fn insert_run(&self, run: &RunRow) -> Result<()> {
        let inserted = self.execute_one(
            "INSERT INTO runs (id, user_id, lease_id, kind, name, tags, status, started_at, summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            vec![
                run.id.clone().into(),
                run.user_id.into(),
                run.lease_id.clone().into(),
                run.kind.clone().into(),
                run.name.clone().into(),
                serde_json::to_string(&run.tags)?.into(),
                run.status.clone().into(),
                run.started_at.into(),
                run.summary.clone().into(),
            ],
        );
        if let Err(e) = inserted.await {
            // The id is new: a row has it only when this insert applied.
            self.applied(e, "SELECT 1 FROM runs WHERE id = ?1", vec![run.id.clone().into()], |_| Ok(())).await?;
        }
        Ok(())
    }

    /// Ends run `id`; `object_key` is the key prefix of its files when storage has them.
    pub async fn finish_run(
        &self,
        id: &str,
        status: &str,
        ended_at: i64,
        bytes: i64,
        summary: &str,
        object_key: Option<&str>,
    ) -> Result<()> {
        self.execute_idempotent(
            "UPDATE runs SET status = ?2, ended_at = ?3, bytes = ?4, summary = ?5, object_key = ?6 WHERE id = ?1",
            vec![id.into(), status.into(), ended_at.into(), bytes.into(), summary.into(), object_key.into()],
        )
        .await?;
        Ok(())
    }

    pub async fn run(&self, id: &str, user_id: i64) -> Result<Option<RunRow>> {
        let rows = self.query(
            format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1 AND user_id = ?2"),
            vec![id.into(), user_id.into()],
        );
        first(rows.await?, run_row)
    }

    /// Newest first. `tag` matches one element of the run's tags.
    pub async fn runs(&self, user_id: i64, status: Option<&str>, tag: Option<&str>, limit: i64) -> Result<Vec<RunRow>> {
        let rows = self.query(
            format!(
                "SELECT {RUN_COLS} FROM runs WHERE user_id = ?1
                   AND (?2 IS NULL OR status = ?2)
                   AND (?3 IS NULL OR EXISTS (SELECT 1 FROM json_each(runs.tags) WHERE json_each.value = ?3))
                 ORDER BY started_at DESC LIMIT ?4"
            ),
            vec![user_id.into(), status.into(), tag.into(), limit.into()],
        );
        decode(rows.await?, run_row)
    }

    pub async fn evidence_bytes(&self, user_id: i64) -> Result<i64> {
        let rows = self.query("SELECT COALESCE(SUM(bytes), 0) FROM runs WHERE user_id = ?1", vec![user_id.into()]);
        i64_at(&rows.await?.rows[0], 0)
    }

    /// Claims for node `node_id` the runs that ended before `before`, and returns them: those of
    /// its leases (their files are on its disk), and with `stored` those in storage; claims as in
    /// [`Store::claim_expired_apps`].
    pub async fn claim_expired_runs(&self, node_id: &str, before: i64, stored: bool) -> Result<Vec<RunRow>> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE runs SET deleting_by = ?1, deleting_at = unixepoch()
                 WHERE ended_at IS NOT NULL AND ended_at < ?2
                   AND CASE WHEN object_key IS NULL THEN lease_id IN (SELECT id FROM leases WHERE node_id = ?1) ELSE ?3 END
                   AND (deleting_by IS NULL OR deleting_at < unixepoch() - 600)
                 RETURNING {RUN_COLS}"
            ),
            vec![node_id.into(), before.into(), stored.into()],
        );
        decode(out.await?.returning, run_row)
    }

    /// Deletes the runs `ids` that node `node_id` claimed.
    pub async fn delete_claimed_runs(&self, node_id: &str, ids: &[&str]) -> Result<()> {
        if !ids.is_empty() {
            self.execute_idempotent(
                "DELETE FROM runs WHERE deleting_by = ?1 AND id IN (SELECT value FROM json_each(?2))",
                vec![node_id.into(), serde_json::to_string(ids)?.into()],
            )
            .await?;
        }
        Ok(())
    }

    /// The ended runs of node `node_id`'s leases whose files storage does not have yet, except
    /// those a retention pass claimed.
    pub async fn pending_runs(&self, node_id: &str) -> Result<Vec<RunRow>> {
        let rows = self.query(
            format!(
                "SELECT {RUN_COLS} FROM runs
                 WHERE object_key IS NULL AND status != 'running' AND deleting_by IS NULL
                   AND lease_id IN (SELECT id FROM leases WHERE node_id = ?1)
                 ORDER BY started_at"
            ),
            vec![node_id.into()],
        );
        decode(rows.await?, run_row)
    }

    /// Records that storage has the files of run `id` under `key`, as
    /// [`Store::set_app_object_key`] does for a build.
    pub async fn set_run_object_key(&self, id: &str, key: &str) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE runs SET object_key = ?2
             WHERE id = ?1 AND (object_key IS NULL OR object_key = ?2) AND deleting_by IS NULL RETURNING id",
            vec![id.into(), key.into()],
        );
        Ok(!out.await?.returning.rows.is_empty())
    }

    /// After a restart no run of this node is still executing: marks them `error` and returns them.
    /// When rqlite cannot say whether the update applied, this is an error and `seiji serve`
    /// stops; if it did apply, the next start finds no running run, and those runs keep the
    /// manifest they had.
    pub async fn fail_running_runs(&self, at: i64, node_id: &str) -> Result<Vec<RunRow>> {
        let out = self.execute_one(
            format!(
                "UPDATE runs SET status = 'error', ended_at = ?1, summary = 'server restarted during the run'
                 WHERE status = 'running' AND lease_id IN (SELECT id FROM leases WHERE node_id = ?2)
                 RETURNING {RUN_COLS}"
            ),
            vec![at.into(), node_id.into()],
        );
        decode(out.await?.returning, run_row)
    }

    pub async fn set_run_bytes(&self, id: &str, bytes: i64) -> Result<()> {
        self.execute_idempotent("UPDATE runs SET bytes = ?2 WHERE id = ?1", vec![id.into(), bytes.into()]).await?;
        Ok(())
    }

    // ---- rollouts ----

    /// Every rollout, the newest first.
    pub async fn rollouts(&self) -> Result<Vec<Rollout>> {
        let sql = format!("SELECT {ROLLOUT_COLS} FROM rollout ORDER BY created_at DESC, version DESC");
        decode(self.query(sql, vec![]).await?, rollout_row)
    }

    /// Inserts a release's rollout unless it exists, only when the store's schema is within the
    /// release's range and no other rollout is unfinished (`waiting_approval`, `running`,
    /// `paused`): a newer release waits until the older rollout is done or aborted, so that at
    /// most two versions run at once. Returns true when this call inserted the row.
    pub async fn insert_rollout(&self, r: &NewRollout<'_>) -> Result<bool> {
        let out = self.execute_idempotent(
            "INSERT INTO rollout (version, commit_sha, state, node_order, canaries, soak_seconds, drain_seconds,
               health_seconds, created_at, since)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9
             WHERE (SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'schema_version') BETWEEN ?10 AND ?11
               AND NOT EXISTS (SELECT 1 FROM rollout WHERE state IN ('waiting_approval', 'running', 'paused'))
             ON CONFLICT (version) DO NOTHING RETURNING version",
            vec![
                r.version.into(),
                r.commit.into(),
                r.state.into(),
                serde_json::to_string(r.order)?.into(),
                r.canaries.into(),
                r.soak_seconds.into(),
                r.drain_seconds.into(),
                r.health_seconds.into(),
                r.at.into(),
                r.schema.requires_at_least.into(),
                r.schema.expands_to.into(),
            ],
        );
        Ok(!out.await?.returning.rows.is_empty())
    }

    /// Appends `node`, `active` or `draining`, to the order of rollout `version` when it is not
    /// in it (it joined the cluster later) and does not run the release's commit; a `done`
    /// rollout runs again for it.
    pub async fn join_rollout(&self, version: &str, node: &str, commit: &str, at: i64) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE rollout SET node_order = json_insert(node_order, '$[#]', ?2),
               since = CASE state WHEN 'done' THEN ?4 ELSE since END,
               state = CASE state WHEN 'done' THEN 'running' ELSE state END
             WHERE version = ?1 AND commit_sha != ?3 AND state IN ('waiting_approval', 'running', 'paused', 'done')
               AND NOT EXISTS (SELECT 1 FROM json_each(rollout.node_order) WHERE value = ?2)
               AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2 AND state IN ('active', 'draining'))",
            vec![version.into(), node.into(), commit.into(), at.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    /// `node` takes the turn of the running rollout `version`, or keeps it, and drains, in one
    /// request. It takes it only at its position, when it does not run the release's commit,
    /// and while no rollout has a node in turn: two nodes never update at once. Returns true
    /// while it holds the turn. `drained` records that the turn drained an `active` node, so
    /// that only the turn undrains it.
    pub async fn take_turn(&self, version: &str, node: &str, commit: &str, at: i64) -> Result<bool> {
        let p = || -> Vec<Value> { vec![version.into(), node.into()] };
        let stmts = vec![
            Stmt::new(
                "UPDATE rollout SET asked_at = ?3 WHERE version = ?1 AND current = ?2 AND state = 'running'",
                vec![version.into(), node.into(), at.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE rollout SET current = ?2, asked_at = ?3, since = ?3, drained = 0, restart_at = NULL,
                       healthy_at = NULL
                     WHERE version = ?1 AND state = 'running' AND current IS NULL AND commit_sha != ?4
                       AND {AT_POSITION} = ?2 AND NOT EXISTS (SELECT 1 FROM rollout r WHERE r.current IS NOT NULL)"
                ),
                vec![version.into(), node.into(), at.into(), commit.into()],
            ),
            Stmt::new(
                "UPDATE rollout SET drained = 1 WHERE version = ?1 AND current = ?2 AND state = 'running'
                   AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2 AND state = 'active')",
                p(),
            ),
            Stmt::new(
                "UPDATE nodes SET state = 'draining' WHERE id = ?2 AND state = 'active'
                   AND EXISTS (SELECT 1 FROM rollout WHERE version = ?1 AND current = ?2 AND state = 'running')",
                p(),
            ),
        ];
        let out = self.db.execute_idempotent(stmts, true).await?;
        Ok(out[0].rows_affected + out[1].rows_affected > 0)
    }

    /// Whether `node`, in turn on the running rollout `version`, may restart now: it holds no
    /// active lease. Records when it was last told so: the updater asks again right before its
    /// restart, so `healthSeconds` counts from there.
    pub async fn restart_turn(&self, version: &str, node: &str, at: i64) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE rollout SET restart_at = ?3
             WHERE version = ?1 AND current = ?2 AND state = 'running'
               AND NOT EXISTS (SELECT 1 FROM leases WHERE node_id = ?2 AND status != 'ended')",
            vec![version.into(), node.into(), at.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    /// Records that the updater of `node` asked about rollout `version` while it may not restart
    /// (outside its window), when the node holds the turn or is next: the rollout does not count
    /// it as gone.
    pub async fn keep_turn(&self, version: &str, node: &str, at: i64) -> Result<bool> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE rollout SET asked_at = ?3
                 WHERE version = ?1 AND state = 'running' AND (current = ?2 OR (current IS NULL AND {AT_POSITION} = ?2))"
            ),
            vec![version.into(), node.into(), at.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    /// Pauses the running rollout `version` with `reason` when it is `node`'s turn and nobody
    /// holds it: the node's updater skips the release.
    pub async fn skip_turn(&self, version: &str, node: &str, reason: &str, at: i64) -> Result<bool> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE rollout SET state = 'paused', reason = ?3, since = ?4
                 WHERE version = ?1 AND state = 'running' AND current IS NULL AND {AT_POSITION} = ?2"
            ),
            vec![version.into(), node.into(), reason.into(), at.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    /// `node`, in turn on rollout `version`, is healthy once its heartbeat within `lost_after`
    /// seconds reports the release's commit. `again`: the node's daemon started since it was
    /// found healthy (a new process), so it is healthy from now. Once it has stayed healthy for
    /// `health_seconds` (its updater's own health check and rollback are over) the turn undrains
    /// it, if the turn drained it. Returns true when this call found it healthy.
    pub async fn turn_healthy(&self, version: &str, node: &str, again: bool, lost_after: i64, at: i64) -> Result<bool> {
        let settled = "version = ?1 AND current = ?2 AND healthy_at IS NOT NULL AND healthy_at <= ?3 - health_seconds";
        let stmts = vec![
            Stmt::new(
                "UPDATE rollout SET healthy_at = ?3 WHERE version = ?1 AND current = ?2 AND (healthy_at IS NULL OR ?5)
                   AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2 AND commit_sha = rollout.commit_sha
                     AND heartbeat_at >= unixepoch() - ?4)",
                vec![version.into(), node.into(), at.into(), lost_after.into(), again.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE nodes SET state = 'active' WHERE id = ?2 AND state = 'draining'
                       AND EXISTS (SELECT 1 FROM rollout WHERE {settled} AND drained = 1)"
                ),
                vec![version.into(), node.into(), at.into()],
            ),
            Stmt::new(
                format!("UPDATE rollout SET drained = 0 WHERE {settled}"),
                vec![version.into(), node.into(), at.into()],
            ),
        ];
        let out = self.db.execute_idempotent(stmts, true).await?;
        Ok(out[0].rows_affected > 0)
    }

    /// `node`, healthy in turn on the running rollout `version`, passes the turn to the next
    /// node once it has stayed healthy for `health_seconds`, plus the soak time for a canary;
    /// after the last node the rollout is `done`. It must still heartbeat (within `lost_after`)
    /// on the release's commit, and a canary must be `active`, so that it soaks with leases.
    /// Returns the rollout's state when the turn passed.
    pub async fn pass_turn(&self, version: &str, node: &str, lost_after: i64, at: i64) -> Result<Option<String>> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE rollout SET {NO_TURN}, position = position + 1, since = ?3, state = {NEXT_STATE}
                 WHERE version = ?1 AND current = ?2 AND state = 'running' AND healthy_at IS NOT NULL
                   AND healthy_at <= ?3 - health_seconds - {SOAK}
                   AND EXISTS (SELECT 1 FROM nodes WHERE id = ?2 AND commit_sha = rollout.commit_sha
                     AND heartbeat_at >= unixepoch() - ?4
                     AND (rollout.position >= rollout.canaries OR state = 'active'))
                 RETURNING state"
            ),
            vec![version.into(), node.into(), at.into(), lost_after.into()],
        );
        first(out.await?.returning, |r| text_at(r, 0))
    }

    /// `node` lets go of its turn on rollout `version` when the rollout is paused or aborted,
    /// unless it was told it may restart and has not stayed healthy for `health_seconds`: then
    /// its restart, or its updater's rollback, may be under way. The position stays, so a
    /// resumed rollout gives the node its turn again.
    pub async fn release_turn(&self, version: &str, node: &str, at: i64) -> Result<bool> {
        let when = "version = ?1 AND current = ?2 AND state IN ('paused', 'aborted')
                    AND (restart_at IS NULL OR healthy_at <= ?3 - health_seconds)";
        self.end_turn(when, version, node, None, at).await
    }

    /// `node`, told it may restart in turn on rollout `version`, runs another commit in a
    /// process that did not take the turn: its updater put the previous version back, before
    /// or after the node was healthy. It lets go of the turn and the rollout, running or
    /// paused, pauses with `reason`.
    pub async fn fail_turn(&self, version: &str, node: &str, reason: &str, at: i64) -> Result<bool> {
        let when = "version = ?1 AND current = ?2 AND restart_at <= ?3";
        self.end_turn(when, version, node, Some(reason), at).await
    }

    /// Ends the turn of `node` on rollout `version` where `when` holds (over `?1` the version,
    /// `?2` the node and `?3` the time), undraining the node if the turn drained it, and pauses a
    /// running or paused rollout with a `reason`.
    async fn end_turn(&self, when: &str, version: &str, node: &str, reason: Option<&str>, at: i64) -> Result<bool> {
        let stmts = vec![
            Stmt::new(
                format!(
                    "UPDATE nodes SET state = 'active' WHERE id = ?2 AND state = 'draining'
                       AND EXISTS (SELECT 1 FROM rollout WHERE {when} AND drained = 1)"
                ),
                vec![version.into(), node.into(), at.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE rollout SET {NO_TURN}, since = ?3,
                       reason = CASE WHEN ?4 IS NOT NULL AND state IN ('running', 'paused') THEN ?4 ELSE reason END,
                       state = CASE WHEN ?4 IS NOT NULL AND state IN ('running', 'paused') THEN 'paused' ELSE state END
                     WHERE {when}"
                ),
                vec![version.into(), node.into(), at.into(), reason.into()],
            ),
        ];
        let out = self.db.execute_idempotent(stmts, true).await?;
        Ok(out[1].rows_affected > 0)
    }

    /// Passes `node`'s place in every running rollout whose release it runs already (commit
    /// `commit`) while nobody holds the turn. Returns the versions.
    pub async fn pass_position(&self, node: &str, commit: &str, at: i64) -> Result<Vec<String>> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE rollout SET position = position + 1, asked_at = NULL, since = ?3, state = {NEXT_STATE}
                 WHERE state = 'running' AND current IS NULL AND commit_sha = ?2 AND {AT_POSITION} = ?1
                 RETURNING version"
            ),
            vec![node.into(), commit.into(), at.into()],
        );
        decode(out.await?.returning, |r| text_at(r, 0))
    }

    /// Passes the place of a node that is `removed` or has no row, in every running rollout
    /// where it is next and nobody holds the turn. Returns the versions.
    pub async fn skip_removed(&self, at: i64) -> Result<Vec<String>> {
        let out = self.execute_idempotent(
            format!(
                "UPDATE rollout SET position = position + 1, asked_at = NULL, since = ?1, state = {NEXT_STATE}
                 WHERE state = 'running' AND current IS NULL AND position < json_array_length(node_order)
                   AND NOT EXISTS (SELECT 1 FROM nodes WHERE id = {AT_POSITION} AND state != 'removed')
                 RETURNING version"
            ),
            vec![at.into()],
        );
        decode(out.await?.returning, |r| text_at(r, 0))
    }

    /// Pauses every running rollout that waits too long at `at`, with the reason, and returns
    /// each version and its reason:
    /// - a restart under way with no healthy heartbeat within `health_seconds`: the node keeps
    ///   the turn and its drain, so nothing else updates and no lease lands on a build that may
    ///   be rolled back; its next heartbeat, on either commit, ends the turn;
    /// - a turn held too long ([`HELD_TOO_LONG`]): the turn is cleared and the node undrained if
    ///   the turn drained it (also in a paused or aborted rollout);
    /// - a next node that has not taken its turn for `drain_seconds` + `health_seconds` (its
    ///   updater does not ask: lost, stopped, or the node runs the version from another commit).
    ///
    /// The position stays.
    pub async fn pause_held_turns(&self, at: i64) -> Result<Vec<(String, String)>> {
        let stmts = vec![
            Stmt::new(
                "UPDATE rollout SET state = 'paused', since = ?1,
                   reason = 'node ' || current || ' did not come back healthy within ' || health_seconds
                     || ' s of its restart; it keeps the turn until it heartbeats again'
                 WHERE state = 'running' AND current IS NOT NULL AND restart_at IS NOT NULL AND healthy_at IS NULL
                   AND restart_at < ?1 - health_seconds
                 RETURNING version, reason",
                vec![at.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE nodes SET state = 'active' WHERE state = 'draining'
                       AND id IN (SELECT current FROM rollout WHERE drained = 1 AND {HELD_TOO_LONG})"
                ),
                vec![at.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE rollout SET {NO_TURN}, since = ?1,
                       reason = CASE WHEN state != 'running' THEN reason
                         WHEN NOT EXISTS (SELECT 1 FROM nodes WHERE id = rollout.current AND state != 'removed')
                           THEN 'node ' || current || ' was removed during its turn'
                         WHEN healthy_at IS NOT NULL THEN 'node ' || current || ' did not pass its turn on'
                         ELSE 'node ' || current || ' held its turn ' || (drain_seconds + health_seconds)
                           || ' s without word from its updater' END,
                       state = CASE WHEN state = 'running' THEN 'paused' ELSE state END
                     WHERE {HELD_TOO_LONG} RETURNING version, COALESCE(reason, state)"
                ),
                vec![at.into()],
            ),
            Stmt::new(
                format!(
                    "UPDATE rollout SET state = 'paused', since = ?1,
                       reason = 'node ' || {AT_POSITION} || ' ('
                         || COALESCE((SELECT state FROM nodes WHERE id = {AT_POSITION}), 'gone')
                         || ') has not taken its turn for ' || (drain_seconds + health_seconds)
                         || ' s: its updater does not ask (stopped or missing), or the node runs the release from another commit'
                     WHERE state = 'running' AND current IS NULL AND position < json_array_length(node_order)
                       AND MAX(since, COALESCE(asked_at, 0)) < ?1 - drain_seconds - health_seconds
                     RETURNING version, reason"
                ),
                vec![at.into()],
            ),
        ];
        let mut paused = Vec::new();
        for (i, exec) in self.db.execute_idempotent(stmts, true).await?.into_iter().enumerate() {
            if i != 1 {
                paused.extend(decode(exec.returning, |r| Ok((text_at(r, 0)?, text_at(r, 1)?)))?);
            }
        }
        Ok(paused)
    }

    /// Moves rollout `version` from one of the states `from` to `to` with `reason`. Returns false
    /// when there is no such rollout or it is in another state.
    pub async fn set_rollout_state(
        &self,
        version: &str,
        from: &[&str],
        to: &str,
        reason: Option<&str>,
        at: i64,
    ) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE rollout SET state = ?2, reason = ?3, since = ?4
             WHERE version = ?1 AND state IN (SELECT value FROM json_each(?5))",
            vec![version.into(), to.into(), reason.into(), at.into(), serde_json::to_string(from)?.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    // ---- backups ----

    /// Writes the whole store, gzip-compressed, to the new file `dest`, as one consistent SQLite
    /// database: rqlite's backup of this node's copy, or SQLite's `VACUUM INTO` a file beside
    /// `dest`, then compressed. On SQLite the copy runs on a read-only connection of its own, so
    /// the store's connection stays free for the reaper and admission (WAL lets them write
    /// meanwhile).
    pub async fn write_backup(&self, dest: &Path) -> Result<()> {
        match &self.db {
            Backend::Rqlite(db) => db.backup(dest).await,
            Backend::Sqlite(db) => {
                let copy = dest.with_extension("copy");
                let into = copy.to_str().context("the backup's directory is not UTF-8")?.to_owned();
                let file = db.path.clone();
                let vacuum = move || -> Result<()> {
                    let conn = Connection::open_with_flags(&file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .with_context(|| format!("opening {}", file.display()))?;
                    conn.busy_timeout(Duration::from_secs(5))?;
                    conn.execute("VACUUM INTO ?1", [into]).with_context(|| format!("copying {}", file.display()))?;
                    Ok(())
                };
                tokio::task::spawn_blocking(vacuum).await.context("copying the store failed")??;
                let (src, out) = (copy.clone(), dest.to_owned());
                let packed = tokio::task::spawn_blocking(move || gzip(&src, &out)).await.context("compressing failed");
                let _ = std::fs::remove_file(&copy);
                packed?
            }
        }
    }

    /// Claims backup `id` for node `node_id` at `at`, to upload it as `key`: a new id, or one
    /// whose claim is older than `takeover` seconds and neither done nor failed, because its node
    /// stopped midway. Returns whether this node has it; sent again, a claim that applied returns
    /// true again.
    pub async fn claim_backup(&self, id: &str, node_id: &str, key: &str, at: i64, takeover: i64) -> Result<bool> {
        let out = self.execute_idempotent(
            "INSERT INTO backups (id, node_id, object_key, claimed_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET node_id = excluded.node_id, object_key = excluded.object_key,
               claimed_at = excluded.claimed_at
             WHERE (backups.node_id = excluded.node_id AND backups.claimed_at = excluded.claimed_at)
                OR (backups.done_at IS NULL AND backups.error IS NULL AND backups.claimed_at < excluded.claimed_at - ?5)
             RETURNING id",
            vec![id.into(), node_id.into(), key.into(), at.into(), takeover.into()],
        );
        Ok(!out.await?.returning.rows.is_empty())
    }

    /// Records the upload of backup `id`, claimed by `node_id` at `claimed_at`. Returns false when
    /// the claim is no longer this one: another node took it over.
    pub async fn finish_backup(
        &self,
        id: &str,
        node_id: &str,
        claimed_at: i64,
        size: i64,
        sha256: &str,
        at: i64,
    ) -> Result<bool> {
        let out = self.execute_idempotent(
            "UPDATE backups SET size = ?4, sha256 = ?5, done_at = ?6
             WHERE id = ?1 AND node_id = ?2 AND claimed_at = ?3 AND error IS NULL AND (done_at IS NULL OR done_at = ?6)",
            vec![id.into(), node_id.into(), claimed_at.into(), size.into(), sha256.into(), at.into()],
        );
        Ok(out.await?.rows_affected > 0)
    }

    /// Records why backup `id`, claimed by `node_id` at `claimed_at`, failed. No node takes a
    /// failed backup over; the next one is the next hour's.
    pub async fn fail_backup(&self, id: &str, node_id: &str, claimed_at: i64, error: &str) -> Result<()> {
        self.execute_idempotent(
            "UPDATE backups SET error = ?4 WHERE id = ?1 AND node_id = ?2 AND claimed_at = ?3 AND done_at IS NULL",
            vec![id.into(), node_id.into(), claimed_at.into(), error.into()],
        )
        .await
        .map(drop)
    }

    /// Every backup, the newest first.
    pub async fn backups(&self) -> Result<Vec<BackupRow>> {
        let rows = self.query(format!("SELECT {BACKUP_COLS} FROM backups ORDER BY claimed_at DESC, id"), vec![]);
        decode(rows.await?, backup_row)
    }

    /// The backups claimed before `before`, whatever their state.
    pub async fn backups_before(&self, before: i64) -> Result<Vec<BackupRow>> {
        let rows = self.query(format!("SELECT {BACKUP_COLS} FROM backups WHERE claimed_at < ?1"), vec![before.into()]);
        decode(rows.await?, backup_row)
    }

    /// Deletes the row of backup `id` when it was claimed before `before`.
    pub async fn delete_backup(&self, id: &str, before: i64) -> Result<()> {
        self.execute_idempotent("DELETE FROM backups WHERE id = ?1 AND claimed_at < ?2", vec![id.into(), before.into()])
            .await
            .map(drop)
    }
}

/// A recorded run. Its files live in `<dataDir>/runs/<user id>/<run id>/` on the home node of
/// its lease, until storage has them under `object_key`.
#[derive(Debug, Clone)]
pub struct RunRow {
    pub id: String,
    pub user_id: i64,
    pub lease_id: String,
    /// `actions`, `flow` or `xctest`.
    pub kind: String,
    pub name: Option<String>,
    pub tags: Vec<String>,
    /// `running`, `passed`, `failed`, `error` or `cancelled`.
    pub status: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub bytes: i64,
    /// One-line verdict.
    pub summary: Option<String>,
    /// The key prefix of its files in the bucket; `None` while only its home node has them.
    pub object_key: Option<String>,
}

const RUN_COLS: &str =
    "id, user_id, lease_id, kind, name, tags, status, started_at, ended_at, bytes, summary, object_key";

fn run_row(r: &Row) -> Result<RunRow> {
    Ok(RunRow {
        id: text_at(r, 0)?,
        user_id: i64_at(r, 1)?,
        lease_id: text_at(r, 2)?,
        kind: text_at(r, 3)?,
        name: opt_text_at(r, 4)?,
        tags: serde_json::from_str(&text_at(r, 5)?).unwrap_or_default(),
        status: text_at(r, 6)?,
        started_at: i64_at(r, 7)?,
        ended_at: opt_i64_at(r, 8)?,
        bytes: i64_at(r, 9)?,
        summary: opt_text_at(r, 10)?,
        object_key: opt_text_at(r, 11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://rqlite";
    const RESULTS: &str = r#"{"results":[{"last_insert_id":1,"rows_affected":1}]}"#;
    const STATEMENT_ERROR: &str = r#"{"results":[{"error":"UNIQUE constraint failed: users.name"}]}"#;
    const FORWARDING: &str = r#"{"error":"forwarding to the leader: connection refused"}"#;

    fn answer(status: u16, body: &'static str) -> Attempt {
        Attempt::Answer(reqwest::StatusCode::from_u16(status).unwrap(), bytes::Bytes::from_static(body.as_bytes()))
    }

    /// `None` when the attempt brought results, else why it failed.
    fn failure(retry: Retry, attempt: Attempt) -> Option<Failure> {
        take_attempt(URL, retry, attempt).err().map(|(failure, _)| failure)
    }

    #[test]
    fn a_read_goes_again_after_any_failure_but_a_final_one() {
        let read = |attempt| failure(Retry::Read, attempt);
        assert_eq!(read(answer(200, RESULTS)), None);
        assert_eq!(read(answer(200, STATEMENT_ERROR)), None, "a statement's error is the caller's");
        assert_eq!(read(Attempt::NotSent("connection refused".into())), Some(Failure::Again));
        assert_eq!(read(Attempt::NoAnswer("timed out".into())), Some(Failure::Again));
        assert_eq!(read(answer(200, FORWARDING)), Some(Failure::Again));
        assert_eq!(read(answer(200, r#"{"resu"#)), Some(Failure::Again));
        assert_eq!(read(answer(503, "leader not found")), Some(Failure::Again));
        assert_eq!(read(answer(503, "store not ready")), Some(Failure::Again));
        assert_eq!(read(answer(500, "internal error")), Some(Failure::Final));
        assert_eq!(read(answer(401, "unauthorized")), Some(Failure::Final));
    }

    #[test]
    fn a_write_goes_again_only_when_it_did_not_run() {
        for retry in [Retry::Write, Retry::Idempotent] {
            let write = |attempt| failure(retry, attempt);
            assert_eq!(write(answer(200, RESULTS)), None);
            assert_eq!(write(answer(200, STATEMENT_ERROR)), None, "a statement's error is the caller's");
            assert_eq!(write(Attempt::NotSent("connection refused".into())), Some(Failure::Again));
            assert_eq!(write(answer(503, "leader not found")), Some(Failure::Again));
            assert_eq!(write(Attempt::NoAnswer("timed out".into())), Some(Failure::Unknown));
            assert_eq!(write(answer(200, FORWARDING)), Some(Failure::Unknown));
            assert_eq!(write(answer(200, r#"{"resu"#)), Some(Failure::Unknown));
            assert_eq!(write(answer(503, "store not ready")), Some(Failure::Unknown));
            assert_eq!(write(answer(500, "internal error")), Some(Failure::Unknown));
            assert_eq!(write(answer(400, "bad request")), Some(Failure::Final));
            assert_eq!(write(answer(401, "remote Execute not authorized")), Some(Failure::Final));
        }
    }

    /// Before the fix, the backup ran `VACUUM INTO` on the store's only connection, so the
    /// reaper and admission waited for the whole copy.
    #[tokio::test]
    async fn a_sqlite_backup_does_not_hold_the_stores_connection() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_sqlite(&dir.path().join("seiji.db")).await.unwrap();
        let Backend::Sqlite(db) = &store.db else { unreachable!() };
        // Another thread holds the store's connection, as a long write would.
        let (conn, (held, locked), (release, done)) =
            (db.conn.clone(), std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let holder = std::thread::spawn(move || {
            let _guard = conn.lock().unwrap();
            held.send(()).unwrap();
            done.recv().unwrap_or(())
        });
        locked.recv().unwrap();
        let dest = dir.path().join("backup.sqlite.gz");
        let backup = tokio::time::timeout(Duration::from_secs(10), store.write_backup(&dest)).await;
        release.send(()).unwrap();
        holder.join().unwrap();
        backup.expect("the backup waited for the store's connection").unwrap();
        assert!(dest.exists());
    }
}
