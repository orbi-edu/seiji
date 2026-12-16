//! The admin operations behind both `seiji user|usage|cluster` on the store's host and the
//! `/v1/admin/…` routes that the same commands call with `--remote`: one implementation, so the
//! checks and the messages are the same either way. Each listing is a type the CLI prints from,
//! whether it reads the store or the admin API.

use std::collections::BTreeMap;

use anyhow::Context;
use serde::{Deserialize, Deserializer, Serialize};

use crate::cluster::{ACTIVE, CatalogModel, DRAINING, ModelSpec};
use crate::config::{AndroidModel, Config, IosModel, IsolationMode, Platform, Quota, Role};
use crate::rollout::{ABORTED, PAUSED, RUNNING, Rollout, WAITING_APPROVAL};
use crate::store::{
    JoinToken, Store, User, failed_check, join_token_id, join_token_id_of, month_label, month_window, now, parse_month,
};

/// Why an admin operation did not happen; the admin API answers it with the status it names.
#[derive(Debug)]
pub enum AdminError {
    /// `400`: the request is not valid.
    Invalid(String),
    /// `404`: no such user, node or model.
    NotFound(String),
    /// `409`: the store's state refuses it (seats taken, devices held, name in use).
    Conflict(String),
    /// `500`: the store failed.
    Failed(anyhow::Error),
}

impl std::fmt::Display for AdminError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdminError::Invalid(m) | AdminError::NotFound(m) | AdminError::Conflict(m) => f.write_str(m),
            AdminError::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for AdminError {}

impl From<anyhow::Error> for AdminError {
    fn from(e: anyhow::Error) -> Self {
        AdminError::Failed(e)
    }
}

type Result<T, E = AdminError> = std::result::Result<T, E>;

/// A finished change, as the CLI prints it.
#[derive(Serialize, Deserialize)]
pub struct Done {
    pub message: String,
}

fn done(message: impl Into<String>) -> Result<Done> {
    Ok(Done { message: message.into() })
}

/// A token, shown once: the answer to `user add` and `user rotate-token`.
#[derive(Serialize, Deserialize)]
pub struct NewToken {
    pub user: String,
    pub token: String,
}

/// A store write refused for `name`: `404` when the user does not exist (any more), else the
/// store's error. Reads the store again only to say which.
async fn user_error(store: &Store, name: &str, e: anyhow::Error) -> AdminError {
    match store.user_by_name(name).await {
        Ok(None) => AdminError::NotFound(format!("{e:#}")),
        _ => AdminError::Failed(e),
    }
}

// ---- users ----

/// A change to a user's quota: an absent field keeps its value. `max_builds: null` makes the
/// user follow `maxBuildsPerUser`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaChange {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_unlimited: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lease_minutes: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<i64>,
    #[serde(default, deserialize_with = "present", skip_serializing_if = "Option::is_none")]
    pub max_builds: Option<Option<i64>>,
}

/// `Some` for a field that is there, `null` included.
fn present<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(d).map(Some)
}

impl QuotaChange {
    pub fn apply(&self, base: Quota) -> Result<Quota> {
        let q = Quota {
            monthly_minutes: self.monthly_minutes.unwrap_or(base.monthly_minutes),
            monthly_unlimited: self.monthly_unlimited.unwrap_or(base.monthly_unlimited),
            max_concurrent: self.max_concurrent.unwrap_or(base.max_concurrent),
            max_lease_minutes: self.max_lease_minutes.unwrap_or(base.max_lease_minutes),
            idle_minutes: self.idle_minutes.unwrap_or(base.idle_minutes),
            max_builds: self.max_builds.unwrap_or(base.max_builds),
        };
        if !q.is_valid() {
            return Err(AdminError::Invalid("quotas must be positive (monthly-minutes may be 0)".into()));
        }
        Ok(q)
    }
}

pub fn valid_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 32
        || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(AdminError::Invalid("user names must be 1-32 chars of [a-z0-9-]".into()));
    }
    Ok(())
}

pub fn os_user_for(config: &Config, name: &str) -> String {
    format!("{}{name}", config.isolation.user_prefix)
}

/// A user with quotas, usage this month and devices held.
#[derive(Serialize, Deserialize)]
pub struct UserEntry {
    pub id: i64,
    pub name: String,
    /// The tenant account (`os_user` isolation only).
    pub os_user: Option<String>,
    pub disabled: bool,
    pub is_admin: bool,
    pub monthly_minutes: i64,
    pub monthly_unlimited: bool,
    pub max_concurrent: i64,
    pub max_lease_minutes: i64,
    pub idle_minutes: i64,
    /// The user's own build limit; `None` (JSON null) follows `maxBuildsPerUser`.
    pub max_builds: Option<i64>,
    pub used_minutes: f64,
    pub active_devices: usize,
}

impl UserEntry {
    pub fn new(config: &Config, user: &User, used_seconds: i64, active_devices: usize) -> Self {
        UserEntry {
            id: user.id,
            name: user.name.clone(),
            os_user: user.os_user.clone(),
            disabled: user.disabled,
            is_admin: config.admin_users.contains(&user.name),
            monthly_minutes: user.quota.monthly_minutes,
            monthly_unlimited: user.quota.monthly_unlimited,
            max_concurrent: user.quota.max_concurrent,
            max_lease_minutes: user.quota.max_lease_minutes,
            idle_minutes: user.quota.idle_minutes,
            max_builds: user.quota.max_builds,
            used_minutes: (used_seconds as f64 / 60.0 * 10.0).round() / 10.0,
            active_devices,
        }
    }
}

/// Devices per platform.
#[derive(Serialize, Deserialize)]
pub struct PlatformCounts {
    pub ios: i64,
    pub android: i64,
}

/// Every user, and the host's capacity, seats and default build limit.
#[derive(Serialize, Deserialize)]
pub struct Users {
    pub users: Vec<UserEntry>,
    pub capacity: PlatformCounts,
    pub in_use: PlatformCounts,
    pub max_builds_per_user: i64,
    pub seats: i64,
}

pub async fn users(config: &Config, store: &Store) -> Result<Users> {
    let users = store.users().await?;
    let active = store.active_leases().await?;
    let t = now();
    let (from, to) = month_window(t);
    let mut entries = Vec::with_capacity(users.len());
    for u in &users {
        let used_seconds = store.used_seconds(u.id, from, to, t).await?;
        let active_devices = active.iter().filter(|l| l.user_id == u.id).count();
        entries.push(UserEntry::new(config, u, used_seconds, active_devices));
    }
    let in_use = |p: Platform| active.iter().filter(|l| l.platform == p).count() as i64;
    Ok(Users {
        users: entries,
        capacity: PlatformCounts { ios: config.capacity.ios, android: config.capacity.android },
        in_use: PlatformCounts { ios: in_use(Platform::Ios), android: in_use(Platform::Android) },
        max_builds_per_user: config.max_builds_per_user,
        seats: config.seats,
    })
}

/// Adds a user with the default quota changed by `quota`; the token is shown once.
pub async fn add_user(config: &Config, store: &Store, name: &str, quota: &QuotaChange) -> Result<NewToken> {
    valid_name(name)?;
    let quota = quota.apply(config.default_quota)?;
    let os_user = match config.isolation.mode {
        IsolationMode::OsUser => {
            let os_user = os_user_for(config, name);
            if let Err(e) = crate::tenant::validate_tenant(&os_user) {
                return Err(AdminError::Conflict(format!("run `sudo seiji tenant provision {name}` first: {e:#}")));
            }
            Some(os_user)
        }
        IsolationMode::Shared => None,
    };
    match store.add_user(name, os_user.as_deref(), quota, config.seats).await {
        Ok((user, token)) => Ok(NewToken { user: user.name, token }),
        Err(e) => {
            // Refused for a full house or a name in use; anything else is the store failing.
            let taken = store.user_by_name(name).await.is_ok_and(|u| u.is_some());
            let full = store.users().await.is_ok_and(|u| u.len() as i64 >= config.seats);
            Err(if taken || full { AdminError::Conflict(format!("{e:#}")) } else { AdminError::Failed(e) })
        }
    }
}

pub async fn set_quota(store: &Store, name: &str, quota: &QuotaChange) -> Result<Done> {
    let user = store.user_by_name(name).await?.ok_or_else(|| AdminError::NotFound(format!("no user {name:?}")))?;
    if let Err(e) = store.set_quota(name, quota.apply(user.quota)?).await {
        return Err(user_error(store, name, e).await);
    }
    done(format!("updated {name}"))
}

pub async fn set_disabled(store: &Store, name: &str, disabled: bool) -> Result<Done> {
    if let Err(e) = store.set_disabled(name, disabled).await {
        return Err(user_error(store, name, e).await);
    }
    if disabled {
        done(format!("disabled {name}; held devices are released within {}s", crate::pool::REAP_INTERVAL.as_secs()))
    } else {
        done(format!("enabled {name}"))
    }
}

pub async fn rotate_token(store: &Store, name: &str) -> Result<NewToken> {
    match store.rotate_token(name).await {
        Ok(token) => Ok(NewToken { user: name.to_string(), token }),
        Err(e) => Err(user_error(store, name, e).await),
    }
}

/// Removes a user, its history and its builds and runs on this host.
pub async fn remove_user(config: &Config, store: &Store, name: &str) -> Result<Done> {
    let id = match store.remove_user(name).await {
        Ok(id) => id,
        Err(e) => {
            let held = match store.user_by_name(name).await {
                Ok(None) => return Err(AdminError::NotFound(format!("{e:#}"))),
                Ok(Some(user)) => store.active_leases().await.is_ok_and(|a| a.iter().any(|l| l.user_id == user.id)),
                Err(_) => false,
            };
            return Err(if held { AdminError::Conflict(format!("{e:#}")) } else { AdminError::Failed(e) });
        }
    };
    for kind in ["apps", "runs"] {
        let dir = config.data_dir.join(kind).join(id.to_string());
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir).await.with_context(|| format!("deleting {}", dir.display()))?;
        }
    }
    done(format!("removed {name} (its tenant account, if any, is left in place)"))
}

// ---- usage ----

/// One user's device-minutes in a month.
#[derive(Serialize, Deserialize)]
pub struct UsageEntry {
    pub user: String,
    pub used_seconds: i64,
    pub leases: i64,
    pub monthly_minutes: i64,
    pub monthly_unlimited: bool,
}

/// Device-minutes per user for a month (`YYYY-MM`, UTC), and the price of a device-hour.
#[derive(Serialize, Deserialize)]
pub struct Usage {
    pub month: String,
    pub users: Vec<UsageEntry>,
    pub cost_per_device_hour_usd: Option<f64>,
}

/// The month `month` (`YYYY-MM`), or the current one.
pub async fn usage(config: &Config, store: &Store, month: Option<&str>) -> Result<Usage> {
    let t = now();
    let (from, to) = match month {
        Some(m) => parse_month(m).map_err(|e| AdminError::Invalid(format!("{e:#}")))?,
        None => month_window(t),
    };
    let users = store
        .usage(from, to, t)
        .await?
        .into_iter()
        .map(|r| UsageEntry {
            user: r.user.name,
            used_seconds: r.used_seconds,
            leases: r.leases,
            monthly_minutes: r.user.quota.monthly_minutes,
            monthly_unlimited: r.user.quota.monthly_unlimited,
        })
        .collect();
    Ok(Usage { month: month_label(from), users, cost_per_device_hour_usd: config.cost_per_device_hour_usd })
}

// ---- nodes ----

/// One platform a node runs: its capacity, the devices in use and the models it offers.
#[derive(Serialize, Deserialize)]
pub struct NodePlatform {
    pub capacity: i64,
    pub in_use: usize,
    pub models: Vec<String>,
}

/// A node as `seiji cluster nodes` shows it.
#[derive(Serialize, Deserialize)]
pub struct NodeEntry {
    pub id: String,
    pub role: String,
    /// `active`, `draining`, `pending` (waits for `seiji cluster approve`) or `removed`.
    pub state: String,
    pub commit: String,
    /// Seconds since the node's last heartbeat.
    pub heartbeat_age: i64,
    /// By platform name (`ios`, `android`).
    pub platforms: BTreeMap<String, NodePlatform>,
}

#[derive(Serialize, Deserialize)]
pub struct Nodes {
    pub nodes: Vec<NodeEntry>,
}

pub async fn nodes(store: &Store) -> Result<Nodes> {
    let rows = store.nodes().await?;
    let active = store.active_leases().await?;
    let nodes = rows
        .into_iter()
        .map(|n| {
            let platforms = n
                .capabilities
                .platforms
                .iter()
                .map(|(p, c)| {
                    let in_use = active.iter().filter(|l| l.node_id == n.id && l.platform.as_str() == p).count();
                    (p.clone(), NodePlatform { capacity: c.capacity, in_use, models: c.models.clone() })
                })
                .collect();
            NodeEntry {
                role: n.capabilities.role.as_str().to_string(),
                id: n.id,
                state: n.state,
                commit: n.commit,
                heartbeat_age: n.heartbeat_age,
                platforms,
            }
        })
        .collect();
    Ok(Nodes { nodes })
}

/// Drains a node (`draining`: no new leases, its leases run to their end) or undrains it.
pub async fn set_node_state(store: &Store, node: &str, draining: bool) -> Result<Done> {
    let state = if draining { DRAINING } else { ACTIVE };
    if !store.set_node_state(node, state).await? {
        return Err(node_error(store, node, "; only an active or draining node drains and undrains").await);
    }
    if draining {
        done(format!("node {node} is draining: it takes no new leases; its leases run to their end"))
    } else {
        done(format!("node {node} is {state}"))
    }
}

/// A refused change of `node`'s state: `404` without the node, else `409` with its state.
/// Reads the store again only to say which.
async fn node_error(store: &Store, node: &str, wanted: &str) -> AdminError {
    match store.nodes().await {
        Ok(nodes) => match nodes.into_iter().find(|n| n.id == node) {
            None => AdminError::NotFound(format!("no node {node:?}; see `seiji cluster nodes`")),
            Some(n) => AdminError::Conflict(format!("node {node} is {}{wanted}", n.state)),
        },
        Err(e) => AdminError::Failed(e),
    }
}

/// Lets a `pending` node take leases.
pub async fn approve_node(store: &Store, node: &str) -> Result<Done> {
    if !store.approve_node(node).await? {
        return Err(node_error(store, node, ", not pending").await);
    }
    done(format!("node {node} is approved and active: it takes leases from now on"))
}

/// Removes a node: it takes no lease any more, every certificate issued to it goes on the deny
/// list, and when the store is rqlite its Raft node (the same id) leaves the Raft cluster. A
/// node that still holds leases is drained instead, and the removal is refused until they end.
/// The last Raft voter is never removed.
pub async fn remove_node(store: &Store, node: &str) -> Result<Done> {
    let raft = store.raft_nodes().await?;
    let in_raft = raft.as_ref().and_then(|r| r.iter().find(|n| n.id == node));
    if let Some(me) = in_raft
        && me.voter
        && raft.iter().flatten().filter(|n| n.voter).count() == 1
    {
        return Err(AdminError::Conflict(format!(
            "node {node} is the store's last Raft voter; removing it would lose the store"
        )));
    }
    let revoked = match store.remove_node(node, now()).await {
        Ok(revoked) => revoked,
        Err(e) => {
            return Err(match failed_check(&e) {
                Some("node_found") => AdminError::NotFound(format!("no node {node:?}; see `seiji cluster nodes`")),
                Some("node_idle") => {
                    store.set_node_state(node, DRAINING).await?;
                    let held = store.active_leases_on(node).await?.len();
                    AdminError::Conflict(format!(
                        "node {node} holds {held} lease(s); it is draining now: run `seiji cluster remove {node}` again when they end"
                    ))
                }
                _ => AdminError::Failed(e),
            });
        }
    };
    let mut message = format!(
        "node {node} removed: {revoked} certificate(s) revoked; every node refuses them within {}s",
        crate::node_api::DENY_LIST_REFRESH.as_secs()
    );
    if in_raft.is_some() {
        store.remove_raft_node(node).await.context("the node is removed, but not from Raft; run the remove again")?;
        message.push_str("; it left the Raft cluster");
    }
    done(message)
}

// ---- join tokens ----

/// What `seiji cluster token create` asks for. An absent field takes its default.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRequest {
    #[serde(default)]
    pub role: Role,
    /// Join Raft as a voter (default) or as a read-only replica.
    #[serde(default = "yes")]
    pub voter: bool,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// 60 s to 30 days; 1 hour by default.
    #[serde(default = "default_ttl")]
    pub ttl_seconds: i64,
    /// 1 to 100 hosts; 1 by default.
    #[serde(default = "one")]
    pub uses: i64,
    /// The node starts `pending` until `seiji cluster approve`.
    #[serde(default)]
    pub approval_required: bool,
}

fn yes() -> bool {
    true
}
fn default_ttl() -> i64 {
    3600
}
fn one() -> i64 {
    1
}

impl Default for TokenRequest {
    fn default() -> Self {
        TokenRequest {
            role: Role::Device,
            voter: true,
            labels: BTreeMap::new(),
            ttl_seconds: default_ttl(),
            uses: one(),
            approval_required: false,
        }
    }
}

/// A join token as `seiji cluster token list` shows it.
#[derive(Serialize, Deserialize)]
pub struct JoinTokenEntry {
    pub id: String,
    pub role: Role,
    pub voter: bool,
    pub labels: BTreeMap<String, String>,
    pub uses_left: i64,
    pub expires_at: i64,
    pub expired: bool,
    pub approval_required: bool,
    pub created_by: String,
    pub created_at: i64,
}

impl JoinTokenEntry {
    fn new(t: JoinToken, at: i64) -> Self {
        JoinTokenEntry {
            expired: t.expires_at <= at,
            id: t.id,
            role: t.role,
            voter: t.voter,
            labels: t.labels,
            uses_left: t.uses_left,
            expires_at: t.expires_at,
            approval_required: t.approval_required,
            created_by: t.created_by,
            created_at: t.created_at,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct JoinTokens {
    pub tokens: Vec<JoinTokenEntry>,
}

/// A new join token, shown once, and the command that joins a host with it.
#[derive(Serialize, Deserialize)]
pub struct NewJoinToken {
    #[serde(flatten)]
    pub entry: JoinTokenEntry,
    /// `sjn_<id>_<secret>`.
    pub token: String,
    /// `sudo seiji node join <enrollment URL> --control <node id> --ca sha256:<root CA> --token -`:
    /// the command reads the token from stdin, so it is never on a command line.
    pub command: String,
}

/// Makes a join token. The join command names this node's enrollment URL and its root CA's
/// pin, so the node must have `cluster.enrollment`.
pub async fn create_join_token(
    config: &Config,
    store: &Store,
    created_by: &str,
    req: &TokenRequest,
) -> Result<NewJoinToken> {
    if !(60..=30 * 86400).contains(&req.ttl_seconds) {
        return Err(AdminError::Invalid("a join token lives 60 s to 30 days".into()));
    }
    if !(1..=100).contains(&req.uses) {
        return Err(AdminError::Invalid("a join token has 1 to 100 uses".into()));
    }
    if req.labels.keys().any(|k| k.is_empty()) {
        return Err(AdminError::Invalid("a label name must not be empty".into()));
    }
    let node = config.node();
    let (Some(url), Some(api)) = (config.enrollment_url(), node.node_api.as_ref()) else {
        return Err(AdminError::Conflict(
            "this node does not enroll nodes: run it on a control node with cluster.enrollment".into(),
        ));
    };
    let root = std::fs::read_to_string(&api.ca_file).with_context(|| format!("reading {}", api.ca_file.display()))?;
    let pin = crate::ca::pin(&root)?;
    let at = now();
    let row = JoinToken {
        id: join_token_id(),
        role: req.role,
        voter: req.voter,
        labels: req.labels.clone(),
        uses_left: req.uses,
        expires_at: at + req.ttl_seconds,
        approval_required: req.approval_required,
        created_by: created_by.to_string(),
        created_at: at,
    };
    let token = store.create_join_token(&row).await?;
    let command = format!("sudo seiji node join {url} --control {} --ca {pin} --token -", node.node_id);
    Ok(NewJoinToken { entry: JoinTokenEntry::new(row, at), token, command })
}

pub async fn join_tokens(store: &Store) -> Result<JoinTokens> {
    let at = now();
    let tokens = store.join_tokens().await?.into_iter().map(|t| JoinTokenEntry::new(t, at)).collect();
    Ok(JoinTokens { tokens })
}

/// Revokes a join token by its id (or the whole token): no host joins with it any more. Nodes
/// that joined with it stay.
pub async fn revoke_join_token(store: &Store, id: &str) -> Result<Done> {
    let id = join_token_id_of(id);
    if !store.revoke_join_token(id).await? {
        return Err(AdminError::NotFound(format!("no join token {id:?}; see `seiji cluster token list`")));
    }
    done(format!("join token {id} revoked; nodes that joined with it stay"))
}

// ---- models ----

/// A catalog model: iOS has `device_type` and `runtime`, Android has `avd`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avd: Option<String>,
}

impl Model {
    pub fn spec(&self) -> Result<ModelSpec> {
        let platform = Platform::parse(&self.platform).map_err(|e| AdminError::Invalid(format!("{e:#}")))?;
        match (platform, &self.device_type, &self.runtime, &self.avd) {
            (Platform::Ios, Some(device_type), Some(runtime), None) => {
                Ok(ModelSpec::Ios(IosModel { device_type: device_type.clone(), runtime: runtime.clone() }))
            }
            (Platform::Android, None, None, Some(avd)) => Ok(ModelSpec::Android(AndroidModel { avd: avd.clone() })),
            (Platform::Ios, ..) => Err(AdminError::Invalid("an iOS model takes --device-type and --runtime".into())),
            (Platform::Android, ..) => Err(AdminError::Invalid("an Android model takes --avd".into())),
        }
    }

    fn of(spec: &ModelSpec) -> Self {
        let platform = spec.platform().as_str().to_string();
        match spec {
            ModelSpec::Ios(m) => Model {
                platform,
                device_type: Some(m.device_type.clone()),
                runtime: Some(m.runtime.clone()),
                avd: None,
            },
            ModelSpec::Android(m) => Model { platform, avd: Some(m.avd.clone()), ..Model::default() },
        }
    }
}

/// A catalog model with its name.
#[derive(Serialize, Deserialize)]
pub struct ModelEntry {
    pub name: String,
    #[serde(flatten)]
    pub model: Model,
}

#[derive(Serialize, Deserialize)]
pub struct Models {
    pub models: Vec<ModelEntry>,
}

pub async fn models(store: &Store) -> Result<Models> {
    let models = store.models().await?.into_iter().map(|m| ModelEntry { model: Model::of(&m.spec), name: m.name });
    Ok(Models { models: models.collect() })
}

/// Adds a model to the catalog, or changes it.
pub async fn set_model(store: &Store, name: &str, model: &Model) -> Result<Done> {
    if name.is_empty()
        || name.len() > 64
        || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '_'))
    {
        return Err(AdminError::Invalid("model names must be 1-64 chars of [a-z0-9._-]".into()));
    }
    store.set_models(&[CatalogModel { name: name.to_string(), spec: model.spec()? }]).await?;
    done(format!("model {name} set; each node offers it from its next heartbeat if its host runs it"))
}

pub async fn remove_model(store: &Store, name: &str) -> Result<Done> {
    if !store.remove_model(name).await? {
        return Err(AdminError::NotFound(format!("no model {name:?} in the catalog")));
    }
    done(format!("model {name} removed; its leases run to their end"))
}

// ---- rollouts ----

/// Every rollout, the newest first, as `seiji cluster update status` shows them.
#[derive(Serialize, Deserialize)]
pub struct Rollouts {
    pub rollouts: Vec<Rollout>,
}

pub async fn rollouts(store: &Store) -> Result<Rollouts> {
    Ok(Rollouts { rollouts: store.rollouts().await? })
}

/// What `seiji cluster update approve|pause|resume|abort` does to a rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RolloutChange {
    /// `waiting_approval` to `running`.
    Approve,
    /// `running` to `paused`: no node takes a new turn; the node in turn keeps a restart under
    /// way and lets go of a turn it has not restarted for.
    Pause,
    /// `paused` to `running`: the node at the rollout's position takes its turn again.
    Resume,
    /// Any unfinished state to `aborted`: no node updates to it any more.
    Abort,
}

impl RolloutChange {
    pub fn parse(verb: &str) -> Option<Self> {
        Some(match verb {
            "approve" => Self::Approve,
            "pause" => Self::Pause,
            "resume" => Self::Resume,
            "abort" => Self::Abort,
            _ => return None,
        })
    }

    pub fn verb(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::Abort => "abort",
        }
    }
}

/// Changes the state of the rollout of `version`; `by` is the admin who asks.
pub async fn change_rollout(store: &Store, version: &str, change: RolloutChange, by: &str) -> Result<Done> {
    let (from, to, reason, message): (&[&str], _, _, _) = match change {
        RolloutChange::Approve => (&[WAITING_APPROVAL], RUNNING, None, "approved: the first node takes its turn"),
        RolloutChange::Pause => {
            (&[RUNNING], PAUSED, Some(format!("paused by {by}")), "paused: no node takes a new turn")
        }
        RolloutChange::Resume => (&[PAUSED], RUNNING, None, "resumed: the next node takes its turn"),
        RolloutChange::Abort => (
            &[WAITING_APPROVAL, RUNNING, PAUSED],
            ABORTED,
            Some(format!("aborted by {by}")),
            "aborted: no node updates to it any more",
        ),
    };
    if !store.set_rollout_state(version, from, to, reason.as_deref(), now()).await? {
        return Err(match store.rollouts().await?.into_iter().find(|r| r.version == version) {
            None => AdminError::NotFound(format!("no rollout of {version:?}; see `seiji cluster update status`")),
            Some(r) => AdminError::Conflict(format!(
                "the rollout of {version} is {}; {} takes a rollout that is {}",
                r.state,
                change.verb(),
                from.join(" or ")
            )),
        });
    }
    done(format!("rollout of {version} {message}"))
}

// ---- backups ----

/// One backup of the store, as `seiji cluster backup list` shows it.
#[derive(Serialize, Deserialize)]
pub struct BackupEntry {
    pub key: String,
    pub node: String,
    /// `done`, `failed`, `taking` (claimed in the last 30 minutes), or `unfinished`: its node
    /// stopped midway (also the backup's own claim, in a store restored from it).
    pub state: String,
    pub claimed_at: i64,
    pub size: Option<i64>,
    pub sha256: Option<String>,
    pub error: Option<String>,
}

/// The backups, the newest first, and how long they are kept.
#[derive(Serialize, Deserialize)]
pub struct Backups {
    pub backups: Vec<BackupEntry>,
    pub keep_days: i64,
}

pub async fn backups(config: &Config, store: &Store) -> Result<Backups> {
    let t = now();
    let backups = store.backups().await?.into_iter().map(|b| {
        let state = match (&b.done_at, &b.error) {
            (Some(_), _) => "done",
            (None, Some(_)) => "failed",
            _ if t - b.claimed_at <= crate::backup::TAKEOVER_SECONDS => "taking",
            _ => "unfinished",
        };
        BackupEntry {
            key: b.object_key,
            node: b.node_id,
            state: state.to_string(),
            claimed_at: b.claimed_at,
            size: b.size,
            sha256: b.sha256,
            error: b.error,
        }
    });
    Ok(Backups { backups: backups.collect(), keep_days: config.backup.keep_days })
}

const NO_STORAGE: &str = "this node has no storage section: backups go into the bucket of `storage`";

/// Takes a backup of the store at once, into the bucket of `storage` (`seiji cluster backup now`
/// on the store's host).
pub async fn backup_now(
    config: &Config,
    store: &Store,
    storage: Option<&crate::storage::Storage>,
) -> Result<crate::backup::Taken> {
    let storage = storage.ok_or_else(|| AdminError::Conflict(NO_STORAGE.into()))?;
    Ok(crate::backup::take_now(config, store, storage).await?)
}

/// Starts a backup of the store on this node's own task (`POST /v1/admin/backups`).
pub async fn start_backup(pool: &std::sync::Arc<crate::pool::Pool>) -> Result<crate::backup::Started> {
    if pool.storage.is_none() {
        return Err(AdminError::Conflict(NO_STORAGE.into()));
    }
    Ok(crate::backup::start_now(pool).await?)
}
