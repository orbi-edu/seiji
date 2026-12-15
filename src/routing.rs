//! Placement and routing in a cluster. A new lease goes to a node that runs its model, chosen by
//! the node that received `acquire_device`; that node, the lease's home node, admits it and boots
//! its device. Every later request on the lease runs on its home node: over the node API when
//! another node received it. Without a `cluster` section the host is the only node and nothing
//! goes elsewhere.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::de::DeserializeOwned;

use crate::cluster::{ACTIVE, NodeRow, PlatformCaps};
use crate::config::Platform;
use crate::mcp::SeijiMcp;
use crate::node_api::{BootRequest, LeaseCall, LeaseOp, PeerError};
use crate::pool::{LeaseView, ModelsView, Pool, new_lease_id};
use crate::store::{Lease, NodeRefused, User, node_refused, now};
use crate::viewer::ViewerLink;

/// How much longer than the home node's boot timeout a node waits for a peer's boot: the device's
/// create and the admission come on top of the boot itself.
const BOOT_MARGIN: Duration = Duration::from_secs(5 * 60);

/// How long to wait for `node` to boot a lease of `platform`: its published boot timeout plus
/// [`BOOT_MARGIN`].
fn boot_wait(node: &NodeRow, platform: Platform) -> Duration {
    let timeout = node.capabilities.platforms.get(platform.as_str()).map_or(0, |c| c.boot_timeout_seconds);
    Duration::from_secs(timeout) + BOOT_MARGIN
}

/// Where the requests on a lease run. Short-lived, on the stack of one request.
#[allow(clippy::large_enum_variant)]
pub enum Home {
    /// On this node, which resolves the lease again.
    Here,
    /// On `node`, the home node of `lease`.
    Peer { lease: Lease, node: NodeRow },
}

/// The nodes that run `model` and carry every one of `labels`: the most free slots of `platform`
/// first, then by id. A full node stays last: its own admission refuses it.
fn candidates<'a>(
    nodes: &'a [NodeRow],
    active: &[Lease],
    platform: Platform,
    model: &str,
    labels: &BTreeMap<String, String>,
) -> Vec<&'a NodeRow> {
    let mut picks: Vec<(&NodeRow, i64)> = nodes
        .iter()
        .filter_map(|n| {
            let caps = n.capabilities.platforms.get(platform.as_str())?;
            let fits = caps.models.iter().any(|m| m == model)
                && labels.iter().all(|(k, v)| n.capabilities.labels.get(k) == Some(v));
            fits.then(|| (n, caps.capacity - in_use(active, &n.id, platform)))
        })
        .collect();
    picks.sort_by(|(a, free_a), (b, free_b)| free_b.cmp(free_a).then_with(|| a.id.cmp(&b.id)));
    picks.into_iter().map(|(n, _)| n).collect()
}

/// The active leases of `platform` on node `node_id`.
fn in_use(active: &[Lease], node_id: &str, platform: Platform) -> i64 {
    active.iter().filter(|l| l.node_id == node_id && l.platform == platform).count() as i64
}

fn show_labels(labels: &BTreeMap<String, String>) -> String {
    labels.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(", ")
}

impl Pool {
    fn in_cluster(&self) -> bool {
        self.config.cluster.is_some()
    }

    /// The nodes that take leases now: `active`, with a heartbeat younger than
    /// `cluster.workerLostSeconds`.
    async fn live_nodes(&self) -> Result<Vec<NodeRow>> {
        let lost_after = self.config.node().worker_lost_seconds as i64;
        Ok(self
            .store
            .nodes()
            .await?
            .into_iter()
            .filter(|n| n.state == ACTIVE && n.heartbeat_age < lost_after)
            .collect())
    }

    /// The default model of `platform`: this node's `defaultModel`, else the first one another
    /// node publishes.
    fn default_model<'a>(
        &self,
        platform: Platform,
        published: impl Iterator<Item = &'a PlatformCaps>,
    ) -> Option<String> {
        let mut published = published;
        self.config
            .default_model(platform)
            .map(String::from)
            .or_else(|| published.find_map(|c| c.default_model.clone()))
    }

    /// Admits a lease and boots its device on a node that runs the model. Candidates come from
    /// the `nodes` table ([`candidates`]); the first one admits the lease in one store request
    /// ([`Pool::admit_here`], on that node), and a refusal by the node goes on to the next one. A
    /// refusal of the user ends the call. A single host admits on itself, as before.
    pub async fn acquire(
        &self,
        user: &User,
        platform: Platform,
        model: Option<String>,
        labels: &BTreeMap<String, String>,
    ) -> Result<LeaseView> {
        if !self.in_cluster() {
            if !labels.is_empty() {
                bail!("this host carries no labels; ask without labels {}", show_labels(labels));
            }
            return self.admit_here(new_lease_id(), user, platform, model).await;
        }
        let nodes = self.live_nodes().await?;
        let active = self.store.active_leases().await?;
        let published = nodes.iter().filter_map(|n| n.capabilities.platforms.get(platform.as_str()));
        let model = match model.or_else(|| self.default_model(platform, published)) {
            Some(m) => m,
            None => bail!("no node offers {} now", platform.as_str()),
        };
        let offered = self.cluster_models(&nodes, platform);
        if !matches!(self.catalog_model(&model), Some((spec, _)) if spec.platform() == platform) {
            bail!("unknown {} model {model:?}; available: {offered:?}", platform.as_str());
        }
        let picks = candidates(&nodes, &active, platform, &model, labels);
        if picks.is_empty() {
            let with = if labels.is_empty() { String::new() } else { format!(" with labels {}", show_labels(labels)) };
            bail!("no node can run {} model {model:?}{with} now; available: {offered:?}", platform.as_str());
        }
        let me = &self.config.node().node_id;
        let mut refused = Vec::new();
        for node in picks {
            let id = new_lease_id();
            let tried = if node.id == *me {
                self.admit_here(id, user, platform, Some(model.clone())).await
            } else {
                self.admit_on(node, id, user, platform, &model).await
            };
            match tried {
                Err(e) if node_refused(&e) => {
                    tracing::info!(node = %node.id, model, "placement: the node refused: {e:#}");
                    refused.push((node.id.clone(), e));
                }
                done => return done,
            }
        }
        if refused.len() == 1 {
            return Err(refused.remove(0).1);
        }
        let why: Vec<String> = refused
            .iter()
            .map(|(id, e)| format!("{id}: {}", format!("{e:#}").trim_end_matches("; try again later")))
            .collect();
        bail!("no node has room for {} model {model:?} now: {}; try again later", platform.as_str(), why.join("; "))
    }

    /// The catalog models of `platform` that at least one of `nodes` runs, in catalog order.
    fn cluster_models(&self, nodes: &[NodeRow], platform: Platform) -> Vec<String> {
        let runs = |m: &String| {
            nodes.iter().any(|n| n.capabilities.platforms.get(platform.as_str()).is_some_and(|c| c.models.contains(m)))
        };
        self.catalog_names(platform).into_iter().filter(runs).collect()
    }

    /// Asks `node` to admit lease `id` and boot its device (`POST /node/v1/leases/{id}/boot`).
    /// A node that takes no connection refuses like a full one. When the request went out but no
    /// answer came back, the lease may exist or may still come: it ends unbilled, or an ended row
    /// takes its id first so its admission fails ([`crate::store::Store::end_unanswered_boot`]).
    /// A home node whose boot then finds the lease ended deletes the device.
    async fn admit_on(
        &self,
        node: &NodeRow,
        id: String,
        user: &User,
        platform: Platform,
        model: &str,
    ) -> Result<LeaseView> {
        let req = BootRequest { user_id: user.id, platform, model: model.to_string() };
        let path = format!("/node/v1/leases/{id}/boot");
        match self.peers.post::<_, LeaseView>(&self.config, node, &path, &req, boot_wait(node, platform)).await {
            Ok(answer) => answer.into_result(),
            Err(PeerError { sent: false, error }) => Err(anyhow!(NodeRefused(format!("{error:#}")))),
            Err(PeerError { sent: true, error }) => {
                let ended = self.store.end_unanswered_boot(&id, user.id, platform, model, &node.id, now());
                if let Err(e) = ended.await {
                    tracing::warn!(lease = %id, "ending a lease whose boot got no answer: {e:#}");
                }
                Err(error.context(format!(
                    "node {} did not answer the boot of lease {id}; it is ended, not billed",
                    node.id
                )))
            }
        }
    }

    /// The home node of the caller's lease `lease_id` (or of their only lease), resolved with the
    /// owner check. A single host is always the home node.
    pub(crate) async fn home_of(&self, user: &User, lease_id: Option<&str>) -> Result<Home> {
        if !self.in_cluster() {
            return Ok(Home::Here);
        }
        let lease = self.resolve(user, lease_id, true).await?;
        self.home_of_lease(lease).await
    }

    async fn home_of_lease(&self, lease: Lease) -> Result<Home> {
        if lease.node_id == self.config.node().node_id {
            return Ok(Home::Here);
        }
        let node = self.store.nodes().await?.into_iter().find(|n| n.id == lease.node_id).with_context(|| {
            format!("lease {} runs on node {:?}, which is not in the cluster", lease.id, lease.node_id)
        })?;
        Ok(Home::Peer { lease, node })
    }

    /// Runs `op` on `lease` on its home node `node`, for `user` (`POST /node/v1/leases/{id}/call`).
    pub(crate) async fn on_peer<T: DeserializeOwned>(
        &self,
        node: &NodeRow,
        lease: &Lease,
        user: &User,
        op: LeaseOp,
    ) -> Result<T> {
        let path = format!("/node/v1/leases/{}/call", lease.id);
        // No request outlives its lease, which ends at its maximum length at the latest.
        let timeout = Duration::from_secs(user.quota.max_lease_minutes.max(1) as u64 * 60 + 60);
        let call = LeaseCall { user_id: user.id, op };
        match self.peers.post::<_, T>(&self.config, node, &path, &call, timeout).await {
            Ok(answer) => answer.into_result(),
            Err(PeerError { error, .. }) => Err(error),
        }
    }

    /// A peer's `POST /node/v1/leases/{id}/boot`: admits lease `id` here and boots it, as
    /// `acquire_device` on this node would.
    pub(crate) async fn boot_for_peer(&self, id: String, req: BootRequest) -> Result<LeaseView> {
        let user = self.store.user_by_id(req.user_id).await?.context("user no longer exists")?;
        self.admit_here(id, &user, req.platform, Some(req.model)).await
    }

    /// A peer's `POST /node/v1/leases/{id}/call`: reads the user again and runs `call` here with
    /// today's code and checks. Only a lease of this node: its device and runtime are here.
    pub(crate) async fn call_for_peer(self: &Arc<Self>, lease_id: &str, call: LeaseCall) -> Result<serde_json::Value> {
        let user = self.store.user_by_id(call.user_id).await?.context("user no longer exists")?;
        if user.disabled {
            bail!("user {:?} is disabled", user.name);
        }
        let me = &self.config.node().node_id;
        match self.store.lease(lease_id).await? {
            Some(lease) if lease.node_id == *me => {}
            Some(lease) => bail!("lease {lease_id} runs on node {:?}, not on {me:?}", lease.node_id),
            None => bail!("no active lease {lease_id:?}"),
        }
        Ok(match call.op {
            LeaseOp::Tool { mut call } => {
                *call.lease_id() = Some(lease_id.to_string());
                serde_json::to_value(SeijiMcp::new(self.clone(), Default::default()).run_here(&user, *call).await)?
            }
            LeaseOp::Viewer { control } => {
                serde_json::to_value(self.create_viewer(&user, Some(lease_id), control).await?)?
            }
            LeaseOp::AdminViewer { control } => {
                serde_json::to_value(self.create_admin_viewer(&user, lease_id, control).await?)?
            }
            LeaseOp::Screenshot => {
                let jpeg = self.screenshot(&user, Some(lease_id)).await?;
                base64::engine::general_purpose::STANDARD.encode(jpeg).into()
            }
        })
    }

    /// `POST /v1/leases/{id}/viewer`: the link comes from the home node, on its `publicUrl`.
    pub async fn viewer_link(&self, user: &User, lease_id: &str, control: bool) -> Result<ViewerLink> {
        match self.home_of(user, Some(lease_id)).await? {
            Home::Here => self.create_viewer(user, Some(lease_id), control).await,
            Home::Peer { lease, node } => self.on_peer(&node, &lease, user, LeaseOp::Viewer { control }).await,
        }
    }

    /// `POST /v1/admin/leases/{id}/viewer`: an admin's link to any lease, from its home node. The
    /// admin check comes before the lookup, which skips the owner check.
    pub async fn admin_viewer_link(&self, admin: &User, lease_id: &str, control: bool) -> Result<ViewerLink> {
        if self.in_cluster() {
            let admin = self.fresh_user(admin).await?;
            if !self.config.admin_users.contains(&admin.name) {
                bail!("admin access required");
            }
            let (_, lease) = self.admin_lease(lease_id).await?;
            if let Home::Peer { lease, node } = self.home_of_lease(lease).await? {
                return self.on_peer(&node, &lease, &admin, LeaseOp::AdminViewer { control }).await;
            }
        }
        self.create_admin_viewer(admin, lease_id, control).await
    }

    /// `GET /v1/leases/{id}/screenshot.jpg`, taken on the home node.
    pub async fn lease_screenshot(&self, user: &User, lease_id: &str) -> Result<Vec<u8>> {
        match self.home_of(user, Some(lease_id)).await? {
            Home::Here => self.screenshot(user, Some(lease_id)).await,
            Home::Peer { lease, node } => {
                let jpeg: String = self.on_peer(&node, &lease, user, LeaseOp::Screenshot).await?;
                base64::engine::general_purpose::STANDARD.decode(jpeg).context("reading the home node's screenshot")
            }
        }
    }

    /// Where `GET /v1/leases/{id}/forward` must go: `None` when the lease runs here, else the
    /// same path on its home node's `publicUrl`, and the home node's id.
    pub async fn forward_elsewhere(&self, user: &User, lease_id: &str) -> Result<Option<(String, String)>> {
        let Home::Peer { lease, node } = self.home_of(user, Some(lease_id)).await? else { return Ok(None) };
        let base = node.public_url.trim_end_matches('/');
        if base.is_empty() || base == self.config.node_public_url().trim_end_matches('/') {
            bail!("lease {} runs on node {}, which has no publicUrl of its own (cluster.publicUrl)", lease.id, node.id);
        }
        Ok(Some((format!("{base}/v1/leases/{}/forward", lease.id), node.id)))
    }

    /// `list_device_models`: per platform, the catalog models that at least one live node runs,
    /// the capacity and leases of those nodes, and each model's free slots across them. A single
    /// host shows itself.
    pub async fn models(&self) -> Result<Vec<ModelsView>> {
        let active = self.store.active_leases().await?;
        let nodes: Vec<(String, BTreeMap<String, PlatformCaps>)> = if self.in_cluster() {
            self.live_nodes().await?.into_iter().map(|n| (n.id, n.capabilities.platforms)).collect()
        } else {
            let platforms = [Platform::Ios, Platform::Android]
                .into_iter()
                .filter(|p| self.config.capacity(*p) > 0)
                .map(|p| (p.as_str().to_string(), self.platform_caps(p)))
                .collect();
            vec![(self.config.node().node_id.clone(), platforms)]
        };
        Ok([Platform::Ios, Platform::Android]
            .into_iter()
            .filter_map(|p| {
                let here: Vec<(&str, &PlatformCaps)> = nodes
                    .iter()
                    .filter_map(|(id, platforms)| Some((id.as_str(), platforms.get(p.as_str())?)))
                    .filter(|(_, c)| c.capacity > 0)
                    .collect();
                if here.is_empty() {
                    return None;
                }
                let models: Vec<String> = self
                    .catalog_names(p)
                    .into_iter()
                    .filter(|m| here.iter().any(|(_, c)| c.models.contains(m)))
                    .collect();
                let free_slots = models
                    .iter()
                    .map(|m| {
                        let free = here
                            .iter()
                            .filter(|(_, c)| c.models.contains(m))
                            .map(|(id, c)| (c.capacity - in_use(&active, id, p)).max(0))
                            .sum();
                        (m.clone(), free)
                    })
                    .collect();
                let default_model = self.default_model(p, here.iter().map(|(_, c)| *c)).filter(|d| models.contains(d));
                Some(ModelsView {
                    platform: p,
                    default_model,
                    capacity: here.iter().map(|(_, c)| c.capacity).sum(),
                    in_use: here.iter().map(|(id, _)| in_use(&active, id, p)).sum(),
                    models,
                    free_slots,
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_boot_is_waited_for_as_long_as_the_home_node_boots_plus_a_margin() {
        let caps = |ios_seconds| {
            let mut c = crate::cluster::Capabilities::default();
            c.platforms.insert("ios".into(), PlatformCaps { boot_timeout_seconds: ios_seconds, ..Default::default() });
            c
        };
        let node = |ios_seconds| NodeRow {
            id: "mac-b".into(),
            advertise: vec![],
            public_url: String::new(),
            capabilities: caps(ios_seconds),
            commit: String::new(),
            state: ACTIVE.into(),
            heartbeat_at: 0,
            started_at: 0,
            heartbeat_age: 0,
        };
        assert_eq!(boot_wait(&node(1800), Platform::Ios), Duration::from_secs(1800) + BOOT_MARGIN);
        assert_eq!(boot_wait(&node(180), Platform::Ios), Duration::from_secs(180) + BOOT_MARGIN);
        assert_eq!(boot_wait(&node(180), Platform::Android), BOOT_MARGIN);
    }
}
