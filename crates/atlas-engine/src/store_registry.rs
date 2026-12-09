//! User-level registry of created Atlas SQLite databases and CAS cache
//! directories (`~/.atlas-store`).
//!
//! Whenever Atlas creates or initializes a persistent database (via CLI
//! `index`/`sync`/TUI or MCP `project(action="open")`) or opens a disk CAS
//! directory (`--cas-dir`), it records a deduplicated entry in `~/.atlas-store`
//! so `atlas store` can summarize total Atlas disk usage across repositories
//! and safely prune or clean stale databases.
//!
//! ## Safety & Concurrency Invariants
//! - **Fail-open recording**: `record_db_best_effort` and
//!   `record_cas_dir_best_effort` log a warning on error and never fail normal
//!   indexing, sync, TUI, or MCP operations.
//! - **Atomic persistence**: updates acquire a short-lived lock file
//!   (`<registry>.lock`, with stale-lock recovery and RAII drop cleanup), write
//!   JSON to a sibling temp file, `sync_all()`, and atomically `rename`.
//! - **Surgical cleanup**: `clean` only removes the recorded DB file, its
//!   SQLite sidecars (`-wal`, `-shm`, `-journal`), matching `.corrupt.*`
//!   backups, and an empty `.atlas` parent directory. It never deletes user
//!   source files and checks `exclusive_lock_held_by_other()` before deleting
//!   unless `force` is requested.
//! - **Test isolation**: unless `ATLAS_STORE_REGISTRY` is explicitly set,
//!   default recording is suppressed in unit tests (`cfg!(test)`) and Cargo
//!   `target/.../deps/` test-harness binaries so `cargo test` never pollutes a
//!   developer's `~/.atlas-store`.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::Store;

/// Default filename inside the user's home directory.
pub const DEFAULT_STORE_REGISTRY_FILENAME: &str = ".atlas-store";
/// Environment variable overriding the default `~/.atlas-store` path.
/// Set to `""`, `"0"`, `"false"`, `"off"`, or `"none"` to disable recording.
pub const ENV_ATLAS_STORE_REGISTRY: &str = "ATLAS_STORE_REGISTRY";

const REGISTRY_SCHEMA_VERSION: u32 = 1;
const LOCK_STALE_SECS: u64 = 30;
const LOCK_WAIT_TIMEOUT: Duration = Duration::from_millis(500);

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Serialized schema persisted in `~/.atlas-store`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct StoreRegistryFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: Vec<StoreRegistryEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cas_dirs: Vec<StoreCasEntry>,
}

fn default_version() -> u32 {
    REGISTRY_SCHEMA_VERSION
}

impl Default for StoreRegistryFile {
    fn default() -> Self {
        Self {
            version: REGISTRY_SCHEMA_VERSION,
            entries: Vec::new(),
            cas_dirs: Vec::new(),
        }
    }
}

/// One recorded persistent Atlas SQLite database entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreRegistryEntry {
    /// Canonical (or raw if removed) path to `atlas.db`.
    pub db_path: PathBuf,
    /// Project root directory associated with this database, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<PathBuf>,
    /// Unix timestamp (seconds) when this DB was first recorded.
    pub created_at: u64,
    /// Unix timestamp (seconds) when this DB was most recently opened/created.
    pub last_opened_at: u64,
}

/// One recorded shared CAS cache directory entry (`--cas-dir`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoreCasEntry {
    /// Canonical (or raw if removed) path to the CAS cache directory.
    pub path: PathBuf,
    /// Unix timestamp (seconds) when this CAS directory was first recorded.
    pub created_at: u64,
    /// Unix timestamp (seconds) when this CAS directory was most recently opened.
    pub last_used_at: u64,
}

/// Live disk inspection for one recorded database entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntryStats {
    pub entry: StoreRegistryEntry,
    pub exists: bool,
    pub project_exists: bool,
    pub db_bytes: u64,
    pub wal_shm_bytes: u64,
    pub backup_bytes: u64,
    pub total_bytes: u64,
    pub file_count: usize,
    pub last_modified_at: Option<u64>,
}

/// Live disk inspection for one recorded CAS cache directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreCasStats {
    pub entry: StoreCasEntry,
    pub exists: bool,
    pub total_bytes: u64,
    pub file_count: usize,
}

/// Aggregate disk-usage summary across all recorded Atlas stores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreUsageSummary {
    pub registry_path: PathBuf,
    pub entries: Vec<StoreEntryStats>,
    pub cas_dirs: Vec<StoreCasStats>,
    pub total_entries: usize,
    pub existing_entries: usize,
    pub missing_entries: usize,
    pub total_db_bytes: u64,
    pub total_wal_shm_bytes: u64,
    pub total_backup_bytes: u64,
    pub total_cas_bytes: u64,
    pub total_bytes: u64,
}

/// Filter selecting which recorded databases `StoreRegistry::clean` operates on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreCleanFilter {
    /// Match a single project root or exact DB path.
    Project(PathBuf),
    /// Match entries untouched for at least the given number of days.
    OlderThanDays(u64),
    /// Match all recorded databases.
    All,
}

/// Outcome of a single skipped database during cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreSkippedEntry {
    pub db_path: PathBuf,
    pub reason: String,
}

/// Outcome returned by [`StoreRegistry::prune_missing`] and [`StoreRegistry::clean`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreCleanReport {
    pub dry_run: bool,
    pub removed_dbs: Vec<PathBuf>,
    pub pruned_missing_dbs: Vec<PathBuf>,
    pub removed_cas_dirs: Vec<PathBuf>,
    pub pruned_missing_cas_dirs: Vec<PathBuf>,
    pub skipped: Vec<StoreSkippedEntry>,
    pub bytes_reclaimed: u64,
    pub files_removed: usize,
}

/// Handle to the `~/.atlas-store` registry file.
#[derive(Debug, Clone)]
pub struct StoreRegistry {
    path: PathBuf,
}

impl StoreRegistry {
    /// Open a registry backed by an explicit file path (e.g. `~/.atlas-store`
    /// or a test temporary path).
    pub fn open(path: PathBuf) -> Self {
        Self { path }
    }

    /// Resolve the default user-level registry path (`~/.atlas-store` or
    /// `ATLAS_STORE_REGISTRY`).
    ///
    /// Returns `None` if recording is explicitly disabled via
    /// `ATLAS_STORE_REGISTRY=off|none|0|false|""`, if no home directory can be
    /// resolved, or when running inside unit tests / Cargo `target/.../deps/`
    /// test harness binaries without `ATLAS_STORE_REGISTRY` explicitly set.
    pub fn default_path() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os(ENV_ATLAS_STORE_REGISTRY) {
            let trimmed = raw.to_string_lossy().trim().to_string();
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "none"
                )
            {
                return None;
            }
            return Some(PathBuf::from(trimmed));
        }

        if cfg!(test) || is_cargo_test_harness_binary() {
            return None;
        }

        home_dir().map(|home| home.join(DEFAULT_STORE_REGISTRY_FILENAME))
    }

    /// Resolve the CLI-facing registry path (ignores test-harness suppression so
    /// explicit CLI commands like `atlas store` always target `~/.atlas-store`
    /// unless overridden by `ATLAS_STORE_REGISTRY` or `--registry`).
    pub fn cli_default_path() -> anyhow::Result<PathBuf> {
        if let Some(raw) = std::env::var_os(ENV_ATLAS_STORE_REGISTRY) {
            let trimmed = raw.to_string_lossy().trim().to_string();
            if !trimmed.is_empty()
                && !matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "none"
                )
            {
                return Ok(PathBuf::from(trimmed));
            }
        }
        home_dir()
            .map(|home| home.join(DEFAULT_STORE_REGISTRY_FILENAME))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Could not determine user home directory for ~/{DEFAULT_STORE_REGISTRY_FILENAME}; pass --registry <PATH> or set {ENV_ATLAS_STORE_REGISTRY}."
                )
            })
    }

    /// Return the backing registry file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Best-effort hook called whenever Atlas creates/initializes a persistent DB.
    ///
    /// Never fails the caller; logs a warning on I/O or lock errors.
    pub fn record_db_best_effort(db_path: &Path, project_root: Option<&Path>) {
        if db_path.as_os_str() == ":memory:" {
            return;
        }
        let Some(registry_path) = Self::default_path() else {
            return;
        };
        let registry = Self::open(registry_path);
        if let Err(err) = registry.record_db(db_path, project_root) {
            tracing::warn!(
                registry = %registry.path.display(),
                db_path = %db_path.display(),
                ?err,
                "Failed to update Atlas store registry (continuing)"
            );
        }
    }

    /// Best-effort hook called whenever Atlas opens a disk CAS cache directory.
    pub fn record_cas_dir_best_effort(cas_dir: &Path) {
        let Some(registry_path) = Self::default_path() else {
            return;
        };
        let registry = Self::open(registry_path);
        if let Err(err) = registry.record_cas_dir(cas_dir) {
            tracing::warn!(
                registry = %registry.path.display(),
                cas_dir = %cas_dir.display(),
                ?err,
                "Failed to record CAS directory in Atlas store registry (continuing)"
            );
        }
    }

    /// Record or touch a persistent database entry in this registry.
    pub fn record_db(&self, db_path: &Path, project_root: Option<&Path>) -> anyhow::Result<()> {
        if db_path.as_os_str() == ":memory:" {
            return Ok(());
        }
        let canonical_db = canonical_or_original(db_path);
        let inferred_root = project_root
            .map(canonical_or_original)
            .or_else(|| infer_project_root_from_db(&canonical_db));
        let now = unix_now_secs();

        self.with_locked_mutation(|file| {
            if let Some(existing) = file.entries.iter_mut().find(|e| e.db_path == canonical_db) {
                existing.last_opened_at = existing.last_opened_at.max(now);
                if existing.project_root.is_none() || inferred_root.is_some() {
                    existing.project_root = inferred_root.or(existing.project_root.take());
                }
            } else {
                file.entries.push(StoreRegistryEntry {
                    db_path: canonical_db,
                    project_root: inferred_root,
                    created_at: now,
                    last_opened_at: now,
                });
            }
            file.entries.sort_by(|a, b| a.db_path.cmp(&b.db_path));
            Ok(())
        })
    }

    /// Record or touch a shared CAS cache directory in this registry.
    pub fn record_cas_dir(&self, cas_dir: &Path) -> anyhow::Result<()> {
        let canonical_cas = canonical_or_original(cas_dir);
        let now = unix_now_secs();

        self.with_locked_mutation(|file| {
            if let Some(existing) = file.cas_dirs.iter_mut().find(|c| c.path == canonical_cas) {
                existing.last_used_at = existing.last_used_at.max(now);
            } else {
                file.cas_dirs.push(StoreCasEntry {
                    path: canonical_cas,
                    created_at: now,
                    last_used_at: now,
                });
            }
            file.cas_dirs.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(())
        })
    }

    /// Inspect all recorded databases and CAS directories and compute live disk usage.
    pub fn inspect(&self) -> anyhow::Result<StoreUsageSummary> {
        let file = self.load_unlocked()?;
        let entries: Vec<StoreEntryStats> =
            file.entries.into_iter().map(inspect_db_entry).collect();
        let cas_dirs: Vec<StoreCasStats> =
            file.cas_dirs.into_iter().map(inspect_cas_entry).collect();

        let total_entries = entries.len();
        let existing_entries = entries.iter().filter(|e| e.exists).count();
        let missing_entries = total_entries - existing_entries;
        let total_db_bytes: u64 = entries.iter().map(|e| e.db_bytes).sum();
        let total_wal_shm_bytes: u64 = entries.iter().map(|e| e.wal_shm_bytes).sum();
        let total_backup_bytes: u64 = entries.iter().map(|e| e.backup_bytes).sum();
        let total_cas_bytes: u64 = cas_dirs.iter().map(|c| c.total_bytes).sum();
        let total_bytes =
            total_db_bytes + total_wal_shm_bytes + total_backup_bytes + total_cas_bytes;

        Ok(StoreUsageSummary {
            registry_path: self.path.clone(),
            entries,
            cas_dirs,
            total_entries,
            existing_entries,
            missing_entries,
            total_db_bytes,
            total_wal_shm_bytes,
            total_backup_bytes,
            total_cas_bytes,
            total_bytes,
        })
    }

    /// Remove registry entries whose backing database (or CAS directory) no longer
    /// exists on disk. Never deletes any files on disk.
    pub fn prune_missing(&self, dry_run: bool) -> anyhow::Result<StoreCleanReport> {
        let mut report = StoreCleanReport {
            dry_run,
            ..Default::default()
        };

        if dry_run {
            let file = self.load_unlocked()?;
            for entry in &file.entries {
                if !inspect_db_entry(entry.clone()).exists {
                    report.pruned_missing_dbs.push(entry.db_path.clone());
                }
            }
            for cas in &file.cas_dirs {
                if !cas.path.exists() {
                    report.pruned_missing_cas_dirs.push(cas.path.clone());
                }
            }
            return Ok(report);
        }

        self.with_locked_mutation(|file| {
            let mut kept_entries = Vec::with_capacity(file.entries.len());
            for entry in std::mem::take(&mut file.entries) {
                if inspect_db_entry(entry.clone()).exists {
                    kept_entries.push(entry);
                } else {
                    report.pruned_missing_dbs.push(entry.db_path);
                }
            }
            file.entries = kept_entries;

            let mut kept_cas = Vec::with_capacity(file.cas_dirs.len());
            for cas in std::mem::take(&mut file.cas_dirs) {
                if cas.path.exists() {
                    kept_cas.push(cas);
                } else {
                    report.pruned_missing_cas_dirs.push(cas.path);
                }
            }
            file.cas_dirs = kept_cas;
            Ok(())
        })?;

        Ok(report)
    }

    /// Delete matching Atlas database files (and optionally recorded CAS caches)
    /// and remove cleaned entries from `~/.atlas-store`.
    pub fn clean(
        &self,
        filter: StoreCleanFilter,
        include_cas: bool,
        dry_run: bool,
        force: bool,
    ) -> anyhow::Result<StoreCleanReport> {
        let mut report = StoreCleanReport {
            dry_run,
            ..Default::default()
        };
        let now = unix_now_secs();

        let run_cleanup = |file: &mut StoreRegistryFile,
                           report: &mut StoreCleanReport|
         -> anyhow::Result<()> {
            let mut kept_entries = Vec::with_capacity(file.entries.len());
            for entry in std::mem::take(&mut file.entries) {
                let stats = inspect_db_entry(entry.clone());
                if !entry_matches_filter(&stats, &filter, now) {
                    kept_entries.push(entry);
                    continue;
                }

                if !stats.exists {
                    report.pruned_missing_dbs.push(entry.db_path);
                    continue;
                }

                if !force && let Some(reason) = check_active_db_lock(&entry.db_path) {
                    report.skipped.push(StoreSkippedEntry {
                        db_path: entry.db_path.clone(),
                        reason,
                    });
                    kept_entries.push(entry);
                    continue;
                }

                if dry_run {
                    report.removed_dbs.push(entry.db_path.clone());
                    report.bytes_reclaimed += stats.total_bytes;
                    report.files_removed += stats.file_count;
                    kept_entries.push(entry);
                    continue;
                }

                match remove_atlas_db_files(&entry.db_path) {
                    Ok((files_removed, bytes_reclaimed)) => {
                        report.removed_dbs.push(entry.db_path);
                        report.files_removed += files_removed;
                        report.bytes_reclaimed += bytes_reclaimed;
                    }
                    Err(err) => {
                        report.skipped.push(StoreSkippedEntry {
                            db_path: entry.db_path.clone(),
                            reason: format!("delete failed: {err:#}"),
                        });
                        kept_entries.push(entry);
                    }
                }
            }
            file.entries = kept_entries;

            if include_cas {
                let mut kept_cas = Vec::with_capacity(file.cas_dirs.len());
                for cas in std::mem::take(&mut file.cas_dirs) {
                    let stats = inspect_cas_entry(cas.clone());
                    let matches_cas = match &filter {
                        StoreCleanFilter::All => true,
                        StoreCleanFilter::OlderThanDays(days) => {
                            let cutoff = now.saturating_sub(days.saturating_mul(86_400));
                            cas.last_used_at <= cutoff
                        }
                        StoreCleanFilter::Project(target) => path_matches_target(&cas.path, target),
                    };
                    if !matches_cas {
                        kept_cas.push(cas);
                        continue;
                    }
                    if !stats.exists {
                        report.pruned_missing_cas_dirs.push(cas.path);
                        continue;
                    }
                    if !looks_like_atlas_cas_dir(&cas.path) {
                        report.skipped.push(StoreSkippedEntry {
                            db_path: cas.path.clone(),
                            reason: "directory does not look like an Atlas CAS cache; skipped for safety"
                                .to_string(),
                        });
                        kept_cas.push(cas);
                        continue;
                    }
                    if dry_run {
                        report.removed_cas_dirs.push(cas.path.clone());
                        report.bytes_reclaimed += stats.total_bytes;
                        report.files_removed += stats.file_count;
                        kept_cas.push(cas);
                        continue;
                    }
                    match remove_atlas_cas_dir(&cas.path) {
                        Ok((files_removed, bytes_reclaimed)) => {
                            report.removed_cas_dirs.push(cas.path);
                            report.files_removed += files_removed;
                            report.bytes_reclaimed += bytes_reclaimed;
                        }
                        Err(err) => {
                            report.skipped.push(StoreSkippedEntry {
                                db_path: cas.path.clone(),
                                reason: format!("CAS cleanup failed: {err:#}"),
                            });
                            kept_cas.push(cas);
                        }
                    }
                }
                file.cas_dirs = kept_cas;
            }

            Ok(())
        };

        if dry_run {
            let mut file = self.load_unlocked()?;
            run_cleanup(&mut file, &mut report)?;
            return Ok(report);
        }

        self.with_locked_mutation(|file| run_cleanup(file, &mut report))?;
        Ok(report)
    }

    fn load_unlocked(&self) -> anyhow::Result<StoreRegistryFile> {
        match fs::read_to_string(&self.path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(StoreRegistryFile::default());
                }
                serde_json::from_str::<StoreRegistryFile>(&raw).with_context(|| {
                    format!(
                        "Failed to parse Atlas store registry at {}",
                        self.path.display()
                    )
                })
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Ok(StoreRegistryFile::default())
            }
            Err(err) => Err(err).with_context(|| {
                format!(
                    "Failed to read Atlas store registry at {}",
                    self.path.display()
                )
            }),
        }
    }

    fn with_locked_mutation<F>(&self, mutate: F) -> anyhow::Result<()>
    where
        F: FnOnce(&mut StoreRegistryFile) -> anyhow::Result<()>,
    {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!(
                    "Failed to create parent directory for registry at {}",
                    parent.display()
                )
            })?;
        }

        let _lock = RegistryLockGuard::acquire(&self.path)?;
        let mut file = self.load_unlocked()?;
        file.version = REGISTRY_SCHEMA_VERSION;
        mutate(&mut file)?;
        self.write_atomic(&file)
    }

    fn write_atomic(&self, file: &StoreRegistryFile) -> anyhow::Result<()> {
        let serialized = serde_json::to_string_pretty(file)
            .context("Failed to serialize Atlas store registry")?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let file_name = self
            .path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(DEFAULT_STORE_REGISTRY_FILENAME);
        let tmp_path = self
            .path
            .with_file_name(format!("{file_name}.tmp.{pid}.{seq}"));

        let write_result = (|| -> anyhow::Result<()> {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)
                .with_context(|| {
                    format!("Failed to create temp registry file {}", tmp_path.display())
                })?;
            f.write_all(serialized.as_bytes())?;
            f.write_all(b"\n")?;
            f.sync_all()?;
            drop(f);
            rename_replace(&tmp_path, &self.path)?;
            Ok(())
        })();

        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }
}

struct RegistryLockGuard {
    lock_path: PathBuf,
}

impl RegistryLockGuard {
    fn acquire(registry_path: &Path) -> anyhow::Result<Self> {
        let file_name = registry_path
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or(DEFAULT_STORE_REGISTRY_FILENAME);
        let lock_path = registry_path.with_file_name(format!("{file_name}.lock"));
        let deadline = Instant::now() + LOCK_WAIT_TIMEOUT;
        let mut backoff_ms = 5u64;

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{}:{}", std::process::id(), unix_now_secs());
                    let _ = f.flush();
                    return Ok(Self { lock_path });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if is_lock_file_stale(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        anyhow::bail!(
                            "Timed out waiting for store registry lock {}",
                            lock_path.display()
                        );
                    }
                    std::thread::sleep(Duration::from_millis(backoff_ms).min(remaining));
                    backoff_ms = (backoff_ms * 2).min(40);
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "Failed to acquire store registry lock {}",
                            lock_path.display()
                        )
                    });
                }
            }
        }
    }
}

impl Drop for RegistryLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn is_lock_file_stale(lock_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    modified
        .elapsed()
        .is_ok_and(|age| age >= Duration::from_secs(LOCK_STALE_SECS))
}

fn rename_replace(src: &Path, dst: &Path) -> anyhow::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => {
            if dst.exists() {
                let _ = fs::remove_file(dst);
            }
            fs::rename(src, dst).with_context(|| {
                format!(
                    "Failed to replace Atlas store registry {} from {}",
                    dst.display(),
                    src.display()
                )
            })
        }
        #[cfg(not(windows))]
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to replace Atlas store registry {} from {}",
                dst.display(),
                src.display()
            )
        }),
    }
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                let drive = std::env::var_os("HOMEDRIVE")?;
                let path = std::env::var_os("HOMEPATH")?;
                let mut combined = PathBuf::from(drive);
                combined.push(path);
                Some(combined)
            })
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Detect Cargo integration test harness binaries (`.../target/.../deps/<name>-<hash>`)
/// so running `cargo test` never pollutes a developer's real `~/.atlas-store`.
fn is_cargo_test_harness_binary() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(parent) = exe.parent() else {
        return false;
    };
    if parent.file_name() != Some(OsStr::new("deps")) {
        return false;
    }
    let Some(stem) = exe.file_stem().and_then(OsStr::to_str) else {
        return false;
    };
    // Cargo appends `-<16 hex chars>` to compiled test harness executables under `deps/`.
    stem.rsplit_once('-')
        .is_some_and(|(_, hash)| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn canonical_or_original(path: &Path) -> PathBuf {
    path.canonicalize()
        .or_else(|_| canonicalize_with_existing_ancestor(path).ok_or(()))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn canonicalize_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let mut tail: Vec<&OsStr> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name);
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut resolved) = parent.canonicalize() {
            for comp in tail.into_iter().rev() {
                resolved.push(comp);
            }
            return Some(resolved);
        }
        cur = parent;
    }
    None
}

fn infer_project_root_from_db(db_path: &Path) -> Option<PathBuf> {
    let parent = db_path.parent()?;
    if parent.file_name() == Some(OsStr::new(".atlas")) {
        return parent.parent().map(Path::to_path_buf);
    }
    Some(parent.to_path_buf())
}

/// Enumerate all Atlas-owned files belonging to `db_path`:
/// `(main_db_files, wal_shm_files, corrupt_backup_files)`.
fn collect_db_related_files(db_path: &Path) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut db_files = Vec::new();
    let mut wal_shm_files = Vec::new();
    let mut backup_files = Vec::new();

    let Some(parent) = db_path.parent() else {
        return (db_files, wal_shm_files, backup_files);
    };
    let Some(base_name) = db_path.file_name().and_then(OsStr::to_str) else {
        return (db_files, wal_shm_files, backup_files);
    };

    if db_path.is_file() {
        db_files.push(db_path.to_path_buf());
    }

    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = parent.join(format!("{base_name}{suffix}"));
        if sidecar.is_file() {
            wal_shm_files.push(sidecar);
        }
    }

    let backup_prefixes = [
        format!("{base_name}.corrupt."),
        format!("{base_name}-wal.corrupt."),
        format!("{base_name}-shm.corrupt."),
    ];
    if let Ok(read_dir) = fs::read_dir(parent) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if backup_prefixes.iter().any(|p| name_str.starts_with(p)) && entry.path().is_file() {
                backup_files.push(entry.path());
            }
        }
    }

    (db_files, wal_shm_files, backup_files)
}

fn file_size_and_mtime(path: &Path) -> (u64, Option<u64>) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, None);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    (meta.len(), mtime)
}

fn inspect_db_entry(entry: StoreRegistryEntry) -> StoreEntryStats {
    let (db_files, wal_shm_files, backup_files) = collect_db_related_files(&entry.db_path);
    let mut last_modified_at: Option<u64> = None;

    let mut sum_files = |paths: &[PathBuf]| -> u64 {
        let mut sum = 0u64;
        for p in paths {
            let (sz, mtime) = file_size_and_mtime(p);
            sum = sum.saturating_add(sz);
            if let Some(ts) = mtime {
                last_modified_at = Some(last_modified_at.map_or(ts, |prev| prev.max(ts)));
            }
        }
        sum
    };

    let db_bytes = sum_files(&db_files);
    let wal_shm_bytes = sum_files(&wal_shm_files);
    let backup_bytes = sum_files(&backup_files);
    let file_count = db_files.len() + wal_shm_files.len() + backup_files.len();
    let exists = file_count > 0;
    let project_exists = entry.project_root.as_ref().is_some_and(|p| p.exists());

    StoreEntryStats {
        entry,
        exists,
        project_exists,
        db_bytes,
        wal_shm_bytes,
        backup_bytes,
        total_bytes: db_bytes
            .saturating_add(wal_shm_bytes)
            .saturating_add(backup_bytes),
        file_count,
        last_modified_at,
    }
}

fn inspect_cas_entry(entry: StoreCasEntry) -> StoreCasStats {
    if !entry.path.is_dir() {
        return StoreCasStats {
            entry,
            exists: false,
            total_bytes: 0,
            file_count: 0,
        };
    }
    let (file_count, total_bytes) = dir_file_count_and_bytes(&entry.path);
    StoreCasStats {
        entry,
        exists: true,
        total_bytes,
        file_count,
    }
}

fn dir_file_count_and_bytes(root: &Path) -> (usize, u64) {
    let mut files = 0usize;
    let mut bytes = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file() {
                files += 1;
                if let Ok(meta) = entry.metadata() {
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    (files, bytes)
}

fn entry_matches_filter(stats: &StoreEntryStats, filter: &StoreCleanFilter, now: u64) -> bool {
    match filter {
        StoreCleanFilter::All => true,
        StoreCleanFilter::OlderThanDays(days) => {
            let cutoff = now.saturating_sub(days.saturating_mul(86_400));
            let latest = stats
                .last_modified_at
                .map_or(stats.entry.last_opened_at, |m| {
                    m.max(stats.entry.last_opened_at)
                });
            latest <= cutoff
        }
        StoreCleanFilter::Project(target) => {
            path_matches_target(&stats.entry.db_path, target)
                || stats
                    .entry
                    .project_root
                    .as_ref()
                    .is_some_and(|root| path_matches_target(root, target))
        }
    }
}

fn path_matches_target(recorded: &Path, target: &Path) -> bool {
    if recorded == target {
        return true;
    }
    let target_canon = canonical_or_original(target);
    if recorded == target_canon {
        return true;
    }
    let recorded_canon = canonical_or_original(recorded);
    recorded_canon == target_canon
}

/// Probe whether another live Atlas process holds an exclusive lock on `db_path`.
///
/// Returns `Some(reason)` when locked, `None` when unlocked or corrupt (corrupt
/// databases should remain cleanable).
fn check_active_db_lock(db_path: &Path) -> Option<String> {
    if !db_path.is_file() {
        return None;
    }
    match Store::open_db_read_only(db_path) {
        Ok(store) => match store.exclusive_lock_held_by_other() {
            Ok(Some(pid)) => Some(format!(
                "database is locked by running Atlas process (PID {pid}); re-run with --force to override"
            )),
            Ok(None) | Err(_) => None,
        },
        Err(err) => {
            let msg = format!("{err:#}").to_ascii_lowercase();
            if msg.contains("database is locked") || msg.contains("database is busy") {
                Some(
                    "database is currently busy/locked by another process; re-run with --force to override"
                        .to_string(),
                )
            } else {
                // Corrupt or unreadable SQLite file: allow cleanup.
                None
            }
        }
    }
}

fn remove_atlas_db_files(db_path: &Path) -> anyhow::Result<(usize, u64)> {
    let (db_files, wal_shm_files, backup_files) = collect_db_related_files(db_path);
    let mut removed_count = 0usize;
    let mut reclaimed = 0u64;

    for path in db_files
        .into_iter()
        .chain(wal_shm_files)
        .chain(backup_files)
    {
        let (sz, _) = file_size_and_mtime(&path);
        fs::remove_file(&path).with_context(|| format!("Failed to remove {}", path.display()))?;
        removed_count += 1;
        reclaimed = reclaimed.saturating_add(sz);
    }

    // Remove the enclosing `.atlas` directory ONLY if it is named `.atlas` and
    // is now completely empty (never touch non-Atlas files).
    if let Some(parent) = db_path.parent()
        && parent.file_name() == Some(OsStr::new(".atlas"))
    {
        let _ = fs::remove_dir(parent);
    }

    Ok((removed_count, reclaimed))
}

fn looks_like_atlas_cas_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    if path.join("facts").is_dir() || path.join(".cas_meta").is_file() {
        return true;
    }
    // Empty directory is also safe to remove.
    fs::read_dir(path)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(false)
}

fn remove_atlas_cas_dir(cas_dir: &Path) -> anyhow::Result<(usize, u64)> {
    let mut files_removed = 0usize;
    let mut bytes_reclaimed = 0u64;

    let facts_dir = cas_dir.join("facts");
    if facts_dir.is_dir() {
        let (count, bytes) = dir_file_count_and_bytes(&facts_dir);
        fs::remove_dir_all(&facts_dir)
            .with_context(|| format!("Failed to remove CAS facts dir {}", facts_dir.display()))?;
        files_removed += count;
        bytes_reclaimed = bytes_reclaimed.saturating_add(bytes);
    }

    let meta_file = cas_dir.join(".cas_meta");
    if meta_file.is_file() {
        let (sz, _) = file_size_and_mtime(&meta_file);
        fs::remove_file(&meta_file)
            .with_context(|| format!("Failed to remove {}", meta_file.display()))?;
        files_removed += 1;
        bytes_reclaimed = bytes_reclaimed.saturating_add(sz);
    }

    // Remove CAS root directory only if now empty.
    let _ = fs::remove_dir(cas_dir);

    Ok((files_removed, bytes_reclaimed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn make_project_db(root: &Path) -> PathBuf {
        let atlas_dir = root.join(".atlas");
        fs::create_dir_all(&atlas_dir).unwrap();
        let db_path = atlas_dir.join("atlas.db");
        let store = Store::open_db(&db_path).unwrap();
        store.init_schema().unwrap();
        drop(store);
        db_path
    }

    #[test]
    fn record_deduplicates_preserves_created_at_and_inspects_disk_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let reg_path = tmp.path().join(".atlas-store");
        let reg = StoreRegistry::open(reg_path.clone());

        let proj_a = tmp.path().join("repo_a");
        let db_a = make_project_db(&proj_a);
        // Add synthetic WAL and corrupt backup files to verify complete byte accounting.
        fs::write(proj_a.join(".atlas/atlas.db-wal"), vec![1u8; 2048]).unwrap();
        fs::write(proj_a.join(".atlas/atlas.db.corrupt.123"), vec![2u8; 512]).unwrap();

        reg.record_db(&db_a, Some(&proj_a)).unwrap();
        let first = reg.inspect().unwrap();
        assert_eq!(first.total_entries, 1);
        assert_eq!(first.existing_entries, 1);
        assert_eq!(first.missing_entries, 0);
        let created = first.entries[0].entry.created_at;
        assert!(first.entries[0].db_bytes > 0);
        assert_eq!(first.entries[0].wal_shm_bytes, 2048);
        assert_eq!(first.entries[0].backup_bytes, 512);
        assert_eq!(first.total_bytes, first.entries[0].db_bytes + 2048 + 512);

        // Recording the same DB again deduplicates and keeps original created_at.
        reg.record_db(&db_a, Some(&proj_a)).unwrap();
        let second = reg.inspect().unwrap();
        assert_eq!(second.total_entries, 1);
        assert_eq!(second.entries[0].entry.created_at, created);
        assert!(reg_path.is_file());
        assert!(!tmp.path().join(".atlas-store.lock").exists());
    }

    #[test]
    fn concurrent_recording_preserves_all_entries_without_corruption() {
        let tmp = tempfile::tempdir().unwrap();
        let reg_path = tmp.path().join(".atlas-store");
        let mut handles = Vec::new();
        for idx in 0..8 {
            let proj = tmp.path().join(format!("repo_{idx}"));
            let db = make_project_db(&proj);
            let rp = reg_path.clone();
            handles.push(std::thread::spawn(move || {
                let reg = StoreRegistry::open(rp);
                reg.record_db(&db, Some(&proj)).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let summary = StoreRegistry::open(reg_path).inspect().unwrap();
        assert_eq!(summary.total_entries, 8);
        assert_eq!(summary.existing_entries, 8);
    }

    #[test]
    fn prune_missing_and_clean_respect_dry_run_safety_and_cas_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = StoreRegistry::open(tmp.path().join(".atlas-store"));

        let proj_a = tmp.path().join("repo_a");
        let proj_b = tmp.path().join("repo_b");
        let proj_gone = tmp.path().join("repo_gone");
        let db_a = make_project_db(&proj_a);
        let db_b = make_project_db(&proj_b);
        let db_gone = make_project_db(&proj_gone);

        // Place a non-Atlas user file inside repo_a/.atlas to prove surgical cleanup preserves it.
        let keep_file = proj_a.join(".atlas/user_notes.txt");
        fs::write(&keep_file, "do not delete").unwrap();

        // Register a CAS directory too.
        let cas_dir = tmp.path().join("shared_cas");
        fs::create_dir_all(cas_dir.join("facts/ab")).unwrap();
        fs::write(cas_dir.join("facts/ab/item.v1.json"), vec![b'x'; 4096]).unwrap();

        reg.record_db(&db_a, Some(&proj_a)).unwrap();
        reg.record_db(&db_b, Some(&proj_b)).unwrap();
        reg.record_db(&db_gone, Some(&proj_gone)).unwrap();
        reg.record_cas_dir(&cas_dir).unwrap();

        // Delete repo_gone externally.
        fs::remove_dir_all(&proj_gone).unwrap();

        // Dry-run prune sees 1 missing entry without mutating registry.
        let dry_prune = reg.prune_missing(true).unwrap();
        assert_eq!(dry_prune.pruned_missing_dbs.len(), 1);
        assert_eq!(reg.inspect().unwrap().total_entries, 3);

        // Real prune removes only repo_gone.
        let pruned = reg.prune_missing(false).unwrap();
        assert_eq!(pruned.pruned_missing_dbs.len(), 1);
        assert_eq!(reg.inspect().unwrap().total_entries, 2);

        // Dry-run clean on repo_a leaves DB intact.
        let dry_clean = reg
            .clean(
                StoreCleanFilter::Project(proj_a.clone()),
                false,
                true,
                false,
            )
            .unwrap();
        assert_eq!(dry_clean.removed_dbs.len(), 1);
        assert!(dry_clean.bytes_reclaimed > 0);
        assert!(db_a.exists());

        // Real clean on repo_a deletes DB, preserves user_notes.txt and repo_b.
        let cleaned_a = reg
            .clean(
                StoreCleanFilter::Project(proj_a.clone()),
                false,
                false,
                false,
            )
            .unwrap();
        assert_eq!(cleaned_a.removed_dbs.len(), 1);
        assert!(!db_a.exists());
        assert!(keep_file.exists(), "non-Atlas file must not be removed");
        assert!(db_b.exists());
        assert_eq!(reg.inspect().unwrap().total_entries, 1);

        // Real clean --all --include-cas deletes repo_b (and empty .atlas dir) + CAS dir.
        let cleaned_all = reg
            .clean(StoreCleanFilter::All, true, false, false)
            .unwrap();
        assert_eq!(cleaned_all.removed_dbs.len(), 1);
        assert_eq!(cleaned_all.removed_cas_dirs.len(), 1);
        assert!(!db_b.exists());
        assert!(
            !proj_b.join(".atlas").exists(),
            "empty .atlas dir should be removed after cleaning DB"
        );
        assert!(!cas_dir.exists());
        let after = reg.inspect().unwrap();
        assert_eq!(after.total_entries, 0);
        assert!(after.cas_dirs.is_empty());
        assert_eq!(after.total_bytes, 0);
    }

    #[test]
    fn clean_skips_database_locked_by_live_other_process_unless_forced() {
        let tmp = tempfile::tempdir().unwrap();
        let reg = StoreRegistry::open(tmp.path().join(".atlas-store"));
        let proj = tmp.path().join("repo_locked");
        let db_path = make_project_db(&proj);
        reg.record_db(&db_path, Some(&proj)).unwrap();

        // Simulate a live foreign process (PID 1 on Unix is always alive; skip on platforms where PID 1 isn't reportable).
        #[cfg(unix)]
        {
            let store = Arc::new(Store::open_db(&db_path).unwrap());
            store.set_metadata("exclusive_lock_pid", "1:100").unwrap();
            let locked = store.exclusive_lock_held_by_other().unwrap();
            drop(store);

            if locked.is_some() {
                let skipped = reg
                    .clean(StoreCleanFilter::Project(proj.clone()), false, false, false)
                    .unwrap();
                assert!(skipped.removed_dbs.is_empty());
                assert_eq!(skipped.skipped.len(), 1);
                assert!(db_path.exists());

                let forced = reg
                    .clean(StoreCleanFilter::Project(proj.clone()), false, false, true)
                    .unwrap();
                assert_eq!(forced.removed_dbs.len(), 1);
                assert!(!db_path.exists());
            }
        }
    }
}
