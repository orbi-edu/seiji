//! The rollout of a release over the cluster, with no conductor
//! ([cluster.md](../docs/design/cluster.md#the-rollout)). A `rollout` row per release says whose
//! turn it is; each node moves it on when its own part is done, in conditional writes.
//!
//! The root updater finds the release, checks its signature and asks the daemon on the question
//! socket whether it may restart ([`crate::updater`]). The daemon answers from the row: the first
//! node whose updater asks inserts it, a node takes its turn in one conditional write and drains,
//! and it may restart once its leases ended. Back on the release's commit, with a heartbeat, it
//! is healthy; after the soak time of a canary it passes the turn on. Every node pauses a turn
//! held too long ([`Pool::rollout_job`]).

use anyhow::Result;
use semver::Version;
use serde::{Deserialize, Serialize};

use crate::cluster::{ACTIVE, DRAINING};
use crate::config::UpdateMode;
use crate::pool::Pool;
use crate::release::Schema;
use crate::store::now;
use crate::updater::Question;

/// A rollout's state in `rollout.state`.
pub const WAITING_APPROVAL: &str = "waiting_approval";
pub const RUNNING: &str = "running";
pub const PAUSED: &str = "paused";
pub const DONE: &str = "done";
pub const ABORTED: &str = "aborted";

/// A row of `rollout`: one release, rolled out over the nodes in `order`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rollout {
    pub version: String,
    /// The release's commit: a node runs the release when its heartbeat reports it.
    pub commit: String,
    /// `waiting_approval`, `running`, `paused`, `done` or `aborted`.
    pub state: String,
    /// The node ids, canaries first.
    pub order: Vec<String>,
    /// How many nodes at the head of `order` are canaries.
    pub canaries: i64,
    pub soak_seconds: i64,
    pub drain_seconds: i64,
    pub health_seconds: i64,
    /// The index in `order` of the node whose turn is now or next.
    pub position: i64,
    /// The node that holds the turn.
    pub current: Option<String>,
    /// When the updater of the node in turn last asked.
    pub asked_at: Option<i64>,
    /// When the node in turn was told it may restart.
    pub restart_at: Option<i64>,
    /// When the node in turn came back on the release's commit.
    pub healthy_at: Option<i64>,
    pub created_at: i64,
    /// When `state` or `current` last changed.
    pub since: i64,
    pub reason: Option<String>,
}

impl Rollout {
    /// Whose turn it is, as `seiji cluster update status` shows it.
    pub fn turn(&self) -> String {
        let of = |i: i64| format!("{} of {}", i + 1, self.order.len());
        match (&self.current, self.order.get(self.position as usize)) {
            (Some(node), _) if self.healthy_at.is_some() => format!("{node} is healthy ({})", of(self.position)),
            (Some(node), _) if self.restart_at.is_some() => format!("{node} restarts ({})", of(self.position)),
            (Some(node), _) => format!("{node} drains ({})", of(self.position)),
            (None, Some(next)) => format!("next: {next} ({})", of(self.position)),
            (None, None) => format!("every node ({})", self.order.len()),
        }
    }
}

/// A release's rollout as the node that finds it first inserts it.
pub struct NewRollout<'a> {
    pub version: &'a str,
    pub commit: &'a str,
    pub state: &'a str,
    pub order: &'a [String],
    pub canaries: i64,
    pub soak_seconds: i64,
    pub drain_seconds: i64,
    pub health_seconds: i64,
    /// The release's schema range: no row unless the store's schema is within it.
    pub schema: Schema,
    pub at: i64,
}

/// What the rollout lets this node do now.
#[derive(Debug, PartialEq, Eq)]
pub enum Turn {
    /// It holds the turn and has no lease: it may restart.
    Restart,
    /// It holds the turn and drains: its leases run to their end.
    Drain,
    /// It may not restart, for this reason.
    Wait(String),
}

impl Pool {
    /// The answer to the updater's question on a node of a cluster. Inserts the release's
    /// rollout when none exists, no other rollout is unfinished and no rollout is of a newer
    /// version; joins its order when this node is not in it (it joined later); and takes or
    /// keeps the turn. A node in turn drains, and may restart once it has no lease. Outside the
    /// updater's window it only records the question: it takes no turn and never restarts. A
    /// skipped release pauses the rollout when it is this node's turn.
    pub(crate) async fn rollout_turn(&self, q: &Question) -> Result<Turn> {
        let me = &self.config.node().node_id;
        let at = now();
        if let Some(reason) = &q.skipped {
            let why = format!("node {me} skips release {}: {reason}", q.version);
            if self.store.skip_turn(&q.version, me, &why, at).await? {
                tracing::warn!(version = %q.version, "rollout paused: {why}");
            }
            return Ok(Turn::Wait(why));
        }
        let version = Version::parse(&q.version)?;
        let rollouts = self.store.rollouts().await?;
        if !rollouts.iter().any(|r| r.version == q.version) {
            let newer = rollouts.iter().filter_map(|r| Version::parse(&r.version).ok()).filter(|v| *v > version).max();
            if let Some(newer) = newer {
                return Ok(Turn::Wait(format!("release {version} is older than the rollout of {newer}")));
            }
            let updates = &self.config.node().updates;
            let (order, canaries) = self.rollout_order().await?;
            let new = NewRollout {
                version: &q.version,
                commit: &q.commit,
                state: if updates.mode == UpdateMode::Auto { RUNNING } else { WAITING_APPROVAL },
                order: &order,
                canaries,
                soak_seconds: (updates.soak_minutes * 60) as i64,
                drain_seconds: (updates.drain_max_minutes * 60) as i64,
                health_seconds: updates.health_seconds as i64,
                schema: q.schema,
                at,
            };
            if self.store.insert_rollout(&new).await? {
                tracing::info!(version = %q.version, ?order, state = new.state, "rollout of a new release");
            }
        }
        if self.store.join_rollout(&q.version, me, &self.commit, at).await? {
            tracing::info!(version = %q.version, "this node joins the end of the rollout's order");
        }
        if q.outside_window {
            self.store.keep_turn(&q.version, me, at).await?;
            return Ok(Turn::Wait("outside the updater's windowHours: no turn and no restart now".into()));
        }
        if self.store.take_turn(&q.version, me, &self.commit, at).await? {
            *self.rollout_held.lock().expect("rollout mutex") = Some(q.version.clone());
            if self.store.restart_turn(&q.version, me, at).await? {
                tracing::info!(version = %q.version, "rollout: this node holds the turn and may restart");
                return Ok(Turn::Restart);
            }
            return Ok(Turn::Drain);
        }
        self.why_not(q).await.map(Turn::Wait)
    }

    /// The nodes of a new rollout, `active` or `draining`: the configured canaries that exist,
    /// in order, then the others by fewest active leases, then id. Without configured canaries
    /// the first `active` node of that order is the one canary and goes first: a drained node
    /// would soak without leases.
    async fn rollout_order(&self) -> Result<(Vec<String>, i64)> {
        let nodes = self.store.nodes().await?;
        let leases = self.store.active_leases().await?;
        let mut ids: Vec<&str> =
            nodes.iter().filter(|n| n.state == ACTIVE || n.state == DRAINING).map(|n| n.id.as_str()).collect();
        let me = self.config.node().node_id.as_str();
        if !ids.contains(&me) {
            ids.push(me);
        }
        let mut canary: Vec<String> =
            self.config.node().updates.canary.iter().filter(|c| ids.contains(&c.as_str())).cloned().collect();
        let mut rest: Vec<&str> = ids.into_iter().filter(|id| !canary.iter().any(|c| c == id)).collect();
        rest.sort_by_key(|id| (leases.iter().filter(|l| l.node_id == *id).count(), *id));
        if canary.is_empty() {
            let active = |id: &&str| nodes.iter().any(|n| n.id == *id && n.state == ACTIVE);
            let first = rest.iter().position(active).unwrap_or(0);
            canary.push(rest.remove(first).to_string());
        }
        let canaries = canary.len() as i64;
        Ok((canary.into_iter().chain(rest.into_iter().map(String::from)).collect(), canaries))
    }

    /// Why this node may not restart for release `q.version` now.
    async fn why_not(&self, q: &Question) -> Result<String> {
        let rollouts = self.store.rollouts().await?;
        let v = &q.version;
        let Some(r) = rollouts.iter().find(|r| r.version == *v) else {
            let open = [WAITING_APPROVAL, RUNNING, PAUSED];
            if let Some(o) = rollouts.iter().find(|o| open.contains(&o.state.as_str())) {
                return Ok(format!(
                    "release {v} waits until the rollout of {} ({}) is done or aborted: at most two versions run at once",
                    o.version, o.state
                ));
            }
            let schema = self.store.schema_version().await?;
            let range = q.schema;
            return Ok(format!(
                "release {v} works with store schemas {} to {}; the store is at {schema}: no rollout",
                range.requires_at_least, range.expands_to
            ));
        };
        let reason = r.reason.as_deref().map(|why| format!(": {why}")).unwrap_or_default();
        Ok(match r.state.as_str() {
            WAITING_APPROVAL => format!("the rollout of {v} waits for `seiji cluster update approve {v}`"),
            PAUSED => format!("the rollout of {v} is paused{reason}"),
            ABORTED => format!("the rollout of {v} is aborted{reason}"),
            DONE => format!("the rollout of {v} is done"),
            _ => match rollouts.iter().find_map(|o| o.current.as_ref().map(|c| (o, c))) {
                Some((o, node)) => format!("node {node} updates to {} now", o.version),
                None => format!("the rollout of {v}: {}", r.turn()),
            },
        })
    }

    /// The rollout job, which every node of a cluster runs every 15 s. For any node: pauses a
    /// rollout whose turn waits too long ([`Store::pause_held_turns`]: a restart with no healthy
    /// heartbeat within `healthSeconds`, no word from the updater of the node in turn or next
    /// for `drainMaxMinutes` + `healthSeconds`, a turn not passed on), and passes over a removed
    /// node. For this node: passes over its place when it already runs the release; in turn,
    /// back on the release's commit with a heartbeat, it is healthy, undrains after
    /// `healthSeconds`, and passes the turn on then, or after the soak time of a canary; on
    /// another commit in a process that did not take the turn after it was told it may
    /// restart, it pauses the rollout (its updater put the previous version back); it lets go
    /// of a turn whose rollout is paused or aborted unless its restart is under way.
    ///
    /// [`Store::pause_held_turns`]: crate::store::Store::pause_held_turns
    pub async fn rollout_job(&self) -> Result<()> {
        let me = &self.config.node().node_id;
        let at = now();
        for (version, reason) in self.store.pause_held_turns(at).await? {
            tracing::warn!(version, "rollout: a turn was held too long: {reason}");
        }
        for version in self.store.skip_removed(at).await? {
            tracing::info!(version, "rollout: a removed node's turn is passed over");
        }
        for version in self.store.pass_position(me, &self.commit, at).await? {
            tracing::info!(version, "rollout: this node runs the release already; its turn passes on");
        }
        let lost_after = self.config.node().worker_lost_seconds as i64;
        for r in self.store.rollouts().await? {
            if r.current.as_deref() != Some(me.as_str()) {
                continue;
            }
            let held = self.rollout_held.lock().expect("rollout mutex").as_deref() == Some(r.version.as_str());
            if r.commit == self.commit {
                // A process that has not found itself healthy yet started since: healthy from now.
                if self.store.turn_healthy(&r.version, me, !held, lost_after, at).await? {
                    tracing::info!(version = %r.version, "rollout: this node runs the release and is healthy");
                    *self.rollout_held.lock().expect("rollout mutex") = Some(r.version.clone());
                }
                if let Some(state) = self.store.pass_turn(&r.version, me, lost_after, at).await? {
                    tracing::info!(version = %r.version, state, "rollout: this node passes the turn on");
                }
            } else if !held {
                let why = format!(
                    "node {me} restarted on commit {} after its update to {} (commit {}): its updater put the previous version back, or the release did not start",
                    short(&self.commit),
                    r.version,
                    short(&r.commit)
                );
                if self.store.fail_turn(&r.version, me, &why, at).await? {
                    tracing::warn!(version = %r.version, "rollout paused: {why}");
                }
            }
            if self.store.release_turn(&r.version, me, at).await? {
                tracing::info!(version = %r.version, "rollout: this node lets go of the turn of a stopped rollout");
            }
        }
        Ok(())
    }
}

fn short(commit: &str) -> &str {
    commit.get(..10).unwrap_or(commit)
}
