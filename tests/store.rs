//! The store's single-request writes, straight against `Store` with no `Pool` lock: admission,
//! ending a lease, removing a user and the schema migrations, on SQLite and on rqlite. Then what
//! only rqlite has: a three-node cluster that loses voters, mutual TLS, the import of a single
//! host's SQLite file, reads and writes whose answer a follower lost, and the foreign-key check.

mod common;

use std::path::Path;
use std::time::Duration;

use serde_json::json;

use common::db::{Fault, Rqlited, TestDb, Tls, rqlite_available};
use seiji::cluster::{Beat, HostFacts};
use seiji::config::{Platform, Quota, Role, StoreKind};
use seiji::store::{
    App, Enroll, JoinToken, Lease, LeaseStatus, RunRow, SCHEMA_VERSION, Store, join_token_id, now, parse_month,
};

const QUOTA: Quota = Quota {
    monthly_minutes: 60,
    monthly_unlimited: false,
    max_concurrent: 2,
    max_lease_minutes: 30,
    idle_minutes: 10,
    max_builds: None,
};

/// A booting lease of `user_id` that starts at `t`.
fn lease(id: &str, user_id: i64, platform: Platform, driver_port: u16, t: i64) -> Lease {
    Lease {
        id: id.into(),
        user_id,
        platform,
        model: "m".into(),
        device_id: None,
        driver_port,
        console_port: (platform == Platform::Android).then_some(5554 + driver_port * 2),
        status: LeaseStatus::Booting,
        started_at: t,
        last_activity_at: t,
        ended_at: None,
        end_reason: None,
        node_id: "local".into(),
    }
}

/// The middle of November 2026, so a test never crosses a month.
fn mid_month() -> i64 {
    parse_month("2026-11").unwrap().0 + 14 * 86_400
}

async fn user(store: &Store, name: &str, quota: Quota) -> i64 {
    store.add_user(name, None, quota, 10).await.unwrap().0.id
}

#[derive(Clone, Copy)]
enum Backend {
    Sqlite,
    Rqlite,
}

/// A new, empty database on `backend`, and the directory that holds a SQLite file.
async fn fresh(backend: Backend) -> (tempfile::TempDir, TestDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = match backend {
        Backend::Sqlite => TestDb::Sqlite(dir.path().join("seiji.db")),
        Backend::Rqlite => TestDb::rqlite().await,
    };
    (dir, db)
}

/// Runs each test as `<name>::sqlite` and `<name>::rqlite`; the second only when `rqlited` is on
/// `PATH`.
macro_rules! on_both_backends {
    ($($name:ident),* $(,)?) => {$(
        mod $name {
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn sqlite() {
                super::$name(super::Backend::Sqlite).await
            }

            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn rqlite() {
                if crate::rqlite_available() {
                    super::$name(super::Backend::Rqlite).await
                }
            }
        }
    )*};
}

on_both_backends!(
    two_admissions_for_the_last_slot_give_one_lease,
    admission_refusals_say_why,
    a_lease_ends_once,
    an_unanswered_boot_ends_its_lease_even_before_the_admission,
    a_user_with_an_active_lease_is_not_removed,
    databases_from_before_schema_versions_open_and_migrate_once,
    a_database_from_before_nodes_gets_nodes_models_and_lease_homes,
    two_nodes_that_start_with_a_newer_schema_migrate_once,
    a_join_token_is_taken_once_and_only_when_valid,
    a_pending_node_takes_no_lease_and_a_removed_node_loses_its_certificates,
);

/// A join token with `uses` that expires at `expires_at`.
async fn join_token(store: &Store, uses: i64, expires_at: i64, approval_required: bool) -> String {
    let token = JoinToken {
        id: join_token_id(),
        role: Role::Device,
        voter: false,
        labels: [("site".to_string(), "lab".to_string())].into(),
        uses_left: uses,
        expires_at,
        approval_required,
        created_by: "test".into(),
        created_at: now(),
    };
    store.create_join_token(&token).await.unwrap()
}

/// Enrolls `node` with `token` and a certificate `serial`.
async fn enroll(store: &Store, token: &str, node: &str, serial: &str) -> anyhow::Result<seiji::store::Joined> {
    let (advertise, host) = (vec![format!("{node}.example.internal:4781")], HostFacts::default());
    let e = Enroll {
        token,
        node_id: node,
        advertise: &advertise,
        host: &host,
        serial,
        not_after: now() + 86400,
        at: now(),
    };
    store.enroll(&e).await
}

fn refused_by(result: anyhow::Result<seiji::store::Joined>, check: &str) {
    let err = format!("{:#}", result.err().unwrap_or_else(|| panic!("not refused, expected {check}")));
    assert!(err.contains(&format!("assertion {check} failed")), "{err}");
}

async fn a_join_token_is_taken_once_and_only_when_valid(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let token = join_token(&store, 1, now() + 3600, false).await;
    let (id, secret) = token.strip_prefix("sjn_").unwrap().split_once('_').unwrap();
    assert_eq!(db.query_i64("SELECT COUNT(*) FROM join_tokens WHERE secret_hash = ?1", json!([secret])).await, 0);
    let hash = seiji::store::hash_token(secret);
    assert_eq!(db.query_i64("SELECT COUNT(*) FROM join_tokens WHERE secret_hash = ?1", json!([hash])).await, 1);

    refused_by(enroll(&store, &format!("sjn_{id}_{secret}x"), "n-a", "s0").await, "join_token_valid");
    let joined = enroll(&store, &token, "n-a", "s1").await.unwrap();
    assert_eq!((joined.role, joined.voter, joined.approval_required), (Role::Device, false, false));
    assert_eq!(joined.labels["site"], "lab");
    refused_by(enroll(&store, &token, "n-b", "s2").await, "join_token_valid");
    let uses_left = |id: String| {
        let store = &store;
        async move { store.join_tokens().await.unwrap().into_iter().find(|t| t.id == id).unwrap().uses_left }
    };
    assert_eq!(uses_left(id.to_string()).await, 0);
    let node = store.nodes().await.unwrap().into_iter().find(|n| n.id == "n-a").unwrap();
    assert_eq!((node.state.as_str(), node.capabilities.labels["site"].as_str()), ("active", "lab"));

    // An id that a node of the cluster has: refused, and the token keeps its use.
    let two = join_token(&store, 2, now() + 3600, false).await;
    refused_by(enroll(&store, &two, "n-a", "s3").await, "node_id_free");
    assert_eq!(uses_left(seiji::store::join_token_id_of(&two).to_string()).await, 2);

    let expired = join_token(&store, 1, now() - 1, false).await;
    refused_by(enroll(&store, &expired, "n-c", "s4").await, "join_token_valid");
    let revoked = join_token(&store, 1, now() + 3600, false).await;
    let revoked_id = seiji::store::join_token_id_of(&revoked).to_string();
    assert!(store.revoke_join_token(&revoked_id).await.unwrap());
    assert!(!store.revoke_join_token(&revoked_id).await.unwrap());
    refused_by(enroll(&store, &revoked, "n-c", "s5").await, "join_token_valid");

    // Two hosts with one use between them, on two connections at once: one joins.
    let (a, b) = (db.open().await, db.open().await);
    for round in 0..10 {
        let once = join_token(&store, 1, now() + 3600, false).await;
        let (x, y) = (format!("x{round}"), format!("y{round}"));
        let (sx, sy) = (format!("sx{round}"), format!("sy{round}"));
        let (ra, rb) = tokio::join!(enroll(&a, &once, &x, &sx), enroll(&b, &once, &y, &sy));
        match (ra, rb) {
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => assert!(format!("{e:#}").contains("join_token_valid"), "{e:#}"),
            (ra, rb) => panic!("round {round}: one host must join, got {:?} and {:?}", ra.is_ok(), rb.is_ok()),
        }
    }
}

async fn a_pending_node_takes_no_lease_and_a_removed_node_loses_its_certificates(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let uid = user(&store, "alice", QUOTA).await;
    let token = join_token(&store, 1, now() + 3600, true).await;
    assert!(enroll(&store, &token, "n-p", "s1").await.unwrap().approval_required);
    let state = || async { store.nodes().await.unwrap().into_iter().find(|n| n.id == "n-p").unwrap().state };
    assert_eq!(state().await, "pending");

    let t = mid_month();
    let mut first = lease("l_1", uid, Platform::Ios, 1, t);
    first.node_id = "n-p".into();
    let err = store.admit(&first, 2).await.unwrap_err();
    assert_eq!(err.to_string(), r#"this host (node "n-p") is pending and takes no new leases; try again later"#);
    assert!(!store.set_node_state("n-p", "active").await.unwrap(), "undrain does not approve");
    assert!(store.approve_node("n-p").await.unwrap());
    assert!(!store.approve_node("n-p").await.unwrap());
    store.admit(&first, 2).await.unwrap();

    // Renewal records the new serial; removal waits for the lease, then revokes both.
    let own = vec!["n-p.example.internal:4781".to_string()];
    store.renew_cert("n-p", "s1", "s2", t + 86400, t, &own).await.unwrap();
    // A renewal for a host of another node is refused.
    let other = join_token(&store, 1, now() + 3600, false).await;
    enroll(&store, &other, "n-q", "q1").await.unwrap();
    let theirs = vec!["N-Q.example.internal:4781".to_string()];
    let err = store.renew_cert("n-p", "s2", "s9", t + 86400, t, &theirs).await.unwrap_err();
    assert!(format!("{err:#}").contains("assertion hosts_free failed"), "{err:#}");
    let err = store.remove_node("n-p", t).await.unwrap_err();
    assert!(format!("{err:#}").contains("assertion node_idle failed"), "{err:#}");
    assert!(store.end_lease("l_1", "released", t + 60, true).await.unwrap());
    assert_eq!(store.remove_node("n-p", t).await.unwrap(), 2);
    let mut revoked: Vec<String> = store.revoked_certs().await.unwrap().into_iter().map(|r| r.serial).collect();
    revoked.sort();
    assert_eq!(revoked, ["s1", "s2"]);
    assert_eq!(state().await, "removed");
    let err = store.remove_node("n-gone", t).await.unwrap_err();
    assert!(format!("{err:#}").contains("assertion node_found failed"), "{err:#}");

    // A removed node renews nothing, takes no lease and its id is free again.
    let err = store.renew_cert("n-p", "s2", "s3", t + 86400, t, &own).await.unwrap_err();
    assert!(format!("{err:#}").contains("assertion node_enrolled failed"), "{err:#}");
    let mut second = lease("l_2", uid, Platform::Ios, 1, t);
    second.node_id = "n-p".into();
    assert!(store.admit(&second, 2).await.is_err());
    let again = join_token(&store, 1, now() + 3600, false).await;
    enroll(&store, &again, "n-p", "s4").await.unwrap();
    assert_eq!(state().await, "active");
}

async fn two_admissions_for_the_last_slot_give_one_lease(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    // Two stores on one database: two connections, as two processes or two nodes would have.
    let (a, b) = (db.open().await, db.open().await);
    let alice = user(&a, "alice", QUOTA).await;
    let bob = user(&a, "bob", QUOTA).await;
    let t = mid_month();
    for round in 0..20u16 {
        let (la, lb) = (
            lease(&format!("l_a{round}"), alice, Platform::Ios, 1, t),
            lease(&format!("l_b{round}"), bob, Platform::Ios, 2, t),
        );
        let (ra, rb) = tokio::join!(a.admit(&la, 1), b.admit(&lb, 1));
        let refused = match (ra, rb) {
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => e.to_string(),
            (ra, rb) => {
                panic!("round {round}: expected one lease, got {:?} and {:?}", ra.map(|u| u.name), rb.map(|u| u.name))
            }
        };
        assert_eq!(refused, "host is full: 1/1 ios devices in use; try again later");
        let active = a.active_leases().await.unwrap();
        assert_eq!(active.len(), 1, "round {round}");
        assert!(a.end_lease(&active[0].id, "released", t, true).await.unwrap());
    }
}

async fn admission_refusals_say_why(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let t = mid_month();

    // Budget: 2 of 1 device-minutes used this month.
    let tight = user(&store, "tight", Quota { monthly_minutes: 1, ..QUOTA }).await;
    store.admit(&lease("l_used", tight, Platform::Ios, 1, t - 180), 10).await.unwrap();
    assert!(store.end_lease("l_used", "released", t - 60, true).await.unwrap());
    let err = store.admit(&lease("l_over", tight, Platform::Ios, 2, t), 10).await.unwrap_err();
    assert_eq!(err.to_string(), "monthly budget exhausted: 2.0 of 1 device-minutes used in 2026-11");
    // An unlimited budget skips the check; a zero budget blocks.
    let unlimited =
        user(&store, "unlimited", Quota { monthly_minutes: 0, monthly_unlimited: true, max_concurrent: 10, ..QUOTA })
            .await;
    store.admit(&lease("l_free", unlimited, Platform::Ios, 3, t), 10).await.unwrap();
    let zero = user(&store, "zero", Quota { monthly_minutes: 0, ..QUOTA }).await;
    let err = store.admit(&lease("l_zero", zero, Platform::Ios, 4, t), 10).await.unwrap_err();
    assert_eq!(err.to_string(), "monthly budget exhausted: 0.0 of 0 device-minutes used in 2026-11");

    // Concurrency, both platforms together.
    let one = user(&store, "one", Quota { max_concurrent: 1, ..QUOTA }).await;
    store.admit(&lease("l_one", one, Platform::Ios, 5, t), 10).await.unwrap();
    let err = store.admit(&lease("l_two", one, Platform::Android, 6, t), 10).await.unwrap_err();
    assert_eq!(err.to_string(), "you already hold 1 device(s), your limit is 1; release one first");

    // A disabled user, and a user that no longer exists.
    let off = user(&store, "off", QUOTA).await;
    store.set_disabled("off", true).await.unwrap();
    let err = store.admit(&lease("l_off", off, Platform::Ios, 7, t), 10).await.unwrap_err();
    assert_eq!(err.to_string(), r#"user "off" is disabled"#);
    let err = store.admit(&lease("l_gone", 999, Platform::Ios, 8, t), 10).await.unwrap_err();
    assert_eq!(err.to_string(), "user no longer exists");

    // Capacity counts only the lease's platform.
    let err = store.admit(&lease("l_full", unlimited, Platform::Ios, 9, t), 2).await.unwrap_err();
    assert_eq!(err.to_string(), "host is full: 2/2 ios devices in use; try again later");
    store.admit(&lease("l_droid", unlimited, Platform::Android, 10, t), 1).await.unwrap();

    // An Android lease without a console port, after the capacity check.
    let no_port = Lease { console_port: None, ..lease("l_noport", unlimited, Platform::Android, 11, t) };
    let err = store.admit(&no_port, 2).await.unwrap_err();
    assert_eq!(err.to_string(), "no free emulator console port in android.consolePortRange");

    // Two active leases of one node never share a driver port.
    let free = store.admit(&lease("l_dup", unlimited, Platform::Ios, 9, t), 10).await;
    assert!(free.is_ok(), "port 9 is free: {free:?}");
    let err = store.admit(&lease("l_dup2", unlimited, Platform::Ios, 9, t), 10).await.unwrap_err();
    assert!(format!("{err:#}").contains("UNIQUE constraint failed: leases.node_id, leases.driver_port"), "{err:#}");

    // A refused admission inserts nothing.
    for id in ["l_over", "l_zero", "l_two", "l_off", "l_gone", "l_full", "l_noport", "l_dup2"] {
        assert!(store.lease(id).await.unwrap().is_none(), "{id} was inserted");
    }
}

async fn a_lease_ends_once(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let t = mid_month();
    let alice = user(&store, "alice", QUOTA).await;
    store.admit(&lease("l_1", alice, Platform::Ios, 1, t), 1).await.unwrap();
    let (first, second) =
        tokio::join!(store.end_lease("l_1", "released", t + 60, true), store.end_lease("l_1", "idle", t + 61, true));
    assert_ne!(first.unwrap(), second.unwrap(), "exactly one end_lease returns true");
    assert!(!store.end_lease("l_1", "released", t + 62, true).await.unwrap());
    assert!(!store.end_lease("l_missing", "released", t, true).await.unwrap());
}

/// A node that sent a boot and got no answer ends the lease, whether the home node's admission
/// came before or comes after; the time is never billed.
async fn an_unanswered_boot_ends_its_lease_even_before_the_admission(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let t = mid_month();
    let alice = user(&store, "alice", QUOTA).await;

    // The admission is still on its way: it comes after the end, and fails.
    store.end_unanswered_boot("l_late", alice, Platform::Ios, "m", "local", t).await.unwrap();
    assert!(store.admit(&lease("l_late", alice, Platform::Ios, 1, t), 1).await.is_err());
    // The admission came first: the lease ends, once, unbilled.
    store.admit(&lease("l_early", alice, Platform::Ios, 2, t), 1).await.unwrap();
    store.end_unanswered_boot("l_early", alice, Platform::Ios, "m", "local", t + 600).await.unwrap();
    store.end_unanswered_boot("l_early", alice, Platform::Ios, "m", "local", t + 900).await.unwrap();
    assert!(!store.end_lease("l_early", "released", t + 900, true).await.unwrap());

    assert!(store.active_leases().await.unwrap().is_empty());
    for id in ["l_late", "l_early"] {
        let lease = store.lease(id).await.unwrap().unwrap();
        assert_eq!((lease.status, lease.end_reason.as_deref()), (LeaseStatus::Ended, Some("boot_failed")), "{id}");
    }
    assert_eq!(store.lease("l_early").await.unwrap().unwrap().ended_at, Some(t + 600));
    assert_eq!(store.used_seconds(alice, t - 3600, t + 3600, t + 3600).await.unwrap(), 0);
}

async fn a_user_with_an_active_lease_is_not_removed(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    let store = db.open().await;
    let t = mid_month();
    let alice = user(&store, "alice", QUOTA).await;
    store.admit(&lease("l_1", alice, Platform::Ios, 1, t), 1).await.unwrap();
    let err = store.remove_user("alice").await.unwrap_err();
    assert_eq!(err.to_string(), r#""alice" holds 1 device(s); disable the user and wait for them to be released"#);
    assert!(store.user_by_name("alice").await.unwrap().is_some());

    assert!(store.end_lease("l_1", "released", t + 60, true).await.unwrap());
    assert_eq!(store.remove_user("alice").await.unwrap(), alice);
    assert!(store.user_by_name("alice").await.unwrap().is_none());
    assert!(store.lease("l_1").await.unwrap().is_none(), "the user's history goes with it");
    assert_eq!(store.remove_user("alice").await.unwrap_err().to_string(), r#"no user "alice""#);
}

const LEASES_V0: &str = "CREATE TABLE leases (
  id TEXT PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), platform TEXT NOT NULL,
  model TEXT NOT NULL, device_id TEXT, driver_port INTEGER NOT NULL, console_port INTEGER,
  status TEXT NOT NULL, started_at INTEGER NOT NULL, last_activity_at INTEGER NOT NULL,
  ended_at INTEGER, end_reason TEXT, billable INTEGER NOT NULL DEFAULT 1)";

/// The `users` table of the first release, and the one from before schema versions.
const USERS_FIRST: &str = "CREATE TABLE users (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, token_hash TEXT NOT NULL UNIQUE, os_user TEXT,
  monthly_minutes INTEGER NOT NULL, max_concurrent INTEGER NOT NULL, max_lease_minutes INTEGER NOT NULL,
  idle_minutes INTEGER NOT NULL, disabled INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL)";
const USERS_LAST: &str = "CREATE TABLE users (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, token_hash TEXT NOT NULL UNIQUE, os_user TEXT,
  monthly_minutes INTEGER NOT NULL, monthly_unlimited INTEGER NOT NULL DEFAULT 0, max_concurrent INTEGER NOT NULL,
  max_lease_minutes INTEGER NOT NULL, idle_minutes INTEGER NOT NULL, disabled INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, max_builds INTEGER)";

async fn schema_version(db: &TestDb) -> i64 {
    db.query_i64("SELECT value FROM meta WHERE key = 'schema_version'", json!([])).await
}

async fn databases_from_before_schema_versions_open_and_migrate_once(backend: Backend) {
    for users in [USERS_FIRST, USERS_LAST] {
        let (_dir, db) = fresh(backend).await;
        db.exec_batch(&format!("{users}; {LEASES_V0};")).await;
        db.exec(
            "INSERT INTO users (name, token_hash, monthly_minutes, max_concurrent, max_lease_minutes, idle_minutes, created_at)
             VALUES ('legacy', 'h', 1200, 2, 120, 15, 1000000)",
            json!([]),
        )
        .await;
        // Open three times; the second and third open find nothing to do.
        for _ in 0..3 {
            let store = db.open().await;
            let legacy = store.user_by_name("legacy").await.unwrap().unwrap();
            assert_eq!((legacy.quota.monthly_minutes, legacy.quota.monthly_unlimited), (1200, false));
            assert_eq!(legacy.quota.max_builds, None);
            assert_eq!(schema_version(&db).await, SCHEMA_VERSION);
        }
    }

    // Two processes that create a database at once both open it.
    let (_dir, db) = fresh(backend).await;
    tokio::join!(db.open(), db.open());
    assert_eq!(schema_version(&db).await, SCHEMA_VERSION);
}

/// The `backups` table, which the newest migration adds.
const NEWEST_SCHEMA: &str = "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'backups'";

async fn two_nodes_that_start_with_a_newer_schema_migrate_once(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    db.open().await;
    assert_eq!(db.query_i64(NEWEST_SCHEMA, json!([])).await, 1);
    // The database as the release before left it: without the newest migration.
    db.exec_batch(&format!(
        "DROP TABLE backups; UPDATE meta SET value = {} WHERE key = 'schema_version'",
        SCHEMA_VERSION - 1
    ))
    .await;
    assert_eq!(db.query_i64(NEWEST_SCHEMA, json!([])).await, 0);

    // Two nodes of the new release start at once: one runs the migration, the other finds the
    // version raised. A second run would fail on the table it creates.
    let (a, b) = tokio::join!(db.open(), db.open());
    assert_eq!(schema_version(&db).await, SCHEMA_VERSION);
    assert_eq!(db.query_i64(NEWEST_SCHEMA, json!([])).await, 1);
    assert_eq!(a.schema_version().await.unwrap(), b.schema_version().await.unwrap());
}

/// The schema C2 left: version 3, with ports unique across all active leases.
const V3_INDEXES: &str = "
  CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
  INSERT INTO meta (key, value) VALUES ('schema_version', 3);
  CREATE UNIQUE INDEX leases_driver_port ON leases(driver_port) WHERE status != 'ended';
  CREATE UNIQUE INDEX leases_console_port ON leases(console_port) WHERE status != 'ended'";

async fn a_database_from_before_nodes_gets_nodes_models_and_lease_homes(backend: Backend) {
    let (_dir, db) = fresh(backend).await;
    db.exec_batch(&format!("{USERS_LAST}; {LEASES_V0}; {V3_INDEXES}")).await;
    db.exec_batch(
        "INSERT INTO users (name, token_hash, monthly_minutes, max_concurrent, max_lease_minutes, idle_minutes, created_at)
           VALUES ('legacy', 'h', 1200, 2, 120, 15, 1000000);
         INSERT INTO leases (id, user_id, platform, model, driver_port, status, started_at, last_activity_at)
           VALUES ('l_old', 1, 'ios', 'iphone-16', 9000, 'ready', 1000000, 1000000)",
    )
    .await;
    let store = db.open().await;
    assert_eq!(schema_version(&db).await, SCHEMA_VERSION);
    // The lease from before nodes belongs to the single host.
    assert_eq!(store.lease("l_old").await.unwrap().unwrap().node_id, "local");
    assert!(store.nodes().await.unwrap().is_empty());
    assert!(store.models().await.unwrap().is_empty());

    // Ports are unique per node: another node may use port 9000, the single host may not.
    let t = mid_month();
    let uid = store.user_by_name("legacy").await.unwrap().unwrap().id;
    store.set_quota("legacy", Quota { monthly_unlimited: true, max_concurrent: 5, ..QUOTA }).await.unwrap();
    let mut there = lease("l_there", uid, Platform::Ios, 9000, t);
    there.node_id = "mac-b".into();
    store.admit(&there, 2).await.unwrap();
    let err = store.admit(&lease("l_here", uid, Platform::Ios, 9000, t), 2).await.unwrap_err();
    assert!(format!("{err:#}").contains("UNIQUE"), "two active leases of one node share a port: {err:#}");
}

#[test]
fn config_checks_the_store_section() {
    let dir = Path::new("/etc/seiji");
    let parse = |store: serde_json::Value| {
        let config = json!({
            "seats": 1,
            "capacity": { "ios": 0, "android": 0 },
            "defaultQuota": QUOTA,
            "isolation": { "mode": "shared" },
            "store": store,
        });
        seiji::config::Config::parse(&config.to_string(), dir).map_err(|e| format!("{e:#}"))
    };
    let sqlite = parse(json!({})).unwrap();
    assert_eq!((sqlite.store.kind, sqlite.db_path()), (StoreKind::Sqlite, dir.join("./data/seiji.db")));
    let rqlite = parse(json!({
        "kind": "rqlite", "url": "https://127.0.0.1:4001",
        "caFile": "cluster/ca.pem", "certFile": "/abs/node.pem", "keyFile": "cluster/node-key.pem"
    }))
    .unwrap();
    assert_eq!(rqlite.store.ca_file.unwrap(), dir.join("cluster/ca.pem"));
    assert_eq!(rqlite.store.cert_file.unwrap(), Path::new("/abs/node.pem"));

    for (store, err) in [
        (json!({ "kind": "rqlite" }), r#"store.url is required when store.kind is "rqlite""#),
        (json!({ "kind": "rqlite", "url": "127.0.0.1:4001" }), "store.url must start with https:// or http://"),
        (
            json!({ "url": "http://127.0.0.1:4001" }),
            r#"store.url, caFile, certFile and keyFile are only for store.kind "rqlite""#,
        ),
        (
            json!({ "kind": "rqlite", "url": "http://127.0.0.1:4001", "caFile": "ca.pem" }),
            "store.caFile, certFile and keyFile need an https:// store.url",
        ),
        (
            json!({ "kind": "rqlite", "url": "https://127.0.0.1:4001", "certFile": "node.pem" }),
            "store.certFile and store.keyFile must be set together",
        ),
    ] {
        assert_eq!(parse(store).unwrap_err(), err);
    }
    let unknown = parse(json!({ "kind": "rqlite", "url": "https://127.0.0.1:4001", "token": "x" })).unwrap_err();
    assert!(unknown.contains("unknown field `token`"), "{unknown}");
}

// ---- rqlite only ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rqlite_keeps_writing_with_one_voter_down_and_stops_with_two() {
    if !rqlite_available() {
        return;
    }
    let mut n1 = Rqlited::start("n1", None).await;
    let n2 = Rqlited::start("n2", Some(&n1.raft)).await;
    let mut n3 = Rqlited::start("n3", Some(&n1.raft)).await;
    // Seiji talks to n2. n1 started the cluster, so it leads.
    let store = Store::open_rqlite(&n2.store_config()).await.unwrap();
    let store = &store;
    let add = |name: String| async move { store.add_user(&name, None, QUOTA, 100).await.map(|(u, _)| u.name) };
    add("before".into()).await.unwrap();

    // The leader dies. Writes fail only until the other two elect a new one.
    n1.kill();
    let mut attempt = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while let Err(e) = add(format!("during{attempt}")).await {
        assert!(std::time::Instant::now() < deadline, "no write went through after the leader died: {e:#}");
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for i in 0..5 {
        add(format!("after{i}")).await.expect("a write with two of three voters up");
    }
    let names: Vec<String> = store.users().await.unwrap().into_iter().map(|u| u.name).collect();
    assert!(["before", "after0", "after4"].iter().all(|n| names.iter().any(|m| m == n)), "{names:?}");

    // Without a quorum no write goes through.
    n3.kill();
    let lost = tokio::time::timeout(Duration::from_secs(60), add("lost".into())).await.expect("the write hangs");
    assert!(lost.is_err(), "a write went through with one of three voters up");
}

fn openssl(dir: &Path, args: &[&str]) -> bool {
    let out = std::process::Command::new("openssl").args(args).current_dir(dir).output();
    out.is_ok_and(|o| o.status.success())
}

/// A CA, and a server and a client certificate that it signed, made with `openssl` in `dir`.
fn certificates(dir: &Path) -> Option<Tls> {
    const EC: &[&str] = &["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"];
    let ca = [
        &["req", "-x509", "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=seiji test CA"][..],
        &["-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign"],
        EC,
    ]
    .concat();
    if !openssl(dir, &ca) {
        return None;
    }
    for (name, usage) in [("server", "serverAuth"), ("client", "clientAuth")] {
        let (key, csr, pem, ext, subject) = (
            format!("{name}.key"),
            format!("{name}.csr"),
            format!("{name}.pem"),
            format!("{name}.ext"),
            format!("/CN={name}"),
        );
        let extensions = format!("subjectAltName=IP:127.0.0.1\nextendedKeyUsage={usage}\nbasicConstraints=CA:FALSE\n");
        std::fs::write(dir.join(&ext), extensions).unwrap();
        let request = [&["req", "-keyout", &key, "-out", &csr, "-subj", &subject][..], EC].concat();
        let sign = ["x509", "-req", "-in", &csr, "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial"];
        let sign = [&sign[..], &["-days", "2", "-out", &pem, "-extfile", &ext]].concat();
        if !(openssl(dir, &request) && openssl(dir, &sign)) {
            return None;
        }
    }
    let file = |name: &str| dir.join(name);
    Some(Tls {
        ca: file("ca.pem"),
        server_cert: file("server.pem"),
        server_key: file("server.key"),
        client_cert: file("client.pem"),
        client_key: file("client.key"),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rqlite_over_mutual_tls_needs_the_client_certificate() {
    if !rqlite_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let Some(tls) = certificates(dir.path()) else {
        eprintln!("skipped: openssl could not make the test certificates");
        return;
    };
    let node = Rqlited::start_with("n1", None, Some(tls), true).await;
    let cfg = node.store_config();
    let store = Store::open_rqlite(&cfg).await.unwrap();
    let alice = user(&store, "alice", QUOTA).await;
    assert_eq!(store.user_by_id(alice).await.unwrap().unwrap().name, "alice");

    let anonymous = seiji::config::Store { cert_file: None, key_file: None, ..cfg };
    let refused = Store::open_rqlite(&anonymous).await.err().expect("rqlite let a client in without a certificate");
    assert!(format!("{refused:#}").contains("reaching rqlite at https://"), "{refused:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sqlite_database_imports_into_an_empty_rqlite_once() {
    if !rqlite_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("seiji.db");
    let t = mid_month();
    // The single host's store stays open, so some of its writes are still in the WAL.
    let sqlite = Store::open_sqlite(&file).await.unwrap();
    let (alice, token) = sqlite.add_user("alice", None, QUOTA, 10).await.unwrap();
    sqlite.admit(&lease("l_done", alice.id, Platform::Ios, 1, t), 10).await.unwrap();
    assert!(sqlite.end_lease("l_done", "released", t + 120, true).await.unwrap());
    sqlite.admit(&lease("l_held", alice.id, Platform::Android, 2, t + 200), 10).await.unwrap();
    let run = RunRow {
        id: "r_1".into(),
        user_id: alice.id,
        lease_id: "l_done".into(),
        kind: "actions".into(),
        name: Some("login".into()),
        tags: vec!["smoke".into()],
        status: "running".into(),
        started_at: t,
        ended_at: None,
        bytes: 0,
        summary: None,
        object_key: None,
    };
    sqlite.insert_run(&run).await.unwrap();
    sqlite.finish_run("r_1", "passed", t + 60, 1234, "2 steps passed", None).await.unwrap();

    let node = Rqlited::start("n1", None).await;
    let config = dir.path().join("seiji.json");
    let store_section = json!({ "kind": "rqlite", "url": node.url() });
    let body = json!({
        "seats": 1,
        "capacity": { "ios": 1, "android": 1 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "store": store_section,
    });
    std::fs::write(&config, body.to_string()).unwrap();
    let import = || {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"));
        cmd.args(["cluster", "import"]).arg(&file).arg("-c").arg(&config).output().unwrap()
    };
    let out = import();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains(": 1 users"), "{}", String::from_utf8_lossy(&out.stdout));

    let store = Store::open_rqlite(&node.store_config()).await.unwrap();
    assert_eq!(store.user_by_token(&token).await.unwrap().map(|u| u.id), Some(alice.id));
    let (from, to) = seiji::store::month_window(t);
    assert_eq!(store.used_seconds(alice.id, from, to, t + 300).await.unwrap(), 120 + 100);
    let active: Vec<String> = store.active_leases().await.unwrap().into_iter().map(|l| l.id).collect();
    assert_eq!(active, ["l_held"]);
    let run = store.run("r_1", alice.id).await.unwrap().unwrap();
    assert_eq!((run.status.as_str(), run.bytes, run.tags), ("passed", 1234, vec!["smoke".to_string()]));

    // rqlite is in use now: a second import refuses and changes nothing.
    let again = import();
    assert!(!again.status.success());
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(err.contains("is not empty") && err.contains("import only into an empty rqlite"), "{err}");
    assert_eq!(store.users().await.unwrap().len(), 1);
}

/// A single host imported as a cluster node keeps reaching its own rows. Before the fix they
/// stayed on node `local`: no retention claimed the builds and no recovery ended the leases.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_imported_single_host_becomes_the_cluster_node_it_runs_as() {
    if !rqlite_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("seiji.db");
    let t = mid_month();
    let sqlite = Store::open_sqlite(&file).await.unwrap();
    let (alice, _) = sqlite.add_user("alice", None, QUOTA, 10).await.unwrap();
    sqlite.admit(&lease("l_held", alice.id, Platform::Ios, 1, t), 10).await.unwrap();
    let app = App {
        id: "a_old".into(),
        user_id: alice.id,
        filename: "a.zip".into(),
        path: "/x/a.zip".into(),
        size: 1,
        node_id: "local".into(),
        object_key: None,
    };
    sqlite.insert_app(&app).await.unwrap();
    TestDb::Sqlite(file.clone()).exec("UPDATE apps SET created_at = ?1", json!([t])).await;

    let node = Rqlited::start("n1", None).await;
    let config = dir.path().join("seiji.json");
    let body = json!({
        "seats": 1,
        "capacity": { "ios": 1, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "store": { "kind": "rqlite", "url": node.url() },
        "cluster": { "nodeId": "mac-a" },
    });
    std::fs::write(&config, body.to_string()).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"))
        .args(["cluster", "import"])
        .arg(&file)
        .arg("-c")
        .arg(&config)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("node mac-a's"), "{}", String::from_utf8_lossy(&out.stdout));

    let store = Store::open_rqlite(&node.store_config()).await.unwrap();
    let held: Vec<String> = store.active_leases_on("mac-a").await.unwrap().into_iter().map(|l| l.id).collect();
    assert_eq!(held, ["l_held"]);
    assert!(store.active_leases_on("local").await.unwrap().is_empty());
    let due = store.claim_expired_apps("mac-a", t + 1, false).await.unwrap();
    let due: Vec<String> = due.into_iter().map(|a| a.id).collect();
    assert_eq!(due, ["a_old"], "mac-a's retention finds the imported build");
}

/// `seiji cluster import --node`: a control node imports a single host that joins later, so the
/// single host's rows go to the node it names, not to the control node. An rqlite that holds
/// tables is still refused, and so is an id that is not a node id.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_import_gives_the_single_hosts_rows_to_the_node_it_names() {
    if !rqlite_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("seiji.db");
    let t = mid_month();
    let sqlite = Store::open_sqlite(&file).await.unwrap();
    let (alice, token) = sqlite.add_user("alice", None, QUOTA, 10).await.unwrap();
    sqlite.admit(&lease("l_held", alice.id, Platform::Ios, 1, t), 10).await.unwrap();
    let app = App {
        id: "a_old".into(),
        user_id: alice.id,
        filename: "a.zip".into(),
        path: "/x/a.zip".into(),
        size: 1,
        node_id: "local".into(),
        object_key: None,
    };
    sqlite.insert_app(&app).await.unwrap();
    TestDb::Sqlite(file.clone()).exec("UPDATE apps SET created_at = ?1", json!([t])).await;
    drop(sqlite);

    let node = Rqlited::start("n1", None).await;
    let config = dir.path().join("seiji.json");
    let body = json!({
        "dataDir": dir.path().join("data"),
        "seats": 1,
        "capacity": { "ios": 0, "android": 0 },
        "defaultQuota": QUOTA,
        "isolation": { "mode": "shared" },
        "store": { "kind": "rqlite", "url": node.url() },
        "cluster": { "nodeId": "control-1", "role": "control" },
    });
    std::fs::write(&config, body.to_string()).unwrap();
    let import = |node: &str| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_seiji"));
        cmd.args(["cluster", "import"]).arg(&file).args(["--node", node]).arg("-c").arg(&config).output().unwrap()
    };
    let bad = import("Mac_1");
    assert!(!bad.status.success());
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("must be 1-63 chars"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let out = import("mac-1");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("node mac-1's"), "{}", String::from_utf8_lossy(&out.stdout));
    // The copy that rqlite loaded went into <dataDir>/run, and is gone.
    assert_eq!(std::fs::read_dir(dir.path().join("data/run")).unwrap().count(), 0);

    let store = Store::open_rqlite(&node.store_config()).await.unwrap();
    assert_eq!(store.user_by_token(&token).await.unwrap().map(|u| u.id), Some(alice.id));
    for (node, held) in [("mac-1", vec!["l_held"]), ("control-1", vec![]), ("local", vec![])] {
        let ids: Vec<String> = store.active_leases_on(node).await.unwrap().into_iter().map(|l| l.id).collect();
        assert_eq!(ids, held, "{node}");
    }
    let due: Vec<String> =
        store.claim_expired_apps("mac-1", t + 1, false).await.unwrap().into_iter().map(|a| a.id).collect();
    assert_eq!(due, ["a_old"], "mac-1's retention finds the imported build");

    let again = import("mac-1");
    assert!(!again.status.success());
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(err.contains("is not empty") && err.contains("import only into an empty rqlite"), "{err}");
}

/// A follower whose forwarding to its leader fails answers `200` with a top-level error; a read
/// waits that out like any other failed read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rqlite_reads_wait_out_a_follower_that_cannot_reach_its_leader() {
    if !rqlite_available() {
        return;
    }
    let mut node = Rqlited::start("n1", None).await;
    let faults = node.front().await;
    let store = Store::open_rqlite(&node.store_config()).await.unwrap();
    user(&store, "alice", QUOTA).await;
    faults.add(Fault { path: "/db/query", body: "FROM users", applied: false, times: 3 });
    assert_eq!(store.user_by_name("alice").await.unwrap().map(|u| u.name).as_deref(), Some("alice"));
    assert_eq!(faults.left(), 0);
}

/// Writes whose answer is lost after the leader applied them: a strong read finds what they did,
/// or an idempotent write goes again. A write that provably did not apply stays an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rqlite_writes_whose_answer_is_lost_settle() {
    if !rqlite_available() {
        return;
    }
    let mut node = Rqlited::start("n1", None).await;
    let faults = node.front().await;
    let store = Store::open_rqlite(&node.store_config()).await.unwrap();
    let applied = |body| Fault { path: "/db/execute", body, applied: true, times: 1 };

    faults.add(applied("INSERT INTO users"));
    let (bob, token) = store.add_user("bob", None, QUOTA, 10).await.unwrap();
    assert_eq!(store.user_by_token(&token).await.unwrap().map(|u| u.id), Some(bob.id));
    faults.add(applied("SET token_hash"));
    let token = store.rotate_token("bob").await.unwrap();
    assert_eq!(store.user_by_token(&token).await.unwrap().map(|u| u.id), Some(bob.id));

    let t = mid_month();
    let run = RunRow {
        id: "r_1".into(),
        user_id: bob.id,
        lease_id: "l_1".into(),
        kind: "actions".into(),
        name: None,
        tags: vec![],
        status: "running".into(),
        started_at: t,
        ended_at: None,
        bytes: 0,
        summary: None,
        object_key: None,
    };
    faults.add(applied("INSERT INTO runs"));
    store.insert_run(&run).await.unwrap();
    faults.add(applied("UPDATE runs SET status"));
    store.finish_run("r_1", "passed", t + 60, 10, "1 step passed", None).await.unwrap();
    assert_eq!(store.run("r_1", bob.id).await.unwrap().unwrap().status, "passed");
    assert_eq!(faults.left(), 0);

    faults.add(Fault { path: "/db/execute", body: "INSERT INTO users", applied: false, times: 1 });
    let lost = store.add_user("carol", None, QUOTA, 10).await.unwrap_err();
    assert!(format!("{lost:#}").contains("forwarding to the leader failed"), "{lost:#}");
    assert!(store.user_by_name("carol").await.unwrap().is_none());
}

/// Each host checks its own `rqlited`: a read at the default level would ask the leader.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rqlite_without_foreign_keys_on_the_local_node_is_refused() {
    if !rqlite_available() {
        return;
    }
    let n1 = Rqlited::start("n1", None).await;
    let n2 = Rqlited::start_with("n2", Some(&n1.raft), None, false).await;
    Store::open_rqlite(&n1.store_config()).await.unwrap();
    let refused = Store::open_rqlite(&n2.store_config()).await.err().expect("a node without -fk was accepted");
    assert!(format!("{refused:#}").contains("runs without foreign keys"), "{refused:#}");
}

/// `seiji cluster remove` takes the node's Raft node (the same id) out of the rqlite cluster, and
/// never the last voter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_node_takes_it_out_of_raft_but_never_the_last_voter() {
    if !rqlite_available() {
        return;
    }
    let n1 = Rqlited::start("n1", None).await;
    let _n2 = Rqlited::start("n2", Some(&n1.raft)).await;
    let store = Store::open_rqlite(&n1.store_config()).await.unwrap();
    for id in ["n1", "n2"] {
        let beat = Beat {
            id: id.into(),
            advertise: vec![],
            public_url: String::new(),
            capabilities: Default::default(),
            commit: "c".into(),
            started_at: 0,
        };
        store.heartbeat(&beat).await.unwrap();
    }
    let voters = |raft: Vec<seiji::store::RaftNode>| {
        let mut ids: Vec<String> = raft.into_iter().filter(|n| n.voter).map(|n| n.id).collect();
        ids.sort();
        ids
    };
    assert_eq!(voters(store.raft_nodes().await.unwrap().unwrap()), ["n1", "n2"]);

    let done = seiji::admin::remove_node(&store, "n2").await.map_err(|e| e.to_string()).unwrap();
    assert!(done.message.ends_with("it left the Raft cluster"), "{}", done.message);
    assert_eq!(voters(store.raft_nodes().await.unwrap().unwrap()), ["n1"]);
    let refused = seiji::admin::remove_node(&store, "n1").await.err().unwrap().to_string();
    assert!(refused.contains("last Raft voter"), "{refused}");
    assert_eq!(store.nodes().await.unwrap()[0].state, "active", "n1 stays");
}
