//! This node in the cluster: the model catalog, the models this host offers, the node's
//! capabilities and the heartbeat that writes them to the `nodes` table.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::future::{BoxFuture, OptionFuture};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::config::{AndroidModel, Config, IosModel, Platform, Role};
use crate::pool::Pool;
use crate::store::{Store, now};

/// A node's state in `nodes.state`.
pub const ACTIVE: &str = "active";
pub const DRAINING: &str = "draining";
/// No heartbeat for `cluster.workerLostSeconds`: another node marked it, and ended its leases.
pub const LOST: &str = "lost";
/// Enrolled with a token that needs approval: takes no lease until `seiji cluster approve`.
pub const PENDING: &str = "pending";
/// Removed with `seiji cluster remove`: its certificates are revoked; it takes no lease.
pub const REMOVED: &str = "removed";

/// What a catalog model is on its platform.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelSpec {
    Ios(IosModel),
    Android(AndroidModel),
}

impl ModelSpec {
    pub fn platform(&self) -> Platform {
        match self {
            ModelSpec::Ios(_) => Platform::Ios,
            ModelSpec::Android(_) => Platform::Android,
        }
    }

    /// The `models.spec` JSON: `{"deviceType", "runtime"}` or `{"avd"}`.
    pub fn to_json(&self) -> String {
        match self {
            ModelSpec::Ios(m) => serde_json::to_string(m),
            ModelSpec::Android(m) => serde_json::to_string(m),
        }
        .expect("a model spec serializes")
    }

    pub fn from_json(platform: Platform, spec: &str) -> Result<Self> {
        Ok(match platform {
            Platform::Ios => ModelSpec::Ios(serde_json::from_str(spec).context("an iOS model spec")?),
            Platform::Android => ModelSpec::Android(serde_json::from_str(spec).context("an Android model spec")?),
        })
    }

    /// The spec for people: device type and runtime, or the AVD.
    pub fn describe(&self) -> String {
        match self {
            ModelSpec::Ios(m) => format!("{} {}", m.device_type, m.runtime),
            ModelSpec::Android(m) => format!("avd {}", m.avd),
        }
    }
}

/// One row of the model catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct CatalogModel {
    pub name: String,
    pub spec: ModelSpec,
}

/// The models of the config's `ios.models` and `android.models`: the catalog of a single host,
/// and what fills an empty catalog.
pub fn config_catalog(config: &Config) -> Vec<CatalogModel> {
    let ios = config.ios.iter().flat_map(|c| &c.models).map(|(name, m)| (name, ModelSpec::Ios(m.clone())));
    let android = config.android.iter().flat_map(|c| &c.models).map(|(name, m)| (name, ModelSpec::Android(m.clone())));
    ios.chain(android).map(|(name, spec)| CatalogModel { name: name.clone(), spec }).collect()
}

/// Facts about the host, read once at start.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostFacts {
    /// e.g. `macos 26.2`, `ubuntu 24.04`.
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xcode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub axe: Option<String>,
    pub arch: String,
}

/// What a node publishes in `nodes.capabilities` at every heartbeat.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub role: Role,
    /// By platform name; only the platforms this node runs.
    pub platforms: BTreeMap<String, PlatformCaps>,
    pub host: HostFacts,
    pub labels: BTreeMap<String, String>,
    pub isolation: String,
    pub viewer: ViewerCaps,
    /// This node holds the enrollment CA: it enrolls nodes and renews their certificates.
    pub enrollment: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PlatformCaps {
    pub capacity: i64,
    /// The catalog models this host runs.
    pub models: Vec<String>,
    /// The node's `defaultModel` for the platform, when the node offers it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// The node's `bootTimeoutSeconds` for the platform: how long its boot may take. A node that
    /// asks it for a boot waits that long, plus a margin.
    pub boot_timeout_seconds: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewerCaps {
    pub webrtc: bool,
}

/// What a heartbeat writes to the node's row.
pub struct Beat {
    pub id: String,
    pub advertise: Vec<String>,
    pub public_url: String,
    pub capabilities: Capabilities,
    pub commit: String,
    pub started_at: i64,
}

/// A row of `nodes`.
#[derive(Debug, Clone)]
pub struct NodeRow {
    pub id: String,
    pub advertise: Vec<String>,
    pub public_url: String,
    pub capabilities: Capabilities,
    pub commit: String,
    /// `active`, `draining`, `pending`, `removed` or `lost`.
    pub state: String,
    pub heartbeat_at: i64,
    pub started_at: i64,
    /// Seconds since the last heartbeat, by the database clock.
    pub heartbeat_age: i64,
}

/// The catalog as this node last read it, and which of its models the host runs.
#[derive(Default)]
pub(crate) struct Offered {
    catalog: Vec<CatalogModel>,
    runnable: HashSet<String>,
    probed: bool,
}

impl Pool {
    /// Reads the catalog and, when it changed since the last read, asks the host which of its
    /// models it runs. Only platforms with capacity on this node are asked about.
    pub async fn refresh_catalog(&self) -> Result<()> {
        let catalog = self.store.models().await?;
        {
            let offered = self.offered.lock().expect("offered mutex");
            if offered.probed && offered.catalog == catalog {
                return Ok(());
            }
        }
        let here: Vec<CatalogModel> =
            catalog.iter().filter(|m| self.config.capacity(m.spec.platform()) > 0).cloned().collect();
        let runnable: HashSet<String> = if here.is_empty() {
            HashSet::new()
        } else {
            let names: HashSet<&str> = here.iter().map(|m| m.name.as_str()).collect();
            self.devices.runnable_models(&here).await.into_iter().filter(|n| names.contains(n.as_str())).collect()
        };
        let mut offered: Vec<&str> = runnable.iter().map(String::as_str).collect();
        offered.sort_unstable();
        let missing: Vec<&str> = here.iter().map(|m| m.name.as_str()).filter(|n| !runnable.contains(*n)).collect();
        tracing::info!(?offered, ?missing, "catalog models this host runs");
        *self.offered.lock().expect("offered mutex") = Offered { catalog, runnable, probed: true };
        Ok(())
    }

    /// The catalog models of `platform` that this node offers, by name.
    pub fn offered(&self, platform: Platform) -> Vec<String> {
        let offered = self.offered.lock().expect("offered mutex");
        offered
            .catalog
            .iter()
            .filter(|m| m.spec.platform() == platform && offered.runnable.contains(&m.name))
            .map(|m| m.name.clone())
            .collect()
    }

    /// The catalog models of `platform`, by name, whichever node runs them.
    pub(crate) fn catalog_names(&self, platform: Platform) -> Vec<String> {
        let offered = self.offered.lock().expect("offered mutex");
        offered.catalog.iter().filter(|m| m.spec.platform() == platform).map(|m| m.name.clone()).collect()
    }

    /// What this node publishes for `platform`: its capacity, the models it offers, its default
    /// model when it offers it, and its boot timeout.
    pub(crate) fn platform_caps(&self, platform: Platform) -> PlatformCaps {
        let models = self.offered(platform);
        let default_model =
            self.config.default_model(platform).filter(|d| models.iter().any(|m| m == d)).map(String::from);
        let boot_timeout_seconds = self.config.boot_timeout_seconds(platform);
        PlatformCaps { capacity: self.config.capacity(platform), models, default_model, boot_timeout_seconds }
    }

    /// `name`'s catalog spec, and whether this node offers it.
    pub(crate) fn catalog_model(&self, name: &str) -> Option<(ModelSpec, bool)> {
        let offered = self.offered.lock().expect("offered mutex");
        let m = offered.catalog.iter().find(|m| m.name == name)?;
        Some((m.spec.clone(), offered.runnable.contains(name)))
    }

    /// `name`'s iOS spec, for device info in runs, recordings and the viewer.
    pub(crate) fn ios_model(&self, name: &str) -> Option<IosModel> {
        match self.catalog_model(name)?.0 {
            ModelSpec::Ios(m) => Some(m),
            ModelSpec::Android(_) => None,
        }
    }

    fn capabilities(&self, host: &HostFacts) -> Capabilities {
        let node = self.config.node();
        Capabilities {
            role: node.role,
            platforms: [Platform::Ios, Platform::Android]
                .into_iter()
                .filter(|p| self.config.capacity(*p) > 0)
                .map(|p| (p.as_str().to_string(), self.platform_caps(p)))
                .collect(),
            host: host.clone(),
            labels: node.labels.clone(),
            isolation: self.config.isolation.mode.as_str().to_string(),
            viewer: ViewerCaps { webrtc: self.config.viewer.webrtc.enabled },
            enrollment: node.enrollment.is_some(),
        }
    }

    async fn beat(&self, host: &HostFacts, started_at: i64) -> Result<()> {
        let node = self.config.node();
        self.store
            .heartbeat(&Beat {
                id: node.node_id.clone(),
                advertise: node.advertise.clone(),
                public_url: self.config.node_public_url().to_string(),
                capabilities: self.capabilities(host),
                commit: self.commit.clone(),
                started_at,
            })
            .await
    }

    /// The lost-node job, which every node of a cluster runs every 15 s: marks `lost` the nodes
    /// whose heartbeat is older than `cluster.workerLostSeconds` by the database clock, then ends
    /// every active lease of a lost node as `worker_lost`, billed up to its last written
    /// activity. Both steps are conditional writes, so nodes that run it at once mark each node
    /// and end each lease once. The home node deletes the devices when it is back
    /// ([`Pool::sweep_ended`]). Returns how many leases this call ended.
    pub async fn end_lost_nodes(&self) -> Result<usize> {
        let lost_after = self.config.node().worker_lost_seconds;
        for node in self.store.mark_lost_nodes(lost_after as i64).await? {
            tracing::warn!(node = %node, "node lost: no heartbeat for {lost_after}s");
        }
        let mut ended = 0;
        for lease in self.store.active_leases_of_lost_nodes().await? {
            let at = lease.last_activity_at.max(lease.started_at);
            if self.store.end_lease(&lease.id, "worker_lost", at, true).await? {
                tracing::warn!(lease = %lease.id, node = %lease.node_id, "lease ended: its node is lost");
                ended += 1;
            }
        }
        Ok(ended)
    }

    /// After a heartbeat that the store took: a node that the cluster marked `lost`, or that
    /// fenced itself, gives up its leases as `worker_lost`, deletes the devices of leases that
    /// ended elsewhere, and becomes `active` again, unless an operator gave it another state.
    async fn rejoin_if_lost(&self) -> Result<()> {
        let me = &self.config.node().node_id;
        let lost = self.store.node_state(me).await?.as_deref() == Some(LOST);
        if !lost && !self.fenced() {
            return Ok(());
        }
        let ended = self.end_own_leases_lost().await?;
        let deleted = self.sweep_ended().await?;
        let active = lost && self.store.rejoin(me).await?;
        self.unfence();
        tracing::warn!(ended, deleted, active, "back in touch with the store: this node's earlier leases are lost");
        Ok(())
    }
}

/// Puts the config's `ios.models` and `android.models` into the catalog. On a single host (no
/// `cluster` section) the config stays the source: its models are written at every start, and
/// replace the catalog's models of the same names; other catalog models stay. In a cluster the
/// config only fills an empty catalog, and `seiji cluster models` edits it after that.
pub async fn fill_catalog(config: &Config, store: &Store) -> Result<()> {
    let models = config_catalog(config);
    if config.cluster.is_none() {
        store.set_models(&models).await
    } else {
        if store.seed_models(&models).await? {
            tracing::info!("model catalog filled from ios.models and android.models");
        }
        Ok(())
    }
}

/// Fills the catalog from the config ([`fill_catalog`]), finds the catalog models this host runs,
/// writes the node's first heartbeat, then beats every `cluster.heartbeatSeconds` until
/// `shutdown`. Each beat reads the catalog again, so a catalog change reaches the node within one
/// beat. In a cluster, a good beat rejoins a lost or fenced node ([`Pool::rejoin_if_lost`]), and
/// the node fences itself ([`Pool::fence`]) one heartbeat before the others can count it lost:
/// `workerLostSeconds - heartbeatSeconds` after it sent the last beat that the store took, also
/// while a beat still hangs.
pub async fn start(pool: &Arc<Pool>, shutdown: CancellationToken) -> Result<()> {
    fill_catalog(&pool.config, &pool.store).await?;
    pool.refresh_catalog().await.context("reading the model catalog")?;
    let host = pool.devices.host_facts().await;
    let started_at = now();
    let sent = Instant::now();
    pool.beat(&host, started_at).await.context("writing the node's first heartbeat")?;
    let in_cluster = pool.config.cluster.is_some();
    if in_cluster && let Err(e) = pool.rejoin_if_lost().await {
        tracing::warn!("rejoining the cluster: {e:#}");
    }
    let node = pool.config.node();
    let fence_after = Duration::from_secs(node.worker_lost_seconds.saturating_sub(node.heartbeat_seconds));
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(pool.config.node().heartbeat_seconds));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        tick.tick().await;
        // When the last beat that the store took was sent: its `heartbeat_at` is not older.
        let mut written = sent;
        // The beat in flight, which yields when it was sent and whether the store took it.
        let mut beat: Option<BoxFuture<'static, (Instant, bool)>> = None;
        loop {
            tokio::select! {
                _ = tick.tick(), if beat.is_none() => {
                    let (pool, host) = (pool.clone(), host.clone());
                    beat = Some(Box::pin(async move {
                        if let Err(e) = pool.refresh_catalog().await {
                            tracing::warn!("reading the model catalog: {e:#}");
                        }
                        let sent = Instant::now();
                        if let Err(e) = pool.beat(&host, started_at).await {
                            tracing::warn!("heartbeat: {e:#}");
                            return (sent, false);
                        }
                        if in_cluster && let Err(e) = pool.rejoin_if_lost().await {
                            tracing::warn!("rejoining the cluster: {e:#}");
                        }
                        (sent, true)
                    }));
                }
                Some((sent, took)) = OptionFuture::from(beat.as_mut()), if beat.is_some() => {
                    beat = None;
                    if took {
                        written = written.max(sent);
                    }
                }
                _ = tokio::time::sleep_until((written + fence_after).into()), if in_cluster && !pool.fenced() => {
                    pool.fence();
                }
                _ = shutdown.cancelled() => return,
            }
        }
    });
    Ok(())
}

/// Runs the lost-node job ([`Pool::end_lost_nodes`]), the sweep of leases that ended elsewhere
/// ([`Pool::sweep_ended`]) and the rollout job ([`Pool::rollout_job`]) every 15 s until
/// `shutdown`, on a node of a cluster.
pub fn spawn_jobs(pool: &Arc<Pool>, shutdown: CancellationToken) {
    if pool.config.cluster.is_none() {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(crate::pool::REAP_INTERVAL);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Err(e) = pool.end_lost_nodes().await {
                        tracing::warn!("lost nodes: {e:#}");
                    }
                    if let Err(e) = pool.sweep_ended().await {
                        tracing::warn!("devices of leases that ended elsewhere: {e:#}");
                    }
                    if let Err(e) = pool.rollout_job().await {
                        tracing::warn!("rollout: {e:#}");
                    }
                }
                _ = shutdown.cancelled() => return,
            }
        }
    });
}
