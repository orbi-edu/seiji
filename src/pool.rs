//! Leases: admission against quotas and host capacity, device lifecycle, and the reaper that
//! enforces idle timeouts, lease length and monthly budgets.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use crate::config::{Config, IsolationMode, Platform};
use crate::devices::{DeviceCtx, Devices, InstalledApp};
use crate::exec::{Account, Runner};
use crate::maestro::Maestro;
use crate::storage::Storage;
use crate::store::{App, Lease, LeaseStatus, NodeRefused, Store, User, month_label, month_window, now};

pub const REAP_INTERVAL: Duration = Duration::from_secs(15);
/// The home node writes a lease's activity to the store at most this often (seconds), and when
/// the lease ends. The idle check reads it from memory.
pub const ACTIVITY_WRITE_EVERY: i64 = 30;
/// A cluster node runs retention this often (seconds), plus a random part of
/// [`RETENTION_JITTER`].
pub const RETENTION_INTERVAL: i64 = 3600;
const RETENTION_JITTER: i64 = 600;
/// How long past its platform's boot timeout the reaper waits before it ends a `booting` lease
/// that no boot runs for on its home node (seconds). A release takes the runtime away before the
/// boot it cancels has stopped; this leaves that boot time to end the lease itself.
const STUCK_BOOT_GRACE: i64 = 300;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) struct LeaseRuntime {
    /// Serializes device operations of one lease (two Maestro processes on one device fight).
    pub(crate) op: Arc<Mutex<()>>,
    /// Cancelled on release: aborts boot, running flows and screen streams.
    pub(crate) cancel: CancellationToken,
    /// Set by `release` before it cancels, so a boot it interrupts ends with this reason.
    end_reason: StdMutex<Option<String>>,
    /// The app installed last on this lease: default target for launches, logs and crash reports.
    pub(crate) app: StdMutex<Option<InstalledApp>>,
    /// The lease's last activity on this node, and the last activity written to the store.
    activity: StdMutex<Activity>,
    /// The booted device, until the one caller that deletes it takes it: a release, the sweep of
    /// leases another node ended, or the fence. A boot in progress deletes its own device.
    device: StdMutex<Option<DeviceCtx>>,
}

impl LeaseRuntime {
    fn take_device(&self) -> Option<DeviceCtx> {
        self.device.lock().expect("device mutex").take()
    }
}

/// Unix seconds; 0 until this node records or writes any.
#[derive(Default)]
struct Activity {
    last: i64,
    written: i64,
}

/// A build's file on this node for one install or XCTest run. A copy that came from storage, or
/// that storage already has, is deleted when this drops.
pub(crate) struct LocalBuild {
    pub(crate) path: PathBuf,
    remove: Option<PathBuf>,
}

impl Drop for LocalBuild {
    fn drop(&mut self) {
        if let Some(dir) = &self.remove
            && let Err(e) = std::fs::remove_dir_all(dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("deleting the build copy {}: {e}", dir.display());
        }
    }
}

pub struct Pool {
    pub config: Arc<Config>,
    pub store: Arc<Store>,
    /// The bucket of builds and run files (`storage`); `None` keeps them in `dataDir` only.
    pub storage: Option<Storage>,
    pub(crate) devices: Arc<dyn Devices>,
    pub(crate) runner: Arc<Runner>,
    pub(crate) maestro: Maestro,
    /// Serializes port selection and the insert of the lease's runtime, so two admissions in this
    /// process never pick the same port. The checks are in `Store::admit`.
    admission: Mutex<()>,
    runtime: StdMutex<HashMap<String, Arc<LeaseRuntime>>>,
    /// Serializes evidence reservations: each one reads the reservations and the stored bytes as
    /// one view.
    pub(crate) evidence_gate: Mutex<()>,
    /// Evidence bytes promised to runs in progress, per user, so parallel runs share the quota.
    pub(crate) evidence_reserved: StdMutex<HashMap<i64, u64>>,
    /// Live screen viewer tickets, sessions and streams.
    pub(crate) viewers: crate::viewer::Viewers,
    /// Open `seiji forward` tunnels per lease.
    pub(crate) forwards: crate::forward::Forwards,
    /// The model catalog as this node last read it, and the models its host runs.
    pub(crate) offered: StdMutex<crate::cluster::Offered>,
    /// The node API client and the address that last answered for each peer.
    pub(crate) peers: crate::node_api::Peers,
    /// Set when this node could not write to the store for `cluster.workerLostSeconds` and
    /// stopped its leases; cleared when it writes again and has rejoined.
    fenced: AtomicBool,
    /// When the next retention pass is due (Unix seconds).
    next_retention: StdMutex<i64>,
    /// Readers of run dirs on this node hold it shared; [`Pool::publish_run`] holds it alone to
    /// delete a run dir once storage has the files, so no reader loses them midway.
    pub(crate) local_runs: Arc<tokio::sync::RwLock<()>>,
    /// The commit this node runs and reports in its heartbeat: the binary's.
    pub(crate) commit: String,
    /// The release whose rollout turn this process took, kept, or found itself healthy in. A
    /// node in turn that does not hold it here has restarted since ([`Pool::rollout_job`]).
    pub(crate) rollout_held: StdMutex<Option<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LeaseView {
    pub lease_id: String,
    pub platform: Platform,
    pub model: String,
    pub device_id: Option<String>,
    pub status: String,
    pub started_at: i64,
    /// The lease is released at this time at the latest (max lease length).
    pub ends_at_latest: i64,
    pub idle_release_minutes: i64,
    /// The lease's home node: the node that runs its device.
    pub node: String,
}

/// An active lease and its owner, for the admin endpoints.
#[derive(Debug, Serialize)]
pub struct AdminLeaseView {
    pub user_id: i64,
    pub user: String,
    #[serde(flatten)]
    pub lease: LeaseView,
}

#[derive(Debug, Serialize)]
pub struct BudgetView {
    pub user: String,
    pub month: String,
    pub used_minutes: f64,
    pub monthly_minutes: i64,
    pub monthly_unlimited: bool,
    /// `None` (JSON null) when unlimited; finite remaining minutes otherwise.
    pub remaining_minutes: Option<f64>,
    pub max_concurrent: i64,
    pub max_lease_minutes: i64,
    pub idle_minutes: i64,
    /// Builds the user may keep at the same time: its `maxBuilds`, or `maxBuildsPerUser`.
    pub max_builds: i64,
    /// Hours a build is kept after it arrives.
    pub app_retention_hours: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub active_leases: Vec<LeaseView>,
}

#[derive(Debug, Serialize)]
pub struct ModelsView {
    pub platform: Platform,
    pub models: Vec<String>,
    pub default_model: Option<String>,
    pub capacity: i64,
    pub in_use: i64,
    /// Free slots for each model: the free slots of every node that runs it, summed.
    pub free_slots: BTreeMap<String, i64>,
}

pub enum AppSource {
    Uploaded(String),
    Url(String),
}

/// Outcome of an admin limits update.
pub enum AdminLimitsOutcome {
    /// Updated successfully; the refreshed user is returned.
    Ok(User),
    /// The caller's token was disabled or deleted while queued.
    CallerGone,
    /// The caller is not in `adminUsers`.
    Forbidden,
    /// The target user does not exist.
    NotFound,
}

/// `true` when `used_seconds` exhausts a finite budget of `monthly_minutes`.
/// Overflow-safe: compares seconds against minutes without multiplying.
fn budget_exhausted(monthly_minutes: i64, used_seconds: i64) -> bool {
    used_seconds >= monthly_minutes.saturating_mul(60)
}

fn status_str(s: LeaseStatus) -> &'static str {
    match s {
        LeaseStatus::Booting => "booting",
        LeaseStatus::Ready => "ready",
        LeaseStatus::Ended => "ended",
    }
}

/// A new lease id: `l_` and 12 hex digits.
pub(crate) fn new_lease_id() -> String {
    format!("l_{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// Whether `id` has the form of [`new_lease_id`].
pub(crate) fn valid_lease_id(id: &str) -> bool {
    id.strip_prefix("l_").is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn free_tcp_port() -> Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The lowest even console port in `android.consolePortRange` whose port and adb port (`+1`)
/// are free and not held by an active lease.
pub fn free_console_port(config: &Config, used: &HashSet<u16>) -> Result<u16> {
    let (lo, hi) = config.android.as_ref().context("android is not configured")?.console_port_range;
    (lo..=hi)
        .step_by(2)
        .find(|p| !used.contains(p) && !used.contains(&(p + 1)) && port_free(*p) && port_free(p + 1))
        .context("no free emulator console port in android.consolePortRange")
}

/// Where and as whom a user's commands run.
pub fn account_for(config: &Config, user: &User) -> Result<Account> {
    match config.isolation.mode {
        IsolationMode::OsUser => {
            let os_user =
                user.os_user.clone().with_context(|| format!("user {:?} has no tenant account", user.name))?;
            let account = crate::tenant::lookup(&os_user)?
                .with_context(|| format!("tenant account {os_user:?} is missing; run `sudo seiji tenant provision`"))?;
            Ok(Account { name: user.name.clone(), os_user: Some(os_user), workspace: account.home.join("seiji") })
        }
        IsolationMode::Shared => Ok(Account {
            name: user.name.clone(),
            os_user: None,
            workspace: config.data_dir.join("tenants").join(&user.name),
        }),
    }
}

impl Pool {
    pub fn new(config: Arc<Config>, store: Arc<Store>, runner: Arc<Runner>, devices: Arc<dyn Devices>) -> Self {
        let maestro = Maestro::new(config.clone(), runner.clone());
        let viewers = crate::viewer::Viewers::new(&config.viewer, &config.data_dir);
        let storage =
            config.storage.as_ref().map(|s| Storage::new(s).expect("Config::parse checks the storage section"));
        Self {
            config,
            store,
            storage,
            devices,
            runner,
            maestro,
            admission: Mutex::new(()),
            runtime: StdMutex::new(HashMap::new()),
            evidence_gate: Mutex::new(()),
            evidence_reserved: StdMutex::new(HashMap::new()),
            viewers,
            forwards: Default::default(),
            offered: Default::default(),
            peers: Default::default(),
            fenced: AtomicBool::new(false),
            next_retention: StdMutex::new(0),
            local_runs: Default::default(),
            commit: crate::COMMIT.unwrap_or("unknown").to_string(),
            rollout_held: StdMutex::new(None),
        }
    }

    /// The same pool on another commit: a test starts a node as if it ran another build.
    pub fn with_commit(mut self, commit: &str) -> Self {
        self.commit = commit.to_string();
        self
    }

    pub fn account(&self, user: &User) -> Result<Account> {
        account_for(&self.config, user)
    }

    pub(crate) fn ctx(&self, lease: &Lease, account: Account) -> DeviceCtx {
        DeviceCtx {
            lease_id: lease.id.clone(),
            platform: lease.platform,
            model: lease.model.clone(),
            device_id: lease.device_id.clone(),
            console_port: lease.console_port,
            account,
        }
    }

    pub(crate) fn view(&self, lease: &Lease, user: &User) -> LeaseView {
        LeaseView {
            lease_id: lease.id.clone(),
            platform: lease.platform,
            model: lease.model.clone(),
            device_id: lease.device_id.clone(),
            status: status_str(lease.status).to_string(),
            started_at: lease.started_at,
            ends_at_latest: lease.started_at + user.quota.max_lease_minutes * 60,
            idle_release_minutes: user.quota.idle_minutes,
            node: lease.node_id.clone(),
        }
    }

    pub(crate) async fn fresh_user(&self, user: &User) -> Result<User> {
        let user = self.store.user_by_id(user.id).await?.context("user no longer exists")?;
        if user.disabled {
            bail!("user {:?} is disabled", user.name);
        }
        Ok(user)
    }

    pub async fn budget(&self, user: &User) -> Result<BudgetView> {
        let user = self.store.user_by_id(user.id).await?.context("user no longer exists")?;
        let t = now();
        let (from, to) = month_window(t);
        let used = self.store.used_seconds(user.id, from, to, t).await? as f64 / 60.0;
        let active = self
            .store
            .active_leases()
            .await?
            .into_iter()
            .filter(|l| l.user_id == user.id)
            .map(|l| self.view(&l, &user))
            .collect();
        Ok(BudgetView {
            user: user.name.clone(),
            month: month_label(t),
            used_minutes: (used * 10.0).round() / 10.0,
            monthly_minutes: user.quota.monthly_minutes,
            monthly_unlimited: user.quota.monthly_unlimited,
            remaining_minutes: if user.quota.monthly_unlimited {
                None
            } else {
                Some(((user.quota.monthly_minutes as f64 - used).max(0.0) * 10.0).round() / 10.0)
            },
            max_concurrent: user.quota.max_concurrent,
            max_lease_minutes: user.quota.max_lease_minutes,
            idle_minutes: user.quota.idle_minutes,
            max_builds: self.config.max_builds(&user.quota),
            app_retention_hours: self.config.app_retention_hours,
            estimated_cost_usd: self.config.cost_per_device_hour_usd.map(|r| (used / 60.0 * r * 100.0).round() / 100.0),
            active_leases: active,
        })
    }

    /// Updates admin-editable limits, re-checking the caller's identity and admin authority at
    /// execution time. Admission reads the limits in its own request.
    pub async fn set_admin_limits(
        &self,
        caller_id: i64,
        target_id: i64,
        monthly_minutes: i64,
        monthly_unlimited: bool,
        max_concurrent: i64,
        max_builds: Option<i64>,
    ) -> Result<AdminLimitsOutcome> {
        let caller = match self.store.user_by_id(caller_id).await? {
            Some(u) if !u.disabled => u,
            _ => return Ok(AdminLimitsOutcome::CallerGone),
        };
        if !self.config.admin_users.contains(&caller.name) {
            return Ok(AdminLimitsOutcome::Forbidden);
        }
        if !self
            .store
            .set_admin_limits(target_id, monthly_minutes, monthly_unlimited, max_concurrent, max_builds)
            .await?
        {
            return Ok(AdminLimitsOutcome::NotFound);
        }
        Ok(AdminLimitsOutcome::Ok(self.store.user_by_id(target_id).await?.context("user vanished after update")?))
    }

    /// Admits lease `id` on this node, then creates and boots its device. `Store::admit` checks
    /// and inserts the lease in one request; boot happens outside the admission lock. A refusal
    /// that another node might not give (this host lacks the model or the user's tenant account,
    /// or the node is full or not active) is a [`NodeRefused`]. Placement
    /// ([`Pool::acquire`]) calls it here or over the node API on the lease's home node.
    pub(crate) async fn admit_here(
        &self,
        id: String,
        user: &User,
        platform: Platform,
        model: Option<String>,
    ) -> Result<LeaseView> {
        let model = match model {
            Some(m) => m,
            None => self
                .config
                .default_model(platform)
                .with_context(|| format!("{} is not available on this host", platform.as_str()))?
                .to_string(),
        };
        let spec = match self.catalog_model(&model) {
            Some((spec, true)) if spec.platform() == platform => spec,
            Some((spec, false)) if spec.platform() == platform => {
                return Err(anyhow!(NodeRefused(format!(
                    "{} model {model:?} is not available on this host; available: {:?}",
                    platform.as_str(),
                    self.offered(platform)
                ))));
            }
            _ => bail!("unknown {} model {model:?}; available: {:?}", platform.as_str(), self.offered(platform)),
        };
        let node_id = self.config.node().node_id.clone();

        // Resolve the account before the lease exists, so a missing account leaves no lease.
        // A user's account never changes, so the caller's copy of the user is enough.
        let account = self.account(user).map_err(|e| anyhow!(NodeRefused(format!("{e:#}"))))?;
        let (lease, user, rt, op) = {
            let _guard = self.admission.lock().await;
            let active = self.store.active_leases_on(&node_id).await?;
            let used_ports: HashSet<u16> = active
                .iter()
                .flat_map(|l| [Some(l.driver_port), l.console_port, l.console_port.map(|p| p + 1)])
                .flatten()
                .collect();
            let driver_port = loop {
                let p = free_tcp_port()?;
                if !used_ports.contains(&p) {
                    break p;
                }
            };
            // Without a free console port, `admit` refuses the lease after its other checks.
            let console_port = match platform {
                Platform::Ios => None,
                Platform::Android => free_console_port(&self.config, &used_ports).ok(),
            };
            let t = now();
            let lease = Lease {
                id,
                user_id: user.id,
                platform,
                model,
                device_id: None,
                driver_port,
                console_port,
                status: LeaseStatus::Booting,
                started_at: t,
                last_activity_at: t,
                ended_at: None,
                end_reason: None,
                node_id,
            };
            let rt = Arc::new(LeaseRuntime {
                op: Arc::new(Mutex::new(())),
                cancel: CancellationToken::new(),
                end_reason: StdMutex::new(None),
                app: StdMutex::new(None),
                activity: StdMutex::new(Activity::default()),
                device: StdMutex::new(None),
            });
            // Hold the op lock and publish the runtime before `admit` makes the lease visible:
            // a release or the reaper that finds the lease then waits for the boot to finish or
            // fail, and never ends the lease before its device exists.
            let op = rt.op.clone().try_lock_owned().expect("fresh op lock");
            self.runtime.lock().expect("runtime mutex").insert(lease.id.clone(), rt.clone());
            // Checked after the insert: a fence that starts now finds this runtime and stops it.
            if self.fenced() {
                self.runtime.lock().expect("runtime mutex").remove(&lease.id);
                return Err(anyhow!(NodeRefused("this node cannot write to the store".into())));
            }
            let user = match self.store.admit(&lease, self.config.capacity(platform)).await {
                Ok(user) => user,
                Err(e) => {
                    // A refusal stored nothing; any other failure `admit` ended as unbilled.
                    self.runtime.lock().expect("runtime mutex").remove(&lease.id);
                    return Err(e);
                }
            };
            (lease, user, rt, op)
        };

        let mut ctx = self.ctx(&lease, account);
        let _op = op;
        let booted: Result<String> = async {
            let id = self.devices.create(&ctx, &spec).await?;
            self.store.set_device_id(&lease.id, &id).await?;
            ctx.device_id = Some(id.clone());
            self.devices.boot(&ctx, &rt.cancel).await?;
            Ok(id)
        }
        .await;
        match booted {
            Ok(id) if !rt.cancel.is_cancelled() => {
                // From here on, whoever ends the lease deletes the device, also when this boot
                // fails to write that it is ready.
                *rt.device.lock().expect("device mutex") = Some(ctx.clone());
                self.store.mark_ready(&lease.id, &id, now()).await?;
                let lease = self.store.lease(&lease.id).await?.context("lease vanished")?;
                if lease.status == LeaseStatus::Ended {
                    // Another node ended the lease without this runtime: the node that asked
                    // for the boot, when its answer was lost.
                    self.runtime.lock().expect("runtime mutex").remove(&lease.id);
                    if let Some(ctx) = rt.take_device() {
                        self.devices.destroy(&ctx).await;
                    }
                    bail!("lease {} ended while the device booted", lease.id);
                }
                tracing::info!(user = %user.name, lease = %lease.id, device = %id, "lease ready");
                Ok(self.view(&lease, &user))
            }
            result => {
                self.runtime.lock().expect("runtime mutex").remove(&lease.id);
                let (reason, billable, err) = match rt.end_reason.lock().expect("reason mutex").take() {
                    // Released while booting: the releaser's reason stands and the time is billed,
                    // so acquiring and releasing during boot is not free.
                    Some(reason) => (reason, true, anyhow!("the lease was released while the device booted")),
                    None => (
                        "boot_failed".to_string(),
                        false,
                        result
                            .err()
                            .unwrap_or_else(|| anyhow!("boot cancelled"))
                            .context("device failed to start (not billed)"),
                    ),
                };
                let ended = self.store.end_lease(&lease.id, &reason, now(), billable).await;
                // This boot made the device and holds the op lock, so it deletes the device
                // whoever ended the lease: a release that waited for it returns without a delete,
                // and another node that ended the lease after a lost answer has no device to delete.
                // It deletes it also when the store cannot be written: the fence stops this boot.
                self.devices.destroy(&ctx).await;
                let ended = ended?;
                if !ended {
                    tracing::info!(lease = %lease.id, "the lease had ended elsewhere during the boot");
                }
                tracing::warn!(user = %user.name, lease = %lease.id, reason, "boot did not complete: {err:#}");
                Err(err)
            }
        }
    }

    /// Ends a lease and deletes its device. Returns false if it was already ended.
    pub async fn release(&self, lease_id: &str, reason: &str) -> Result<bool> {
        self.end_and_delete(lease_id, reason, true).await
    }

    /// A lease the asking node never got: ends it unbilled as `boot_failed` and deletes its
    /// device. The home node calls it when it could not deliver the answer to a boot.
    pub(crate) async fn end_unanswered(&self, lease_id: &str) -> Result<bool> {
        self.end_and_delete(lease_id, "boot_failed", false).await
    }

    async fn end_and_delete(&self, lease_id: &str, reason: &str, billable: bool) -> Result<bool> {
        let stopped = self.stop_runtime(lease_id, reason).await;
        let Some(lease) = self.store.lease(lease_id).await? else { return Ok(false) };
        if let Some((rt, _)) = &stopped {
            self.write_pending_activity(lease_id, rt).await;
        }
        // Resolve the owner first: once the lease has ended, nothing would retry the deletion.
        let user = self.store.user_by_id(lease.user_id).await?.context("lease owner missing")?;
        let ctx = self.ctx(&lease, self.account(&user)?);
        let device = stopped.as_ref().and_then(|(rt, _)| rt.take_device());
        if !self.store.end_lease(lease_id, reason, now(), billable).await? {
            // Ended elsewhere. A boot still running deletes its own device; the device of a
            // ready lease that another node ended is deleted here, once.
            if let Some(device) = device {
                self.devices.destroy(&device).await;
            }
            return Ok(stopped.is_some());
        }
        self.devices.destroy(&ctx).await;
        tracing::info!(user = %user.name, lease = %lease_id, reason, "lease released");
        Ok(true)
    }

    /// Takes the lease's runtime off this node, cancels what runs on it with `reason`, and waits
    /// until it stops. `None` when this node has no runtime for the lease.
    async fn stop_runtime(&self, lease_id: &str, reason: &str) -> Option<(Arc<LeaseRuntime>, OwnedMutexGuard<()>)> {
        let rt = self.runtime.lock().expect("runtime mutex").remove(lease_id)?;
        *rt.end_reason.lock().expect("reason mutex") = Some(reason.to_string());
        rt.cancel.cancel();
        let op = rt.op.clone().lock_owned().await;
        Some((rt, op))
    }

    pub async fn release_for(&self, user: &User, lease_id: Option<&str>) -> Result<String> {
        let lease = self.resolve(user, lease_id, true).await?;
        if !self.release(&lease.id, "released").await? {
            bail!("lease {} was already released", lease.id);
        }
        Ok(lease.id)
    }

    /// The caller's lease: the given id (must be theirs), or their only active lease.
    pub(crate) async fn resolve(&self, user: &User, lease_id: Option<&str>, allow_booting: bool) -> Result<Lease> {
        let lease = match lease_id {
            Some(id) => self
                .store
                .lease(id)
                .await?
                .filter(|l| l.user_id == user.id && l.status != LeaseStatus::Ended)
                .with_context(|| format!("no active lease {id:?} for you"))?,
            None => {
                let mut mine: Vec<Lease> =
                    self.store.active_leases().await?.into_iter().filter(|l| l.user_id == user.id).collect();
                match mine.len() {
                    0 => bail!("you hold no device; call acquire_device first"),
                    1 => mine.remove(0),
                    _ => bail!("you hold {} devices; pass lease_id", mine.len()),
                }
            }
        };
        if !allow_booting && lease.status != LeaseStatus::Ready {
            bail!("lease {} is still booting", lease.id);
        }
        Ok(lease)
    }

    /// Runs `f` on the caller's ready lease under its op lock, recording activity before and after.
    /// Fails if the lease is released meanwhile.
    pub(crate) async fn with_lease<T, F, Fut>(&self, user: &User, lease_id: Option<&str>, f: F) -> Result<T>
    where
        F: FnOnce(DeviceCtx, Lease, CancellationToken, Arc<LeaseRuntime>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.with_lease_inner(user, lease_id, true, f).await
    }

    /// Like `with_lease`, but returns `f`'s result even when the lease is released while it runs
    /// (a run records its own cancellation).
    pub(crate) async fn with_lease_keep<T, F, Fut>(&self, user: &User, lease_id: Option<&str>, f: F) -> Result<T>
    where
        F: FnOnce(DeviceCtx, Lease, CancellationToken, Arc<LeaseRuntime>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.with_lease_inner(user, lease_id, false, f).await
    }

    async fn with_lease_inner<T, F, Fut>(
        &self,
        user: &User,
        lease_id: Option<&str>,
        fail_if_released: bool,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(DeviceCtx, Lease, CancellationToken, Arc<LeaseRuntime>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let user = self.fresh_user(user).await?;
        let lease = self.resolve(&user, lease_id, false).await?;
        let rt =
            self.runtime.lock().expect("runtime mutex").get(&lease.id).cloned().context("lease is being released")?;
        let _op = rt.op.lock().await;
        if rt.cancel.is_cancelled() {
            bail!("lease {} was released", lease.id);
        }
        self.record_activity(&lease.id, &rt).await;
        let ctx = self.ctx(&lease, self.account(&user)?);
        let result = f(ctx, lease.clone(), rt.cancel.clone(), rt.clone()).await;
        if fail_if_released && rt.cancel.is_cancelled() {
            let ended = self.store.lease(&lease.id).await?.and_then(|l| l.end_reason).unwrap_or_default();
            bail!("lease {} was released during the operation ({ended})", lease.id);
        }
        self.record_activity(&lease.id, &rt).await;
        result
    }

    /// Records activity now on lease `lease_id` of this node: a viewer, a tunnel. A lease without
    /// a runtime here is ending or lives on another node, and records nothing.
    pub(crate) async fn touch(&self, lease_id: &str) {
        if let Some(rt) = self.runtime_of(lease_id) {
            self.record_activity(lease_id, &rt).await;
        }
    }

    /// Records activity now in the lease's runtime, which the idle check reads. The store gets it
    /// only when its last write is [`ACTIVITY_WRITE_EVERY`] seconds old, so a burst of operations
    /// writes once; the rest waits for the next write or the lease's end. A runtime whose lease
    /// is ending writes nothing.
    async fn record_activity(&self, lease_id: &str, rt: &LeaseRuntime) {
        let (before, at) = {
            let mut a = rt.activity.lock().expect("activity mutex");
            a.last = a.last.max(now());
            if rt.cancel.is_cancelled() || a.last - a.written < ACTIVITY_WRITE_EVERY {
                return;
            }
            // Claimed before the write, so two operations at once write once.
            let at = a.last;
            (std::mem::replace(&mut a.written, at), at)
        };
        if let Err(e) = self.store.touch_lease(lease_id, at).await {
            tracing::warn!(lease = %lease_id, "writing the lease's activity: {e:#}");
            let mut a = rt.activity.lock().expect("activity mutex");
            if a.written == at {
                a.written = before;
            }
        }
    }

    /// Writes the activity the store does not have yet, as the lease ends.
    async fn write_pending_activity(&self, lease_id: &str, rt: &LeaseRuntime) {
        let pending = {
            let a = rt.activity.lock().expect("activity mutex");
            (a.last > a.written).then_some(a.last)
        };
        if let Some(at) = pending
            && let Err(e) = self.store.touch_lease(lease_id, at).await
        {
            tracing::warn!(lease = %lease_id, "writing the lease's activity: {e:#}");
        }
    }

    /// The caller's lease, checked for ownership and readiness, without taking its op lock.
    pub(crate) async fn peek_lease(&self, user: &User, lease_id: Option<&str>) -> Result<Lease> {
        self.resolve(&self.fresh_user(user).await?, lease_id, false).await
    }

    /// Every active lease with its owner, for an admin. The caller checks `adminUsers`.
    pub async fn admin_leases(&self) -> Result<Vec<AdminLeaseView>> {
        let users: HashMap<i64, User> = self.store.users().await?.into_iter().map(|u| (u.id, u)).collect();
        Ok(self
            .store
            .active_leases()
            .await?
            .into_iter()
            .filter_map(|l| {
                let u = users.get(&l.user_id)?;
                Some(AdminLeaseView { user_id: u.id, user: u.name.clone(), lease: self.view(&l, u) })
            })
            .collect())
    }

    /// Any user's ready lease and its enabled owner, for an admin. This is the one lookup that
    /// skips the owner check of `resolve`; its callers check `adminUsers` first.
    pub(crate) async fn admin_lease(&self, lease_id: &str) -> Result<(User, Lease)> {
        let lease = self
            .store
            .lease(lease_id)
            .await?
            .filter(|l| l.status != LeaseStatus::Ended)
            .with_context(|| format!("no active lease {lease_id:?}"))?;
        if lease.status != LeaseStatus::Ready {
            bail!("lease {} is still booting", lease.id);
        }
        let owner = self
            .store
            .user_by_id(lease.user_id)
            .await?
            .filter(|u| !u.disabled)
            .with_context(|| format!("the user of lease {} is disabled or removed", lease.id))?;
        Ok((owner, lease))
    }

    pub(crate) fn runtime_of(&self, lease_id: &str) -> Option<Arc<LeaseRuntime>> {
        self.runtime.lock().expect("runtime mutex").get(lease_id).cloned()
    }

    pub async fn hierarchy(&self, user: &User, lease_id: Option<&str>) -> Result<String> {
        self.with_lease(user, lease_id, |ctx, lease, cancel, _| async move {
            match ctx.platform {
                Platform::Ios => Ok(crate::actions::render_tree(&self.devices.describe_ui(&ctx).await?)),
                Platform::Android => self.maestro.hierarchy(&ctx, lease.driver_port, &cancel).await,
            }
        })
        .await
    }

    pub async fn screenshot(&self, user: &User, lease_id: Option<&str>) -> Result<Vec<u8>> {
        self.with_lease(user, lease_id, |ctx, _, _, _| async move { self.devices.screenshot(&ctx).await }).await
    }

    pub async fn install(&self, user: &User, lease_id: Option<&str>, source: AppSource) -> Result<InstalledApp> {
        // Fail fast on a bad lease before a download that may take minutes.
        self.peek_lease(user, lease_id).await?;
        let (app, build) = match source {
            AppSource::Uploaded(id) => {
                let app = self.store.app(&id, user.id).await?.with_context(|| format!("no uploaded app {id:?}"))?;
                let build = self.local_build(&app).await?;
                (app, build)
            }
            AppSource::Url(url) => {
                let app = self.download_app(user, &url).await?;
                let build = match app.object_key {
                    // Storage has it: install from the download, then delete it.
                    Some(_) => {
                        LocalBuild { path: PathBuf::from(&app.path), remove: Some(self.apps_dir(app.user_id, &app.id)) }
                    }
                    // This node keeps it until storage takes it, which may happen during the install.
                    None => self.local_build(&app).await?,
                };
                (app, build)
            }
        };
        self.with_lease(user, lease_id, |ctx, _, _, rt| async move {
            let installed = self.devices.install(&ctx, &build.path, &app.filename).await?;
            *rt.app.lock().expect("app mutex") = Some(installed.clone());
            Ok(installed)
        })
        .await
    }

    /// A file of `app` on this node for one install or XCTest run, deleted after it: a hard link
    /// (else a copy) of the file where it arrived, while storage does not have it, so that its
    /// upload may delete that directory meanwhile; or a download from storage. Both in
    /// `<dataDir>/run/build-<uuid>/`.
    pub(crate) async fn local_build(&self, app: &App) -> Result<LocalBuild> {
        if app.object_key.is_none() && app.node_id != self.config.node().node_id {
            bail!(
                "build {} is on node {} and not in storage{}; upload it again, or install from a url",
                app.id,
                app.node_id,
                if self.storage.is_some() { " yet" } else { " (this cluster has no storage section)" }
            );
        }
        let dir = self.config.data_dir.join("run").join(format!("build-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        let build = LocalBuild { path: dir.join(&app.filename), remove: Some(dir) };
        match &app.object_key {
            None => {
                let at = Path::new(&app.path);
                if std::fs::hard_link(at, &build.path).is_err() {
                    std::fs::copy(at, &build.path).with_context(|| format!("reading build {}", app.id))?;
                }
            }
            Some(key) => {
                let storage = self
                    .storage
                    .as_ref()
                    .with_context(|| format!("build {} is in storage, and this node has no storage section", app.id))?;
                storage.download(key, &build.path).await.with_context(|| format!("fetching build {}", app.id))?;
            }
        }
        Ok(build)
    }

    /// Records a build that arrived on this node at `app.path`. With storage, uploads it first,
    /// so that its row names the object; a failed upload leaves the build on this node, which
    /// uploads it later ([`Pool::upload_pending`]).
    pub async fn keep_build(&self, app: &mut App) -> Result<()> {
        if let Some(storage) = &self.storage {
            let key = storage.app_key(app.user_id, &app.id, &app.filename);
            match storage.put_file(&key, Path::new(&app.path)).await {
                Ok(()) => app.object_key = Some(key),
                Err(e) => tracing::warn!(app = %app.id, "the build stays on this node until storage takes it: {e:#}"),
            }
        }
        self.store.insert_app(app).await
    }

    /// Refuses a new build when the user already keeps its build limit (`maxBuilds`, or
    /// `maxBuildsPerUser`).
    pub async fn check_build_room(&self, user: &User) -> Result<()> {
        let held = self.store.count_apps(user.id).await?;
        let limit = self.config.max_builds(&user.quota);
        if held >= limit {
            bail!(
                "you already keep {held} builds, the limit is {limit}; they expire {}h after upload",
                self.config.app_retention_hours
            );
        }
        Ok(())
    }

    pub fn apps_dir(&self, user_id: i64, app_id: &str) -> PathBuf {
        self.config.data_dir.join("apps").join(user_id.to_string()).join(app_id)
    }

    /// Deletes one of the user's builds before it expires and frees its place in the build limit.
    /// Returns `false` when the user has no build `app_id`. A device that has the app installed
    /// keeps it: an install copies the build into the lease dir.
    pub async fn delete_build(&self, user: &User, app_id: &str) -> Result<bool> {
        let Some(app) = self.store.take_app(app_id, user.id).await? else { return Ok(false) };
        match self.remove_build(&app).await {
            Ok(()) => tracing::info!(app = %app.id, user_id = app.user_id, "build deleted"),
            Err(e) => tracing::warn!(app = %app.id, "deleting the build's object: {e:#}"),
        }
        Ok(true)
    }

    /// Deletes the object of a build, and its directory when it arrived on this node. Fails only
    /// when storage does: an object that is gone already is fine.
    async fn remove_build(&self, app: &App) -> Result<()> {
        if app.node_id == self.config.node().node_id
            && let Err(e) = std::fs::remove_dir_all(self.apps_dir(app.user_id, &app.id))
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(app = %app.id, "deleting the build's directory: {e}");
        }
        if let Some(key) = &app.object_key {
            let storage = self.storage.as_ref().context("this node has no storage section")?;
            storage.delete(key).await?;
        }
        Ok(())
    }

    async fn download_app(&self, user: &User, url: &str) -> Result<App> {
        self.check_build_room(user).await?;
        let parsed = reqwest::Url::parse(url).context("invalid url")?;
        if parsed.scheme() != "https" {
            bail!("only https URLs are accepted");
        }
        let filename = parsed
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .map(sanitize_filename)
            .context("url has no file name")?;
        let client = reqwest::Client::builder()
            .timeout(DOWNLOAD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.url().scheme() != "https" {
                    attempt.error("redirect to a non-https URL")
                } else if attempt.previous().len() >= 5 {
                    attempt.error("too many redirects")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        let id = format!("a_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
        let dir = self.apps_dir(user.id, &id);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(&filename);
        let fetched: Result<u64> = async {
            let mut resp = client.get(parsed).send().await?.error_for_status()?;
            let mut file = tokio::fs::File::create(&path).await?;
            let mut size: u64 = 0;
            while let Some(chunk) = resp.chunk().await? {
                size += chunk.len() as u64;
                if size > self.config.max_upload_bytes {
                    bail!("download exceeds {} bytes", self.config.max_upload_bytes);
                }
                tokio::io::AsyncWriteExt::write_all(&mut file, &chunk).await?;
            }
            tokio::io::AsyncWriteExt::flush(&mut file).await?;
            Ok(size)
        }
        .await;
        let size = match fetched {
            Ok(size) => size,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(e);
            }
        };
        let mut app = App {
            id,
            user_id: user.id,
            filename,
            path: path.to_string_lossy().into_owned(),
            size: size as i64,
            node_id: self.config.node().node_id.clone(),
            object_key: None,
        };
        self.keep_build(&mut app).await?;
        Ok(app)
    }

    /// One reaper pass: release leases that went idle, ran too long, or whose owner ran out of budget;
    /// end leases stuck `booting` with no boot on this node; prune session recordings older than
    /// `viewer.recording.retentionHours`. Retention and uploads run on their own task
    /// ([`Pool::spawn_reaper`]), so a slow bucket never delays a release.
    pub async fn reap(&self) -> Result<()> {
        let t = now();
        self.viewers.prune(t);
        self.viewers.recordings.prune(t);
        // A fenced node stopped its leases without the store, and its rejoin ends them as
        // `worker_lost` at their written activity. Ending them here, now, would bill the outage.
        if self.fenced() {
            return Ok(());
        }
        let (from, to) = month_window(t);
        for lease in self.store.active_leases_on(&self.config.node().node_id).await? {
            let rt = self.runtime_of(&lease.id);
            if lease.status == LeaseStatus::Booting
                && rt.is_none()
                && t - lease.started_at >= self.config.boot_timeout_seconds(lease.platform) as i64 + STUCK_BOOT_GRACE
            {
                // No boot runs for it here: an admission whose undo could not reach the store.
                // Nothing booted, so nothing is billed.
                match self.store.end_lease(&lease.id, "boot_failed", t, false).await {
                    Ok(true) => tracing::warn!(lease = %lease.id, "ended a booting lease that no boot runs for"),
                    Ok(false) => {}
                    Err(e) => tracing::warn!(lease = %lease.id, "ending a booting lease without a boot: {e:#}"),
                }
                continue;
            }
            let Some(user) = self.store.user_by_id(lease.user_id).await? else { continue };
            let (busy, active_at) = match rt {
                Some(rt) => {
                    let busy = rt.op.try_lock().is_err();
                    if busy {
                        // A long operation is activity all along: a restart or a loss during it
                        // then bills up to within `ACTIVITY_WRITE_EVERY` of its end.
                        self.record_activity(&lease.id, &rt).await;
                    }
                    (busy, rt.activity.lock().expect("activity mutex").last)
                }
                None => (false, 0),
            };
            // This node's activity in memory is newer than the store's, which lags it by up to
            // `ACTIVITY_WRITE_EVERY`.
            let last_activity = lease.last_activity_at.max(active_at);
            let used = self.store.used_seconds(user.id, from, to, t).await?;
            let reason = if user.disabled {
                Some("user_disabled")
            } else if !user.quota.monthly_unlimited && budget_exhausted(user.quota.monthly_minutes, used) {
                Some("budget_exhausted")
            } else if t - lease.started_at >= user.quota.max_lease_minutes * 60 {
                Some("max_lease_duration")
            } else if lease.status == LeaseStatus::Ready && !busy && t - last_activity >= user.quota.idle_minutes * 60 {
                Some("idle")
            } else {
                None
            };
            if let Some(reason) = reason
                && let Err(e) = self.release(&lease.id, reason).await
            {
                tracing::warn!(lease = %lease.id, "release ({reason}) failed: {e:#}");
            }
        }
        Ok(())
    }

    /// After a restart no device process of this node survives as ours: end its recorded leases,
    /// then sweep simulators nobody owns.
    pub async fn recover(&self) -> Result<()> {
        let node_id = &self.config.node().node_id;
        for run in self.store.fail_running_runs(now(), node_id).await? {
            tracing::warn!(run = %run.id, "run interrupted by the restart is marked as an error");
            let verdict = "server restarted during the run";
            let warning = "the server restarted during the run; only files written before that are kept";
            if let Err(e) = self.close_run_with_error(&run, verdict, warning).await {
                tracing::warn!(run = %run.id, "writing its manifest: {e:#}");
            }
        }
        for lease in self.store.active_leases_on(node_id).await? {
            // The crash time is unknown; bill up to the last recorded activity, not the downtime.
            self.store
                .end_lease(&lease.id, "server_restart", lease.last_activity_at.max(lease.started_at), true)
                .await?;
            if let Some(user) = self.store.user_by_id(lease.user_id).await?
                && let Ok(account) = self.account(&user)
            {
                self.devices.destroy(&self.ctx(&lease, account)).await;
            }
        }
        let mut seen = HashSet::new();
        for user in self.store.users().await? {
            let Ok(account) = self.account(&user) else { continue };
            if seen.insert(account.os_user.clone()) {
                self.devices.cleanup_orphans(&account, &[]).await;
            }
        }
        Ok(())
    }

    /// Whether a retention pass is due at `t`. A single host runs one in every pass of the files
    /// task; a cluster node every [`RETENTION_INTERVAL`] seconds plus a random part of
    /// [`RETENTION_JITTER`], so the nodes' passes spread out.
    fn retention_due(&self, t: i64) -> bool {
        let mut next = self.next_retention.lock().expect("retention mutex");
        if t < *next {
            return false;
        }
        if self.config.cluster.is_some() {
            *next = t + RETENTION_INTERVAL + rand::random_range(0..RETENTION_JITTER);
        }
        true
    }

    /// One retention pass of this node: claims the builds older than `appRetentionHours` and the
    /// runs that ended more than `evidence.retentionHours` ago, deletes their objects or files,
    /// then their rows. It claims an item in storage only with a `storage` section, and an item
    /// not in storage only on the node whose disk has it. A claim gives each item to one pass
    /// ([`Store::claim_expired_apps`]); an item whose objects storage did not delete keeps its
    /// row, and a pass after the claim's 10 minutes tries again. Returns how many items it deleted.
    pub async fn retention(&self) -> Result<usize> {
        let t = now();
        let me = &self.config.node().node_id;
        let stored = self.storage.is_some();
        let apps = self.store.claim_expired_apps(me, t - self.config.app_retention_hours * 3600, stored).await?;
        let mut gone = Vec::new();
        for app in &apps {
            match self.remove_build(app).await {
                Ok(()) => gone.push(app.id.as_str()),
                Err(e) => tracing::warn!(app = %app.id, "deleting an expired build: {e:#}"),
            }
        }
        self.store.delete_claimed_apps(me, &gone).await?;
        let runs = self.store.claim_expired_runs(me, t - self.config.evidence.retention_hours * 3600, stored).await?;
        let mut gone_runs = Vec::new();
        for run in &runs {
            match self.remove_run_files(run).await {
                Ok(()) => gone_runs.push(run.id.as_str()),
                Err(e) => tracing::warn!(run = %run.id, "deleting expired evidence: {e:#}"),
            }
        }
        self.store.delete_claimed_runs(me, &gone_runs).await?;
        Ok(gone.len() + gone_runs.len())
    }

    /// With storage, uploads what only this node's disk has: builds whose upload failed, and the
    /// files of ended runs that are not in storage. Each item's row then names its object, and
    /// its directory goes. An item that fails is logged and left for the next pass; the others
    /// go on. Returns how many items it uploaded.
    pub async fn upload_pending(&self) -> Result<usize> {
        let Some(storage) = &self.storage else { return Ok(0) };
        let me = &self.config.node().node_id;
        let mut done = 0;
        for app in self.store.pending_apps(me).await? {
            match self.publish_build(storage, &app).await {
                Ok(true) => done += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!(app = %app.id, "the build waits on this node: {e:#}"),
            }
        }
        for run in self.store.pending_runs(me).await? {
            match self.publish_run(run.user_id, &run.id).await {
                Ok(true) => done += 1,
                Ok(false) => {}
                Err(e) => tracing::warn!(run = %run.id, "the run's files wait on this node: {e:#}"),
            }
        }
        Ok(done)
    }

    /// Uploads a build that only this node has, names the object in its row, and deletes the
    /// directory. `false` when the file is gone, or when the row is (or a retention pass claimed
    /// it) by the time the upload is done: the object is deleted again then.
    async fn publish_build(&self, storage: &Storage, app: &App) -> Result<bool> {
        let path = Path::new(&app.path);
        if !path.is_file() {
            return Ok(false);
        }
        let key = storage.app_key(app.user_id, &app.id, &app.filename);
        storage.put_file(&key, path).await?;
        if !self.store.set_app_object_key(&app.id, &key).await? {
            storage.delete(&key).await?;
            return Ok(false);
        }
        if let Err(e) = std::fs::remove_dir_all(self.apps_dir(app.user_id, &app.id)) {
            tracing::warn!(app = %app.id, "deleting the build's directory after its upload: {e}");
        }
        Ok(true)
    }

    /// Whether this node stopped its leases because it could not write to the store.
    pub fn fenced(&self) -> bool {
        self.fenced.load(Ordering::SeqCst)
    }

    /// Stops every lease of this node and deletes its devices, without the store: the node could
    /// not write long enough that the cluster ends its leases as `worker_lost`. Marks the node
    /// fenced at once, so admission refuses and the reaper leaves the leases alone until
    /// [`Pool::unfence`]; the leases stop on their own task. Does nothing when already fenced.
    pub fn fence(self: &Arc<Self>) {
        if self.fenced.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = self.clone();
        tokio::spawn(async move {
            if !pool.fenced() {
                return; // a rejoin came first and stopped the leases itself
            }
            let ids: Vec<String> = pool.runtime.lock().expect("runtime mutex").keys().cloned().collect();
            tracing::warn!(leases = ids.len(), "cannot write to the store: stopping this node's leases");
            futures_util::future::join_all(ids.iter().map(|id| {
                let pool = &pool;
                async move {
                    if let Some((rt, _op)) = pool.stop_runtime(id, "worker_lost").await
                        && let Some(device) = rt.take_device()
                    {
                        pool.devices.destroy(&device).await;
                    }
                }
            }))
            .await;
        });
    }

    pub(crate) fn unfence(&self) {
        self.fenced.store(false, Ordering::SeqCst);
    }

    /// Deletes the devices of this node's runtimes whose lease another node ended: as
    /// `worker_lost` while this node was lost, or as `boot_failed` when the asking node got no
    /// answer to a boot. Only the home node reaches the device. A boot still running sees the end
    /// itself and deletes its own device. Returns how many devices it deleted.
    pub async fn sweep_ended(&self) -> Result<usize> {
        let runtimes: Vec<(String, Arc<LeaseRuntime>)> =
            self.runtime.lock().expect("runtime mutex").iter().map(|(id, rt)| (id.clone(), rt.clone())).collect();
        let mut deleted = 0;
        for (id, rt) in runtimes {
            // No row yet: an admission on its way.
            let Some(lease) = self.store.lease(&id).await? else { continue };
            if lease.status != LeaseStatus::Ended {
                continue;
            }
            rt.cancel.cancel();
            let Some(device) = rt.take_device() else { continue };
            {
                let mut runtime = self.runtime.lock().expect("runtime mutex");
                if runtime.get(&id).is_some_and(|r| Arc::ptr_eq(r, &rt)) {
                    runtime.remove(&id);
                }
            }
            let _op = rt.op.lock().await;
            self.devices.destroy(&device).await;
            let reason = lease.end_reason.as_deref().unwrap_or_default();
            tracing::info!(lease = %id, reason, "deleted the device of a lease that ended elsewhere");
            deleted += 1;
        }
        Ok(deleted)
    }

    /// Ends every active lease of this node as `worker_lost`, billed up to its last written
    /// activity, and deletes the devices this node still has: the node was marked `lost`, or it
    /// fenced itself, so the cluster counts its leases lost. Returns how many it ended.
    pub(crate) async fn end_own_leases_lost(&self) -> Result<usize> {
        let mut ended = 0;
        for lease in self.store.active_leases_on(&self.config.node().node_id).await? {
            let stopped = self.stop_runtime(&lease.id, "worker_lost").await;
            let device = stopped.as_ref().and_then(|(rt, _)| rt.take_device());
            let at = lease.last_activity_at.max(lease.started_at);
            let result = self.store.end_lease(&lease.id, "worker_lost", at, true).await;
            if let Some(device) = device {
                self.devices.destroy(&device).await;
            }
            if result? {
                ended += 1;
            }
        }
        Ok(ended)
    }

    /// Runs [`Pool::reap`] every [`REAP_INTERVAL`] until `shutdown`, and on a task of its own the
    /// files task: [`Pool::retention`] when it is due and, with storage, [`Pool::upload_pending`].
    /// So neither a slow bucket nor a long upload delays a release.
    pub fn spawn_reaper(self: &Arc<Self>, shutdown: CancellationToken) {
        let (pool, stop) = (self.clone(), shutdown.clone());
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(REAP_INTERVAL);
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if pool.retention_due(now())
                            && let Err(e) = pool.retention().await
                        {
                            tracing::warn!("retention: {e:#}");
                        }
                        match pool.upload_pending().await {
                            Ok(0) => {}
                            Ok(n) => tracing::info!("uploaded {n} waiting builds and runs to storage"),
                            Err(e) => tracing::warn!("builds and runs wait on this node: {e:#}"),
                        }
                    }
                    _ = stop.cancelled() => return,
                }
            }
        });
        let pool = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(REAP_INTERVAL);
            loop {
                tokio::select! {
                    _ = tick.tick() => {
                        if let Err(e) = pool.reap().await {
                            tracing::warn!("reaper: {e:#}");
                        }
                    }
                    _ = shutdown.cancelled() => return,
                }
            }
        });
    }

    /// Releases every lease of this node at once (graceful shutdown): cancels running flows and
    /// deletes devices.
    pub async fn release_all(&self, reason: &str) {
        let ids: Vec<String> = self
            .store
            .active_leases_on(&self.config.node().node_id)
            .await
            .map(|ls| ls.into_iter().map(|l| l.id).collect())
            .unwrap_or_default();
        futures_util::future::join_all(ids.iter().map(|id| async move {
            if let Err(e) = self.release(id, reason).await {
                tracing::warn!(lease = %id, "release on shutdown failed: {e:#}");
            }
        }))
        .await;
    }
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String =
        name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    let trimmed = cleaned.trim_start_matches('.');
    if trimmed.is_empty() { "app".to_string() } else { trimmed.to_string() }
}
