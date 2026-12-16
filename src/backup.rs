//! Backups of the store in the bucket of `storage`, with no leader. Every hour one node claims
//! the hour in `backups` (a conditional write), writes the whole store as one gzip-compressed
//! SQLite database, uploads it with a `<key>.sha256` file beside it, records its size and
//! SHA-256, then deletes the backups older than `backup.keepDays`. A claim whose node stopped
//! midway is taken over after [`TAKEOVER_SECONDS`]; a failed backup waits for the next hour.
//! [`restore`] loads a backup into an empty store (`seiji cluster restore`).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::config::{self, Config, StoreKind};
use crate::evidence::sha256_file;
use crate::pool::Pool;
use crate::storage::Storage;
use crate::store::{self, Store, now};

/// A claim this old that is neither done nor failed belongs to a node that stopped midway:
/// another node takes it over.
pub const TAKEOVER_SECONDS: i64 = 30 * 60;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// A backup this node uploaded.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Taken {
    pub key: String,
    /// Bytes of the compressed file.
    pub size: i64,
    /// SHA-256 of the compressed file, in hex.
    pub sha256: String,
    /// The backups older than `backup.keepDays` deleted after it.
    pub pruned: usize,
}

/// A backup that a node claimed and takes on its own task (`POST /v1/admin/backups`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Started {
    pub key: String,
    pub node: String,
}

/// A directory deleted with what it holds when this drops, also when the task that holds it is
/// cancelled midway (a dropped request, a shutdown).
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The key of the SHA-256 file beside the backup `key`.
pub fn checksum_key(key: &str) -> String {
    format!("{key}.sha256")
}

/// The hourly backup at `at`, when this node gets the hour: a new hour, or one whose claim
/// another node left unfinished for [`TAKEOVER_SECONDS`]. `None` when another node has it, or
/// had it.
pub async fn hourly(pool: &Pool, at: i64) -> Result<Option<Taken>> {
    let storage = pool.storage.as_ref().context("this node has no storage section")?;
    let hour = at - at.rem_euclid(HOUR);
    let key = storage.backup_key(hour, &pool.config.node().node_id, None);
    let id = format!("hourly-{}", hour / HOUR);
    if !pool.store.claim_backup(&id, &pool.config.node().node_id, &key, at, TAKEOVER_SECONDS).await? {
        return Ok(None);
    }
    take(&pool.config, &pool.store, storage, &id, &key, at).await.map(Some)
}

/// A backup at once, whatever the hour (`seiji cluster backup now` on the store's host).
pub async fn take_now(config: &Config, store: &Store, storage: &Storage) -> Result<Taken> {
    let (id, key, at) = claim_now(config, store, storage).await?;
    take(config, store, storage, &id, &key, at).await
}

/// A backup at once on a task of its own (`POST /v1/admin/backups`): claims it, then answers
/// with its key while the task writes and uploads it, so that neither a client's timeout nor a
/// dropped connection stops it midway. `seiji cluster backup list` shows how it went.
pub async fn start_now(pool: &Arc<Pool>) -> Result<Started> {
    let storage = pool.storage.as_ref().context("this node has no storage section")?;
    let (id, key, at) = claim_now(&pool.config, &pool.store, storage).await?;
    let started = Started { key: key.clone(), node: pool.config.node().node_id.clone() };
    let pool = pool.clone();
    tokio::spawn(async move {
        let Some(storage) = pool.storage.as_ref() else { return };
        match take(&pool.config, &pool.store, storage, &id, &key, at).await {
            Ok(t) => tracing::info!(key = %t.key, size = t.size, pruned = t.pruned, "backed up the store"),
            Err(e) => tracing::warn!("backup of the store: {e:#}"),
        }
    });
    Ok(started)
}

/// Claims a new backup at once. Returns its id, key and time.
async fn claim_now(config: &Config, store: &Store, storage: &Storage) -> Result<(String, String, i64)> {
    let at = now();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let key = storage.backup_key(at, &config.node().node_id, Some(&id[..8]));
    if !store.claim_backup(&id, &config.node().node_id, &key, at, TAKEOVER_SECONDS).await? {
        bail!("the new backup's claim did not apply");
    }
    Ok((id, key, at))
}

/// Takes backup `id`, which this node claimed at `at`: uploads the store as `key`, records it,
/// and deletes the backups older than `backup.keepDays`. Only a backup that went through deletes
/// older ones.
async fn take(config: &Config, store: &Store, storage: &Storage, id: &str, key: &str, at: i64) -> Result<Taken> {
    let node = &config.node().node_id;
    // It holds a copy of the whole store: gone however this ends.
    let scratch = Scratch(config.data_dir.join("run").join(format!("backup-{}", uuid::Uuid::new_v4().simple())));
    let uploaded = upload(store, storage, &scratch.0, key).await;
    drop(scratch);
    let (size, sha256) = match uploaded {
        Ok(done) => done,
        Err(e) => {
            if let Err(f) = store.fail_backup(id, node, at, &format!("{e:#}")).await {
                tracing::warn!(backup = id, "recording the failed backup: {f:#}");
            }
            return Err(e.context(format!("backing up the store to {key}")));
        }
    };
    if !store.finish_backup(id, node, at, size, &sha256, now()).await? {
        // Another node took the claim over meanwhile: its backup counts.
        delete(storage, key).await?;
        bail!("another node took backup {id} over while this node uploaded it");
    }
    let pruned = match prune(store, storage, at - config.backup.keep_days * DAY).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!("deleting the backups older than {} days: {e:#}", config.backup.keep_days);
            0
        }
    };
    Ok(Taken { key: key.to_string(), size, sha256, pruned })
}

/// Writes the store into the new directory `scratch`, checks the file, uploads it as `key` and
/// its SHA-256 file beside it. Returns the file's size and SHA-256.
async fn upload(store: &Store, storage: &Storage, scratch: &Path, key: &str) -> Result<(i64, String)> {
    /// One dump at a time on a node: rqlite refuses a second `/db/backup` while one runs
    /// ("CAS conflict"), for example an hourly backup and a `backup now` together.
    static DUMP: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    std::fs::create_dir_all(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    let file = scratch.join("seiji.sqlite.gz");
    {
        let _one = DUMP.lock().await;
        store.write_backup(&file).await?;
    }
    let checked = file.clone();
    let (size, sha256) = tokio::task::spawn_blocking(move || check(&checked)).await.context("checking failed")??;
    storage.put_file(key, &file).await?;
    let sum = scratch.join("seiji.sqlite.gz.sha256");
    let name = key.rsplit('/').next().unwrap_or(key);
    std::fs::write(&sum, format!("{sha256}  {name}\n")).with_context(|| format!("writing {}", sum.display()))?;
    storage.put_file(&checksum_key(key), &sum).await?;
    Ok((size, sha256))
}

/// The size and SHA-256 of the gzip file `file`, once it decompresses whole into a SQLite
/// database: a backup cut short fails here.
fn check(file: &Path) -> Result<(i64, String)> {
    let (size, sha256) = sha256_file(file)?;
    let opened = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    let mut gz = flate2::read::GzDecoder::new(std::io::BufReader::new(opened));
    let mut head = [0u8; 16];
    gz.read_exact(&mut head).context("the backup does not decompress")?;
    if &head != b"SQLite format 3\0" {
        bail!("the backup is not a SQLite database");
    }
    std::io::copy(&mut gz, &mut std::io::sink()).context("the backup does not decompress whole")?;
    Ok((size as i64, sha256))
}

/// Deletes the backup `key` and its SHA-256 file. Objects that are not there are fine.
async fn delete(storage: &Storage, key: &str) -> Result<()> {
    storage.delete(key).await?;
    storage.delete(&checksum_key(key)).await
}

/// Deletes the backups claimed before `before`: their objects, then their rows.
async fn prune(store: &Store, storage: &Storage, before: i64) -> Result<usize> {
    let old = store.backups_before(before).await?;
    for b in &old {
        delete(storage, &b.object_key).await?;
        store.delete_backup(&b.id, before).await?;
    }
    Ok(old.len())
}

/// Runs the hourly backup until `shutdown`, when the config has `storage` and `backup.enabled`:
/// at start, then within the first two minutes of every hour. When another node has the hour,
/// this node looks again after [`TAKEOVER_SECONDS`], to take over a claim whose node stopped.
/// It runs on its own task, never on the reaper's path.
pub fn spawn(pool: &Arc<Pool>, shutdown: CancellationToken) {
    if pool.storage.is_none() || !pool.config.backup.enabled {
        return;
    }
    let pool = pool.clone();
    tokio::spawn(async move {
        loop {
            let at = now();
            let next_hour = HOUR - at.rem_euclid(HOUR) + rand::random_range(0..120);
            let wait = match hourly(&pool, at).await {
                Ok(Some(t)) => {
                    tracing::info!(key = %t.key, size = t.size, pruned = t.pruned, "backed up the store");
                    next_hour
                }
                Ok(None) => next_hour.min(TAKEOVER_SECONDS),
                Err(e) => {
                    tracing::warn!("backup of the store: {e:#}; the next hour tries again");
                    next_hour
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(wait as u64)) => {}
                _ = shutdown.cancelled() => return,
            }
        }
    });
}

/// Where `seiji cluster restore` loads a backup.
pub enum Target {
    /// An empty rqlite.
    Rqlite(config::Store),
    /// A new SQLite file.
    Sqlite(PathBuf),
}

impl Target {
    /// `--into`: an `http://` or `https://` URL is an rqlite, reached with the TLS files of
    /// `store`; anything else is the path of a new SQLite file.
    pub fn parse(into: &str, store: &config::Store) -> Target {
        if into.starts_with("http://") || into.starts_with("https://") {
            Target::Rqlite(config::Store { kind: StoreKind::Rqlite, url: Some(into.to_string()), ..store.clone() })
        } else {
            Target::Sqlite(PathBuf::from(into))
        }
    }
}

/// A store that a restore loaded, and the SHA-256 of the backup it came from.
pub struct Restored {
    pub store: Store,
    pub sha256: String,
}

/// Loads the backup `source` into `target`, which must be empty: an rqlite with no table, or a
/// SQLite file that does not exist, with no `-wal`, `-shm` or `-journal` file beside it.
/// `source` is a file on this host when there is one, else a key in `storage`. Its SHA-256 must
/// be `sha256`, or else the one in the `.sha256` file beside it; without either, it is refused.
/// The download and the decompressed database go into a new directory in `scratch`, deleted
/// after.
pub async fn restore(
    storage: Option<&Storage>,
    source: &str,
    sha256: Option<&str>,
    target: &Target,
    scratch: &Path,
) -> Result<Restored> {
    match target {
        Target::Rqlite(cfg) => store::require_empty_rqlite(cfg).await?,
        Target::Sqlite(path) => store::require_new_sqlite(path)?,
    }
    let scratch = Scratch(scratch.join(format!("seiji-restore-{}", uuid::Uuid::new_v4().simple())));
    std::fs::create_dir_all(&scratch.0).with_context(|| format!("creating {}", scratch.0.display()))?;
    restore_with(&scratch.0, storage, source, sha256, target).await
}

async fn restore_with(
    scratch: &Path,
    storage: Option<&Storage>,
    source: &str,
    sha256: Option<&str>,
    target: &Target,
) -> Result<Restored> {
    let no_checksum = || format!("no checksum for {source}: give --sha256, or keep {source}.sha256 beside it");
    let local = Path::new(source);
    let (file, checksum) = if local.is_file() {
        let checksum = match sha256 {
            Some(s) => s.to_string(),
            None => match std::fs::read_to_string(checksum_key(source)) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(no_checksum()),
                Err(e) => return Err(anyhow::Error::new(e).context(format!("reading {}", checksum_key(source)))),
            },
        };
        (local.to_path_buf(), checksum)
    } else {
        let storage = storage.with_context(|| {
            format!("{source} is not a file on this host, and the config has no storage section to read it from")
        })?;
        let file = scratch.join("backup.sqlite.gz");
        storage.download(source, &file).await?;
        let checksum = match sha256 {
            Some(s) => s.to_string(),
            None => match storage.get(&checksum_key(source), None).await? {
                Some(object) => String::from_utf8_lossy(&object.bytes().await?).into_owned(),
                None => bail!(no_checksum()),
            },
        };
        (file, checksum)
    };
    let want = checksum.split_whitespace().next().unwrap_or_default().to_ascii_lowercase();
    if want.len() != 64 || !want.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the checksum of {source} is not a SHA-256 in hex: {:?}", checksum.trim());
    }
    let (gz, image, expected) = (file, scratch.join("seiji.sqlite"), want.clone());
    let unpacked = image.clone();
    // The file decompresses only once its SHA-256 matches.
    let got = tokio::task::spawn_blocking(move || -> Result<String> {
        let (_, got) = sha256_file(&gz)?;
        if got == expected {
            gunzip(&gz, &unpacked)?;
        }
        Ok(got)
    });
    let got = got.await.context("reading the backup failed")??;
    if got != want {
        bail!("{source} does not match its checksum: its SHA-256 is {got}, the checksum says {want}");
    }
    let store = match target {
        Target::Rqlite(cfg) => store::restore_rqlite(&image, cfg).await?,
        Target::Sqlite(path) => store::restore_sqlite(&image, path).await?,
    };
    Ok(Restored { store, sha256: got })
}

/// Decompresses the gzip file `src` into the new file `dest`.
fn gunzip(src: &Path, dest: &Path) -> Result<()> {
    let opened = std::fs::File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let mut gz = flate2::read::GzDecoder::new(std::io::BufReader::new(opened));
    let mut out = std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    std::io::copy(&mut gz, &mut out).context("the backup does not decompress")?;
    Ok(())
}
