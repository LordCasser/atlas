//! BootstrapManager — lightweight background bootstrap for focus-driven analysis.
//!
//! When MCP activates a cold project with no persistent facts, BootstrapManager
//! runs two lightweight pure-Rust phases in the background:
//!
//! - **Tier 0 (`file_inventory`)**: parallel `ignore` walk with direct stat metadata
//!   written via single-transaction `Store::insert_file_inventory_batch`.
//! - **Tier 1 (`token_bloom`)**: low-priority, preemptible batch computation of
//!   256-byte dual-mode `TokenBloom` bitmaps (no tree-sitter parsing). Automatically
//!   yields whenever a foreground Focus write is active so interactive queries never
//!   contend for SQLite write locks.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use db::{DiscoveredFile, Store, TokenBloomUpdate};
use filesync::discovery::{DiscoveryConfig, discover_files_with_metadata_while};
use rayon::prelude::*;
use types::ids::FileId;

use super::candidate_scanner::TokenBloom;

const TIER0_TX_BATCH_SIZE: usize = 500;
const TIER1_BLOOM_BATCH_SIZE: usize = 128;
const MAX_BLOOM_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Manages lightweight background bootstrap (`file_inventory` + `token_bloom`).
pub struct BootstrapManager {
    store: Arc<Store>,
    project_root: Option<PathBuf>,
    running: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    foreground_active: Arc<AtomicBool>,
    tier0_complete: Arc<AtomicBool>,
    tier0_notify: Arc<(Mutex<bool>, Condvar)>,
    tier1_hot_complete: Arc<AtomicBool>,
    bloom_built: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl BootstrapManager {
    /// Create a new BootstrapManager. Does NOT start any threads.
    pub fn new(store: Arc<Store>, project_root: Option<PathBuf>) -> Self {
        Self {
            store,
            project_root,
            running: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            foreground_active: Arc::new(AtomicBool::new(false)),
            tier0_complete: Arc::new(AtomicBool::new(false)),
            tier0_notify: Arc::new((Mutex::new(false), Condvar::new())),
            tier1_hot_complete: Arc::new(AtomicBool::new(false)),
            bloom_built: Arc::new(AtomicU64::new(0)),
            handle: None,
        }
    }

    /// Attach a shared foreground-active flag so Tier 1 bloom filling yields
    /// immediately whenever interactive foreground Focus work is running.
    pub fn set_foreground_active_flag(&mut self, flag: Arc<AtomicBool>) {
        self.foreground_active = flag;
    }

    /// Lock-free handle to the Tier 0 inventory-complete flag so callers can
    /// query bootstrap completion without locking `FocusRuntime`.
    pub fn tier0_complete_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.tier0_complete)
    }

    /// Start background bootstrap thread. Idempotent — second call is a no-op.
    pub fn start(&mut self) {
        self.start_inner(false, false);
    }

    /// Restart background bootstrap after a quiesced delta refresh.
    ///
    /// Forces Tier 0 whenever:
    /// - Tier 0 had not yet completed before refresh stopped bootstrap (even if
    ///   earlier scoped queries already populated some `files` rows), OR
    /// - `file_inventory` has fewer rows than `files` (e.g. a CLI-indexed repo
    ///   that just downgraded from `FullCache` to Focus and needs `file_inventory`
    ///   backfilled so candidate scans can see all untouched files).
    ///
    /// Otherwise starts Tier 1 when deferred unbloomed `file_inventory` rows remain.
    pub fn start_after_refresh(&mut self, tier0_was_complete: bool) {
        let inventory_behind_files =
            self.store.file_inventory_count().unwrap_or(0) < self.store.count_files().unwrap_or(0);
        let force_tier0 = !tier0_was_complete || inventory_behind_files;
        self.start_inner(force_tier0, true);
    }

    fn start_inner(&mut self, force_tier0: bool, allow_tier1_on_persistent: bool) {
        if self.running.load(Ordering::SeqCst) {
            return;
        }
        // Reap any finished prior thread handle before spawning a fresh one.
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }

        // Persistent project facts are already the discovery source of truth
        // unless Tier 0 was interrupted or inventory lags behind CLI-indexed files.
        let has_persistent_facts = !force_tier0
            && (self.store.file_inventory_count().unwrap_or(0) > 0
                || self.store.count_files().unwrap_or(0) > 0);
        let has_unbloomed = allow_tier1_on_persistent
            && has_persistent_facts
            && self
                .store
                .get_unbloomed_inventory_files(1)
                .map(|rows| !rows.is_empty())
                .unwrap_or(false);
        if has_persistent_facts && !has_unbloomed {
            self.mark_tier0_complete();
            self.tier1_hot_complete.store(true, Ordering::SeqCst);
            return;
        }
        let skip_tier0 = has_persistent_facts;

        if self.project_root.is_none() {
            self.mark_tier0_complete();
            self.tier1_hot_complete.store(true, Ordering::SeqCst);
            return;
        }

        if skip_tier0 {
            self.mark_tier0_complete();
        } else {
            self.tier0_complete.store(false, Ordering::SeqCst);
            let (lock, _) = &*self.tier0_notify;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
        }

        self.cancelled.store(false, Ordering::SeqCst);
        self.tier1_hot_complete.store(false, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);

        let store = Arc::clone(&self.store);
        let project_root = self.project_root.clone();
        let running = Arc::clone(&self.running);
        let cancelled = Arc::clone(&self.cancelled);
        let foreground_active = Arc::clone(&self.foreground_active);
        let tier0_complete = Arc::clone(&self.tier0_complete);
        let tier0_notify = Arc::clone(&self.tier0_notify);
        let tier1_hot_complete = Arc::clone(&self.tier1_hot_complete);
        let bloom_built = Arc::clone(&self.bloom_built);

        let handle = thread::spawn(move || {
            let res = run_bootstrap(
                store,
                project_root,
                skip_tier0,
                &running,
                &foreground_active,
                &tier0_complete,
                &tier0_notify,
                &tier1_hot_complete,
                &bloom_built,
            );
            if let Err(e) = res {
                tracing::error!(?e, "bootstrap background thread failed");
                // Unblock waiters on hard error too.
                signal_tier0_ready(&tier0_complete, &tier0_notify);
            } else if cancelled.load(Ordering::Acquire) || !running.load(Ordering::Acquire) {
                // Cancelled mid-Tier 0: wake waiters without falsely marking
                // Tier 0 complete so a follow-up restart knows Tier 0 was partial.
                let (lock, cvar) = &*tier0_notify;
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                cvar.notify_all();
            } else {
                signal_tier0_ready(&tier0_complete, &tier0_notify);
            }
            running.store(false, Ordering::SeqCst);
        });

        self.handle = Some(handle);
    }

    fn mark_tier0_complete(&self) {
        signal_tier0_ready(&self.tier0_complete, &self.tier0_notify);
    }

    /// Check if Tier 0 (`file_inventory`) is complete.
    pub fn is_minimum_ready(&self) -> bool {
        self.tier0_complete.load(Ordering::Acquire)
    }

    /// Block on Condvar until Tier 0 is complete (or cancelled).
    pub fn ensure_minimum_ready(&self) {
        if self.tier0_complete.load(Ordering::Acquire) || self.cancelled.load(Ordering::Acquire) {
            return;
        }
        let (lock, cvar) = &*self.tier0_notify;
        let mut ready = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready
            && !self.tier0_complete.load(Ordering::Acquire)
            && !self.cancelled.load(Ordering::Acquire)
        {
            ready = cvar.wait(ready).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Block on Condvar until Tier 0 is complete (or cancelled) or `timeout` elapses.
    pub fn wait_minimum_ready(&self, timeout: Duration) -> bool {
        if self.tier0_complete.load(Ordering::Acquire) {
            return true;
        }
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let (lock, cvar) = &*self.tier0_notify;
        let mut ready = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*ready && !self.tier0_complete.load(Ordering::Acquire) {
            if self.cancelled.load(Ordering::Acquire) {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            let (guard, wait_res) = cvar
                .wait_timeout(ready, remaining)
                .unwrap_or_else(|e| e.into_inner());
            ready = guard;
            if wait_res.timed_out() {
                return *ready || self.tier0_complete.load(Ordering::Acquire);
            }
        }
        true
    }

    /// Check if Tier 0 (`file_inventory`) is complete.
    pub fn is_tier0_complete(&self) -> bool {
        self.tier0_complete.load(Ordering::Acquire)
    }

    /// Check if Tier 1 (`token_bloom` population) is complete.
    pub fn is_tier1_hot_complete(&self) -> bool {
        self.tier1_hot_complete.load(Ordering::Acquire)
    }

    /// Number of files whose `token_bloom` bitmap was populated by Tier 1.
    pub fn bloom_built_count(&self) -> u64 {
        self.bloom_built.load(Ordering::Relaxed)
    }

    /// Legacy metric retained for compatibility (Tier 2 duplicate manifest extraction removed).
    pub fn tier2_extracted(&self) -> u64 {
        0
    }

    /// Cancel background work. Thread finishes its current batch and exits.
    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        let (lock, cvar) = &*self.tier0_notify;
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        cvar.notify_all();
    }

    /// Cancel and synchronously join any running bootstrap background thread so
    /// no concurrent inventory/bloom writes can race with delta refresh.
    pub fn stop_and_join(&mut self) {
        self.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for BootstrapManager {
    fn drop(&mut self) {
        self.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn signal_tier0_ready(tier0_complete: &AtomicBool, notify: &(Mutex<bool>, Condvar)) {
    tier0_complete.store(true, Ordering::Release);
    let (lock, cvar) = notify;
    let mut ready = lock.lock().unwrap_or_else(|e| e.into_inner());
    *ready = true;
    cvar.notify_all();
}

#[allow(clippy::too_many_arguments)]
fn run_bootstrap(
    store: Arc<Store>,
    project_root: Option<PathBuf>,
    skip_tier0: bool,
    running: &AtomicBool,
    foreground_active: &AtomicBool,
    tier0_complete: &AtomicBool,
    tier0_notify: &(Mutex<bool>, Condvar),
    tier1_hot_complete: &AtomicBool,
    bloom_built: &AtomicU64,
) -> Result<()> {
    let Some(ref root) = project_root else {
        signal_tier0_ready(tier0_complete, tier0_notify);
        tier1_hot_complete.store(true, Ordering::Release);
        return Ok(());
    };

    // ── Tier 0: parallel file discovery + batched single-tx file_inventory ──
    if !skip_tier0 {
        if !running.load(Ordering::SeqCst) {
            return Ok(());
        }
        bootstrap_tier0(&store, root, running)?;
        if !running.load(Ordering::SeqCst) {
            return Ok(());
        }
        signal_tier0_ready(tier0_complete, tier0_notify);
    }

    // ── Tier 1: low-priority preemptible batch TokenBloom population ────────
    if !running.load(Ordering::SeqCst) {
        return Ok(());
    }
    let count = bootstrap_tier1_blooms(&store, root, running, foreground_active)?;
    bloom_built.fetch_add(count as u64, Ordering::Relaxed);
    if running.load(Ordering::SeqCst) {
        tier1_hot_complete.store(true, Ordering::Release);
    }

    Ok(())
}

// ── Tier 0: batched file_inventory ──────────────────────────────────────────

fn bootstrap_tier0(store: &Store, root: &Path, running: &AtomicBool) -> Result<()> {
    let entries =
        discover_files_with_metadata_while(root, &DiscoveryConfig::default(), Some(running))?;
    if !running.load(Ordering::SeqCst) {
        return Ok(());
    }
    let discovered: Vec<DiscoveredFile> = entries
        .into_iter()
        .filter_map(|entry| {
            let rel = entry.path.to_string_lossy().replace('\\', "/");
            if rel.is_empty() {
                return None;
            }
            Some(DiscoveredFile {
                file_id: FileId::generate(&rel),
                path: rel,
                language: entry.language,
                mtime: entry.mtime,
                size: entry.size,
                inode: entry.inode,
                dev: entry.dev,
            })
        })
        .collect();

    for chunk in discovered.chunks(TIER0_TX_BATCH_SIZE) {
        if !running.load(Ordering::SeqCst) {
            return Ok(());
        }
        store.insert_file_inventory_batch(chunk)?;
    }

    Ok(())
}

// ── Tier 1: preemptible batch TokenBloom builder ────────────────────────────

/// Populate missing/stale `file_inventory.token_bloom` bitmaps in batches.
///
/// Yields politely whenever `foreground_active` is set so interactive Focus
/// queries never wait behind background bloom writes.
pub(crate) fn bootstrap_tier1_blooms(
    store: &Store,
    root: &Path,
    running: &AtomicBool,
    foreground_active: &AtomicBool,
) -> Result<usize> {
    let mut total_built = 0usize;

    loop {
        if !running.load(Ordering::SeqCst) {
            break;
        }
        // Cooperatively pause while foreground Focus holds or needs the DB.
        while foreground_active.load(Ordering::Acquire) {
            if !running.load(Ordering::SeqCst) {
                return Ok(total_built);
            }
            thread::sleep(Duration::from_millis(15));
        }

        let batch = store.get_unbloomed_inventory_files(TIER1_BLOOM_BATCH_SIZE)?;
        if batch.is_empty() {
            break;
        }

        // Parallel byte-level bloom construction (no tree-sitter, no DB lock).
        let updates: Vec<TokenBloomUpdate> = batch
            .par_iter()
            .filter_map(|(file_id, rel_path, mtime, size)| {
                if !running.load(Ordering::Relaxed) {
                    return None;
                }
                if (*size).max(0) as u64 > MAX_BLOOM_FILE_BYTES {
                    return None;
                }
                let full_path = root.join(rel_path);
                let meta = fs::metadata(&full_path).ok()?;
                let disk_mtime = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or_default();
                if !meta.is_file() || meta.len() as i64 != *size || disk_mtime != *mtime {
                    return None;
                }
                let raw = fs::read(&full_path).ok()?;
                if raw.len() as u64 > MAX_BLOOM_FILE_BYTES || raw.len() as i64 != *size {
                    return None;
                }
                let bloom_bytes = TokenBloom::from_source_bytes(&raw).to_bytes();
                Some(TokenBloomUpdate {
                    file_id: *file_id,
                    mtime: *mtime,
                    size: *size,
                    bloom: bloom_bytes,
                })
            })
            .collect();

        if !running.load(Ordering::SeqCst) {
            break;
        }

        // Yield once more right before acquiring SQLite write lock.
        while foreground_active.load(Ordering::Acquire) {
            if !running.load(Ordering::SeqCst) {
                return Ok(total_built);
            }
            thread::sleep(Duration::from_millis(15));
        }

        if updates.is_empty() {
            // Remaining entries were unreadable or oversized; stop looping forever.
            break;
        }

        let written = store.update_file_token_blooms_batch(&updates)?;
        total_built += written;

        if batch.len() < TIER1_BLOOM_BATCH_SIZE {
            break;
        }
    }

    Ok(total_built)
}
