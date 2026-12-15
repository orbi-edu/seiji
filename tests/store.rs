//! The store's single-request writes, straight against `Store` with no `Pool` lock: admission,
//! ending a lease, removing a user and the schema migrations.

use std::path::Path;

use seiji::config::{Platform, Quota};
use seiji::store::{Lease, LeaseStatus, Store, parse_month};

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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_admissions_for_the_last_slot_give_one_lease() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seiji.db");
    // Two stores on one file: two connections, as two processes would have.
    let (a, b) = (Store::open(&path).await.unwrap(), Store::open(&path).await.unwrap());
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

#[tokio::test]
async fn admission_refusals_say_why() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("seiji.db")).await.unwrap();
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

#[tokio::test]
async fn a_lease_ends_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("seiji.db")).await.unwrap();
    let t = mid_month();
    let alice = user(&store, "alice", QUOTA).await;
    store.admit(&lease("l_1", alice, Platform::Ios, 1, t), 1).await.unwrap();
    let (first, second) =
        tokio::join!(store.end_lease("l_1", "released", t + 60, true), store.end_lease("l_1", "idle", t + 61, true));
    assert_ne!(first.unwrap(), second.unwrap(), "exactly one end_lease returns true");
    assert!(!store.end_lease("l_1", "released", t + 62, true).await.unwrap());
    assert!(!store.end_lease("l_missing", "released", t, true).await.unwrap());
}

#[tokio::test]
async fn a_user_with_an_active_lease_is_not_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("seiji.db")).await.unwrap();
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

fn schema_version(path: &Path) -> i64 {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| r.get(0)).unwrap()
}

#[tokio::test]
async fn databases_from_before_schema_versions_open_and_migrate_once() {
    for users in [USERS_FIRST, USERS_LAST] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seiji.db");
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(&format!("{users}; {LEASES_V0};")).unwrap();
            conn.execute(
                "INSERT INTO users (name, token_hash, monthly_minutes, max_concurrent, max_lease_minutes, idle_minutes, created_at)
                 VALUES ('legacy', 'h', 1200, 2, 120, 15, 1000000)",
                [],
            )
            .unwrap();
        }
        // Open three times; the second and third open find nothing to do.
        for _ in 0..3 {
            let store = Store::open(&path).await.unwrap();
            let legacy = store.user_by_name("legacy").await.unwrap().unwrap();
            assert_eq!((legacy.quota.monthly_minutes, legacy.quota.monthly_unlimited), (1200, false));
            assert_eq!(legacy.quota.max_builds, None);
            assert_eq!(schema_version(&path), 4);
        }
    }

    // Two processes that create a database at once both open it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seiji.db");
    let (a, b) = tokio::join!(Store::open(&path), Store::open(&path));
    a.unwrap();
    b.unwrap();
    assert_eq!(schema_version(&path), 4);
}

/// The schema C2 left: version 3, with ports unique across all active leases.
const V3_INDEXES: &str = "
  CREATE TABLE meta (key TEXT PRIMARY KEY, value INTEGER NOT NULL);
  INSERT INTO meta (key, value) VALUES ('schema_version', 3);
  CREATE UNIQUE INDEX leases_driver_port ON leases(driver_port) WHERE status != 'ended';
  CREATE UNIQUE INDEX leases_console_port ON leases(console_port) WHERE status != 'ended';";

#[tokio::test]
async fn a_database_from_before_nodes_gets_nodes_models_and_lease_homes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("seiji.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(&format!("{USERS_LAST}; {LEASES_V0}; {V3_INDEXES}")).unwrap();
        conn.execute_batch(
            "INSERT INTO users (name, token_hash, monthly_minutes, max_concurrent, max_lease_minutes, idle_minutes, created_at)
               VALUES ('legacy', 'h', 1200, 2, 120, 15, 1000000);
             INSERT INTO leases (id, user_id, platform, model, driver_port, status, started_at, last_activity_at)
               VALUES ('l_old', 1, 'ios', 'iphone-16', 9000, 'ready', 1000000, 1000000);",
        )
        .unwrap();
    }
    let store = Store::open(&path).await.unwrap();
    assert_eq!(schema_version(&path), 4);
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
