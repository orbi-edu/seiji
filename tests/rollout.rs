//! The rollout of a release over three nodes in one process, with fake updaters: each asks its
//! node's daemon as the root updater does on the question socket (`updater::answer`), and when
//! it may restart, starts the node again on the release's commit, or on the old one when the
//! update failed and the updater put the previous version back. The tests run the rollout job
//! (`Pool::rollout_job`) themselves, and move the rollout's times back instead of waiting.

mod common;

use std::collections::BTreeMap;

use serde_json::{Value, json};

use common::*;
use seiji::config::{Platform, Quota};
use seiji::release::Schema;
use seiji::rollout::Rollout;
use seiji::store::{Store, User};
use seiji::updater::{self, Answer, Question};

/// The release's commit.
const NEW: &str = "9f8e7d6c5b4a39281706f5e4d3c2b1a098765432";
const VERSION: &str = "1.1.0";
const ROOMY: Quota = Quota { max_concurrent: 3, ..QUOTA };

/// The commit the nodes run before the update: the test binary's.
fn old() -> &'static str {
    seiji::COMMIT.unwrap_or("unknown")
}

fn question_for(version: &str) -> Question {
    Question {
        version: version.into(),
        commit: NEW.into(),
        schema: Schema::current(),
        skipped: None,
        outside_window: false,
    }
}

fn question() -> Question {
    question_for(VERSION)
}

/// `mac-a`, `mac-b` and `mac-c` without a node API, each labelled `node=<its id>`, with
/// `updates` as their `cluster.updates`.
async fn three_nodes(updates: Value) -> Nodes {
    let with = |id: &str| {
        let cluster = json!({ "nodeId": id, "nodeApi": null, "labels": { "node": id }, "updates": updates });
        (json!({ "cluster": cluster }), FakeDevices::default())
    };
    start_nodes(vec![with("mac-a"), with("mac-b"), with("mac-c")]).await
}

async fn alice(store: &Store) -> User {
    store.add_user("alice", None, ROOMY, 3).await.unwrap().0
}

/// A lease of `user` on node `i`, admitted by that node.
async fn lease_on(nodes: &Nodes, i: usize, user: &User) -> String {
    let node = &nodes.nodes[i];
    let id = node.pool.config.node().node_id.clone();
    let labels = BTreeMap::from([("node".to_string(), id.clone())]);
    let view = node.pool.acquire(user, Platform::Ios, None, &labels).await.unwrap();
    assert_eq!(view.node, id);
    view.lease_id
}

/// Node `i`'s updater asks `q`; when it may restart, the node starts again on commit `on`.
async fn ask(nodes: &mut Nodes, i: usize, q: &Question, on: &str) -> Answer {
    let answer = updater::answer(&nodes.nodes[i].pool, q).await.unwrap();
    if answer.may_restart {
        nodes.restart(i, on).await;
    }
    answer
}

/// Node `i`'s updater asks about release 1.1.0.
async fn update(nodes: &mut Nodes, i: usize, on: &str) -> Answer {
    ask(nodes, i, &question(), on).await
}

/// Every node that runs runs the rollout job once.
async fn jobs(nodes: &Nodes) {
    for node in nodes.nodes.iter().filter(|n| !n.stop.is_cancelled()) {
        node.pool.rollout_job().await.unwrap();
    }
}

/// Moves the rollouts' time `column` `seconds` back.
async fn age(nodes: &Nodes, column: &str, seconds: i64) {
    nodes.db.exec(&format!("UPDATE rollout SET {column} = {column} - ?1"), json!([seconds])).await;
}

async fn rollout_of(store: &Store, version: &str) -> Rollout {
    let found = store.rollouts().await.unwrap().into_iter().find(|r| r.version == version);
    found.unwrap_or_else(|| panic!("no rollout of {version}"))
}

async fn rollout(store: &Store) -> Rollout {
    rollout_of(store, VERSION).await
}

async fn state(store: &Store, id: &str) -> String {
    store.node_state(id).await.unwrap().unwrap()
}

/// Node `i`'s answer: it may not restart now.
async fn waits(nodes: &mut Nodes, i: usize) -> String {
    let answer = update(nodes, i, NEW).await;
    assert!(!answer.may_restart, "node {i} may not restart now: {answer:?}");
    answer.wait.unwrap_or_default()
}

#[tokio::test]
async fn a_release_reaches_each_node_in_turn_and_ends_no_lease() {
    let mut nodes =
        three_nodes(json!({ "mode": "auto", "canary": ["mac-b"], "soakMinutes": 1, "healthSeconds": 30 })).await;
    let store = nodes.nodes[0].pool.store.clone();
    let alice = alice(&store).await;
    let lease = lease_on(&nodes, 1, &alice).await;

    // A's updater finds the release first: A inserts the rollout, with the canary B first.
    let wait = waits(&mut nodes, 0).await;
    assert!(wait.contains("next: mac-b"), "{wait}");
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.canaries), ("running", 1));
    assert_eq!(r.order, ["mac-b", "mac-a", "mac-c"]);

    // B takes its turn and drains: its lease runs on, and no new lease lands on B.
    let b = update(&mut nodes, 1, NEW).await;
    assert_eq!((b.may_restart, b.draining, b.active_leases), (false, true, 1));
    assert_eq!(state(&store, "mac-b").await, "draining");
    let labels = BTreeMap::from([("node".to_string(), "mac-b".to_string())]);
    assert!(nodes.nodes[0].pool.acquire(&alice, Platform::Ios, None, &labels).await.is_err());
    for i in [0, 2] {
        let wait = waits(&mut nodes, i).await;
        assert!(wait.contains("node mac-b updates to 1.1.0 now"), "{wait}");
    }
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-b"));
    assert_eq!(store.lease(&lease).await.unwrap().unwrap().end_reason, None, "the drain waits for the lease");

    // Alice gives the device back: B may restart, and comes back on the release.
    assert!(nodes.nodes[1].pool.release(&lease, "released").await.unwrap());
    assert!(update(&mut nodes, 1, NEW).await.may_restart);
    for i in [0, 2] {
        waits(&mut nodes, i).await;
    }
    jobs(&nodes).await;
    // B is healthy, but drains on until its updater's own health check is over.
    let r = rollout(&store).await;
    assert_eq!((r.current.as_deref(), r.healthy_at.is_some()), (Some("mac-b"), true));
    assert_eq!(state(&store, "mac-b").await, "draining");
    age(&nodes, "healthy_at", 31).await;
    jobs(&nodes).await;
    // Then it takes leases again; as a canary it keeps the turn for its soak time.
    assert_eq!(state(&store, "mac-b").await, "active");
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-b"));
    waits(&mut nodes, 0).await;
    age(&nodes, "healthy_at", 60).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.current, r.position), (None, 1));

    // A, then C, without a soak; each passes the turn only once its health check is over.
    for (i, id, other) in [(0, "mac-a", 2), (2, "mac-c", 1)] {
        assert!(waits(&mut nodes, other).await.contains(&format!("next: {id}")));
        assert!(update(&mut nodes, i, NEW).await.may_restart, "{id}'s turn");
        waits(&mut nodes, other).await;
        jobs(&nodes).await;
        assert_eq!(rollout(&store).await.current.as_deref(), Some(id), "{id} passes no turn at its first heartbeat");
        age(&nodes, "healthy_at", 31).await;
        jobs(&nodes).await;
    }
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current, r.position), ("done", None, 3));
    for n in store.nodes().await.unwrap() {
        assert_eq!((n.commit.as_str(), n.state.as_str()), (NEW, "active"), "{}", n.id);
    }
    // The only lease ended once, as alice released it.
    let leases = nodes.db.query_i64("SELECT COUNT(*) FROM leases", json!([])).await;
    let ended = store.lease(&lease).await.unwrap().unwrap();
    assert_eq!((leases, ended.end_reason.as_deref()), (1, Some("released")));
    let status = nodes.cli(&["cluster", "status"]).unwrap();
    assert!(status.contains("rollout         1.1.0 done, every node (3)"), "{status}");
}

#[tokio::test]
async fn a_failing_canary_pauses_the_rollout_until_an_admin_resumes_it() {
    let mut nodes = three_nodes(json!({})).await;
    let store = nodes.nodes[0].pool.store.clone();

    // A release whose schema range does not fit the store gets no rollout.
    let far = Question { schema: Schema { expands_to: 1, requires_at_least: 0 }, ..question() };
    let answer = updater::answer(&nodes.nodes[0].pool, &far).await.unwrap();
    assert!(answer.wait.unwrap().contains("works with store schemas 0 to 1"));
    assert!(store.rollouts().await.unwrap().is_empty());

    // The rollout waits for an admin's approval (`approve` is the default mode).
    let wait = waits(&mut nodes, 0).await;
    assert!(wait.contains("waits for `seiji cluster update approve 1.1.0`"), "{wait}");
    let out = nodes.cli(&["cluster", "update", "approve", VERSION]).unwrap();
    assert!(out.starts_with("rollout of 1.1.0 approved"), "{out}");

    // A, the canary (the fewest leases, then the id), restarts; its updater puts the old version
    // back. Back on the old commit, A pauses the rollout and takes leases again.
    assert!(update(&mut nodes, 0, old()).await.may_restart);
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current, r.position), ("paused", None, 0));
    assert!(r.reason.as_deref().unwrap().starts_with("node mac-a restarted on commit"), "{:?}", r.reason);
    assert_eq!(state(&store, "mac-a").await, "active");
    for i in [1, 2] {
        assert!(waits(&mut nodes, i).await.contains("the rollout of 1.1.0 is paused: node mac-a restarted"));
    }
    let status = nodes.cli(&["cluster", "update", "status"]).unwrap();
    assert!(status.starts_with("1.1.0 paused, next: mac-a (1 of 3): node mac-a restarted"), "{status}");
    assert!(status.contains("order  mac-a (canary), mac-b, mac-c"), "{status}");
    // A's updater skips the failed release from now on: the rollout stays paused at A.
    let skipped = Question { skipped: Some("release 1.1.0 failed on this host before".into()), ..question() };
    updater::answer(&nodes.nodes[0].pool, &skipped).await.unwrap();
    assert_eq!(rollout(&store).await.state, "paused");
    let err = nodes.cli(&["cluster", "update", "pause", VERSION]).unwrap_err();
    assert!(err.contains("the rollout of 1.1.0 is paused; pause takes a rollout that is running"), "{err}");

    // The operator fixes A and resumes: A takes its turn again, and this time it works.
    nodes.cli(&["cluster", "update", "resume", VERSION]).unwrap();
    assert!(update(&mut nodes, 0, NEW).await.may_restart);
    jobs(&nodes).await;
    age(&nodes, "healthy_at", 300 + 1800).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.position, 1);

    // Paused while B drains for a lease: B lets go of its turn and takes leases again.
    let alice = alice(&store).await;
    lease_on(&nodes, 1, &alice).await;
    assert!(!update(&mut nodes, 1, NEW).await.may_restart);
    assert_eq!(state(&store, "mac-b").await, "draining");
    nodes.cli(&["cluster", "update", "pause", VERSION]).unwrap();
    jobs(&nodes).await;
    assert_eq!((rollout(&store).await.current, state(&store, "mac-b").await), (None, "active".to_string()));
    assert!(waits(&mut nodes, 1).await.contains("is paused: paused by local"));

    // Aborted, the release reaches no other node.
    let out = nodes.cli(&["cluster", "update", "abort", VERSION]).unwrap();
    assert!(out.starts_with("rollout of 1.1.0 aborted"), "{out}");
    assert!(waits(&mut nodes, 2).await.contains("the rollout of 1.1.0 is aborted: aborted by local"));
    let status = nodes.cli(&["cluster", "status"]).unwrap();
    assert!(status.contains("rollout         1.1.0 aborted, next: mac-b (2 of 3): aborted by local"), "{status}");
    let err = nodes.cli(&["cluster", "update", "resume", "9.9.9"]).unwrap_err();
    assert!(err.contains("no rollout of \"9.9.9\""), "{err}");
}

#[tokio::test]
async fn a_restart_under_way_keeps_its_turn_and_drain_until_the_node_heartbeats_again() {
    let mut nodes = three_nodes(json!({ "mode": "auto", "healthSeconds": 30 })).await;
    let store = nodes.nodes[1].pool.store.clone();

    // A may restart. Its download takes longer than healthSeconds; the updater asks again right
    // before the restart, and healthSeconds counts from there.
    assert!(updater::answer(&nodes.nodes[0].pool, &question()).await.unwrap().may_restart);
    age(&nodes, "restart_at", 31).await;
    assert!(updater::answer(&nodes.nodes[0].pool, &question()).await.unwrap().may_restart);
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current.as_deref()), ("running", Some("mac-a")), "{:?}", r.reason);

    // A's daemon stops for the install, and does not come back within healthSeconds: the
    // rollout pauses, but A keeps the turn and its drain, so no lease lands on a build its
    // updater may roll back, and no other node restarts.
    nodes.stop(0);
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.state, "running", "within healthSeconds A keeps the turn");
    age(&nodes, "restart_at", 31).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current.as_deref(), r.position), ("paused", Some("mac-a"), 0));
    let reason =
        "node mac-a did not come back healthy within 30 s of its restart; it keeps the turn until it heartbeats again";
    assert_eq!(r.reason.as_deref(), Some(reason));
    assert_eq!(state(&store, "mac-a").await, "draining");
    nodes.cli(&["cluster", "update", "resume", VERSION]).unwrap();
    jobs(&nodes).await;
    for i in [1, 2] {
        assert!(waits(&mut nodes, i).await.contains("is paused: node mac-a did not come back"));
    }

    // A heartbeats again, on the old commit: its updater rolled it back. That ends the turn.
    nodes.restart(0, old()).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current), ("paused", None));
    assert!(r.reason.as_deref().unwrap().starts_with("node mac-a restarted on commit"), "{:?}", r.reason);
    assert_eq!(state(&store, "mac-a").await, "active");
}

#[tokio::test]
async fn a_node_whose_updater_stops_asking_during_its_drain_pauses_the_rollout() {
    let mut nodes =
        three_nodes(json!({ "mode": "auto", "canary": ["mac-a"], "healthSeconds": 30, "drainMaxMinutes": 1 })).await;
    let store = nodes.nodes[1].pool.store.clone();
    let alice = alice(&store).await;
    let lease = lease_on(&nodes, 0, &alice).await;

    // A, the canary, takes its turn and drains for its lease. While its updater asks, A keeps
    // its turn, however long the lease runs.
    let a = update(&mut nodes, 0, NEW).await;
    assert_eq!((a.may_restart, a.draining), (false, true));
    age(&nodes, "asked_at", 3600).await;
    update(&mut nodes, 0, NEW).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-a"));

    // A dies: no word from its updater for drainMaxMinutes + healthSeconds pauses the rollout.
    nodes.stop(0);
    age(&nodes, "asked_at", 91).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current), ("paused", None));
    assert_eq!(r.reason.as_deref(), Some("node mac-a held its turn 90 s without word from its updater"));
    assert_eq!(state(&store, "mac-a").await, "active", "the rollout undrains the node it drained");
    assert_eq!(store.lease(&lease).await.unwrap().unwrap().end_reason, None, "the rollout ends no lease");
}

#[tokio::test]
async fn a_node_that_never_takes_its_turn_pauses_the_rollout() {
    let mut nodes = three_nodes(json!({ "mode": "auto", "healthSeconds": 30, "drainMaxMinutes": 1 })).await;
    let store = nodes.nodes[1].pool.store.clone();

    // B's updater starts the rollout; A, the canary, never asks (its updater is off, or A runs
    // 1.1.0 from another commit, so its updater is up to date).
    waits(&mut nodes, 1).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.state, "running");
    age(&nodes, "since", 91).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current, r.position), ("paused", None, 0));
    let reason = r.reason.unwrap();
    assert!(reason.starts_with("node mac-a (active) has not taken its turn for 90 s"), "{reason}");
}

#[tokio::test]
async fn outside_the_window_a_node_keeps_its_turn_and_never_restarts() {
    let mut nodes =
        three_nodes(json!({ "mode": "auto", "canary": ["mac-a"], "healthSeconds": 30, "drainMaxMinutes": 1 })).await;
    let store = nodes.nodes[1].pool.store.clone();
    let alice = alice(&store).await;
    let lease = lease_on(&nodes, 0, &alice).await;
    let outside = Question { outside_window: true, ..question() };

    // A takes its turn in the window and drains for its lease past the window's end. Outside
    // it, its updater still asks: the turn stays, however long the wait for the next window.
    assert!(!update(&mut nodes, 0, NEW).await.may_restart);
    age(&nodes, "asked_at", 91).await;
    let answer = ask(&mut nodes, 0, &outside, NEW).await;
    assert!(answer.wait.unwrap().contains("outside the updater's windowHours"));
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current.as_deref()), ("running", Some("mac-a")), "{:?}", r.reason);

    // The lease ends; still no restart outside the window.
    assert!(nodes.nodes[0].pool.release(&lease, "released").await.unwrap());
    assert!(!ask(&mut nodes, 0, &outside, NEW).await.may_restart);
    assert_eq!(rollout(&store).await.restart_at, None);
    assert!(update(&mut nodes, 0, NEW).await.may_restart, "back in the window");
}

#[tokio::test]
async fn health_waits_out_the_updaters_rollback_even_during_a_canarys_soak() {
    let mut nodes =
        three_nodes(json!({ "mode": "auto", "canary": ["mac-a"], "soakMinutes": 1, "healthSeconds": 30 })).await;
    let store = nodes.nodes[1].pool.store.clone();

    // A updates and is healthy; healthSeconds later it takes leases and soaks.
    assert!(update(&mut nodes, 0, NEW).await.may_restart);
    jobs(&nodes).await;
    assert_eq!(state(&store, "mac-a").await, "draining");
    age(&nodes, "healthy_at", 31).await;
    jobs(&nodes).await;
    assert_eq!((state(&store, "mac-a").await, rollout(&store).await.current), ("active".into(), Some("mac-a".into())));

    // During its soak its updater puts the old version back: the rollout pauses.
    nodes.restart(0, old()).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current, r.position), ("paused", None, 0));
    assert!(r.reason.as_deref().unwrap().starts_with("node mac-a restarted on commit"), "{:?}", r.reason);
    assert_eq!(state(&store, "mac-a").await, "active");
}

#[tokio::test]
async fn a_canary_is_an_active_node_and_soaks_only_while_active_and_up() {
    let mut nodes = three_nodes(json!({ "mode": "auto", "soakMinutes": 1, "healthSeconds": 30 })).await;
    let store = nodes.nodes[1].pool.store.clone();
    let alice = alice(&store).await;
    let leases = [lease_on(&nodes, 0, &alice).await, lease_on(&nodes, 2, &alice).await];
    // B has the fewest leases, but an operator drained it: A goes first as the canary.
    nodes.cli(&["cluster", "drain", "mac-b"]).unwrap();
    waits(&mut nodes, 1).await;
    let r = rollout(&store).await;
    assert_eq!((r.order.as_slice(), r.canaries), (&["mac-a", "mac-b", "mac-c"].map(String::from)[..], 1));

    assert!(nodes.nodes[0].pool.release(&leases[0], "released").await.unwrap());
    assert!(update(&mut nodes, 0, NEW).await.may_restart);
    jobs(&nodes).await;
    age(&nodes, "healthy_at", 31).await;
    jobs(&nodes).await;
    // An operator drains A during its soak: it soaks without leases, so its turn does not pass.
    nodes.cli(&["cluster", "drain", "mac-a"]).unwrap();
    age(&nodes, "healthy_at", 60).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-a"));
    // Undrained, but A's daemon restarted since it was healthy: the soak starts again.
    nodes.cli(&["cluster", "undrain", "mac-a"]).unwrap();
    nodes.restart(0, NEW).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-a"));
    age(&nodes, "healthy_at", 91).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.current, r.position), (None, 1));
}

#[tokio::test]
async fn a_newer_release_waits_for_an_unfinished_rollout_and_versions_compare_as_semver() {
    let mut nodes = three_nodes(json!({ "mode": "auto" })).await;
    let store = nodes.nodes[1].pool.store.clone();

    // The rollout of 1.9.0 has not reached every node when 1.10.0 is out: 1.10.0 waits, so no
    // node runs a third version.
    assert!(!ask(&mut nodes, 1, &question_for("1.9.0"), NEW).await.may_restart);
    let answer = ask(&mut nodes, 2, &question_for("1.10.0"), NEW).await;
    let wait = answer.wait.unwrap();
    assert!(wait.contains("release 1.10.0 waits until the rollout of 1.9.0 (running) is done or aborted"), "{wait}");
    assert_eq!(store.rollouts().await.unwrap().len(), 1);
    assert_eq!(rollout_of(&store, "1.9.0").await.state, "running");

    // Once 1.9.0 is aborted, 1.10.0 starts; 1.9.5 is older than 1.10.0 and starts nothing.
    nodes.cli(&["cluster", "update", "abort", "1.9.0"]).unwrap();
    ask(&mut nodes, 2, &question_for("1.10.0"), NEW).await;
    assert_eq!(rollout_of(&store, "1.10.0").await.state, "running");
    let wait = ask(&mut nodes, 1, &question_for("1.9.5"), NEW).await.wait.unwrap();
    assert!(wait.contains("release 1.9.5 is older than the rollout of 1.10.0"), "{wait}");
    assert_eq!(store.rollouts().await.unwrap().len(), 2);
}
