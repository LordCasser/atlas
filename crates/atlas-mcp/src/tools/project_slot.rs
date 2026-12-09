//! Multi-project slot registry with transactional LRU eviction, per-request
//! RAII leases, synchronous close draining, symlink-safe path resolution, and
//! epoch-isolated idle in-memory cache eviction.
//!
//! Design invariants:
//! - Canonical project paths uniquely identify open slots; `raw_aliases` and
//!   longest-existing-ancestor canonicalization allow `close` to succeed even
//!   if a symlinked worktree directory was removed before `close`.
//! - Holding `ProjectRegistry.state` mutex MUST NEVER perform SQLite I/O or
//!   acquire sub-module locks (`JobRuntime`, `FocusRuntime`, `GraphState`).
//! - Every in-flight project-scoped tool call holds a [`ProjectLease`] that
//!   increments `in_flight` on acquire and decrements + notifies `drain_cv` on
//!   drop. No bare `Arc<ActiveProject>` is leaked across async boundaries.
//! - `open` reserves LRU victims in `SlotState::Evicting` before disk I/O and
//!   rolls them back to `Active` if opening fails or panics.
//! - `close` transitions the target slot to `Closing`, waits up to
//!   `drain_timeout` for `in_flight == 0`, removes the slot, synchronously
//!   drops `ActiveProject` (verifying `Weak<Store>` reaches zero), and calls
//!   Linux glibc `malloc_trim(0)` before returning `Ok`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use atlas_engine::{CasCache, CasCacheConfig, StoreOpenOptions};
use serde_json::{Value, json};

use crate::tools::active_project::ActiveProject;
use crate::tools::query_snapshot::QUERY_SNAPSHOT_TTL_SECS;

/// Default maximum simultaneously open projects in one `atlas mcp` process.
pub const DEFAULT_MAX_OPEN_PROJECTS: usize = 4;
/// Default maximum concurrent blocking tool calls in one `atlas mcp` process.
pub const DEFAULT_MAX_CONCURRENT_CALLS: usize = 4;
/// Default per-store SQLite page cache budget in MiB for MCP mode.
pub const DEFAULT_MCP_SQLITE_CACHE_MB: u32 = 16;
/// Default per-store SQLite mmap cap in MiB for MCP mode.
pub const DEFAULT_MCP_SQLITE_MMAP_MB: u32 = 64;
/// Default idle seconds before soft-evicting in-memory GraphSnapshot & InventoryScanCache.
pub const DEFAULT_IDLE_SNAPSHOT_EVICT_SECS: u64 = 300;
/// Default max wait (ms) for `project(action="close")` and `project(action="refresh")` drain.
pub const DEFAULT_DRAIN_TIMEOUT_MS: u64 = 5_000;
/// Hard cap (ms) on `drain_timeout_ms`.
pub const MAX_DRAIN_TIMEOUT_MS: u64 = 60_000;
/// Minimum interval between opportunistic idle-eviction sweeps.
const IDLE_SWEEP_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// Runtime configuration for a multi-project `atlas mcp` server process.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    pub max_open_projects: usize,
    pub max_concurrent_calls: usize,
    pub sqlite_cache_mb: u32,
    pub sqlite_mmap_mb: u32,
    pub idle_snapshot_evict_secs: u64,
    pub cas_dir: Option<PathBuf>,
    pub cas_max_mb: u64,
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            max_open_projects: DEFAULT_MAX_OPEN_PROJECTS,
            max_concurrent_calls: DEFAULT_MAX_CONCURRENT_CALLS,
            sqlite_cache_mb: DEFAULT_MCP_SQLITE_CACHE_MB,
            sqlite_mmap_mb: DEFAULT_MCP_SQLITE_MMAP_MB,
            idle_snapshot_evict_secs: DEFAULT_IDLE_SNAPSHOT_EVICT_SECS,
            cas_dir: None,
            cas_max_mb: atlas_engine::DEFAULT_CAS_MAX_MB,
        }
    }
}

impl McpServerConfig {
    /// Clamp values into safe documented bounds.
    pub fn normalized(mut self) -> Self {
        self.max_open_projects = self.max_open_projects.clamp(1, 64);
        self.max_concurrent_calls = self.max_concurrent_calls.clamp(1, 64);
        self.sqlite_cache_mb = self.sqlite_cache_mb.clamp(4, 512);
        self.sqlite_mmap_mb = self.sqlite_mmap_mb.min(1024);
        self
    }

    /// Derive SQLite open options for stores opened by this MCP server.
    pub fn store_open_options(&self) -> StoreOpenOptions {
        StoreOpenOptions::with_budget_mb(self.sqlite_cache_mb, self.sqlite_mmap_mb)
    }
}

/// Request glibc on Linux to return freed heap arenas to the OS.
pub(crate) fn maybe_malloc_trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: glibc's `malloc_trim(0)` is thread-safe and asks the allocator
        // to release unused top-of-heap pages back to the OS.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

/// Machine-readable multi-project slot errors serialized into `content[0].text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SlotError {
    NotOpen {
        project_path: Option<String>,
        message: String,
    },
    SlotsBusy {
        open_slots: usize,
        opening_slots: usize,
        max_slots: usize,
        message: String,
    },
    Busy {
        project_path: String,
        message: String,
    },
    Mismatch {
        query_id: String,
        requested_project_path: String,
        owner_project_path: String,
    },
}

impl SlotError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotOpen { .. } => "project_not_open",
            Self::SlotsBusy { .. } => "project_slots_busy",
            Self::Busy { .. } => "project_busy",
            Self::Mismatch { .. } => "project_mismatch",
        }
    }

    pub(crate) fn retryable(&self) -> bool {
        matches!(self, Self::SlotsBusy { .. } | Self::Busy { .. })
    }

    pub(crate) fn to_json_value(&self) -> Value {
        match self {
            Self::NotOpen {
                project_path,
                message,
            } => {
                let mut obj = json!({
                    "ok": false,
                    "code": self.code(),
                    "retryable": self.retryable(),
                    "error": message,
                });
                if let Some(path) = project_path {
                    obj["project_path"] = json!(path);
                }
                obj
            }
            Self::SlotsBusy {
                open_slots,
                opening_slots,
                max_slots,
                message,
            } => json!({
                "ok": false,
                "code": self.code(),
                "retryable": self.retryable(),
                "error": message,
                "open_slots": open_slots,
                "opening_slots": opening_slots,
                "max_slots": max_slots,
            }),
            Self::Busy {
                project_path,
                message,
            } => json!({
                "ok": false,
                "code": self.code(),
                "retryable": self.retryable(),
                "error": message,
                "project_path": project_path,
            }),
            Self::Mismatch {
                query_id,
                requested_project_path,
                owner_project_path,
            } => json!({
                "ok": false,
                "code": self.code(),
                "retryable": self.retryable(),
                "error": format!(
                    "query_id '{query_id}' belongs to project '{owner_project_path}', not '{requested_project_path}'"
                ),
                "query_id": query_id,
                "project_path": requested_project_path,
                "owner_project_path": owner_project_path,
            }),
        }
    }

    pub(crate) fn to_json_string(&self) -> String {
        serde_json::to_string_pretty(&self.to_json_value()).unwrap_or_else(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Active,
    SoftEvicting,
    Evicting,
    Closing,
    Refreshing,
}

impl SlotState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::SoftEvicting => "soft_evicting",
            Self::Evicting => "evicting",
            Self::Closing => "closing",
            Self::Refreshing => "refreshing",
        }
    }
}

struct SlotEntry {
    root: PathBuf,
    project: Arc<ActiveProject>,
    state: SlotState,
    in_flight: usize,
    last_used: Instant,
    opened_at: Instant,
}

struct RegistryState {
    slots: HashMap<PathBuf, SlotEntry>,
    opening_paths: HashSet<PathBuf>,
    /// Maps raw (possibly symlinked or non-canonical) paths passed to `open`
    /// onto their canonical slot key so `close` still hits the slot after the
    /// directory is deleted on disk.
    raw_aliases: HashMap<PathBuf, PathBuf>,
    default_active: Option<PathBuf>,
    query_owners: HashMap<String, (PathBuf, Instant)>,
    last_idle_sweep: Instant,
}

struct ProjectRegistryInner {
    config: McpServerConfig,
    cas_cache: Option<Arc<CasCache>>,
    state: Mutex<RegistryState>,
    drain_cv: Condvar,
}

/// Snapshot metadata for one open slot returned by `project(action="list")`.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SlotSummary {
    pub(crate) project_path: String,
    pub(crate) db_path: String,
    pub(crate) is_default: bool,
    pub(crate) state: String,
    pub(crate) in_flight: usize,
    pub(crate) idle_secs: u64,
    pub(crate) open_secs: u64,
    pub(crate) graph_initialized: bool,
    pub(crate) open_read_connections: usize,
    pub(crate) active_background_jobs: usize,
}

/// Pure metadata outcome returned by [`ProjectRegistry::open_or_reuse`].
///
/// Intentionally does NOT expose a bare `Arc<ActiveProject>` outside the
/// registry/lease lifecycle.
pub(crate) struct OpenSlotOutcome {
    pub(crate) project_path: String,
    pub(crate) db_path: String,
    pub(crate) reused: bool,
    pub(crate) evicted_project: Option<String>,
    pub(crate) open_slots: usize,
    pub(crate) max_slots: usize,
}

/// Outcome returned by [`ProjectRegistry::close_project`].
pub(crate) struct CloseSlotOutcome {
    pub(crate) closed_project: String,
    pub(crate) open_slots: usize,
    pub(crate) max_slots: usize,
    pub(crate) active_project: Option<String>,
}

/// RAII in-flight lease guarding an open [`ActiveProject`] against concurrent
/// eviction, refresh, or premature `close`.
pub(crate) struct ProjectLease {
    registry: Option<Arc<ProjectRegistryInner>>,
    root: PathBuf,
    project: Option<Arc<ActiveProject>>,
    touch_last_used: bool,
}

impl ProjectLease {
    pub(crate) fn project(&self) -> &Arc<ActiveProject> {
        self.project
            .as_ref()
            .expect("ProjectLease holds ActiveProject until drop")
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for ProjectLease {
    fn drop(&mut self) {
        // Release our strong Arc<ActiveProject> BEFORE decrementing `in_flight`
        // and notifying `drain_cv`, so a concurrent `close_project` that wakes
        // immediately never observes a lingering strong reference during drop.
        drop(self.project.take());
        let Some(ref registry) = self.registry else {
            return;
        };
        let mut state = registry.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.slots.get_mut(&self.root) {
            entry.in_flight = entry.in_flight.saturating_sub(1);
            if self.touch_last_used {
                entry.last_used = Instant::now();
            }
            if entry.in_flight == 0 {
                registry.drain_cv.notify_all();
            }
        }
    }
}

/// RAII exclusive refresh guard holding a slot in `SlotState::Refreshing` while
/// delta refresh runs, guaranteeing restoration to `Active` on drop.
pub(crate) struct RefreshLease {
    registry: Arc<ProjectRegistryInner>,
    root: PathBuf,
    project: Option<Arc<ActiveProject>>,
}

impl RefreshLease {
    pub(crate) fn project(&self) -> &Arc<ActiveProject> {
        self.project
            .as_ref()
            .expect("RefreshLease holds ActiveProject until drop")
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for RefreshLease {
    fn drop(&mut self) {
        // Drop strong Arc<ActiveProject> BEFORE restoring `Active` and waking waiters.
        drop(self.project.take());
        let mut state = self
            .registry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.slots.get_mut(&self.root)
            && entry.state == SlotState::Refreshing
        {
            entry.state = SlotState::Active;
            entry.last_used = Instant::now();
        }
        self.registry.drain_cv.notify_all();
    }
}

/// RAII guard holding a slot in `SlotState::SoftEvicting` while idle in-memory
/// snapshots/caches are dropped outside the registry lock.
struct SoftEvictGuard {
    registry: Arc<ProjectRegistryInner>,
    root: PathBuf,
    project: Option<Arc<ActiveProject>>,
}

impl Drop for SoftEvictGuard {
    fn drop(&mut self) {
        // Drop strong Arc<ActiveProject> BEFORE restoring `Active` and waking waiters.
        drop(self.project.take());
        let mut state = self
            .registry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.slots.get_mut(&self.root)
            && entry.state == SlotState::SoftEvicting
        {
            entry.state = SlotState::Active;
        }
        self.registry.drain_cv.notify_all();
    }
}

/// RAII rollback guard ensuring `opening_paths` and reserved `Evicting` slots
/// cleanly roll back to `Active` if an open fails or panics.
struct OpeningGuard {
    registry: Arc<ProjectRegistryInner>,
    root: PathBuf,
    reserved_victims: Vec<PathBuf>,
    armed: bool,
}

impl OpeningGuard {
    fn disarm(&mut self) -> Vec<PathBuf> {
        self.armed = false;
        std::mem::take(&mut self.reserved_victims)
    }
}

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self
            .registry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.opening_paths.remove(&self.root);
        for victim_root in &self.reserved_victims {
            if let Some(entry) = state.slots.get_mut(victim_root)
                && entry.state == SlotState::Evicting
            {
                entry.state = SlotState::Active;
            }
        }
        self.registry.drain_cv.notify_all();
    }
}

/// Thread-safe multi-project registry shared across all concurrent MCP calls.
#[derive(Clone)]
pub(crate) struct ProjectRegistry {
    inner: Arc<ProjectRegistryInner>,
}

impl ProjectRegistry {
    pub(crate) fn open_cas_cache(config: &McpServerConfig) -> Option<Arc<CasCache>> {
        config.cas_dir.as_ref().and_then(|dir| {
            match CasCache::open(CasCacheConfig::from_mb(dir.clone(), config.cas_max_mb)) {
                Ok(cache) => Some(Arc::new(cache)),
                Err(err) => {
                    tracing::warn!(
                        cas_dir = %dir.display(),
                        ?err,
                        "Failed to open CAS cache directory; continuing without disk CAS"
                    );
                    None
                }
            }
        })
    }

    pub(crate) fn new(config: McpServerConfig, initial: Option<Arc<ActiveProject>>) -> Self {
        let config = config.normalized();
        let cas_cache = Self::open_cas_cache(&config);
        Self::new_with_cas(config, cas_cache, initial)
    }

    pub(crate) fn new_with_cas(
        config: McpServerConfig,
        cas_cache: Option<Arc<CasCache>>,
        initial: Option<Arc<ActiveProject>>,
    ) -> Self {
        let config = config.normalized();
        let now = Instant::now();
        let mut slots = HashMap::new();
        let mut raw_aliases = HashMap::new();
        let mut default_active = None;
        if let Some(project) = initial {
            let raw = project.root.clone();
            let root = canonical_or_original(&raw);
            if raw != root {
                raw_aliases.insert(raw, root.clone());
            }
            default_active = Some(root.clone());
            slots.insert(
                root.clone(),
                SlotEntry {
                    root,
                    project,
                    state: SlotState::Active,
                    in_flight: 0,
                    last_used: now,
                    opened_at: now,
                },
            );
        }
        Self {
            inner: Arc::new(ProjectRegistryInner {
                config,
                cas_cache,
                state: Mutex::new(RegistryState {
                    slots,
                    opening_paths: HashSet::new(),
                    raw_aliases,
                    default_active,
                    query_owners: HashMap::new(),
                    last_idle_sweep: now,
                }),
                drain_cv: Condvar::new(),
            }),
        }
    }

    pub(crate) fn config(&self) -> &McpServerConfig {
        &self.inner.config
    }

    #[cfg(test)]
    pub(crate) fn has_default_active(&self) -> bool {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .default_active
            .as_ref()
            .and_then(|root| state.slots.get(root))
            .is_some_and(|entry| entry.state == SlotState::Active)
    }

    pub(crate) fn default_active_path(&self) -> Option<PathBuf> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.default_active.clone()
    }

    /// Replace / upsert a project directly as the default active project.
    /// Used by existing tests and internal single-project helpers.
    #[cfg(test)]
    pub(crate) fn replace_default(&self, project: Arc<ActiveProject>) {
        let raw = project.root.clone();
        let root = canonical_or_original(&raw);
        let now = Instant::now();
        let mut evicted: Vec<Arc<ActiveProject>> = Vec::new();
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = state.slots.remove(&root) {
                prune_aliases_for_root(&mut state.raw_aliases, &root);
                evicted.push(prev.project);
            }
            while state
                .slots
                .values()
                .filter(|e| e.state != SlotState::Evicting)
                .count()
                + state.opening_paths.len()
                >= self.inner.config.max_open_projects
            {
                let Some(victim_key) = pick_lru_victim(&state.slots) else {
                    break;
                };
                if let Some(victim) = state.slots.remove(&victim_key) {
                    prune_aliases_for_root(&mut state.raw_aliases, &victim_key);
                    prune_owners_for_root(&mut state.query_owners, &victim_key);
                    evicted.push(victim.project);
                }
            }
            if raw != root {
                state.raw_aliases.insert(raw, root.clone());
            }
            state.default_active = Some(root.clone());
            state.slots.insert(
                root.clone(),
                SlotEntry {
                    root,
                    project,
                    state: SlotState::Active,
                    in_flight: 0,
                    last_used: now,
                    opened_at: now,
                },
            );
            self.inner.drain_cv.notify_all();
        }
        for project in evicted {
            synchronous_release_project(project);
        }
    }

    /// Return the default active `Arc<ActiveProject>` without taking an in-flight lease.
    pub(crate) fn get_default_arc(&self) -> Result<Arc<ActiveProject>, SlotError> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(root) = state.default_active.clone() else {
                return Err(SlotError::NotOpen {
                    project_path: None,
                    message: "No active project. Call project(action=\"open\") first.".to_string(),
                });
            };
            match state.slots.get(&root) {
                Some(entry) if entry.state == SlotState::Active => {
                    return Ok(Arc::clone(&entry.project));
                }
                Some(entry) if entry.state == SlotState::SoftEvicting => {
                    state = self
                        .inner
                        .drain_cv
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                Some(entry) => {
                    return Err(SlotError::Busy {
                        project_path: entry.root.display().to_string(),
                        message: format!(
                            "Project '{}' is currently {}",
                            entry.root.display(),
                            entry.state.as_str()
                        ),
                    });
                }
                None => {
                    return Err(SlotError::NotOpen {
                        project_path: Some(root.display().to_string()),
                        message: format!(
                            "Project '{}' is not open. Call project(action=\"open\") first.",
                            root.display()
                        ),
                    });
                }
            }
        }
    }

    /// Pure-memory peek returning `(canonical_root, Weak<ActiveProject>)` for
    /// `args.project_path` (or default active project) WITHOUT bumping `in_flight`.
    /// Used when offering MRTR delete confirmations before the concurrency gate.
    pub(crate) fn peek_weak_for_args(
        &self,
        args: &Value,
    ) -> Option<(PathBuf, Weak<ActiveProject>)> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let root = match explicit_project_path(args) {
                Some(raw) => resolve_open_key(&state.slots, &state.raw_aliases, raw)?,
                None => state.default_active.clone()?,
            };
            let entry = state.slots.get(&root)?;
            if entry.state == SlotState::SoftEvicting {
                state = self
                    .inner
                    .drain_cv
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            if entry.state != SlotState::Active {
                return None;
            }
            return Some((entry.root.clone(), Arc::downgrade(&entry.project)));
        }
    }

    /// Acquire an in-flight lease for `root` ONLY if the open slot still holds
    /// the exact `ActiveProject` instance pointed to by `expected`.
    ///
    /// Checks raw pointer identity under `self.inner.state` WITHOUT calling
    /// `Weak::upgrade()`, so a closing or evicted `ActiveProject` can never have
    /// its strong refcount bumped after removal from the registry.
    ///
    /// Called inside `spawn_blocking` after the concurrency gate permit is held
    /// by MCP Query Tasks and MRTR overlay-delete confirmation redemptions.
    pub(crate) fn acquire_lease_for_weak_project(
        &self,
        root: &Path,
        expected: &Weak<ActiveProject>,
    ) -> Result<ProjectLease, SlotError> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let Some(key) =
                resolve_open_key(&state.slots, &state.raw_aliases, &root.to_string_lossy())
            else {
                return Err(SlotError::NotOpen {
                    project_path: Some(root.display().to_string()),
                    message: format!(
                        "Project '{}' is no longer open. Call project(action=\"open\") first.",
                        root.display()
                    ),
                });
            };
            match state.slots.get_mut(&key) {
                Some(entry) => {
                    // Safe & ABA-free: while `expected` is live its `ArcInner`
                    // allocation cannot be freed/reused, and `entry.project` is
                    // live under the registry lock. Never calls `Weak::upgrade()`.
                    if !std::ptr::eq(expected.as_ptr(), Arc::as_ptr(&entry.project)) {
                        return Err(SlotError::NotOpen {
                            project_path: Some(entry.root.display().to_string()),
                            message: format!(
                                "Project '{}' was closed and reopened since this request started.",
                                entry.root.display()
                            ),
                        });
                    }
                    if entry.state == SlotState::SoftEvicting {
                        state = self
                            .inner
                            .drain_cv
                            .wait(state)
                            .unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    if entry.state == SlotState::Active {
                        entry.in_flight += 1;
                        entry.last_used = Instant::now();
                        return Ok(ProjectLease {
                            registry: Some(Arc::clone(&self.inner)),
                            root: entry.root.clone(),
                            project: Some(Arc::clone(&entry.project)),
                            touch_last_used: true,
                        });
                    }
                    return Err(SlotError::Busy {
                        project_path: entry.root.display().to_string(),
                        message: format!(
                            "Project '{}' is currently {}; retry shortly.",
                            entry.root.display(),
                            entry.state.as_str()
                        ),
                    });
                }
                None => {
                    return Err(SlotError::NotOpen {
                        project_path: Some(root.display().to_string()),
                        message: format!("Project '{}' is no longer open.", root.display()),
                    });
                }
            }
        }
    }

    /// Acquire an in-flight lease for the default active project.
    pub(crate) fn acquire_default_lease(&self) -> Result<ProjectLease, SlotError> {
        self.maybe_sweep_idle_snapshots();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(root) = state.default_active.clone() else {
            return Err(SlotError::NotOpen {
                project_path: None,
                message: "No active project. Call project(action=\"open\") first.".to_string(),
            });
        };
        acquire_lease_waiting(&self.inner, state, &root, None)
    }

    /// Acquire an in-flight lease for a caller-specified `project_path`.
    /// Never opens a closed project and never mutates `default_active`.
    pub(crate) fn acquire_lease_for_path(&self, raw_path: &str) -> Result<ProjectLease, SlotError> {
        self.maybe_sweep_idle_snapshots();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(root) = resolve_open_key(&state.slots, &state.raw_aliases, raw_path) else {
            if is_path_opening(&state.opening_paths, &state.raw_aliases, raw_path) {
                return Err(SlotError::Busy {
                    project_path: raw_path.to_string(),
                    message: format!("Project '{raw_path}' is currently opening; retry shortly."),
                });
            }
            return Err(SlotError::NotOpen {
                project_path: Some(raw_path.to_string()),
                message: format!(
                    "Project '{raw_path}' is not open. Call project(action=\"open\", project_path=\"{raw_path}\") first."
                ),
            });
        };
        acquire_lease_waiting(&self.inner, state, &root, Some(raw_path))
    }

    /// Resolve optional `project_path` from MCP arguments and acquire a lease.
    pub(crate) fn acquire_lease_for_args(&self, args: &Value) -> Result<ProjectLease, SlotError> {
        match explicit_project_path(args) {
            Some(raw) => self.acquire_lease_for_path(raw),
            None => self.acquire_default_lease(),
        }
    }

    /// Resolve an explicit or default project for `resume_query` / `tasks(query_id)`,
    /// enforcing `project_mismatch` if `project_path` disagrees with `query_id`'s
    /// registered owner. Never acquires sub-module locks inside the registry lock.
    pub(crate) fn acquire_lease_for_resume(
        &self,
        query_id: &str,
        explicit_path: Option<&str>,
    ) -> Result<ProjectLease, SlotError> {
        self.maybe_sweep_idle_snapshots();
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired_query_owners(&mut state.query_owners);

        let known_owner = state
            .query_owners
            .get(query_id)
            .map(|(root, _)| root.clone());

        if let Some(raw_path) = explicit_path {
            let Some(requested_root) = resolve_open_key(&state.slots, &state.raw_aliases, raw_path)
            else {
                return Err(SlotError::NotOpen {
                    project_path: Some(raw_path.to_string()),
                    message: format!(
                        "Project '{raw_path}' is not open. Call project(action=\"open\", project_path=\"{raw_path}\") first."
                    ),
                });
            };
            if let Some(owner_root) = known_owner
                && owner_root != requested_root
            {
                return Err(SlotError::Mismatch {
                    query_id: query_id.to_string(),
                    requested_project_path: requested_root.display().to_string(),
                    owner_project_path: owner_root.display().to_string(),
                });
            }
            return acquire_lease_waiting(&self.inner, state, &requested_root, Some(raw_path));
        }

        if let Some(owner_root) = known_owner {
            return acquire_lease_waiting(&self.inner, state, &owner_root, None);
        }

        let Some(default_root) = state.default_active.clone() else {
            return Err(SlotError::NotOpen {
                project_path: None,
                message: "No active project. Call project(action=\"open\") first.".to_string(),
            });
        };
        acquire_lease_waiting(&self.inner, state, &default_root, None)
    }

    /// Record which project owns a newly created `query_id` snapshot.
    pub(crate) fn register_query_owner(&self, query_id: String, root: PathBuf) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired_query_owners(&mut state.query_owners);
        state.query_owners.insert(query_id, (root, Instant::now()));
    }

    /// Remove a single `query_id` ownership entry (e.g. temporary replay snapshot).
    pub(crate) fn unregister_query_owner(&self, query_id: &str) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.query_owners.remove(query_id);
    }

    /// Clear all `query_id` ownership entries for `root` (used by `refresh`).
    pub(crate) fn clear_query_owners_for_root(&self, root: &Path) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        prune_owners_for_root(&mut state.query_owners, root);
    }

    /// Open a project slot (or reuse an existing open slot for the same canonical
    /// path), transactionally reserving an idle LRU slot if at capacity.
    ///
    /// - Disk I/O (`open_fn`, which also calls `ensure_focus_started()`) and
    ///   evicted-project drops execute OUTSIDE the registry lock.
    /// - If `open_fn` fails or panics, reserved `Evicting` victims cleanly roll
    ///   back to `Active` so healthy slots are never lost.
    pub(crate) fn open_or_reuse<F, E>(
        &self,
        raw_path: Option<&str>,
        canonical: PathBuf,
        activate: bool,
        open_fn: F,
    ) -> Result<OpenSlotOutcome, Result<SlotError, E>>
    where
        F: FnOnce(&Path, StoreOpenOptions, Option<Arc<CasCache>>) -> Result<Arc<ActiveProject>, E>,
    {
        self.maybe_sweep_idle_snapshots();
        let store_options = self.inner.config.store_open_options();
        let cas_cache = self.inner.cas_cache.clone();
        let max_slots = self.inner.config.max_open_projects;
        let raw_path_buf = raw_path.map(PathBuf::from).filter(|raw| raw != &canonical);
        let opening_guard: OpeningGuard;

        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let wait_deadline = Instant::now() + Duration::from_secs(10);

            loop {
                if let Some(entry) = state.slots.get_mut(&canonical) {
                    if entry.state == SlotState::SoftEvicting {
                        let remaining = wait_deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Err(Ok(SlotError::Busy {
                                project_path: canonical.display().to_string(),
                                message: format!(
                                    "Project '{}' is currently {}; retry shortly.",
                                    canonical.display(),
                                    entry.state.as_str()
                                ),
                            }));
                        }
                        let (guard, _) = self
                            .inner
                            .drain_cv
                            .wait_timeout(state, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        state = guard;
                        continue;
                    }
                    if entry.state != SlotState::Active {
                        return Err(Ok(SlotError::Busy {
                            project_path: canonical.display().to_string(),
                            message: format!(
                                "Project '{}' is currently {}; retry shortly.",
                                canonical.display(),
                                entry.state.as_str()
                            ),
                        }));
                    }
                    entry.last_used = Instant::now();
                    let project_path = entry.root.display().to_string();
                    let db_path = entry.project.store.db_path().display().to_string();
                    if let Some(raw) = raw_path_buf {
                        state.raw_aliases.insert(raw, canonical.clone());
                    }
                    if activate {
                        state.default_active = Some(canonical.clone());
                    }
                    let open_slots = state.slots.len();
                    return Ok(OpenSlotOutcome {
                        project_path,
                        db_path,
                        reused: true,
                        evicted_project: None,
                        open_slots,
                        max_slots,
                    });
                }

                // Serialize concurrent opens targeting the exact same path.
                if state.opening_paths.contains(&canonical) {
                    let remaining = wait_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(Ok(SlotError::Busy {
                            project_path: canonical.display().to_string(),
                            message: format!(
                                "Project '{}' is already being opened by another request; retry shortly.",
                                canonical.display()
                            ),
                        }));
                    }
                    let (guard, _) = self
                        .inner
                        .drain_cv
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                    continue;
                }

                // Enforce max_open_projects via transactional idle LRU reservation.
                // Exclude ALL `SlotState::Evicting` slots (including those reserved by
                // concurrent openers whose replacements are already counted in
                // `opening_paths`) so concurrent opens reserve victims 1:1 instead of
                // double-counting.
                let mut reserved_victims: Vec<PathBuf> = Vec::new();
                let mut wait_for_soft_evict = false;
                while state
                    .slots
                    .values()
                    .filter(|e| e.state != SlotState::Evicting)
                    .count()
                    + state.opening_paths.len()
                    >= max_slots
                {
                    let Some(victim_key) = pick_lru_victim(&state.slots) else {
                        for v in &reserved_victims {
                            if let Some(entry) = state.slots.get_mut(v)
                                && entry.state == SlotState::Evicting
                            {
                                entry.state = SlotState::Active;
                            }
                        }
                        if state
                            .slots
                            .values()
                            .any(|e| e.state == SlotState::SoftEvicting)
                        {
                            wait_for_soft_evict = true;
                            break;
                        }
                        let open_slots = state.slots.len();
                        let opening_slots = state.opening_paths.len();
                        return Err(Ok(SlotError::SlotsBusy {
                            open_slots,
                            opening_slots,
                            max_slots,
                            message: format!(
                                "All {max_slots} project slots are currently busy ({open_slots} open, {opening_slots} opening); close an idle project or retry shortly."
                            ),
                        }));
                    };
                    if let Some(entry) = state.slots.get_mut(&victim_key) {
                        entry.state = SlotState::Evicting;
                        reserved_victims.push(victim_key);
                    }
                }
                if wait_for_soft_evict {
                    let remaining = wait_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        let open_slots = state.slots.len();
                        let opening_slots = state.opening_paths.len();
                        return Err(Ok(SlotError::SlotsBusy {
                            open_slots,
                            opening_slots,
                            max_slots,
                            message: format!(
                                "All {max_slots} project slots are currently busy ({open_slots} open, {opening_slots} opening); close an idle project or retry shortly."
                            ),
                        }));
                    }
                    let (guard, _) = self
                        .inner
                        .drain_cv
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                    continue;
                }

                state.opening_paths.insert(canonical.clone());
                opening_guard = OpeningGuard {
                    registry: Arc::clone(&self.inner),
                    root: canonical.clone(),
                    reserved_victims,
                    armed: true,
                };
                break;
            }
        }

        let mut opening_guard = opening_guard;
        let project = match open_fn(&canonical, store_options, cas_cache) {
            Ok(p) => p,
            Err(err) => return Err(Err(err)),
        };

        let project_path = project.root.display().to_string();
        let db_path = project.store.db_path().display().to_string();

        let (evicted_projects, evicted_label, open_slots) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let reserved_victims = opening_guard.disarm();
            state.opening_paths.remove(&canonical);

            let mut evicted_projects: Vec<(PathBuf, Arc<ActiveProject>)> = Vec::new();
            for victim_key in reserved_victims {
                if let Some(victim) = state.slots.remove(&victim_key) {
                    if state.default_active.as_ref() == Some(&victim_key) {
                        state.default_active = None;
                    }
                    prune_aliases_for_root(&mut state.raw_aliases, &victim_key);
                    prune_owners_for_root(&mut state.query_owners, &victim_key);
                    evicted_projects.push((victim_key, victim.project));
                }
            }
            let evicted_label = evicted_projects
                .first()
                .map(|(p, _)| p.display().to_string());

            let now = Instant::now();
            if let Some(raw) = raw_path_buf {
                state.raw_aliases.insert(raw, canonical.clone());
            }
            state.slots.insert(
                canonical.clone(),
                SlotEntry {
                    root: canonical.clone(),
                    project,
                    state: SlotState::Active,
                    in_flight: 0,
                    last_used: now,
                    opened_at: now,
                },
            );
            if activate {
                state.default_active = Some(canonical.clone());
            }
            let open_slots = state.slots.len();
            self.inner.drain_cv.notify_all();
            (evicted_projects, evicted_label, open_slots)
        };

        // Synchronously drop evicted victim projects outside the lock.
        for (_, evicted) in evicted_projects {
            synchronous_release_project(evicted);
        }

        Ok(OpenSlotOutcome {
            project_path,
            db_path,
            reused: false,
            evicted_project: evicted_label,
            open_slots,
            max_slots,
        })
    }

    /// Close a project slot with strict synchronous drain & resource release.
    ///
    /// Marks the slot `Closing` (rejecting new requests), waits up to
    /// `drain_timeout` for `in_flight == 0`, removes it, and synchronously
    /// drops `ActiveProject` (joining Focus/Bootstrap/GraphState threads,
    /// verifying `Weak<Store>` drops to zero, and closing SQLite handles)
    /// before returning `Ok`.
    pub(crate) fn close_project(
        &self,
        raw_path: Option<&str>,
        drain_timeout: Duration,
    ) -> Result<CloseSlotOutcome, SlotError> {
        let max_slots = self.inner.config.max_open_projects;
        let deadline = Instant::now() + drain_timeout;

        let (removed_project, closed_root, open_slots, active_project) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let target_root = match raw_path {
                Some(raw) => match resolve_open_key(&state.slots, &state.raw_aliases, raw) {
                    Some(k) => k,
                    None => {
                        if is_path_opening(&state.opening_paths, &state.raw_aliases, raw) {
                            return Err(SlotError::Busy {
                                project_path: raw.to_string(),
                                message: format!(
                                    "Project '{raw}' is currently opening; retry shortly."
                                ),
                            });
                        }
                        return Err(SlotError::NotOpen {
                            project_path: Some(raw.to_string()),
                            message: format!("Project '{raw}' is not open."),
                        });
                    }
                },
                None => match state.default_active.clone() {
                    Some(k) if state.slots.contains_key(&k) => k,
                    _ => {
                        return Err(SlotError::NotOpen {
                            project_path: None,
                            message: "No active project to close.".to_string(),
                        });
                    }
                },
            };

            loop {
                match state.slots.get_mut(&target_root) {
                    Some(entry) if entry.state == SlotState::Active => {
                        entry.state = SlotState::Closing;
                        break;
                    }
                    Some(entry) if entry.state == SlotState::SoftEvicting => {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            return Err(SlotError::Busy {
                                project_path: target_root.display().to_string(),
                                message: format!(
                                    "Project '{}' is currently {}; retry shortly.",
                                    target_root.display(),
                                    entry.state.as_str()
                                ),
                            });
                        }
                        let (guard, _) = self
                            .inner
                            .drain_cv
                            .wait_timeout(state, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        state = guard;
                    }
                    Some(entry) => {
                        return Err(SlotError::Busy {
                            project_path: target_root.display().to_string(),
                            message: format!(
                                "Project '{}' is currently {}; retry shortly.",
                                target_root.display(),
                                entry.state.as_str()
                            ),
                        });
                    }
                    None => {
                        return Err(SlotError::NotOpen {
                            project_path: Some(target_root.display().to_string()),
                            message: format!("Project '{}' is not open.", target_root.display()),
                        });
                    }
                }
            }

            // Wait for all in-flight leases on this slot to finish.
            loop {
                let in_flight = state
                    .slots
                    .get(&target_root)
                    .map(|e| e.in_flight)
                    .unwrap_or(0);
                if in_flight == 0 {
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    // Roll back so the slot does not stay wedged in `Closing`.
                    if let Some(entry) = state.slots.get_mut(&target_root) {
                        entry.state = SlotState::Active;
                    }
                    self.inner.drain_cv.notify_all();
                    return Err(SlotError::Busy {
                        project_path: target_root.display().to_string(),
                        message: format!(
                            "Timed out after {}ms waiting for {in_flight} in-flight request(s) on '{}' to finish.",
                            drain_timeout.as_millis(),
                            target_root.display()
                        ),
                    });
                }
                let (guard, _) = self
                    .inner
                    .drain_cv
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                state = guard;
            }

            let entry = state
                .slots
                .remove(&target_root)
                .expect("closing slot remained in registry until drained");
            if state.default_active.as_ref() == Some(&target_root) {
                state.default_active = None;
            }
            prune_aliases_for_root(&mut state.raw_aliases, &target_root);
            prune_owners_for_root(&mut state.query_owners, &target_root);
            let open_slots = state.slots.len();
            let active_project = state
                .default_active
                .as_ref()
                .map(|p| p.display().to_string());
            self.inner.drain_cv.notify_all();
            (entry.project, target_root, open_slots, active_project)
        };

        // Synchronously drop outside the lock so all background threads join
        // and SQLite handles close BEFORE `ok: true` is returned.
        synchronous_release_project(removed_project);

        Ok(CloseSlotOutcome {
            closed_project: closed_root.display().to_string(),
            open_slots,
            max_slots,
            active_project,
        })
    }

    /// Enter exclusive `Refreshing` state for a project slot, draining any
    /// in-flight queries first. Returned [`RefreshLease`] restores `Active` on drop.
    pub(crate) fn begin_refresh(
        &self,
        raw_path: Option<&str>,
        drain_timeout: Duration,
    ) -> Result<RefreshLease, SlotError> {
        let deadline = Instant::now() + drain_timeout;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let target_root = match raw_path {
            Some(raw) => match resolve_open_key(&state.slots, &state.raw_aliases, raw) {
                Some(k) => k,
                None => {
                    if is_path_opening(&state.opening_paths, &state.raw_aliases, raw) {
                        return Err(SlotError::Busy {
                            project_path: raw.to_string(),
                            message: format!(
                                "Project '{raw}' is currently opening; retry shortly."
                            ),
                        });
                    }
                    return Err(SlotError::NotOpen {
                        project_path: Some(raw.to_string()),
                        message: format!("Project '{raw}' is not open."),
                    });
                }
            },
            None => match state.default_active.clone() {
                Some(k) if state.slots.contains_key(&k) => k,
                _ => {
                    return Err(SlotError::NotOpen {
                        project_path: None,
                        message: "No active project. Call project(action=\"open\") first."
                            .to_string(),
                    });
                }
            },
        };

        loop {
            match state.slots.get_mut(&target_root) {
                Some(entry) if entry.state == SlotState::Active => {
                    entry.state = SlotState::Refreshing;
                    break;
                }
                Some(entry) if entry.state == SlotState::SoftEvicting => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(SlotError::Busy {
                            project_path: target_root.display().to_string(),
                            message: format!(
                                "Project '{}' is currently {}; retry shortly.",
                                target_root.display(),
                                entry.state.as_str()
                            ),
                        });
                    }
                    let (guard, _) = self
                        .inner
                        .drain_cv
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                }
                Some(entry) => {
                    return Err(SlotError::Busy {
                        project_path: target_root.display().to_string(),
                        message: format!(
                            "Project '{}' is currently {}; retry shortly.",
                            target_root.display(),
                            entry.state.as_str()
                        ),
                    });
                }
                None => {
                    return Err(SlotError::NotOpen {
                        project_path: Some(target_root.display().to_string()),
                        message: format!("Project '{}' is not open.", target_root.display()),
                    });
                }
            }
        }

        loop {
            let in_flight = state
                .slots
                .get(&target_root)
                .map(|e| e.in_flight)
                .unwrap_or(0);
            if in_flight == 0 {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Some(entry) = state.slots.get_mut(&target_root) {
                    entry.state = SlotState::Active;
                }
                self.inner.drain_cv.notify_all();
                return Err(SlotError::Busy {
                    project_path: target_root.display().to_string(),
                    message: format!(
                        "Timed out after {}ms waiting for {in_flight} in-flight request(s) before refreshing '{}'.",
                        drain_timeout.as_millis(),
                        target_root.display()
                    ),
                });
            }
            let (guard, _) = self
                .inner
                .drain_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }

        let project = Arc::clone(
            &state
                .slots
                .get(&target_root)
                .expect("refreshing slot stayed present")
                .project,
        );
        Ok(RefreshLease {
            registry: Arc::clone(&self.inner),
            root: target_root,
            project: Some(project),
        })
    }

    /// List all currently open slots for `project(action="list")`.
    ///
    /// Pure O(N) in-memory read — performs ZERO SQLite I/O and acquires ZERO
    /// sub-module mutexes while holding the registry lock.
    pub(crate) fn list_slots(&self) -> (Vec<SlotSummary>, Option<String>, usize) {
        self.maybe_sweep_idle_snapshots();
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let mut summaries: Vec<SlotSummary> = state
            .slots
            .values()
            .map(|entry| {
                let is_default = state.default_active.as_ref() == Some(&entry.root);
                SlotSummary {
                    project_path: entry.root.display().to_string(),
                    db_path: entry.project.store.db_path().display().to_string(),
                    is_default,
                    state: entry.state.as_str().to_string(),
                    in_flight: entry.in_flight,
                    idle_secs: now.saturating_duration_since(entry.last_used).as_secs(),
                    open_secs: now.saturating_duration_since(entry.opened_at).as_secs(),
                    graph_initialized: entry
                        .project
                        .graph_runtime
                        .state
                        .graph_initialized
                        .load(std::sync::atomic::Ordering::Acquire),
                    open_read_connections: entry.project.store.open_read_connection_count(),
                    active_background_jobs: entry
                        .project
                        .query_runtime
                        .active_background_jobs_count(),
                }
            })
            .collect();
        summaries.sort_by(|a, b| a.project_path.cmp(&b.project_path));
        let default_active = state
            .default_active
            .as_ref()
            .map(|p| p.display().to_string());
        (
            summaries,
            default_active,
            self.inner.config.max_open_projects,
        )
    }

    /// Soft-evict in-memory `GraphSnapshot`, `InventoryScanCache`, `TraceEngine`
    /// source file cache, and idle pooled SQLite read connections for slots idle
    /// longer than `threshold`.
    ///
    /// Transitions selected idle slots (`in_flight == 0`) exclusively into
    /// `SlotState::SoftEvicting` under RAII [`SoftEvictGuard`]s so concurrent
    /// queries wait briefly instead of racing with `GraphState` teardown.
    pub(crate) fn evict_idle_snapshots(&self, threshold: Duration) -> usize {
        let guards: Vec<SoftEvictGuard> = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut candidates = Vec::new();
            for entry in state.slots.values_mut() {
                if entry.state != SlotState::Active || entry.in_flight > 0 {
                    continue;
                }
                if now.saturating_duration_since(entry.last_used) < threshold {
                    continue;
                }
                let has_warm_memory = entry
                    .project
                    .graph_runtime
                    .state
                    .graph_initialized
                    .load(std::sync::atomic::Ordering::Acquire)
                    || entry.project.store.has_inventory_scan_cache()
                    || entry.project.store.open_read_connection_count() > 0;
                if !has_warm_memory {
                    continue;
                }
                entry.state = SlotState::SoftEvicting;
                candidates.push(SoftEvictGuard {
                    registry: Arc::clone(&self.inner),
                    root: entry.root.clone(),
                    project: Some(Arc::clone(&entry.project)),
                });
            }
            candidates
        };

        let evicted = guards.len();
        for guard in guards {
            if let Some(ref project) = guard.project {
                project
                    .graph_runtime
                    .state
                    .evict_in_memory_snapshot(&project.query_runtime.lazy_refresh_queue);
                project.store.evict_in_memory_caches();
                project
                    .engine
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear_file_cache();
            }
            drop(guard);
        }
        if evicted > 0 {
            maybe_malloc_trim();
        }
        evicted
    }

    /// Opportunistically sweep idle snapshots at most once every 30 seconds.
    pub(crate) fn maybe_sweep_idle_snapshots(&self) {
        let secs = self.inner.config.idle_snapshot_evict_secs;
        if secs == 0 {
            return;
        }
        let should_sweep = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.last_idle_sweep.elapsed() >= IDLE_SWEEP_MIN_INTERVAL {
                state.last_idle_sweep = Instant::now();
                true
            } else {
                false
            }
        };
        if should_sweep {
            let _ = self.evict_idle_snapshots(Duration::from_secs(secs));
        }
    }
}

fn canonical_or_original(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Canonicalize `path` when it exists; if it was already removed from disk
/// (e.g. external `git worktree remove` on macOS `/var/...` -> `/private/var/...`),
/// canonicalize the longest existing ancestor and rejoin the remaining tail.
fn canonicalize_with_existing_ancestor(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = path.canonicalize() {
        return Some(canon);
    }
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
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

fn resolve_open_key(
    slots: &HashMap<PathBuf, SlotEntry>,
    raw_aliases: &HashMap<PathBuf, PathBuf>,
    raw_path: &str,
) -> Option<PathBuf> {
    let raw = Path::new(raw_path);
    if let Ok(canon) = raw.canonicalize()
        && slots.contains_key(&canon)
    {
        return Some(canon);
    }
    if let Some(mapped) = raw_aliases.get(raw)
        && slots.contains_key(mapped)
    {
        return Some(mapped.clone());
    }
    if let Some(ancestor_resolved) = canonicalize_with_existing_ancestor(raw)
        && slots.contains_key(&ancestor_resolved)
    {
        return Some(ancestor_resolved);
    }
    if slots.contains_key(raw) {
        return Some(raw.to_path_buf());
    }
    None
}

fn is_path_opening(
    opening_paths: &HashSet<PathBuf>,
    raw_aliases: &HashMap<PathBuf, PathBuf>,
    raw_path: &str,
) -> bool {
    if opening_paths.is_empty() {
        return false;
    }
    let raw = Path::new(raw_path);
    if opening_paths.contains(raw) {
        return true;
    }
    if let Ok(canon) = raw.canonicalize()
        && opening_paths.contains(&canon)
    {
        return true;
    }
    if let Some(mapped) = raw_aliases.get(raw)
        && opening_paths.contains(mapped)
    {
        return true;
    }
    if let Some(ancestor_resolved) = canonicalize_with_existing_ancestor(raw)
        && opening_paths.contains(&ancestor_resolved)
    {
        return true;
    }
    false
}

fn acquire_lease_waiting(
    inner: &Arc<ProjectRegistryInner>,
    mut state: std::sync::MutexGuard<'_, RegistryState>,
    root: &Path,
    display_raw: Option<&str>,
) -> Result<ProjectLease, SlotError> {
    loop {
        match state.slots.get_mut(root) {
            Some(entry) if entry.state == SlotState::Active => {
                entry.in_flight += 1;
                entry.last_used = Instant::now();
                return Ok(ProjectLease {
                    registry: Some(Arc::clone(inner)),
                    root: entry.root.clone(),
                    project: Some(Arc::clone(&entry.project)),
                    touch_last_used: true,
                });
            }
            Some(entry) if entry.state == SlotState::SoftEvicting => {
                state = inner
                    .drain_cv
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            Some(entry) => {
                return Err(SlotError::Busy {
                    project_path: entry.root.display().to_string(),
                    message: format!(
                        "Project '{}' is currently {}; retry shortly.",
                        entry.root.display(),
                        entry.state.as_str()
                    ),
                });
            }
            None => {
                let display = display_raw
                    .map(str::to_string)
                    .unwrap_or_else(|| root.display().to_string());
                return Err(SlotError::NotOpen {
                    project_path: Some(display.clone()),
                    message: format!(
                        "Project '{display}' is not open. Call project(action=\"open\") first."
                    ),
                });
            }
        }
    }
}

fn pick_lru_victim(slots: &HashMap<PathBuf, SlotEntry>) -> Option<PathBuf> {
    // Prefer idle Active slots with zero queued/running background Focus jobs;
    // fall back to any idle Active slot. Pure lock-free atomic read — zero SQLite I/O.
    let mut best_clean: Option<(&PathBuf, Instant)> = None;
    let mut best_any_idle: Option<(&PathBuf, Instant)> = None;
    for (root, entry) in slots {
        if entry.state != SlotState::Active || entry.in_flight > 0 {
            continue;
        }
        if best_any_idle.is_none_or(|(_, ts)| entry.last_used < ts) {
            best_any_idle = Some((root, entry.last_used));
        }
        let has_active_jobs = entry.project.query_runtime.active_background_jobs_count() > 0;
        if !has_active_jobs && best_clean.is_none_or(|(_, ts)| entry.last_used < ts) {
            best_clean = Some((root, entry.last_used));
        }
    }
    best_clean.or(best_any_idle).map(|(root, _)| root.clone())
}

fn prune_expired_query_owners(owners: &mut HashMap<String, (PathBuf, Instant)>) {
    let ttl = Duration::from_secs(QUERY_SNAPSHOT_TTL_SECS);
    owners.retain(|_, (_, created)| created.elapsed() < ttl);
}

fn prune_owners_for_root(owners: &mut HashMap<String, (PathBuf, Instant)>, root: &Path) {
    owners.retain(|_, (owner, _)| owner != root);
}

fn prune_aliases_for_root(aliases: &mut HashMap<PathBuf, PathBuf>, root: &Path) {
    aliases.retain(|_, target| target != root);
}

fn synchronous_release_project(project: Arc<ActiveProject>) {
    let weak_store = Arc::downgrade(&project.store);
    let root_display = project.root.display().to_string();
    project.graph_runtime.state.join_rebuild_thread();
    project.store.evict_in_memory_caches();
    drop(project);
    if weak_store.strong_count() > 0 {
        tracing::error!(
            project = %root_display,
            strong_refs = weak_store.strong_count(),
            "ActiveProject dropped on close/eviction but Arc<Store> still has live strong references"
        );
    }
    maybe_malloc_trim();
}

/// Extract optional non-empty `project_path` string from tool arguments.
pub(crate) fn explicit_project_path(args: &Value) -> Option<&str> {
    args.get("project_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Parse bounded `drain_timeout_ms` from tool arguments (default 5000ms, max 60000ms).
pub(crate) fn parse_drain_timeout(args: &Value) -> Duration {
    let ms = args
        .get("drain_timeout_ms")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_DRAIN_TIMEOUT_MS)
        .min(MAX_DRAIN_TIMEOUT_MS);
    Duration::from_millis(ms)
}

/// Project handle stored on [`crate::tools::ToolRouter`].
///
/// Top-level routers hold a shared [`ProjectRegistry`]; per-request scoped
/// views hold an `Arc<ProjectLease>` pinned to one exact `ActiveProject`.
pub(crate) enum ProjectSlot {
    Registry(ProjectRegistry),
    Pinned {
        lease: Arc<ProjectLease>,
        registry: Option<ProjectRegistry>,
    },
    #[cfg(test)]
    Unopened,
}

impl ProjectSlot {
    pub(crate) fn new(active: Option<Arc<ActiveProject>>) -> Self {
        Self::Registry(ProjectRegistry::new(McpServerConfig::default(), active))
    }

    pub(crate) fn new_with_config(
        config: McpServerConfig,
        active: Option<Arc<ActiveProject>>,
    ) -> Self {
        Self::Registry(ProjectRegistry::new(config, active))
    }

    pub(crate) fn new_with_config_and_cas(
        config: McpServerConfig,
        cas_cache: Option<Arc<CasCache>>,
        active: Option<Arc<ActiveProject>>,
    ) -> Self {
        Self::Registry(ProjectRegistry::new_with_cas(config, cas_cache, active))
    }

    pub(crate) fn from_lease(lease: ProjectLease, registry: Option<ProjectRegistry>) -> Self {
        Self::Pinned {
            lease: Arc::new(lease),
            registry,
        }
    }

    pub(crate) fn from_shared_lease(
        lease: Arc<ProjectLease>,
        registry: Option<ProjectRegistry>,
    ) -> Self {
        Self::Pinned { lease, registry }
    }

    #[cfg(test)]
    pub(crate) fn unopened_pinned() -> Self {
        Self::Unopened
    }

    /// Return the underlying multi-project registry when backed by one.
    pub(crate) fn registry(&self) -> Option<&ProjectRegistry> {
        match self {
            Self::Registry(reg) => Some(reg),
            Self::Pinned { registry, .. } => registry.as_ref(),
            #[cfg(test)]
            Self::Unopened => None,
        }
    }

    /// Return the pinned or default active project `Arc`.
    pub(crate) fn get(&self) -> Result<Arc<ActiveProject>, String> {
        match self {
            Self::Registry(reg) => reg.get_default_arc().map_err(|e| e.to_json_string()),
            Self::Pinned { lease, .. } => Ok(Arc::clone(lease.project())),
            #[cfg(test)]
            Self::Unopened => Err(SlotError::NotOpen {
                project_path: None,
                message: "No active project. Call project(action=\"open\") first.".to_string(),
            }
            .to_json_string()),
        }
    }

    /// Replace the default active project (primarily used by tests and legacy callers).
    #[cfg(test)]
    pub(crate) fn replace(&self, project: Arc<ActiveProject>) {
        if let Self::Registry(reg) = self {
            reg.replace_default(project);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_active(&self) -> bool {
        match self {
            Self::Registry(reg) => reg.has_default_active(),
            Self::Pinned { .. } => true,
            Self::Unopened => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_engine::Store;
    use std::sync::Barrier;

    fn make_active(root: &Path) -> Arc<ActiveProject> {
        let store = Store::open_in_memory().unwrap();
        store.init_schema().unwrap();
        ActiveProject::new(Arc::new(store), root.to_path_buf()).unwrap()
    }

    #[test]
    fn new_empty_returns_is_active_false() {
        let slot = ProjectSlot::new(None);
        assert!(!slot.is_active());
        assert!(slot.get().is_err());
    }

    #[test]
    fn registry_reuses_open_slot_and_honors_activate_false() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let root_a = dir_a.path().canonicalize().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();

        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        let out_a = reg
            .open_or_reuse(None, root_a.clone(), true, |p, _, _| {
                Ok::<_, String>(make_active(p))
            })
            .unwrap();
        assert!(!out_a.reused);
        assert_eq!(reg.default_active_path(), Some(root_a.clone()));

        // Open B with activate=false: default remains A.
        let out_b = reg
            .open_or_reuse(None, root_b.clone(), false, |p, _, _| {
                Ok::<_, String>(make_active(p))
            })
            .unwrap();
        assert!(!out_b.reused);
        assert_eq!(reg.default_active_path(), Some(root_a.clone()));
        let ptr_b_first = {
            let lease = reg
                .acquire_lease_for_path(root_b.to_str().unwrap())
                .unwrap();
            Arc::as_ptr(lease.project())
        };

        // Re-open B reuses exact same ActiveProject without invoking open_fn.
        let mut called = false;
        let out_b2 = reg
            .open_or_reuse(None, root_b.clone(), false, |p, _, _| {
                called = true;
                Ok::<_, String>(make_active(p))
            })
            .unwrap();
        assert!(out_b2.reused);
        assert!(!called);
        let ptr_b_second = {
            let lease = reg
                .acquire_lease_for_path(root_b.to_str().unwrap())
                .unwrap();
            Arc::as_ptr(lease.project())
        };
        assert_eq!(ptr_b_first, ptr_b_second);
    }

    #[test]
    fn registry_evicts_lru_idle_rolls_back_on_open_error_and_fast_fails_when_all_busy() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let root_a = dir_a.path().canonicalize().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();
        let root_c = dir_c.path().canonicalize().unwrap();

        let cfg = McpServerConfig {
            max_open_projects: 2,
            ..Default::default()
        };
        let reg = ProjectRegistry::new(cfg, None);
        reg.open_or_reuse(None, root_a.clone(), true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();
        reg.open_or_reuse(None, root_b.clone(), false, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();

        // Failing open when at capacity MUST roll back reserved LRU victim A!
        let open_fail = reg.open_or_reuse(None, root_c.clone(), false, |_, _, _| {
            Err::<Arc<ActiveProject>, String>("simulated corrupt db".to_string())
        });
        assert!(matches!(open_fail, Err(Err(_))));
        // Both A and B must still be Active and healthy!
        let lease_a = reg
            .acquire_lease_for_path(root_a.to_str().unwrap())
            .unwrap();
        let lease_b = reg
            .acquire_lease_for_path(root_b.to_str().unwrap())
            .unwrap();

        // Hold leases on both A and B -> opening C must fast-fail with project_slots_busy.
        let err = reg
            .open_or_reuse(None, root_c.clone(), false, |p, _, _| {
                Ok::<_, String>(make_active(p))
            })
            .err()
            .unwrap()
            .unwrap();
        assert_eq!(err.code(), "project_slots_busy");
        assert!(err.retryable());
        assert_eq!(err.to_json_value()["opening_slots"], 0);

        // Release A (older), keep B busy -> opening C evicts A.
        drop(lease_a);
        let out_c = reg
            .open_or_reuse(None, root_c.clone(), false, |p, _, _| {
                Ok::<_, String>(make_active(p))
            })
            .unwrap();
        assert_eq!(out_c.evicted_project, Some(root_a.display().to_string()));
        assert_eq!(out_c.open_slots, 2);

        // Querying evicted A must return project_not_open (never auto-open).
        let not_open = reg
            .acquire_lease_for_path(root_a.to_str().unwrap())
            .err()
            .unwrap();
        assert_eq!(not_open.code(), "project_not_open");
        assert!(!not_open.retryable());
        drop(lease_b);
    }

    #[test]
    fn close_drains_in_flight_drops_last_store_ref_and_rolls_back_on_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        let weak_store: Mutex<Option<Weak<Store>>> = Mutex::new(None);
        reg.open_or_reuse(None, root.clone(), true, |p, _, _| {
            let active = make_active(p);
            *weak_store.lock().unwrap() = Some(Arc::downgrade(&active.store));
            Ok::<_, String>(active)
        })
        .unwrap();
        let weak_store = weak_store.into_inner().unwrap().unwrap();
        assert!(weak_store.upgrade().is_some());

        // Timeout case: lease stays held past drain_timeout -> returns project_busy and restores Active.
        let held = reg.acquire_lease_for_path(root.to_str().unwrap()).unwrap();
        let err = reg
            .close_project(Some(root.to_str().unwrap()), Duration::from_millis(40))
            .err()
            .unwrap();
        assert_eq!(err.code(), "project_busy");
        assert!(err.retryable());

        // After timeout rollback, slot must still accept new leases.
        let second = reg.acquire_lease_for_path(root.to_str().unwrap()).unwrap();
        drop(second);

        // Concurrent drain case: close waits until held lease drops, then succeeds synchronously.
        let barrier = Arc::new(Barrier::new(2));
        let reg_close = reg.clone();
        let root_str = root.to_string_lossy().to_string();
        let b2 = Arc::clone(&barrier);
        let closer = std::thread::spawn(move || {
            b2.wait();
            reg_close.close_project(Some(&root_str), Duration::from_secs(2))
        });

        barrier.wait();
        std::thread::sleep(Duration::from_millis(50));
        // While closer is draining, new requests on this slot must be rejected with project_busy.
        let during_close = reg
            .acquire_lease_for_path(root.to_str().unwrap())
            .err()
            .unwrap();
        assert_eq!(during_close.code(), "project_busy");
        assert!(during_close.retryable());

        // Dropping the held lease lets close finish and release the last Arc<Store>.
        drop(held);
        let outcome = closer.join().unwrap().unwrap();
        assert_eq!(outcome.closed_project, root.display().to_string());
        assert_eq!(outcome.open_slots, 0);
        assert!(reg.default_active_path().is_none());
        assert!(
            weak_store.upgrade().is_none(),
            "Arc<Store> must have zero remaining strong references when close returns Ok"
        );
    }

    #[cfg(unix)]
    #[test]
    fn close_succeeds_for_symlinked_directory_deleted_before_close() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().unwrap();
        let real_wt = parent.path().join("real_wt");
        std::fs::create_dir_all(&real_wt).unwrap();
        let symlink_base = parent.path().join("sym_base");
        symlink(parent.path(), &symlink_base).unwrap();
        let raw_via_symlink = symlink_base.join("real_wt");
        let canonical = raw_via_symlink.canonicalize().unwrap();

        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        reg.open_or_reuse(
            Some(raw_via_symlink.to_str().unwrap()),
            canonical.clone(),
            true,
            |p, _, _| Ok::<_, String>(make_active(p)),
        )
        .unwrap();

        // Remove the worktree directory BEFORE calling close via the symlink path.
        std::fs::remove_dir_all(&real_wt).unwrap();
        assert!(raw_via_symlink.canonicalize().is_err());

        let closed = reg
            .close_project(
                Some(raw_via_symlink.to_str().unwrap()),
                Duration::from_secs(2),
            )
            .expect("close must still match slot after directory deletion");
        assert_eq!(closed.closed_project, canonical.display().to_string());
        assert_eq!(closed.open_slots, 0);
    }

    #[test]
    fn close_while_opening_returns_project_busy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = ProjectRegistry::new(McpServerConfig::default(), None);

        let enter_open = Arc::new(Barrier::new(2));
        let release_open = Arc::new(Barrier::new(2));
        let reg_open = reg.clone();
        let root_open = root.clone();
        let enter2 = Arc::clone(&enter_open);
        let release2 = Arc::clone(&release_open);

        let opener = std::thread::spawn(move || {
            reg_open.open_or_reuse(None, root_open, true, |p, _, _| {
                enter2.wait();
                release2.wait();
                Ok::<_, String>(make_active(p))
            })
        });

        enter_open.wait();
        let err = reg
            .close_project(Some(root.to_str().unwrap()), Duration::from_millis(50))
            .err()
            .unwrap();
        assert_eq!(err.code(), "project_busy");
        assert!(err.retryable());

        release_open.wait();
        opener.join().unwrap().unwrap();
    }

    #[test]
    fn resume_query_routes_to_owner_and_rejects_project_mismatch() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let root_a = dir_a.path().canonicalize().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();

        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        reg.open_or_reuse(None, root_a.clone(), true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();
        reg.open_or_reuse(None, root_b.clone(), true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();
        // Default active is now B, while query belongs to A.
        reg.register_query_owner("q_owner_a".to_string(), root_a.clone());

        // Omitting project_path routes to owner A despite default being B.
        let lease = reg.acquire_lease_for_resume("q_owner_a", None).unwrap();
        assert_eq!(lease.root(), root_a.as_path());
        drop(lease);

        // Passing matching project_path A succeeds.
        let lease_ok = reg
            .acquire_lease_for_resume("q_owner_a", Some(root_a.to_str().unwrap()))
            .unwrap();
        assert_eq!(lease_ok.root(), root_a.as_path());
        drop(lease_ok);

        // Passing mismatched project_path B fails with project_mismatch, retryable=false.
        let mismatch = reg
            .acquire_lease_for_resume("q_owner_a", Some(root_b.to_str().unwrap()))
            .err()
            .unwrap();
        assert_eq!(mismatch.code(), "project_mismatch");
        assert!(!mismatch.retryable());
    }

    #[test]
    fn evict_idle_snapshots_clears_graph_resets_refresh_queue_and_discards_stale_rebuild() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        reg.open_or_reuse(None, root.clone(), true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();

        // Warm the graph snapshot and simulate an in-progress rebuild flag.
        {
            let lease = reg.acquire_lease_for_path(root.to_str().unwrap()).unwrap();
            let proj = lease.project();
            proj.graph_runtime
                .state
                .ensure_initialized(
                    &proj.store,
                    &atlas_engine::SourceExtractor::new(Arc::clone(&proj.store), root.clone()),
                    &root,
                )
                .unwrap();
            assert!(
                proj.graph_runtime
                    .state
                    .graph_initialized
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            assert!(proj.query_runtime.lazy_refresh_queue.try_start_rebuild());
            assert!(
                proj.query_runtime
                    .lazy_refresh_queue
                    .is_rebuild_in_progress()
            );
        }

        let evicted = reg.evict_idle_snapshots(Duration::ZERO);
        assert_eq!(evicted, 1);

        // Slot remains open, graph cleared, and rebuild_in_progress is NOT wedged!
        let lease = reg.acquire_lease_for_path(root.to_str().unwrap()).unwrap();
        let proj = lease.project();
        assert!(
            !proj
                .graph_runtime
                .state
                .graph_initialized
                .load(std::sync::atomic::Ordering::Acquire)
        );
        assert!(
            !proj
                .query_runtime
                .lazy_refresh_queue
                .is_rebuild_in_progress(),
            "soft eviction must reset LazyRefreshQueue so future rebuilds are not locked out"
        );
        assert_eq!(lease.root(), root.as_path());
    }

    #[test]
    fn concurrent_opens_at_capacity_evict_1_to_1_without_spurious_slots_busy() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let dir_d = tempfile::tempdir().unwrap();
        let root_a = dir_a.path().canonicalize().unwrap();
        let root_b = dir_b.path().canonicalize().unwrap();
        let root_c = dir_c.path().canonicalize().unwrap();
        let root_d = dir_d.path().canonicalize().unwrap();

        let cfg = McpServerConfig {
            max_open_projects: 2,
            ..Default::default()
        };
        let reg = ProjectRegistry::new(cfg, None);
        reg.open_or_reuse(None, root_a, true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();
        reg.open_or_reuse(None, root_b, true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();

        // Synchronize both concurrent opens inside `open_fn` so both hold
        // `opening_paths` entries while both victims are in `SlotState::Evicting`.
        let both_opening = Arc::new(Barrier::new(2));
        let reg_c = reg.clone();
        let reg_d = reg.clone();
        let b_c = Arc::clone(&both_opening);
        let b_d = Arc::clone(&both_opening);
        let rc = root_c.clone();
        let rd = root_d.clone();

        let t_c = std::thread::spawn(move || {
            reg_c.open_or_reuse(None, rc, false, |p, _, _| {
                b_c.wait();
                Ok::<_, String>(make_active(p))
            })
        });
        let t_d = std::thread::spawn(move || {
            reg_d.open_or_reuse(None, rd, false, |p, _, _| {
                b_d.wait();
                Ok::<_, String>(make_active(p))
            })
        });

        let out_c = t_c
            .join()
            .unwrap()
            .expect("concurrent open C must not hit spurious project_slots_busy");
        let out_d = t_d
            .join()
            .unwrap()
            .expect("concurrent open D must not hit spurious project_slots_busy");
        assert!(out_c.evicted_project.is_some());
        assert!(out_d.evicted_project.is_some());

        let (slots, _, max_slots) = reg.list_slots();
        assert_eq!(max_slots, 2);
        assert_eq!(slots.len(), 2);
        let paths: HashSet<String> = slots.into_iter().map(|s| s.project_path).collect();
        assert!(paths.contains(&root_c.display().to_string()));
        assert!(paths.contains(&root_d.display().to_string()));
    }

    #[test]
    fn evict_idle_snapshots_and_concurrent_graph_queries_never_race() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        reg.open_or_reuse(None, root.clone(), true, |p, _, _| {
            Ok::<_, String>(make_active(p))
        })
        .unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reg_evict = reg.clone();
        let stop_evict = Arc::clone(&stop);
        let evictor = std::thread::spawn(move || {
            while !stop_evict.load(std::sync::atomic::Ordering::Acquire) {
                let _ = reg_evict.evict_idle_snapshots(Duration::ZERO);
                std::thread::yield_now();
            }
        });

        let root_str = root.to_string_lossy().to_string();
        for _ in 0..80 {
            let lease = reg
                .acquire_lease_for_path(&root_str)
                .expect("lease must wait for SoftEvicting instead of failing");
            let proj = lease.project();
            proj.graph_runtime
                .ensure_initialized()
                .expect("graph ensure_initialized must not race with soft eviction");
            assert!(
                proj.graph_runtime
                    .state
                    .graph_initialized
                    .load(std::sync::atomic::Ordering::Acquire),
                "graph must stay initialized for the entire duration of an active ProjectLease"
            );
            use crate::tools::runtime::graph_provider::GraphProvider;
            assert!(proj.graph_runtime.state.is_initialized());
            assert!(proj.graph_runtime.state.graph_snapshot().is_some());
        }

        stop.store(true, std::sync::atomic::Ordering::Release);
        evictor.join().unwrap();
    }

    #[test]
    fn acquire_lease_for_weak_project_checks_state_without_upgrading_closing_slot() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let reg = ProjectRegistry::new(McpServerConfig::default(), None);
        let weak_store: Mutex<Option<Weak<Store>>> = Mutex::new(None);
        reg.open_or_reuse(None, root.clone(), true, |p, _, _| {
            let active = make_active(p);
            *weak_store.lock().unwrap() = Some(Arc::downgrade(&active.store));
            Ok::<_, String>(active)
        })
        .unwrap();
        let weak_store = weak_store.into_inner().unwrap().unwrap();
        let (peek_root, weak_proj) = reg
            .peek_weak_for_args(&json!({ "project_path": root.to_string_lossy() }))
            .expect("weak peek succeeds while active");

        let held = reg.acquire_lease_for_path(root.to_str().unwrap()).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let reg_close = reg.clone();
        let root_str = root.to_string_lossy().to_string();
        let b2 = Arc::clone(&barrier);
        let closer = std::thread::spawn(move || {
            b2.wait();
            reg_close.close_project(Some(&root_str), Duration::from_secs(2))
        });

        barrier.wait();
        std::thread::sleep(Duration::from_millis(40));

        // While slot is Closing, weak lease acquisition returns Busy (never upgrades).
        let busy = reg
            .acquire_lease_for_weak_project(&peek_root, &weak_proj)
            .err()
            .unwrap();
        assert_eq!(busy.code(), "project_busy");

        // Release held lease -> close finishes synchronously with zero Store refs.
        drop(held);
        closer.join().unwrap().unwrap();
        assert_eq!(weak_store.strong_count(), 0);

        // Once closed, returns NotOpen.
        let not_open = reg
            .acquire_lease_for_weak_project(&peek_root, &weak_proj)
            .err()
            .unwrap();
        assert_eq!(not_open.code(), "project_not_open");
    }
}
