//! Recorded runs (`run_actions`, `run_flow`, `run_xctest`) and native device operations.
//!
//! A run happens under the lease's op lock. Around the engine it starts a screen recording and a
//! log stream, collects crash reports afterwards, copies the tenant's files into the daemon's
//! evidence directory, and writes a manifest with a SHA-256 for every file. With storage, the
//! home node then uploads the files, and every node serves them from there.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt, TryStreamExt};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::actions::{self, Action, Plan, RunDirs, StepStatus, valid_bundle_id, valid_name};
use crate::config::Platform;
use crate::devices::{Capture, DeviceCtx, DeviceOp, XctestOptions};
use crate::evidence::{self, DeviceInfo, Manifest};
use crate::exec::CmdSpec;
use crate::ios;
use crate::pool::{LeaseRuntime, LocalBuild, Pool};
use crate::storage::Storage;
use crate::store::{Lease, RunRow, User, now};

/// Objects of one run that go to or come from storage at once.
const STORAGE_PARALLEL: usize = 4;

const MAX_TAGS: usize = 10;
const MAX_LOG_TEXT: usize = 200_000;

/// What every run records besides its engine's own output.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub name: Option<String>,
    pub tags: Vec<String>,
    pub record_video: bool,
    pub capture_logs: bool,
    /// Unified-log predicate; defaults to the installed app's process and subsystem.
    pub log_predicate: Option<String>,
}

impl RunOptions {
    fn validate(&self) -> Result<()> {
        if let Some(n) = &self.name
            && (n.is_empty() || n.len() > 200)
        {
            bail!("name must be 1-200 characters");
        }
        if self.tags.len() > MAX_TAGS {
            bail!("at most {MAX_TAGS} tags");
        }
        for t in &self.tags {
            valid_name(t).context("tags")?;
        }
        if let Some(p) = &self.log_predicate
            && (p.is_empty() || p.len() > 2000)
        {
            bail!("log_predicate must be 1-2000 characters");
        }
        Ok(())
    }
}

pub struct RunResult {
    pub manifest: Manifest,
    pub manifest_sha256: String,
    /// JPEG of the screen when the run did not pass.
    pub screenshot: Option<Vec<u8>>,
}

enum Engine {
    Actions { actions: Vec<Action>, screenshot_each_step: bool, continue_on_error: bool },
    Flow { yaml_file: PathBuf, env: BTreeMap<String, String> },
    Xctest { filename: String, build: LocalBuild, opts: XctestOptions },
}

impl Engine {
    fn kind(&self) -> &'static str {
        match self {
            Engine::Actions { .. } => "actions",
            Engine::Flow { .. } => "flow",
            Engine::Xctest { .. } => "xctest",
        }
    }

    fn tool(&self) -> &'static str {
        match self {
            Engine::Actions { .. } => "run_actions",
            Engine::Flow { .. } => "run_flow",
            Engine::Xctest { .. } => "run_xctest",
        }
    }
}

/// One run in progress: its row, its two directories and the lease it runs on.
struct Run<'a> {
    row: RunRow,
    daemon_dir: PathBuf,
    tenant_dir: PathBuf,
    user_name: &'a str,
    ctx: &'a DeviceCtx,
    lease: &'a Lease,
    cancel: &'a CancellationToken,
    rt: &'a LeaseRuntime,
    budget: u64,
}

/// Drops `null` members so stored actions list only what the agent set.
fn strip_nulls(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Object(o) => serde_json::Value::Object(
            o.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, strip_nulls(v))).collect(),
        ),
        serde_json::Value::Array(a) => serde_json::Value::Array(a.into_iter().map(strip_nulls).collect()),
        other => other,
    }
}

/// Where a run's per-step records come from.
enum Steps {
    Inline(serde_json::Value),
    /// Maestro's `commands-*.json` debug files.
    Maestro,
    /// `xcresulttool get test-results tests`.
    Xctest,
}

struct Outcome {
    status: &'static str,
    /// Empty means "derive it from the test results".
    verdict: String,
    steps: Steps,
}

/// A run's summary row for `list_runs`.
#[derive(Debug, Serialize)]
pub struct RunView {
    pub run_id: String,
    pub kind: String,
    pub name: Option<String>,
    pub tags: Vec<String>,
    pub status: String,
    pub verdict: Option<String>,
    pub lease_id: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub bytes: i64,
}

impl From<RunRow> for RunView {
    fn from(r: RunRow) -> Self {
        Self {
            run_id: r.id,
            kind: r.kind,
            name: r.name,
            tags: r.tags,
            status: r.status,
            verdict: r.summary,
            lease_id: r.lease_id,
            started_at: r.started_at,
            ended_at: r.ended_at,
            bytes: r.bytes,
        }
    }
}

fn dir_size(dir: &Path) -> u64 {
    walk_size(dir).unwrap_or(0)
}

fn walk_size(dir: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        total += if meta.is_dir() { walk_size(&entry.path())? } else { meta.len() };
    }
    Ok(total)
}

fn ios_lease(lease: &Lease, what: &str) -> Result<()> {
    if lease.platform != Platform::Ios {
        bail!("{what} supports iOS simulators only for now");
    }
    Ok(())
}

/// Returns a run's reserved evidence budget when the run ends, however it ends.
struct Reservation<'a> {
    pool: &'a Pool,
    user_id: i64,
    bytes: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut reserved = self.pool.evidence_reserved.lock().expect("reservation mutex");
        if let Some(r) = reserved.get_mut(&self.user_id) {
            *r = r.saturating_sub(self.bytes);
        }
    }
}

impl Pool {
    fn default_app(rt: &LeaseRuntime) -> Option<String> {
        rt.app.lock().expect("app mutex").as_ref().and_then(|a| a.bundle_id.clone())
    }

    fn device_info(&self, lease: &Lease) -> DeviceInfo {
        let model = self.ios_model(&lease.model);
        DeviceInfo {
            platform: lease.platform,
            model: lease.model.clone(),
            udid: lease.device_id.clone(),
            device_type: model.as_ref().map(|m| m.device_type.clone()),
            runtime: model.map(|m| m.runtime),
        }
    }

    /// Runs a native operation on the caller's iOS simulator.
    pub async fn device_op(&self, user: &User, lease_id: Option<&str>, op: DeviceOp) -> Result<String> {
        self.with_lease(user, lease_id, |ctx, lease, _, rt| async move {
            ios_lease(&lease, op.name())?;
            let out = self.devices.device_op(&ctx, &op).await?;
            if let DeviceOp::Uninstall { bundle_id } = &op {
                let mut app = rt.app.lock().expect("app mutex");
                if app.as_ref().and_then(|a| a.bundle_id.as_deref()) == Some(bundle_id) {
                    *app = None;
                }
            }
            Ok(out)
        })
        .await
    }

    /// The bundle id to act on: the given one, or the app installed last on the lease.
    pub async fn app_or_default(&self, user: &User, lease_id: Option<&str>, given: Option<String>) -> Result<String> {
        if let Some(b) = given {
            valid_bundle_id(&b)?;
            return Ok(b);
        }
        let lease = self.peek_lease(user, lease_id).await?;
        let rt = self.runtime_of(&lease.id).context("lease is being released")?;
        Self::default_app(&rt).context("no bundle_id given and no app installed on this lease")
    }

    /// Recent unified-log lines of the simulator; defaults to the installed app's lines.
    pub async fn logs(
        &self,
        user: &User,
        lease_id: Option<&str>,
        last_seconds: u64,
        predicate: Option<String>,
    ) -> Result<String> {
        if !(1..=3600).contains(&last_seconds) {
            bail!("last_seconds must be 1-3600");
        }
        self.with_lease(user, lease_id, |ctx, lease, _, rt| async move {
            ios_lease(&lease, "get_logs")?;
            let predicate = predicate
                .or_else(|| {
                    let app = rt.app.lock().expect("app mutex").clone()?;
                    Some(ios::app_log_predicate(app.bundle_id.as_deref()?, app.executable.as_deref()))
                })
                .context("no app is installed on this lease; pass predicate")?;
            let op = DeviceOp::LogShow { last_seconds, predicate: Some(predicate) };
            let text = self.devices.device_op(&ctx, &op).await?;
            Ok(crate::exec::tail(&text, MAX_LOG_TEXT).to_string())
        })
        .await
    }

    pub async fn run_actions(
        &self,
        user: &User,
        lease_id: Option<&str>,
        options: RunOptions,
        actions: Vec<Action>,
        screenshot_each_step: bool,
        continue_on_error: bool,
    ) -> Result<RunResult> {
        if actions.is_empty() || actions.len() > self.config.evidence.max_steps {
            bail!("run_actions takes 1-{} actions", self.config.evidence.max_steps);
        }
        for (i, a) in actions.iter().enumerate() {
            a.validate().with_context(|| format!("action {} ({})", i + 1, a.kind()))?;
        }
        let stored: Vec<Action> = actions.iter().map(Action::redacted).collect();
        let input = serde_json::json!({ "actions": stored, "screenshot_each_step": screenshot_each_step, "continue_on_error": continue_on_error });
        self.record(
            user,
            lease_id,
            options,
            input,
            Engine::Actions { actions, screenshot_each_step, continue_on_error },
        )
        .await
    }

    pub async fn run_flow(
        &self,
        user: &User,
        lease_id: Option<&str>,
        options: RunOptions,
        yaml: &str,
        env: BTreeMap<String, String>,
    ) -> Result<RunResult> {
        self.config.maestro.as_ref().context("Maestro is not configured on this host (`maestro` in seiji.json)")?;
        for k in env.keys() {
            if k.is_empty() || k.len() > 128 || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                bail!("env key {k:?} must match [A-Za-z0-9_]+");
            }
        }
        let yaml_file = self.config.data_dir.join("run").join(format!("{}.yaml", uuid::Uuid::new_v4().simple()));
        std::fs::write(&yaml_file, yaml)?;
        // Values can be secrets: the manifest keeps only the keys.
        let input = serde_json::json!({ "yaml": yaml, "env_keys": env.keys().collect::<Vec<_>>() });
        let result =
            self.record(user, lease_id, options, input, Engine::Flow { yaml_file: yaml_file.clone(), env }).await;
        let _ = std::fs::remove_file(&yaml_file);
        result
    }

    pub async fn run_xctest(
        &self,
        user: &User,
        lease_id: Option<&str>,
        options: RunOptions,
        app_id: &str,
        opts: XctestOptions,
    ) -> Result<RunResult> {
        if !self.config.xctest.enabled {
            bail!("run_xctest is turned off on this host (xctest.enabled)");
        }
        let app = self.store.app(app_id, user.id).await?.with_context(|| format!("no uploaded app {app_id:?}"))?;
        if let Some(name) = &opts.xctestrun
            && (!name.ends_with(".xctestrun")
                || name.contains('/')
                || evidence::clean_relative(name).as_deref() != Some(name))
        {
            bail!("xctestrun must be a file name ending in .xctestrun");
        }
        for t in opts.only_testing.iter().chain(&opts.skip_testing) {
            ios::valid_test_id(t)?;
        }
        if let Some(c) = &opts.test_configuration
            && (c.is_empty() || c.len() > 200 || c.contains('\n'))
        {
            bail!("test_configuration must be 1-200 characters on one line");
        }
        let input = serde_json::json!({
            "app_id": app.id, "filename": app.filename, "xctestrun": opts.xctestrun,
            "only_testing": opts.only_testing, "skip_testing": opts.skip_testing,
            "test_configuration": opts.test_configuration,
        });
        // Fail fast on a bad lease before a download that may take minutes.
        self.peek_lease(user, lease_id).await?;
        let build = self.local_build(&app).await?;
        let engine = Engine::Xctest { filename: app.filename, build, opts };
        self.record(user, lease_id, options, input, engine).await
    }

    async fn record(
        &self,
        user: &User,
        lease_id: Option<&str>,
        options: RunOptions,
        input: serde_json::Value,
        engine: Engine,
    ) -> Result<RunResult> {
        options.validate()?;
        let user = self.fresh_user(user).await?;
        let ev = &self.config.evidence;
        // The gate makes reservations one at a time. Under it, the reservations are read before
        // the stored bytes: a run writes its bytes before it returns its reservation, so a run
        // that ends in between is counted once or twice, never zero times.
        let gate = self.evidence_gate.lock().await;
        let reserved = self.evidence_reserved.lock().expect("reservation mutex").get(&user.id).copied().unwrap_or(0);
        let held = self.store.evidence_bytes(user.id).await?.max(0) as u64 + reserved;
        if held >= ev.max_bytes_per_user {
            bail!(
                "evidence quota full: {held} of {} bytes kept or reserved by running runs; runs expire {}h after they end",
                ev.max_bytes_per_user,
                ev.retention_hours
            );
        }
        let budget = ev.max_run_bytes.min(ev.max_bytes_per_user - held);
        *self.evidence_reserved.lock().expect("reservation mutex").entry(user.id).or_default() += budget;
        drop(gate);
        let _reservation = Reservation { pool: self, user_id: user.id, bytes: budget };
        let lease = self.peek_lease(&user, lease_id).await?;
        if !matches!(engine, Engine::Flow { .. }) {
            ios_lease(&lease, engine.tool())?;
        }
        let user_name = user.name.clone();
        let result = self
            .with_lease_keep(&user, lease_id, |ctx, lease, cancel, rt| async move {
                self.record_locked(&user_name, &ctx, &lease, &cancel, &rt, options, input, engine, budget).await
            })
            .await?;
        // After the op lock: a release or the reaper never waits on the upload.
        if self.storage.is_some()
            && let Err(e) = self.publish_run(user.id, &result.manifest.run_id).await
        {
            tracing::warn!(run = %result.manifest.run_id, "the run's files wait on this node: {e:#}");
        }
        Ok(result)
    }

    /// Writes an `error` manifest for a run that did not finish normally, so its partial evidence
    /// stays readable and counts against the quota.
    pub(crate) async fn close_run_with_error(&self, run: &RunRow, verdict: &str, warning: &str) -> Result<()> {
        let dir = evidence::run_dir(&self.config, run.user_id, &run.id);
        std::fs::create_dir_all(&dir)?;
        let lease = self.store.lease(&run.lease_id).await?;
        let user = self.store.user_by_id(run.user_id).await?.map(|u| u.name).unwrap_or_default();
        let device = match &lease {
            Some(l) => self.device_info(l),
            None => DeviceInfo {
                platform: Platform::Ios,
                model: String::new(),
                udid: None,
                device_type: None,
                runtime: None,
            },
        };
        let ended_at = run.ended_at.unwrap_or_else(now);
        let manifest = Manifest {
            schema: evidence::SCHEMA.into(),
            run_id: run.id.clone(),
            kind: run.kind.clone(),
            name: run.name.clone(),
            tags: run.tags.clone(),
            status: "error".into(),
            verdict: verdict.to_string(),
            user,
            lease_id: run.lease_id.clone(),
            device,
            app: None,
            started_at: run.started_at,
            ended_at,
            seiji_version: env!("CARGO_PKG_VERSION").into(),
            input: serde_json::Value::Null,
            steps: serde_json::json!([]),
            files: evidence::hash_tree(&dir)?,
            dropped: Vec::new(),
            warnings: vec![warning.to_string()],
        };
        evidence::write_manifest(&dir, &manifest)?;
        self.end_run(run, &manifest, dir_size(&dir) as i64).await
    }

    /// Ends a run whose manifest `dir` has. Its files stay in `dir`, where its home node serves
    /// them, until [`Pool::publish_run`] puts them in storage.
    async fn end_run(&self, run: &RunRow, manifest: &Manifest, bytes: i64) -> Result<()> {
        let (status, verdict) = (&manifest.status, &manifest.verdict);
        self.store.finish_run(&run.id, status, manifest.ended_at, bytes, verdict, None).await
    }

    /// Uploads the files of an ended run of this node, names their prefix in its row, and
    /// deletes its run dir, holding [`Pool::local_runs`] alone so that no reader loses a file.
    /// `false` when the run dir has no manifest, or when the row is gone (or a retention pass
    /// claimed it) by the time the upload is done: the objects are deleted again then. An upload
    /// that fails halfway leaves objects under the prefix but no manifest; the next try writes
    /// the same keys again, and a retention of the run that never reached storage deletes them.
    pub(crate) async fn publish_run(&self, user_id: i64, run_id: &str) -> Result<bool> {
        let storage = self.stored()?;
        let dir = evidence::run_dir(&self.config, user_id, run_id);
        let Ok(manifest) = evidence::read_manifest(&dir) else { return Ok(false) };
        let prefix = storage.run_prefix(user_id, run_id);
        self.upload_run_files(storage, &prefix, &dir, &manifest).await?;
        if !self.store.set_run_object_key(run_id, &prefix).await? {
            self.delete_run_objects(storage, &prefix, &manifest).await?;
            return Ok(false);
        }
        let _alone = self.local_runs.write().await;
        if let Err(e) = std::fs::remove_dir_all(&dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(run = run_id, "deleting the run's directory after its upload: {e}");
        }
        Ok(true)
    }

    /// Uploads the files `manifest` lists from `dir`, then `manifest.json`, under `prefix`. The
    /// manifest goes last: a prefix with a manifest has every file it lists.
    async fn upload_run_files(&self, storage: &Storage, prefix: &str, dir: &Path, manifest: &Manifest) -> Result<()> {
        stream::iter(&manifest.files)
            .map(Ok)
            .try_for_each_concurrent(STORAGE_PARALLEL, |f| {
                let (key, path) = (format!("{prefix}{}", f.path), dir.join(&f.path));
                async move { storage.put_file(&key, &path).await }
            })
            .await?;
        storage.put_file(&format!("{prefix}{}", evidence::MANIFEST), &dir.join(evidence::MANIFEST)).await
    }

    /// Deletes the objects of the files `manifest` lists under `prefix`, then the manifest's.
    async fn delete_run_objects(&self, storage: &Storage, prefix: &str, manifest: &Manifest) -> Result<()> {
        stream::iter(&manifest.files)
            .map(Ok)
            .try_for_each_concurrent(STORAGE_PARALLEL, |f| {
                let key = format!("{prefix}{}", f.path);
                async move { storage.delete(&key).await }
            })
            .await?;
        storage.delete(&format!("{prefix}{}", evidence::MANIFEST)).await
    }

    /// Deletes a run's objects (the files its stored manifest lists, then the manifest), or its
    /// directory while storage does not have it, and then with storage the objects a failed
    /// upload may have left. Fails only when storage does; objects that are gone already are
    /// fine.
    pub(crate) async fn remove_run_files(&self, run: &RunRow) -> Result<()> {
        let Some(prefix) = &run.object_key else {
            let dir = evidence::run_dir(&self.config, run.user_id, &run.id);
            if let Some(storage) = &self.storage
                && let Ok(manifest) = evidence::read_manifest(&dir)
            {
                self.delete_run_objects(storage, &storage.run_prefix(run.user_id, &run.id), &manifest).await?;
            }
            if let Err(e) = std::fs::remove_dir_all(&dir)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(run = %run.id, "deleting the run's directory: {e}");
            }
            return Ok(());
        };
        let storage = self.stored()?;
        let key = format!("{prefix}{}", evidence::MANIFEST);
        let Some(object) = storage.get(&key, None).await? else { return Ok(()) };
        match serde_json::from_slice::<Manifest>(&object.bytes().await?) {
            Ok(manifest) => self.delete_run_objects(storage, prefix, &manifest).await,
            Err(e) => {
                tracing::warn!(run = %run.id, "its stored manifest is not valid ({e}); only the manifest goes");
                storage.delete(&key).await
            }
        }
    }

    /// This node's storage, for an item that storage has.
    fn stored(&self) -> Result<&Storage> {
        self.storage.as_ref().context("the files are in storage, and this node has no storage section")
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_locked(
        &self,
        user_name: &str,
        ctx: &DeviceCtx,
        lease: &Lease,
        cancel: &CancellationToken,
        rt: &LeaseRuntime,
        options: RunOptions,
        input: serde_json::Value,
        engine: Engine,
        budget: u64,
    ) -> Result<RunResult> {
        let row = RunRow {
            id: format!("r_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            user_id: lease.user_id,
            lease_id: lease.id.clone(),
            kind: engine.kind().to_string(),
            name: options.name.clone(),
            tags: options.tags.clone(),
            status: "running".into(),
            started_at: now(),
            ended_at: None,
            bytes: 0,
            summary: None,
            object_key: None,
        };
        let run = Run {
            daemon_dir: evidence::run_dir(&self.config, lease.user_id, &row.id),
            tenant_dir: ctx.dir().join("runs").join(&row.id),
            row,
            user_name,
            ctx,
            lease,
            cancel,
            rt,
            budget,
        };
        std::fs::create_dir_all(run.daemon_dir.join("steps"))?;
        let prepare = CmdSpec::sh(r#"set -e; mkdir -p "$1/steps"; : > "$1/.started""#, [run.tenant_dir.as_os_str()]);
        self.runner.run(&ctx.account, prepare, Duration::from_secs(30), cancel).await?.check("preparing the run")?;
        self.store.insert_run(&run.row).await?;
        match self.record_body(&run, options, input, engine).await {
            Ok(r) => Ok(r),
            Err(e) => {
                let verdict = format!("{e:#}");
                if let Err(close) = self.close_run_with_error(&run.row, &verdict, "recording the run failed").await {
                    tracing::warn!(run = %run.row.id, "closing a failed run: {close:#}");
                }
                Err(e.context(format!("run {} failed while recording its evidence", run.row.id)))
            }
        }
    }

    async fn record_body(
        &self,
        run: &Run<'_>,
        options: RunOptions,
        input: serde_json::Value,
        engine: Engine,
    ) -> Result<RunResult> {
        let (ctx, lease, cancel, rt, budget) = (run.ctx, run.lease, run.cancel, run.rt, run.budget);
        let (daemon_dir, tenant_dir) = (&run.daemon_dir, &run.tenant_dir);
        let app = rt.app.lock().expect("app mutex").clone();
        let ios = lease.platform == Platform::Ios;
        let mut warnings = Vec::new();
        let mut captures = Vec::new();
        if options.record_video && ios {
            match self.devices.start_capture(ctx, &Capture::Video { dest: tenant_dir.join("video.mp4") }).await {
                Ok(h) => captures.push(h),
                Err(e) => warnings.push(format!("video: {e:#}")),
            }
        }
        if options.capture_logs && ios {
            let predicate = options.log_predicate.clone().or_else(|| {
                let a = app.as_ref()?;
                Some(ios::app_log_predicate(a.bundle_id.as_deref()?, a.executable.as_deref()))
            });
            match predicate {
                Some(predicate) => {
                    let out = daemon_dir.join("app.log");
                    match self.devices.start_capture(ctx, &Capture::Log { predicate, out }).await {
                        Ok(h) => captures.push(h),
                        Err(e) => warnings.push(format!("logs: {e:#}")),
                    }
                }
                None => warnings.push("logs: no app is installed on this lease; pass log_predicate".into()),
            }
        }

        let scratch = self.config.data_dir.join("run");
        let dirs = RunDirs { tenant: tenant_dir, daemon: daemon_dir, scratch: &scratch };
        let outcome = match self.run_engine(ctx, lease, rt, &dirs, cancel, engine).await {
            Ok(o) => o,
            Err(e) => {
                Outcome { status: "error", verdict: format!("{e:#}"), steps: Steps::Inline(serde_json::json!([])) }
            }
        };
        let outcome = if cancel.is_cancelled() && outcome.status != "passed" {
            let verdict = if outcome.verdict.starts_with("the lease was released") {
                outcome.verdict
            } else {
                format!("the lease was released during the run: {}", outcome.verdict)
            };
            Outcome { status: "cancelled", verdict, ..outcome }
        } else {
            outcome
        };

        // Evidence collection: never cancelled, bounded by its own timeouts.
        for h in &captures {
            self.devices.stop_capture(ctx, h).await;
        }
        if ios
            && let Some(exe) = app.as_ref().and_then(|a| a.executable.as_deref())
            && let Err(e) = self.devices.collect_crashes(ctx, tenant_dir, exe).await
        {
            warnings.push(format!("crash reports: {e:#}"));
        }
        let screenshot = if outcome.status != "passed" && outcome.status != "cancelled" {
            self.devices.screenshot(ctx).await.ok()
        } else {
            None
        };
        let log = daemon_dir.join("app.log");
        if let Ok(meta) = std::fs::metadata(&log)
            && meta.len() > budget / 2
        {
            std::fs::OpenOptions::new().write(true).open(&log)?.set_len(budget / 2)?;
            warnings.push(format!("app.log was cut to {} bytes", budget / 2));
        }
        let room = budget.saturating_sub(dir_size(daemon_dir));
        let report = evidence::copy_out(&self.runner, &ctx.account, tenant_dir, daemon_dir, room).await?;
        warnings.extend(report.warnings);
        let cleanup = CmdSpec::new("/bin/rm").arg("-rf").arg(tenant_dir);
        if let Err(e) = self.runner.run(&ctx.account, cleanup, Duration::from_secs(60), &CancellationToken::new()).await
        {
            warnings.push(format!("removing the tenant's copy: {e:#}"));
        }

        // Engines whose steps come from files read them from the daemon's copy.
        let steps = match outcome.steps {
            Steps::Inline(v) => v,
            Steps::Maestro => serde_json::Value::Array(evidence::maestro_steps(&daemon_dir.join("maestro/debug"))),
            Steps::Xctest => {
                serde_json::Value::Array(evidence::xctest_steps(&daemon_dir.join("xctest/xcresult-tests.json")))
            }
        };
        let verdict = if outcome.verdict.is_empty() { test_verdict(&steps) } else { outcome.verdict };
        let mut manifest = Manifest {
            schema: evidence::SCHEMA.into(),
            run_id: run.row.id.clone(),
            kind: run.row.kind.clone(),
            name: options.name,
            tags: options.tags,
            status: outcome.status.to_string(),
            verdict,
            user: run.user_name.to_string(),
            lease_id: lease.id.clone(),
            device: self.device_info(lease),
            app: app.map(|a| serde_json::to_value(a).unwrap_or_default()),
            started_at: run.row.started_at,
            ended_at: now(),
            seiji_version: env!("CARGO_PKG_VERSION").into(),
            input: strip_nulls(input),
            steps: strip_nulls(steps),
            files: Vec::new(),
            dropped: report.dropped,
            warnings,
        };
        manifest.files = evidence::hash_tree(daemon_dir)?;
        evidence::write_manifest(daemon_dir, &manifest)?;
        let (_, manifest_sha256) = evidence::sha256_file(&daemon_dir.join(evidence::MANIFEST))?;
        let bytes = dir_size(daemon_dir) as i64;
        self.end_run(&run.row, &manifest, bytes).await?;
        tracing::info!(run = %run.row.id, lease = %lease.id, status = %manifest.status, bytes, "run recorded");
        Ok(RunResult { manifest, manifest_sha256, screenshot })
    }

    async fn run_engine(
        &self,
        ctx: &DeviceCtx,
        lease: &Lease,
        rt: &LeaseRuntime,
        dirs: &RunDirs<'_>,
        cancel: &CancellationToken,
        engine: Engine,
    ) -> Result<Outcome> {
        match engine {
            Engine::Actions { actions, screenshot_each_step, continue_on_error } => {
                let plan = Plan {
                    actions: &actions,
                    screenshot_each_step,
                    continue_on_error,
                    deadline: Instant::now() + Duration::from_secs(self.config.evidence.max_run_seconds),
                    default_app: Self::default_app(rt),
                };
                let records = actions::execute(self.devices.as_ref(), ctx, dirs, &plan, cancel).await;
                let failed: Vec<_> = records.iter().filter(|r| r.status == StepStatus::Failed).collect();
                let passed = records.iter().filter(|r| r.status == StepStatus::Passed).count();
                let (status, verdict) = match failed.first() {
                    None if passed == records.len() => {
                        ("passed", format!("{passed} of {} steps passed", records.len()))
                    }
                    None if cancel.is_cancelled() => ("cancelled", format!("{passed} of {} steps ran", records.len())),
                    None => {
                        let why = records.iter().find_map(|r| r.error.clone()).unwrap_or_default();
                        ("failed", format!("{passed} of {} steps ran: {why}", records.len()))
                    }
                    Some(f) => (
                        "failed",
                        format!(
                            "step {} ({}) failed: {}{}",
                            f.index + 1,
                            f.action.kind(),
                            f.error.as_deref().unwrap_or("?"),
                            if failed.len() > 1 { format!(" (+{} more)", failed.len() - 1) } else { String::new() }
                        ),
                    ),
                };
                Ok(Outcome { status, verdict, steps: Steps::Inline(serde_json::to_value(&records)?) })
            }
            Engine::Flow { yaml_file, env } => {
                let flow = self.maestro.run_flow(ctx, lease.driver_port, &yaml_file, &env, dirs.tenant, cancel).await?;
                std::fs::create_dir_all(dirs.daemon.join("maestro"))?;
                std::fs::write(dirs.daemon.join("maestro/output.txt"), flow.output.text())?;
                let last =
                    flow.output.text().lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                let (status, verdict) = if flow.passed {
                    ("passed", "the flow passed".to_string())
                } else if flow.output.timed_out {
                    ("failed", "the flow timed out (maestro.flowTimeoutSeconds)".to_string())
                } else {
                    (
                        "failed",
                        format!(
                            "the flow failed (exit {}): {last}",
                            flow.output.code.map_or("signal".into(), |c| c.to_string())
                        ),
                    )
                };
                Ok(Outcome { status, verdict, steps: Steps::Maestro })
            }
            Engine::Xctest { filename, build, opts } => {
                let out_dir = dirs.tenant.join("xctest");
                let timeout = Duration::from_secs(self.config.xctest.timeout_seconds);
                let r = self.devices.run_xctest(ctx, &build.path, &filename, &opts, &out_dir, timeout, cancel).await?;
                std::fs::create_dir_all(dirs.daemon.join("xctest"))?;
                std::fs::write(dirs.daemon.join("xctest/output-tail.txt"), &r.output_tail)?;
                let (status, verdict) = match r.exit_code {
                    _ if r.cancelled => ("cancelled", "the lease was released".to_string()),
                    _ if r.timed_out => ("failed", "xcodebuild timed out (xctest.timeoutSeconds)".to_string()),
                    Some(0) => ("passed", String::new()),
                    // xcodebuild exits 65 when tests fail.
                    Some(65) => ("failed", String::new()),
                    code => (
                        "error",
                        format!(
                            "xcodebuild exited {}: {}",
                            code.map_or("by signal".into(), |c| c.to_string()),
                            crate::exec::tail(r.output_tail.trim(), 400)
                        ),
                    ),
                };
                Ok(Outcome { status, verdict, steps: Steps::Xctest })
            }
        }
    }

    pub async fn list_runs(
        &self,
        user: &User,
        status: Option<&str>,
        tag: Option<&str>,
        limit: i64,
    ) -> Result<Vec<RunView>> {
        if let Some(s) = status
            && !["running", "passed", "failed", "error", "cancelled"].contains(&s)
        {
            bail!("status must be running, passed, failed, error or cancelled");
        }
        Ok(self.store.runs(user.id, status, tag, limit.clamp(1, 200)).await?.into_iter().map(RunView::from).collect())
    }

    /// One of the caller's finished runs: its manifest, and where its files are. The files are
    /// in storage once the run ended, or, while storage does not have them (no `storage`
    /// section, or an upload that failed), on its home node only; another node refuses then.
    pub async fn run_manifest(&self, user: &User, run_id: &str) -> Result<RunEvidence> {
        // Taken before the row is read: a run dir that the row says is here stays until this
        // reader is done ([`Pool::publish_run`]).
        let reading = self.local_runs.clone().read_owned().await;
        let run = self.store.run(run_id, user.id).await?.with_context(|| format!("no run {run_id:?} for you"))?;
        if run.status == "running" {
            bail!("run {run_id} is still running");
        }
        let (bytes, files) = match &run.object_key {
            Some(prefix) => {
                let key = format!("{prefix}{}", evidence::MANIFEST);
                let object = self.stored()?.get(&key, None).await?;
                let object = object.with_context(|| format!("the manifest of run {run_id} is missing from storage"))?;
                (object.bytes().await?.to_vec(), Place::Stored(prefix.clone()))
            }
            None => {
                let home = self.store.lease(&run.lease_id).await?.map(|l| l.node_id);
                if let Some(node) = home.filter(|n| *n != self.config.node().node_id) {
                    match self.storage {
                        Some(_) => bail!(
                            "the files of run {run_id} are on node {node} and not in storage yet; try again later"
                        ),
                        None => bail!(
                            "the files of run {run_id} are on node {node}; this cluster has no storage section, so only that node reads them"
                        ),
                    }
                }
                let dir = evidence::run_dir(&self.config, user.id, run_id);
                (std::fs::read(dir.join(evidence::MANIFEST)).context("the run has no manifest yet")?, Place::Local(dir))
            }
        };
        let reading = matches!(files, Place::Local(_)).then_some(reading);
        Ok(RunEvidence {
            manifest: serde_json::from_slice(&bytes).context("reading the run's manifest")?,
            manifest_sha256: hex::encode(Sha256::digest(&bytes)),
            manifest_bytes: bytes.len() as u64,
            files,
            _reading: reading,
        })
    }

    /// A file of one of the caller's finished runs that its manifest lists, or `manifest.json`.
    pub async fn run_file(&self, user: &User, run_id: &str, rel: &str) -> Result<RunFile> {
        let ev = self.run_manifest(user, run_id).await?;
        if rel == evidence::MANIFEST {
            return Ok(RunFile {
                bytes: ev.manifest_bytes,
                place: ev.files.join(evidence::MANIFEST),
                _reading: ev._reading,
            });
        }
        let entry = evidence::listed(&ev.manifest, rel)?;
        Ok(RunFile { bytes: entry.bytes, place: ev.files.join(&entry.path), _reading: ev._reading })
    }

    /// A run file as a stream, with its length when known.
    pub async fn open_run_file(
        &self,
        file: &RunFile,
    ) -> Result<(BoxStream<'static, std::io::Result<Bytes>>, Option<u64>)> {
        match &file.place {
            Place::Local(path) => {
                let f = tokio::fs::File::open(path).await.context("opening the file")?;
                let len = f.metadata().await?.len();
                Ok((tokio_util::io::ReaderStream::new(f).boxed(), Some(len)))
            }
            Place::Stored(key) => {
                let object = self.stored()?.get(key, None).await?.context("the file is missing from storage")?;
                let len = object.content_length();
                Ok((object.into_stream().boxed(), len))
            }
        }
    }

    /// The bytes of a run file: all of them, or with `tail` only the last `tail`.
    pub async fn read_run_file(&self, file: &RunFile, tail: Option<u64>) -> Result<Vec<u8>> {
        match &file.place {
            Place::Local(path) => {
                use std::io::{Read, Seek, SeekFrom};
                let mut f = std::fs::File::open(path).context("opening the file")?;
                let len = f.metadata()?.len();
                let max = tail.unwrap_or(len);
                f.seek(SeekFrom::Start(len.saturating_sub(max)))?;
                let mut buf = Vec::with_capacity(max.min(len) as usize);
                f.take(max).read_to_end(&mut buf)?;
                Ok(buf)
            }
            Place::Stored(key) => {
                let object = self.stored()?.get(key, tail).await?.context("the file is missing from storage")?;
                Ok(object.bytes().await?.to_vec())
            }
        }
    }

    /// Builds `evidence.zip` of a finished run at `dest`: its files and `manifest.json`, under a
    /// top folder named `run_id`. A run in storage is fetched into `<dataDir>/run/` first, and
    /// that copy deleted after.
    pub async fn evidence_zip(&self, run_id: &str, ev: &RunEvidence, dest: &Path) -> Result<()> {
        let prefix = match &ev.files {
            Place::Local(dir) => return evidence::zip(dir, dest).await,
            Place::Stored(prefix) => prefix,
        };
        let storage = self.stored()?;
        let scratch = self.config.data_dir.join("run").join(format!("zip-{}", uuid::Uuid::new_v4().simple()));
        let dir = scratch.join(run_id);
        let fetched = async {
            for f in &ev.manifest.files {
                crate::storage::check_relative(&f.path)?;
                std::fs::create_dir_all(dir.join(&f.path).parent().context("a file without a directory")?)?;
            }
            std::fs::create_dir_all(&dir)?;
            let paths = ev.manifest.files.iter().map(|f| f.path.as_str()).chain([evidence::MANIFEST]);
            stream::iter(paths)
                .map(Ok)
                .try_for_each_concurrent(STORAGE_PARALLEL, |rel| {
                    let (key, path) = (format!("{prefix}{rel}"), dir.join(rel));
                    async move { storage.download(&key, &path).await.map(|_| ()) }
                })
                .await
        };
        let zipped = match fetched.await {
            Ok(()) => evidence::zip(&dir, dest).await,
            Err(e) => Err(e),
        };
        if let Err(e) = std::fs::remove_dir_all(&scratch) {
            tracing::warn!(run = run_id, "deleting the copy behind evidence.zip: {e}");
        }
        zipped
    }

    /// Base URL of a run's HTTP files (absolute with `listen.publicUrl`).
    pub fn run_url(&self, run_id: &str) -> String {
        let base = self.config.listen.public_url.as_deref().unwrap_or("").trim_end_matches('/');
        format!("{base}/v1/runs/{run_id}")
    }
}

/// Where the files of a finished run are, or one of them.
#[derive(Debug, Clone)]
pub enum Place {
    /// This node's disk: the run dir, or a file in it.
    Local(PathBuf),
    /// Storage: the key prefix of the run's objects, or one object's key.
    Stored(String),
}

impl Place {
    fn join(&self, rel: &str) -> Place {
        match self {
            Place::Local(dir) => Place::Local(dir.join(rel)),
            Place::Stored(prefix) => Place::Stored(format!("{prefix}{rel}")),
        }
    }
}

/// A finished run as its readers see it.
pub struct RunEvidence {
    pub manifest: Manifest,
    /// The SHA-256 of `manifest.json` as kept.
    pub manifest_sha256: String,
    manifest_bytes: u64,
    pub files: Place,
    /// Keeps a run dir on this node in place while this is read.
    _reading: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

/// One file of a finished run: its size, and where it is.
pub struct RunFile {
    pub bytes: u64,
    place: Place,
    _reading: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
}

fn test_verdict(steps: &serde_json::Value) -> String {
    let Some(steps) = steps.as_array() else { return String::new() };
    let count = |s: &str| steps.iter().filter(|t| t.get("status").and_then(|v| v.as_str()) == Some(s)).count();
    format!(
        "{} tests: {} passed, {} failed, {} skipped",
        steps.len(),
        count("passed"),
        count("failed"),
        count("skipped")
    )
}
