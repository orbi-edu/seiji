//! The rollout of a release over three nodes in one process, with fake updaters: each asks its
//! node's daemon as the root updater does on the question socket (`updater::answer`), and when
//! it may restart, starts the node again on the release's commit, or on the old one when the
//! update failed and the updater put the previous version back. The tests run the rollout job
//! (`Pool::rollout_job`) themselves.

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

fn question() -> Question {
    Question { version: VERSION.into(), commit: NEW.into(), schema: Schema::current(), skipped: None }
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

/// Node `i`'s updater: asks its daemon about the release and, when it may restart, starts the
/// node again on commit `on`.
async fn update(nodes: &mut Nodes, i: usize, on: &str) -> Answer {
    let answer = updater::answer(&nodes.nodes[i].pool, &question()).await.unwrap();
    if answer.may_restart {
        nodes.restart(i, on).await;
    }
    answer
}

/// Every node that runs runs the rollout job once.
async fn jobs(nodes: &Nodes) {
    for node in nodes.nodes.iter().filter(|n| !n.stop.is_cancelled()) {
        node.pool.rollout_job().await.unwrap();
    }
}

async fn rollout(store: &Store) -> Rollout {
    store.rollouts().await.unwrap().into_iter().find(|r| r.version == VERSION).expect("a rollout of 1.1.0")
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
    let mut nodes = three_nodes(json!({ "mode": "auto", "canary": ["mac-b"], "soakMinutes": 1 })).await;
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
    // B is healthy and takes leases again; as a canary it keeps the turn for its soak time.
    let r = rollout(&store).await;
    assert_eq!((r.current.as_deref(), r.healthy_at.is_some()), (Some("mac-b"), true));
    assert_eq!(state(&store, "mac-b").await, "active");
    waits(&mut nodes, 0).await;
    nodes.db.exec("UPDATE rollout SET healthy_at = healthy_at - 60", json!([])).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.current, r.position), (None, 1));

    // A, then C, without a soak.
    for (i, id) in [(0, "mac-a"), (2, "mac-c")] {
        if i == 0 {
            assert!(waits(&mut nodes, 2).await.contains("next: mac-a"));
        }
        assert!(update(&mut nodes, i, NEW).await.may_restart, "{id}'s turn");
        let other = if i == 0 { 2 } else { 1 };
        waits(&mut nodes, other).await;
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
    nodes.db.exec("UPDATE rollout SET healthy_at = healthy_at - 1800", json!([])).await;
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
async fn a_node_that_dies_on_its_turn_pauses_the_rollout() {
    let mut nodes = three_nodes(json!({ "mode": "auto", "healthSeconds": 30 })).await;
    let store = nodes.nodes[1].pool.store.clone();

    // A may restart, and never comes back.
    assert!(updater::answer(&nodes.nodes[0].pool, &question()).await.unwrap().may_restart);
    nodes.stop(0);
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-a"), "within healthSeconds A keeps the turn");
    assert!(waits(&mut nodes, 1).await.contains("node mac-a updates to 1.1.0 now"));

    // After healthSeconds any node pauses the rollout; nobody else takes the turn.
    nodes.db.exec("UPDATE rollout SET restart_at = restart_at - 31", json!([])).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current, r.position), ("paused", None, 0));
    assert_eq!(r.reason.as_deref(), Some("node mac-a did not come back healthy within 30 s of its restart"));
    for i in [1, 2] {
        assert!(waits(&mut nodes, i).await.contains("is paused: node mac-a did not come back"));
    }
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
    nodes.db.exec("UPDATE rollout SET asked_at = asked_at - 3600", json!([])).await;
    update(&mut nodes, 0, NEW).await;
    jobs(&nodes).await;
    assert_eq!(rollout(&store).await.current.as_deref(), Some("mac-a"));

    // A dies: no word from its updater for drainMaxMinutes + healthSeconds pauses the rollout.
    nodes.stop(0);
    nodes.db.exec("UPDATE rollout SET asked_at = asked_at - 91", json!([])).await;
    jobs(&nodes).await;
    let r = rollout(&store).await;
    assert_eq!((r.state.as_str(), r.current), ("paused", None));
    assert_eq!(r.reason.as_deref(), Some("node mac-a held its turn 90 s without word from its updater"));
    assert_eq!(state(&store, "mac-a").await, "active", "the rollout undrains the node it drained");
    assert_eq!(store.lease(&lease).await.unwrap().unwrap().end_reason, None, "the rollout ends no lease");
}
