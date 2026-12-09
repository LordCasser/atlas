//! FocusRuntime — single control-plane entry point for all MCP focus/lazy queries.
//!
//! # Architecture
//!
//! FocusRuntime detects whether the project has a full index. If so, it returns
//! `AccessStrategy::FullCache` so MCP tools can use the existing resolution + graph
//! code path. If not, it orchestrates:
//!
//! ```text
//!   bootstrap → seed locate → closure build → scoped resolve → scoped graph
//! ```
//!
//! # Concurrency
//!
//! - Synchronous minimal closure build (user-blocking) happens in `prepare()`.
//! - Background expansion is enqueued via [`FocusScheduler`] for pre-warming.
//! - All DB writes are serialized through the scheduler's write coordinator.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result};
use db::Store;
use types::enums::Language;
use types::ids::{FileId, SymbolId};
use types::structs::{AnswerQuality, CoverageTier, KnownGap, SemanticConfidence, SymbolTier};

use crate::closure_planner::IncludeRoot;
use crate::focus::materialize::{CandidateProvider, DefaultCandidateProvider, FocusMaterialize};

use super::bootstrap::BootstrapManager;
use super::candidate_scanner::terminal_identifier;
use super::engine::ClosureEngine;
use super::job_tracker::{CompletedJobRegion, JobTracker};
use super::query::{QueryIntent, QueryNeed};
use super::scheduler::{self, FocusPriority, FocusScheduler};
use super::types::{
    ClosureStrategy, Direction, FocusSeed, FocusWindow, RegionCoverage, WindowBudget,
};
use super::writer_coordinator::ProjectWriteCoordinator;

/// Maximum time a foreground MCP request should wait for initial file
/// inventory. Bootstrap continues in the background after this deadline.
const BOOTSTRAP_MIN_READY_WAIT_MS: u64 = 5_000;
/// Foreground wall-clock budget for synchronous single-function dataflow
/// (`SemanticFunction`: `lifecycle` / `branch_diff`). Exceeding this falls back
/// cleanly to the background `Sync` blocking closure.
const FOREGROUND_SEMANTIC_DATAFLOW_BUDGET_MS: u64 = 8_000;
/// Number of top-ranked cold symbol candidates probed via lightweight
/// `ExtractionMode::Manifest` in `locate_calls_seed` to confirm true defining files.
const SEED_MANIFEST_PROBE_LIMIT: usize = 5;
/// Maximum number of independent hot regions kept in memory for
/// in-memory (non-persistent) stores.  When exceeded, the shallowest
/// and oldest region is evicted.  Persistent stores keep all regions
/// indefinitely since they are bounded by the project's natural
/// investigation breadth — an LRU would discard useful state that
/// can survive across sessions.
const MAX_MEMORY_HOT_REGIONS: usize = 10;

fn call_direction(direction: Option<&str>) -> Direction {
    match direction {
        Some("incoming") => Direction::Incoming,
        Some("outgoing") => Direction::Outgoing,
        _ => Direction::Both,
    }
}

fn strategies_for(
    intent: &QueryIntent,
    background: bool,
    language: Language,
) -> Vec<ClosureStrategy> {
    let import = ClosureStrategy::ImportNeighborhood { depth: 1 };
    let type_depth = if background { 2 } else { 1 };
    match intent {
        QueryIntent::SemanticFunction { .. } => Vec::new(),
        QueryIntent::SymbolDetail { .. } => vec![import, ClosureStrategy::SameDirectory],
        QueryIntent::Calls {
            direction, depth, ..
        } => {
            let dir = call_direction(direction.as_deref());
            // Fixed 1-hop outgoing calls benefit from 2-hop foreground import
            // resolution so barrel/re-export files resolve synchronously.
            let outgoing_import = if !background && dir == Direction::Outgoing && depth.is_none() {
                ClosureStrategy::ImportNeighborhood { depth: 2 }
            } else {
                import
            };
            vec![
                ClosureStrategy::CallGraph {
                    direction: dir,
                    depth: 1,
                },
                outgoing_import,
            ]
        }
        QueryIntent::Context { .. } => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            ClosureStrategy::TypeGraph {
                max_depth: type_depth,
            },
            import,
        ],
        QueryIntent::Explore { .. } => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            import,
        ],
        QueryIntent::Path { .. } => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            import,
        ],
        QueryIntent::Impact { .. } => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            ClosureStrategy::TypeGraph {
                max_depth: type_depth,
            },
            import,
        ],
        QueryIntent::Search { .. } => vec![import, ClosureStrategy::SameDirectory],
        QueryIntent::TracePoint { .. } => vec![import, ClosureStrategy::SameDirectory],
        QueryIntent::TraceVariable { .. } if language == Language::ArkTS => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            ClosureStrategy::TypeGraph {
                max_depth: type_depth,
            },
            import,
            ClosureStrategy::SameDirectory,
            ClosureStrategy::StateChannel,
        ],
        QueryIntent::TraceVariable { .. } => vec![
            ClosureStrategy::CallGraph {
                direction: Direction::Both,
                depth: 1,
            },
            ClosureStrategy::TypeGraph {
                max_depth: type_depth,
            },
            import,
            ClosureStrategy::SameDirectory,
        ],
    }
}

fn iterations_for(intent: &QueryIntent, background: bool) -> u32 {
    if !background {
        return 0;
    }
    match intent {
        QueryIntent::SemanticFunction { .. } => 0,
        QueryIntent::Calls { depth, .. } => depth.unwrap_or(1).clamp(1, 5) as u32,
        QueryIntent::Path { max_depth, .. } => max_depth.unwrap_or(5).clamp(1, 10) as u32,
        QueryIntent::Impact { depth, .. } => depth.unwrap_or(3).clamp(1, 5) as u32,
        QueryIntent::Explore { .. } | QueryIntent::Context { .. } => 2,
        QueryIntent::TraceVariable { max_depth, .. } => (*max_depth).clamp(2, 5) as u32,
        QueryIntent::Search { .. }
        | QueryIntent::SymbolDetail { .. }
        | QueryIntent::TracePoint { .. } => 1,
    }
}

/// Whether an intent's own answer is completely satisfied by its synchronous
/// foreground closure (provided no foreground extraction jobs remain pending).
///
/// For these intents, speculative background neighborhood expansion is routed to
/// `FocusResult::warming_closure_ids` at low priority instead of blocking the
/// current response in `pending_closure_ids`.
pub(crate) fn is_foreground_complete_intent(intent: &QueryIntent) -> bool {
    match intent {
        QueryIntent::SymbolDetail { .. } | QueryIntent::TracePoint { .. } => true,
        QueryIntent::Calls {
            direction, depth, ..
        } => direction.as_deref() == Some("outgoing") && depth.is_none(),
        _ => false,
    }
}

/// Required analytical directions/layers for a query intent to consider an
/// existing [`HotRegion`] already covered.
fn required_region_coverage(intent: &QueryIntent) -> RegionCoverage {
    match intent {
        QueryIntent::Calls { direction, .. } => match direction.as_deref() {
            Some("incoming") => RegionCoverage::INCOMING,
            Some("outgoing") => RegionCoverage::OUTGOING,
            _ => RegionCoverage::OUTGOING.union(RegionCoverage::INCOMING),
        },
        QueryIntent::Impact { semantic: true, .. } => {
            RegionCoverage::INCOMING.union(RegionCoverage::DATAFLOW)
        }
        QueryIntent::Impact {
            semantic: false, ..
        } => RegionCoverage::INCOMING,
        QueryIntent::Path { .. } => RegionCoverage::OUTGOING,
        QueryIntent::Explore { .. } => RegionCoverage::OUTGOING.union(RegionCoverage::INCOMING),
        QueryIntent::Context { .. } => RegionCoverage::OUTGOING
            .union(RegionCoverage::INCOMING)
            .union(RegionCoverage::TYPE),
        QueryIntent::SemanticFunction { .. } | QueryIntent::TracePoint { .. } => {
            RegionCoverage::DATAFLOW
        }
        QueryIntent::TraceVariable { .. } => RegionCoverage::OUTGOING
            .union(RegionCoverage::INCOMING)
            .union(RegionCoverage::TYPE)
            .union(RegionCoverage::DATAFLOW),
        QueryIntent::SymbolDetail { .. } | QueryIntent::Search { .. } => RegionCoverage::NONE,
    }
}

// ── AccessStrategy ───────────────────────────────────────────────────────────────

/// Whether the project has a full index or needs focus-driven analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessStrategy {
    /// Full cache exists — use existing resolution + graph code path.
    FullCache,
    /// No full index — use focus-driven incremental analysis.
    Focus,
}

// ── FocusResult ─────────────────────────────────────────────────────────────

/// Result of a focus query preparation.
///
/// MCP tools use this to decide which code path to take and what precision
/// guarantees can be made.
#[derive(Debug, Clone)]
pub struct FocusResult {
    /// The index mode. MCP uses this to decide which code path to take.
    pub access: AccessStrategy,
    /// For Focus mode: precision of the returned results.
    pub quality: Option<AnswerQuality>,
    /// For Focus mode: known gaps.
    pub gaps: Vec<KnownGap>,
    /// For Focus mode: query-blocking pending closure IDs being built in background.
    ///
    /// Only jobs that change the correctness or completeness of THIS query belong
    /// here; they drive `analysis.retry_after_ms` and MCP's interactive settle gate.
    pub pending_closure_ids: Vec<String>,
    /// For Focus mode: non-blocking speculative hot-region warming closure IDs.
    ///
    /// These run asynchronously in the background and feed graph refreshes once
    /// complete, but NEVER block or withhold the current foreground-complete query.
    pub warming_closure_ids: Vec<String>,
    /// Raw extraction jobs encountered by foreground closure preparation.
    ///
    /// These come from `extraction_jobs` in-flight de-duplication. They are
    /// retryable pending work, but not Focus closure jobs and not terminal gaps.
    pub pending_extraction_job_ids: Vec<String>,
    /// For Focus mode: the closure_id if a closure was built.
    pub closure_id: Option<String>,
    /// For Focus mode: seed symbol_id if located.
    pub seed_symbol_id: Option<SymbolId>,
    /// For Focus mode: seed file_id.
    pub seed_file_id: Option<FileId>,
    /// For Focus mode: FileIds that were structurally built during preparation.
    pub built_files: Vec<FileId>,
    /// For Focus mode: distribution of results by coverage tier
    /// (e.g. {"local_complete": 8, "boundary": 5, "basic": 12}).
    /// None in FullIndex mode or when coverage data is unavailable.
    pub coverage_counts: Option<HashMap<String, usize>>,
    /// Shared job tracker for checking background job completion.
    /// `None` in FullIndex mode (no background jobs are running).
    pub job_tracker: Option<Arc<JobTracker>>,
}

impl FocusResult {
    /// Pending work visible to the public retry model.
    pub fn pending_work_count_and_eta_ms(&self) -> (usize, u64) {
        let (closure_pending, closure_eta) = self
            .job_tracker
            .as_ref()
            .map(|tracker| tracker.pending_count_and_eta_ms(&self.pending_closure_ids))
            .unwrap_or((0, 0));
        let extraction_pending = self.pending_extraction_job_ids.len();
        let pending = closure_pending + extraction_pending;
        if pending == 0 {
            return (0, 0);
        }
        let extraction_eta = 5000 * extraction_pending as u64;
        (pending, (closure_eta + extraction_eta).clamp(5000, 60000))
    }

    /// Foreground and completed background files that must be reflected in the
    /// in-memory graph before replaying this query.
    pub fn materialized_files(&self) -> Vec<FileId> {
        let mut files = self.built_files.clone();
        if let Some(tracker) = &self.job_tracker {
            files.extend(tracker.built_files_for(&self.pending_closure_ids));
            files.extend(tracker.built_files_for(&self.warming_closure_ids));
        }
        let mut seen = HashSet::new();
        files.retain(|file_id| seen.insert(*file_id));
        files
    }
}

// ── FocusRuntime ────────────────────────────────────────────────────────────

/// Single control-plane entry point for MCP Focus queries.
///
/// Detects access strategy, orchestrates bootstrap, seed location, closure
/// building, and background expansion. Materialize is Focus-owned
/// ([`FocusMaterialize`]).
pub struct FocusRuntime {
    store: Arc<Store>,
    project_root: Option<PathBuf>,
    bootstrap: BootstrapManager,
    scheduler: Arc<std::sync::Mutex<FocusScheduler>>,
    coordinator: Arc<ProjectWriteCoordinator>,
    closure_engine: Option<ClosureEngine>,
    started: AtomicBool,
    /// Join handle for the background worker thread (if spawned).
    bg_handle: Option<JoinHandle<()>>,
    /// Index mode override for testing. When `Some`, `detect_access_strategy()`
    /// returns this value instead of calling `Store::read_catalog_tier()`.
    detect_access_strategy_override: Option<AccessStrategy>,
    /// Focus materialize stack (structural + dataflow with rebuilder).
    /// Required at construction — no silent second stack.
    materialize: FocusMaterialize,
    /// Runtime-owned hot region state. The scheduler executes jobs; this
    /// tracker decides whether a new query is extending an existing closure.
    hot_regions: HotRegionTracker,
    /// Shared tracker for background job completion.
    /// Foreground jobs are marked done immediately; background
    /// jobs are marked by the scheduler on completion.
    job_tracker: Arc<JobTracker>,
    /// Active or failed file warming job per bounded batch key, together with
    /// the incomplete files that the job was required to materialize. A
    /// completed job that made zero progress across its batch remains terminal
    /// so resume cannot enqueue it forever.
    file_focus_jobs: HashMap<String, (String, Vec<FileId>)>,
    /// Files already queued for low-priority `Investigation` warming during
    /// this runtime session (deduplication guard).
    warmed_investigation_files: HashSet<FileId>,
}

// ── Hot region tracking ────────────────────────────────────────────────────

#[derive(Debug)]
struct HotRegionTracker {
    regions: Vec<HotRegion>,
    next_region_id: u64,
    /// When `true`, the backing store is persistent (disk-backed atlas.db).
    /// Persistent stores keep all hot regions indefinitely — investigations
    /// span sessions and evicting would discard useful state.
    /// When `false` (in-memory store), regions are bounded by
    /// [`MAX_MEMORY_HOT_REGIONS`] with LRU eviction.
    is_persistent: bool,
}

impl Default for HotRegionTracker {
    fn default() -> Self {
        // Default to persistent; FocusRuntime::new() sets this correctly
        // from Store::db_path().
        Self {
            regions: Vec::new(),
            next_region_id: 0,
            is_persistent: true,
        }
    }
}

#[derive(Debug)]
struct HotRegion {
    id: String,
    /// Structurally materialized core files inside this hot region.
    core_files: HashSet<FileId>,
    /// Outer frontier files (e.g. `resolution_symbols` import dependencies)
    /// not yet promoted into `core_files`. Strictly disjoint from `core_files`.
    boundary_files: HashSet<FileId>,
    /// Bitmask of directions/layers covered by closures merged into this region.
    coverage_mask: RegionCoverage,
    depth: u32,
    pending_closure_ids: Vec<String>,
    /// Target `(depth, coverage_mask)` promised by each in-flight closure job
    /// attached to this region; promoted into `(depth, coverage_mask)` once the
    /// job finishes cleanly in `JobTracker`.
    pending_job_targets: HashMap<String, (u32, RegionCoverage)>,
}

impl HotRegion {
    fn effective_depth(&self) -> u32 {
        let pending_max = self
            .pending_job_targets
            .values()
            .map(|(d, _)| *d)
            .max()
            .unwrap_or(0);
        self.depth.max(pending_max)
    }
}

#[derive(Debug, Clone)]
struct BoundaryHit {
    region_id: String,
    depth: u32,
    coverage_mask: RegionCoverage,
    in_core: bool,
}

impl BoundaryHit {
    fn covers(&self, required_depth: u32, required_coverage: RegionCoverage) -> bool {
        self.in_core
            && self.depth >= required_depth
            && self.coverage_mask.contains(required_coverage)
    }
}

impl HotRegionTracker {
    fn boundary_hit(&self, seed_file_id: Option<FileId>) -> Option<BoundaryHit> {
        let seed_file_id = seed_file_id?;
        self.boundary_hit_for_file(seed_file_id)
    }

    fn boundary_hit_for_files(&self, file_ids: &[FileId]) -> Option<BoundaryHit> {
        file_ids
            .iter()
            .find_map(|file_id| self.boundary_hit_for_file(*file_id))
    }

    fn boundary_hit_for_file(&self, file_id: FileId) -> Option<BoundaryHit> {
        // Prefer core hits over boundary-only hits when multiple regions exist.
        if let Some(region) = self
            .regions
            .iter()
            .find(|region| region.core_files.contains(&file_id))
        {
            return Some(BoundaryHit {
                region_id: region.id.clone(),
                depth: region.depth,
                coverage_mask: region.coverage_mask,
                in_core: true,
            });
        }
        self.regions
            .iter()
            .find(|region| region.boundary_files.contains(&file_id))
            .map(|region| BoundaryHit {
                region_id: region.id.clone(),
                depth: region.depth,
                coverage_mask: region.coverage_mask,
                in_core: false,
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn observe_closure(
        &mut self,
        seed_file_id: Option<FileId>,
        core_files: &[FileId],
        boundary_files: &[FileId],
        pending_closure_ids: &[String],
        covered_depth: u32,
        coverage_mask: RegionCoverage,
        pending_target_depth: u32,
        pending_target_coverage: RegionCoverage,
    ) -> Option<String> {
        if seed_file_id.is_none() && core_files.is_empty() && boundary_files.is_empty() {
            return None;
        }

        let mut region = match self.find_region_index(seed_file_id, core_files, boundary_files) {
            Some(index) => self.regions.remove(index),
            None => {
                let id = format!("hr_{}", self.next_region_id);
                self.next_region_id += 1;
                HotRegion {
                    id,
                    core_files: HashSet::new(),
                    boundary_files: HashSet::new(),
                    coverage_mask: RegionCoverage::NONE,
                    depth: 0,
                    pending_closure_ids: Vec::new(),
                    pending_job_targets: HashMap::new(),
                }
            }
        };

        region.depth = region.depth.max(covered_depth);
        region.coverage_mask = region.coverage_mask.union(coverage_mask);

        if let Some(file_id) = seed_file_id {
            region.core_files.insert(file_id);
            region.boundary_files.remove(&file_id);
        }
        for &file_id in core_files {
            region.core_files.insert(file_id);
            region.boundary_files.remove(&file_id);
        }
        for &file_id in boundary_files {
            if !region.core_files.contains(&file_id) {
                region.boundary_files.insert(file_id);
            }
        }
        for closure_id in pending_closure_ids {
            if !region.pending_closure_ids.contains(closure_id) {
                region.pending_closure_ids.push(closure_id.clone());
            }
            region
                .pending_job_targets
                .entry(closure_id.clone())
                .and_modify(|(d, cov)| {
                    *d = (*d).max(pending_target_depth);
                    *cov = cov.union(pending_target_coverage);
                })
                .or_insert((pending_target_depth, pending_target_coverage));
        }

        let region_id = region.id.clone();
        self.regions.push(region);

        // In-memory stores keep only a bounded set of hot regions. The Vec
        // order is the LRU order: every touched region is moved to the back
        // above, and eviction chooses the shallowest oldest region while
        // preserving the just-touched region.
        if !self.is_persistent && self.regions.len() > MAX_MEMORY_HOT_REGIONS {
            let touched_idx = self.regions.len() - 1;
            let evict_idx = self
                .regions
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != touched_idx)
                .min_by_key(|(idx, region)| (region.effective_depth(), *idx))
                .map(|(idx, _)| idx);

            if let Some(idx) = evict_idx {
                tracing::info!(
                    region_id = %self.regions[idx].id,
                    depth = self.regions[idx].depth,
                    remaining = self.regions.len() - 1,
                    "evicting LRU hot region (in-memory mode)"
                );
                self.regions.remove(idx);
            }
        }

        Some(region_id)
    }

    /// Merge a completed background closure into its matching region IN-PLACE
    /// (without disturbing user LRU recency order). If no region matches yet,
    /// creates a new region.
    fn merge_completed_region(&mut self, completed: CompletedJobRegion) {
        if let Some(idx) = self.find_region_index(
            completed.seed_file_id,
            &completed.core_files,
            &completed.boundary_files,
        ) {
            let region = &mut self.regions[idx];
            region.depth = region.depth.max(completed.depth);
            region.coverage_mask = region.coverage_mask.union(completed.coverage_mask);
            if let Some(file_id) = completed.seed_file_id {
                region.core_files.insert(file_id);
                region.boundary_files.remove(&file_id);
            }
            for &file_id in &completed.core_files {
                region.core_files.insert(file_id);
                region.boundary_files.remove(&file_id);
            }
            for &file_id in &completed.boundary_files {
                if !region.core_files.contains(&file_id) {
                    region.boundary_files.insert(file_id);
                }
            }
        } else {
            self.observe_closure(
                completed.seed_file_id,
                &completed.core_files,
                &completed.boundary_files,
                &[],
                completed.depth,
                completed.coverage_mask,
                0,
                RegionCoverage::NONE,
            );
        }
    }

    /// Promote target `(depth, coverage_mask)` for any tracked background jobs
    /// that have completed cleanly in `tracker`.
    fn sync_completed_job_targets(&mut self, tracker: &JobTracker) {
        for region in &mut self.regions {
            let completed_ids: Vec<String> = region
                .pending_job_targets
                .keys()
                .filter(|job_id| {
                    let ids = std::slice::from_ref(*job_id);
                    tracker.pending_count(ids) == 0
                })
                .cloned()
                .collect();
            for job_id in completed_ids {
                if let Some((target_depth, target_cov)) = region.pending_job_targets.remove(&job_id)
                {
                    let ids = std::slice::from_ref(&job_id);
                    if tracker.failures_for(ids).is_empty() {
                        region.depth = region.depth.max(target_depth);
                        region.coverage_mask = region.coverage_mask.union(target_cov);
                    }
                }
            }
        }
    }

    fn reusable_jobs(
        &self,
        region_id: &str,
        tracker: &JobTracker,
        required_depth: u32,
        required_coverage: RegionCoverage,
    ) -> Vec<String> {
        self.regions
            .iter()
            .find(|region| region.id == region_id)
            .map(|region| {
                region
                    .pending_closure_ids
                    .iter()
                    .filter(|job_id| {
                        let ids = std::slice::from_ref(*job_id);
                        let active_or_failed =
                            tracker.pending_count(ids) > 0 || !tracker.failures_for(ids).is_empty();
                        if !active_or_failed {
                            return false;
                        }
                        region
                            .pending_job_targets
                            .get(*job_id)
                            .is_none_or(|(d, cov)| {
                                *d >= required_depth && cov.contains(required_coverage)
                            })
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn find_region_index(
        &self,
        seed_file_id: Option<FileId>,
        core_files: &[FileId],
        boundary_files: &[FileId],
    ) -> Option<usize> {
        self.regions.iter().position(|region| {
            seed_file_id.is_some_and(|file_id| {
                region.core_files.contains(&file_id) || region.boundary_files.contains(&file_id)
            }) || core_files.iter().any(|file_id| {
                region.core_files.contains(file_id) || region.boundary_files.contains(file_id)
            }) || boundary_files
                .iter()
                .any(|file_id| region.core_files.contains(file_id))
        })
    }
}

impl FocusRuntime {
    // ── Construction ─────────────────────────────────────────────────────

    /// Create a new FocusRuntime with a required materialize stack.
    ///
    /// Does NOT start bootstrap. Callers (MCP `ActiveProject`, tests) must
    /// supply the same [`FocusMaterialize`] used by Engine / analysis ensure —
    /// there is no silent `FocusMaterialize::open` fallback on prepare.
    ///
    /// Detects whether the backing store is persistent (on-disk atlas.db)
    /// or in-memory, and configures the hot region tracker accordingly:
    /// persistent stores keep all hot regions indefinitely, while
    /// in-memory stores evict the shallowest/LRU region beyond
    /// [`MAX_MEMORY_HOT_REGIONS`].
    pub fn new(
        store: Arc<Store>,
        project_root: Option<PathBuf>,
        materialize: FocusMaterialize,
    ) -> Self {
        let is_persistent = store.db_path().to_string_lossy() != ":memory:";
        let job_tracker = Arc::new(JobTracker::new());
        let scheduler_inner =
            FocusScheduler::new(store.clone()).with_job_tracker(Arc::clone(&job_tracker));
        let coordinator = scheduler_inner.coordinator();
        let mut bootstrap = BootstrapManager::new(store.clone(), project_root.clone());
        bootstrap.set_foreground_active_flag(coordinator.foreground_active_flag());
        Self {
            store,
            project_root,
            bootstrap,
            scheduler: Arc::new(std::sync::Mutex::new(scheduler_inner)),
            coordinator,
            closure_engine: None,
            started: AtomicBool::new(false),
            bg_handle: None,
            detect_access_strategy_override: None,
            materialize,
            hot_regions: HotRegionTracker {
                is_persistent,
                ..HotRegionTracker::default()
            },
            job_tracker,
            file_focus_jobs: HashMap::new(),
            warmed_investigation_files: HashSet::new(),
        }
    }

    /// Focus materialize stack (always present after construction).
    pub fn materialize(&self) -> &FocusMaterialize {
        &self.materialize
    }

    /// Lock-free handle to queued + in-flight background Focus jobs (for MCP
    /// ProjectRegistry LRU ranking without touching SQLite or mutexes).
    pub fn active_background_jobs_counter(&self) -> Arc<std::sync::atomic::AtomicUsize> {
        self.scheduler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_background_jobs_counter()
    }

    /// Stop and join all background threads (`BootstrapManager` + `FocusScheduler`),
    /// wipe all 5 in-memory Focus caches (including `ClosureEngine` / `ImportResolver`),
    /// run `refresh_fn` while zero background threads can touch SQLite, then restart
    /// Tier 1 bloom population if unbloomed inventory rows exist.
    pub fn run_delta_refresh<T, F>(&mut self, changed_file_ids: &[FileId], refresh_fn: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _fg_guard = self.coordinator.enter_foreground_owned();
        let tier0_was_complete = self.bootstrap.is_tier0_complete();

        // 1. Signal both background workers in parallel, then synchronously join.
        self.bootstrap.cancel();
        if let Ok(s) = self.scheduler.lock() {
            s.stop_background();
        }
        self.bootstrap.stop_and_join();
        if let Some(handle) = self.bg_handle.take() {
            let _ = handle.join();
        }

        // 2. Clear all in-memory Focus / scheduler / ImportResolver / tracker state.
        if let Ok(mut s) = self.scheduler.lock() {
            s.reset_after_stop();
        }
        self.closure_engine = None;
        self.hot_regions.regions.clear();
        self.file_focus_jobs.clear();
        self.warmed_investigation_files.clear();
        self.job_tracker.clear();
        if changed_file_ids.is_empty() {
            self.materialize.structural().clear_verified_type_ranges();
        } else {
            self.materialize
                .structural()
                .invalidate_verified_type_ranges(changed_file_ids);
        }
        self.started.store(false, Ordering::SeqCst);

        // 3. Execute DB delta refresh with zero concurrent background writers.
        let outcome = refresh_fn();

        // 4. Restart Tier 0 (if interrupted before finishing) or Tier 1 bloom filling
        // if deferred unbloomed rows remain.
        self.bootstrap.start_after_refresh(tier0_was_complete);

        outcome
    }

    // ── Index mode detection ─────────────────────────────────────────────

    /// Detect whether a CLI-finalized whole-project cache satisfies `need`, or
    /// whether the query must continue through incremental Focus.
    ///
    /// Focus can write rich layers for a small closure. Those rows are useful
    /// cache entries, but they are not proof that the repository is fully
    /// indexed. A full-index decision therefore requires both fresh rich
    /// extraction state, index-finalization metadata, whole-project scope, and
    /// the fact layer required by the current query.
    pub fn detect_access_strategy(&self, need: QueryNeed) -> AccessStrategy {
        if let Some(mode) = self.detect_access_strategy_override {
            return mode;
        }
        if crate::has_finalized_repo_cache_for(&self.store, need) {
            AccessStrategy::FullCache
        } else {
            AccessStrategy::Focus
        }
    }

    // ── Main entry point ─────────────────────────────────────────────────

    /// Prepare for a query. This is the main entry point.
    ///
    /// For **FullIndex** mode: returns `FocusResult` with `mode = FullIndex`
    /// immediately — the caller should use the existing resolution + graph path.
    ///
    /// For **Focus** mode: ensures bootstrap minimum, locates the seed, builds
    /// a minimal closure synchronously, then enqueues background expansion.
    pub fn prepare(
        &mut self,
        intent: &QueryIntent,
        include_roots: Vec<IncludeRoot>,
    ) -> Result<FocusResult> {
        let mode = self.detect_access_strategy(intent.required_analysis());

        if mode == AccessStrategy::FullCache {
            return Ok(FocusResult {
                access: AccessStrategy::FullCache,
                quality: None,
                gaps: Vec::new(),
                pending_closure_ids: Vec::new(),
                warming_closure_ids: Vec::new(),
                pending_extraction_job_ids: Vec::new(),
                closure_id: None,
                seed_symbol_id: None,
                seed_file_id: None,
                built_files: Vec::new(),
                coverage_counts: None,
                job_tracker: None,
            });
        }

        // ── Focus path ──────────────────────────────────────────────────
        // Merge any completed background closures back into HotRegionTracker
        // before deciding whether this seed/intent is already covered.
        self.drain_completed_hot_regions();

        // Preempt low-priority Bootstrap Tier 1 bloom writes and speculative
        // warming closures while this interactive foreground query runs.
        let _fg_guard = self.coordinator.enter_foreground_owned();

        // 1. Ensure bootstrap is started and minimum tier is ready
        self.ensure_started();
        let bootstrap_ready = self
            .bootstrap
            .wait_minimum_ready(Duration::from_millis(BOOTSTRAP_MIN_READY_WAIT_MS));

        // 2. Locate seed
        let (seed, seed_file_id, seed_symbol_id, language) = self.locate_seed(intent)?;
        let mut boundary_hit = self.hot_regions.boundary_hit(seed_file_id);

        // 3. Ensure closure engine exists
        self.ensure_closure_engine()?;

        // 4. Build minimal closure synchronously
        //
        let minimal_iterations = iterations_for(intent, false);
        let minimal_budget = WindowBudget {
            max_iterations: minimal_iterations,
            ..WindowBudget::default()
        };
        let minimal_window = FocusWindow {
            seed: seed.clone(),
            strategies: strategies_for(intent, false, language),
            include_roots: include_roots.clone(),
            budget: minimal_budget,
            language,
            max_iterations: minimal_iterations,
        };

        let closure_id = scheduler::next_job_id();
        let engine = self
            .closure_engine
            .as_ref()
            .context("ClosureEngine not initialized")?;
        let closure = if matches!(intent, QueryIntent::SemanticFunction { .. }) {
            engine.build_seed_only_closure(&minimal_window, &closure_id)?
        } else {
            engine.build_closure(&minimal_window, &closure_id)?
        };

        // 5. Compute coverage distribution from the closure_coverage table.
        let coverage_counts: Option<HashMap<String, usize>> = self
            .store
            .get_coverage_counts(&closure_id)
            .ok()
            .map(|rows| {
                rows.into_iter()
                    .map(|(source, count)| (map_coverage_source_to_tier(&source), count as usize))
                    .collect()
            });

        let mut gaps = closure.gaps.clone();
        if !bootstrap_ready {
            gaps.push(KnownGap::BudgetExhausted {
                strategy: "bootstrap_tier0_wait".to_string(),
                remaining: 0,
            });
        }

        // 5b. Derive precision from actual structural closure and gaps. A
        // resolution-symbol dependency is useful coverage, but not proof that
        // the requested code closure is structurally complete.
        let precision = if closure.files.is_empty() {
            AnswerQuality {
                coverage: CoverageTier::Boundary {
                    target_tier: SymbolTier::Manifest,
                },
                confidence: SemanticConfidence::Low,
            }
        } else if !gaps.is_empty() {
            AnswerQuality {
                coverage: CoverageTier::Partial { gaps: gaps.clone() },
                confidence: SemanticConfidence::Medium,
            }
        } else {
            AnswerQuality {
                coverage: CoverageTier::ClosureComplete {
                    closure_id: closure_id.clone(),
                },
                confidence: SemanticConfidence::High,
            }
        };

        let built_files: Vec<FileId> = closure.files.iter().copied().collect();
        if boundary_hit.is_none() {
            boundary_hit = self.hot_regions.boundary_hit_for_files(&built_files);
        }

        // Mark foreground closure as immediately done in the tracker.
        self.job_tracker.mark_done(&closure_id);
        let mut pending_ids: Vec<String> = Vec::new();
        let mut warming_ids: Vec<String> = Vec::new();

        // 5c. Foreground synchronous single-function dataflow for SemanticFunction
        // (`lifecycle` / `branch_diff`). Only falls back to a background Sync
        // blocking job if foreground build fails, times out, or has no disk root.
        let mut needs_dataflow = intent.required_analysis() == QueryNeed::Dataflow
            && !matches!(
                intent,
                QueryIntent::SemanticFunction { .. }
                    if !matches!(language, Language::C | Language::Cpp)
            );
        if needs_dataflow
            && matches!(intent, QueryIntent::SemanticFunction { .. })
            && self.project_root.is_some()
            && !closure.files.is_empty()
            && closure.pending_extraction_job_ids.is_empty()
            && let Some(engine) = self.closure_engine.as_ref()
        {
            match engine.build_dataflow_for_closure_with_timeout(
                &closure_id,
                &seed,
                0,
                &closure.files,
                Duration::from_millis(FOREGROUND_SEMANTIC_DATAFLOW_BUDGET_MS),
            ) {
                Ok(built) if built > 0 => {
                    needs_dataflow = false;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(
                        closure_id = %closure_id,
                        error = %err,
                        "foreground SemanticFunction dataflow fell back to background Sync queue"
                    );
                }
            }
        }

        // 6. Enqueue background expansion:
        //    - Query-blocking work → `pending_closure_ids`
        //    - Speculative warming for foreground-complete intents → `warming_closure_ids`
        let background_iterations = iterations_for(intent, true);
        let background_budget = WindowBudget {
            max_iterations: background_iterations,
            ..WindowBudget::background()
        };
        let bg_window = FocusWindow {
            seed,
            strategies: strategies_for(intent, true, language),
            include_roots: include_roots.clone(),
            budget: background_budget,
            language,
            max_iterations: background_iterations,
        };
        let foreground_complete = is_foreground_complete_intent(intent)
            && closure.pending_extraction_job_ids.is_empty()
            && !closure.files.is_empty();
        let required_coverage = required_region_coverage(intent);
        let foreground_coverage = RegionCoverage::from_strategies(
            &minimal_window.strategies,
            intent.required_analysis() == QueryNeed::Dataflow && !needs_dataflow,
        );
        let background_target_coverage =
            RegionCoverage::from_strategies(&bg_window.strategies, needs_dataflow)
                .union(required_coverage);

        if background_iterations > 0 || needs_dataflow {
            if needs_dataflow {
                let job_id = self
                    .scheduler
                    .lock()
                    .unwrap()
                    .enqueue(bg_window, FocusPriority::Sync);
                pending_ids.push(job_id);
            } else if foreground_complete {
                // Foreground closure already answers this query completely.
                // Enqueue neighborhood expansion solely as non-blocking warming.
                let already_covered = boundary_hit.as_ref().is_some_and(|hit| {
                    hit.covers(background_iterations, required_coverage)
                        || !self
                            .hot_regions
                            .reusable_jobs(
                                &hit.region_id,
                                &self.job_tracker,
                                background_iterations,
                                required_coverage,
                            )
                            .is_empty()
                });
                if !already_covered {
                    let job_id = self
                        .scheduler
                        .lock()
                        .unwrap()
                        .enqueue(bg_window, FocusPriority::Recent);
                    warming_ids.push(job_id);
                }
            } else if let Some(hit) = boundary_hit.as_ref() {
                let reusable = self.hot_regions.reusable_jobs(
                    &hit.region_id,
                    &self.job_tracker,
                    background_iterations,
                    required_coverage,
                );
                if !reusable.is_empty() {
                    pending_ids.extend(reusable);
                } else if !hit.covers(background_iterations, required_coverage) {
                    let job_id = self
                        .scheduler
                        .lock()
                        .unwrap()
                        .enqueue(bg_window, FocusPriority::UserFocus);
                    pending_ids.push(job_id);
                }
            } else {
                let job_id = self
                    .scheduler
                    .lock()
                    .unwrap()
                    .enqueue(bg_window, FocusPriority::UserFocus);
                pending_ids.push(job_id);
            }
        }

        let boundary_files: Vec<FileId> = closure.boundary_files.iter().copied().collect();
        let mut observed_jobs = pending_ids.clone();
        observed_jobs.extend(warming_ids.iter().cloned());
        // Record only the depth/coverage actually materialized synchronously;
        // pending background jobs promote their target depth/coverage once done
        // (and merge expanded core/boundary files via `drain_completed_hot_regions`).
        self.hot_regions.observe_closure(
            seed_file_id,
            &built_files,
            &boundary_files,
            &observed_jobs,
            minimal_iterations,
            foreground_coverage,
            background_iterations,
            background_target_coverage,
        );

        Ok(FocusResult {
            access: AccessStrategy::Focus,
            quality: Some(precision),
            gaps,
            pending_closure_ids: pending_ids,
            warming_closure_ids: warming_ids,
            pending_extraction_job_ids: closure.pending_extraction_job_ids.clone(),
            closure_id: Some(closure_id),
            seed_symbol_id,
            seed_file_id,
            built_files,
            coverage_counts,
            job_tracker: Some(Arc::clone(&self.job_tracker)),
        })
    }

    // ── Bootstrap lifecycle ──────────────────────────────────────────────

    /// Ensure the bootstrap manager has started and the background focus
    /// worker thread is running.
    ///
    /// Idempotent — second call is a no-op.
    pub fn ensure_started(&mut self) {
        if self.started.swap(true, Ordering::SeqCst) {
            return; // already started
        }
        self.bootstrap.start();

        // Mark the scheduler as running so the background worker doesn't
        // exit immediately on its first loop iteration.
        {
            let mut s = self.scheduler.lock().unwrap();
            s.set_running(true);
        }

        // Start the background focus scheduler worker.
        // The scheduler processes jobs from ALL priority queues
        // (UserFocus, Recent, Speculative) for pre-warming.
        //
        // We spawn the thread here rather than in FocusScheduler::start_background
        // so that ensure_started() owns the JoinHandle and can shut down cleanly.
        let sched = Arc::clone(&self.scheduler);
        let handle = std::thread::Builder::new()
            .name("atlas-focus-bg".into())
            .spawn(move || {
                FocusScheduler::background_worker_loop(sched);
            })
            .expect("failed to spawn focus background worker thread");
        self.bg_handle = Some(handle);
    }

    /// Check if bootstrap minimum tier is ready.
    pub fn is_ready(&self) -> bool {
        self.bootstrap.is_minimum_ready()
    }

    /// Check if Tier 0 (file_inventory) bootstrap is complete.
    pub fn is_tier0_complete(&self) -> bool {
        self.bootstrap.is_tier0_complete()
    }

    /// Shared lock-free flag indicating Tier 0 (`file_inventory`) completion.
    pub fn tier0_complete_flag(&self) -> Arc<AtomicBool> {
        self.bootstrap.tier0_complete_flag()
    }

    /// Check if Tier 1 (symbol hints for hot files) bootstrap is complete.
    pub fn is_tier1_hot_complete(&self) -> bool {
        self.bootstrap.is_tier1_hot_complete()
    }

    /// Number of files extracted during Tier 2 bootstrap.
    pub fn tier2_extracted(&self) -> u64 {
        self.bootstrap.tier2_extracted()
    }

    /// Whether the bootstrap/background worker has been started.
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// Access the underlying store for DB queries.
    pub fn db_store(&self) -> &Arc<Store> {
        &self.store
    }

    /// Check if the scheduler has pending background jobs.
    pub fn has_pending_jobs(&self) -> bool {
        self.scheduler.lock().unwrap().has_pending()
    }

    /// Merge completed background closure regions from `JobTracker` back into
    /// `HotRegionTracker`, and promote target depth/coverage for cleanly
    /// completed jobs.
    pub fn drain_completed_hot_regions(&mut self) {
        self.hot_regions
            .sync_completed_job_targets(&self.job_tracker);
        for completed in self.job_tracker.take_completed_regions() {
            self.hot_regions.merge_completed_region(completed);
        }
    }

    /// Take files materialized by background jobs since the previous drain,
    /// also reflowing completed background closures into `HotRegionTracker`.
    pub fn take_background_refresh_files(&mut self) -> Vec<FileId> {
        self.drain_completed_hot_regions();
        self.job_tracker.take_refresh_files()
    }

    /// Submit low-priority, preemptible `Recent` background warming for files
    /// associated with the active MCP `Investigation`.
    ///
    /// Strictly non-blocking: skips if the runtime has not entered Focus mode,
    /// deduplicates per session, and caps each invocation to a bounded budget.
    pub fn warm_investigation_files(&mut self, file_ids: &[FileId]) {
        const MAX_INVESTIGATION_WARM_PER_UPDATE: usize = 4;

        if file_ids.is_empty()
            || !self.is_started()
            || self.detect_access_strategy(QueryNeed::Structural) == AccessStrategy::FullCache
        {
            return;
        }
        if self.ensure_closure_engine().is_err() {
            return;
        }

        let mut candidates = Vec::new();
        for &file_id in file_ids {
            if candidates.len() >= MAX_INVESTIGATION_WARM_PER_UPDATE {
                break;
            }
            if !self.warmed_investigation_files.insert(file_id) {
                continue;
            }
            if self
                .hot_regions
                .boundary_hit_for_file(file_id)
                .is_some_and(|hit| hit.in_core)
                && self
                    .materialize
                    .structural()
                    .has_structural_layer(&file_id)
                    .unwrap_or(false)
            {
                continue;
            }
            candidates.push(file_id);
        }

        if candidates.is_empty() {
            return;
        }

        let mut scheduler = self.scheduler.lock().unwrap();
        for file_id in candidates {
            let language = self.resolve_language_for_file(&file_id).unwrap_or_default();
            let window = FocusWindow {
                seed: FocusSeed::File { file_id, language },
                strategies: vec![ClosureStrategy::ImportNeighborhood { depth: 1 }],
                include_roots: Vec::new(),
                budget: WindowBudget {
                    max_files: 8,
                    max_iterations: 0,
                    ..WindowBudget::background()
                },
                language,
                max_iterations: 0,
            };
            scheduler.enqueue(window, FocusPriority::Recent);
        }
    }

    /// Enqueue file-focused background warming without building a foreground closure.
    ///
    /// Materializes ONLY the explicitly deferred candidate files in bounded
    /// parallel batches (no `SameDirectory` 100-file sibling fanout and no
    /// speculative import expansion). MCP's outer 18-second gate withholds the
    /// provisional body while the tracked scheduler work runs, then either
    /// replays a complete response or returns a ticket.
    pub fn enqueue_file_focus_warm(&mut self, file_ids: &[FileId]) -> Result<Option<FocusResult>> {
        const FILE_FOCUS_WARM_BATCH_SIZE: usize = 16;

        if file_ids.is_empty()
            || self.detect_access_strategy(QueryNeed::Structural) == AccessStrategy::FullCache
        {
            return Ok(None);
        }

        self.ensure_closure_engine()?;
        self.ensure_started();

        let mut seen = HashSet::with_capacity(file_ids.len());
        let mut pending_files: Vec<FileId> = file_ids
            .iter()
            .copied()
            .filter(|file_id| {
                seen.insert(*file_id)
                    && !self
                        .materialize
                        .structural()
                        .has_structural_layer(file_id)
                        .unwrap_or(false)
            })
            .collect();

        if pending_files.is_empty() {
            return Ok(None);
        }

        pending_files.sort_by_key(FileId::to_hex);

        let mut job_ids =
            Vec::with_capacity(pending_files.len().div_ceil(FILE_FOCUS_WARM_BATCH_SIZE));
        let mut scheduler = self.scheduler.lock().unwrap();
        for chunk in pending_files.chunks(FILE_FOCUS_WARM_BATCH_SIZE) {
            let batch_key = Self::file_focus_batch_key(chunk);
            if let Some((job_id, tracked_files)) = self.file_focus_jobs.get(&batch_key).cloned() {
                let ids = std::slice::from_ref(&job_id);
                if self.job_tracker.pending_count(ids) > 0
                    || !self.job_tracker.failures_for(ids).is_empty()
                {
                    job_ids.push(job_id);
                    continue;
                }
                let made_progress = tracked_files.iter().any(|fid| {
                    self.materialize
                        .structural()
                        .has_structural_layer(fid)
                        .unwrap_or(false)
                });
                if !made_progress {
                    // The completed batch made no progress on any of its
                    // required files. Reuse the terminal job so the caller
                    // publishes a bounded gap instead of looping forever.
                    job_ids.push(job_id);
                    continue;
                }
                self.file_focus_jobs.remove(&batch_key);
            }

            let language = self
                .resolve_language_for_file(&chunk[0])
                .unwrap_or_default();
            let window = FocusWindow {
                seed: FocusSeed::Files {
                    file_ids: chunk.to_vec(),
                    language,
                },
                strategies: Vec::new(),
                include_roots: Vec::new(),
                budget: WindowBudget {
                    max_files: chunk.len(),
                    max_iterations: 0,
                    ..WindowBudget::background()
                },
                language,
                max_iterations: 0,
            };
            let job_id = scheduler.enqueue(window, FocusPriority::UserFocus);
            self.file_focus_jobs
                .insert(batch_key, (job_id.clone(), chunk.to_vec()));
            job_ids.push(job_id);
        }
        drop(scheduler);

        Ok(Some(FocusResult {
            access: AccessStrategy::Focus,
            quality: None,
            gaps: Vec::new(),
            pending_closure_ids: job_ids,
            warming_closure_ids: Vec::new(),
            pending_extraction_job_ids: Vec::new(),
            closure_id: None,
            seed_symbol_id: None,
            seed_file_id: None,
            built_files: Vec::new(),
            coverage_counts: None,
            job_tracker: Some(Arc::clone(&self.job_tracker)),
        }))
    }

    fn file_focus_batch_key(sorted_files: &[FileId]) -> String {
        let mut hasher = blake3::Hasher::new();
        for file_id in sorted_files {
            hasher.update(file_id.as_bytes());
        }
        format!("batch:{}", hasher.finalize().to_hex())
    }

    /// Called when a file is structurally ensured — pre-warm its imports
    /// so the import neighborhood is ready before the user queries it.
    pub fn on_file_read(&self, file_id: FileId) {
        self.scheduler.lock().unwrap().on_file_read(file_id);
    }

    /// Get queue depths by priority.
    pub fn queue_depths(&self) -> Vec<(FocusPriority, usize)> {
        self.scheduler.lock().unwrap().queue_depths()
    }

    /// Shut down the background worker thread.
    ///
    /// Sets the running flag to false and joins the thread. Idempotent.
    pub fn shutdown(&mut self) {
        // Signal the background worker to stop.
        if let Ok(s) = self.scheduler.lock() {
            s.stop_background();
        }
        // Join the thread if we have a handle.
        if let Some(handle) = self.bg_handle.take() {
            let _ = handle.join();
        }
    }

    // ── Private helpers ──────────────────────────────────────────────────

    /// Locate the seed from a QueryIntent.
    ///
    /// Returns (FocusSeed, Option<FileId>, Option<SymbolId>, Language).
    fn locate_seed(
        &self,
        intent: &QueryIntent,
    ) -> Result<(FocusSeed, Option<FileId>, Option<SymbolId>, Language)> {
        match intent {
            QueryIntent::SemanticFunction {
                symbol_name,
                file_id,
                symbol_id,
            } => self.locate_calls_seed(symbol_name, file_id, symbol_id),
            QueryIntent::SymbolDetail {
                symbol_name,
                file_id,
                symbol_id,
            } => self.locate_calls_seed(symbol_name, file_id, symbol_id),
            QueryIntent::Calls {
                symbol_name,
                file_id,
                symbol_id,
                ..
            } => self.locate_calls_seed(symbol_name, file_id, symbol_id),
            QueryIntent::Path { from_name, .. } => {
                // Use the "from" symbol as the seed for path queries.
                self.locate_calls_seed(from_name, &None, &None)
            }
            QueryIntent::Impact { symbol_name, .. } => {
                // Use the symbol name as the seed for impact analysis.
                self.locate_calls_seed(symbol_name, &None, &None)
            }
            QueryIntent::Explore {
                symbol_name,
                file_id,
                symbol_id,
            } => {
                // Explore uses the same symbol-based seed location as Calls
                self.locate_calls_seed(symbol_name, file_id, symbol_id)
            }
            QueryIntent::Context {
                symbol_name,
                file_id,
                symbol_id,
            } => {
                // Context uses the same symbol-based seed location as Calls
                self.locate_calls_seed(symbol_name, file_id, symbol_id)
            }
            QueryIntent::Search {
                query,
                scope: _scope,
            } => {
                // Search is also a seed-bearing query: use the actual query
                // text so the candidate provider can find matching files from
                // symbol hints, indexed symbols, or ripgrep + file_inventory.
                let language = Language::default();
                let seed = FocusSeed::Symbol {
                    name: query.clone(),
                    kind: None,
                    language,
                    file_id: None,
                };
                Ok((seed, None, None, language))
            }
            QueryIntent::TracePoint {
                file_id,
                line,
                column,
            } => {
                let language = self.resolve_language_for_file(file_id).unwrap_or_default();
                let seed = FocusSeed::Position {
                    file_id: *file_id,
                    line: *line,
                    column: *column,
                };
                Ok((seed, Some(*file_id), None, language))
            }
            QueryIntent::TraceVariable {
                file_id,
                line,
                column,
                ..
            } => {
                // TraceVariable uses same position-based seed as TracePoint
                let language = self.resolve_language_for_file(file_id).unwrap_or_default();
                let seed = FocusSeed::Position {
                    file_id: *file_id,
                    line: *line,
                    column: *column,
                };
                Ok((seed, Some(*file_id), None, language))
            }
        }
    }

    /// Locate seed for a Calls intent.
    fn locate_calls_seed(
        &self,
        symbol_name: &str,
        file_id: &Option<FileId>,
        symbol_id: &Option<SymbolId>,
    ) -> Result<(FocusSeed, Option<FileId>, Option<SymbolId>, Language)> {
        // Priority: symbol_id > file_id > candidate search
        if let Some(sym_id) = symbol_id {
            let sym = self
                .store
                .find_symbol_by_id(sym_id)?
                .with_context(|| format!("Symbol not found: {sym_id:?}"))?;
            let seed = FocusSeed::Symbol {
                name: sym.name.clone(),
                kind: Some(sym.kind),
                language: sym.language,
                file_id: Some(sym.file_id),
            };
            return Ok((seed, Some(sym.file_id), Some(*sym_id), sym.language));
        }

        if let Some(fid) = file_id {
            let language = self.resolve_language_for_file(fid).unwrap_or_default();
            let seed = FocusSeed::Symbol {
                name: symbol_name.to_string(),
                kind: None,
                language,
                file_id: Some(*fid),
            };
            return Ok((seed, Some(*fid), None, language));
        }

        // Candidate-based search using DefaultCandidateProvider
        let provider = DefaultCandidateProvider::new(self.store.clone(), self.project_root.clone());
        let candidates = provider
            .candidates_for_symbol(symbol_name)
            .context("Failed to locate candidates for symbol")?;

        let seed_file_id = self
            .probe_defining_candidate(symbol_name, &candidates)
            .or_else(|| candidates.first().copied());
        let language = seed_file_id
            .map(|fid| self.resolve_language_for_file(&fid).unwrap_or_default())
            .unwrap_or_default();

        let seed = FocusSeed::Symbol {
            name: symbol_name.to_string(),
            kind: None,
            language,
            file_id: seed_file_id,
        };

        Ok((seed, seed_file_id, None, language))
    }

    /// Confirm which candidate file actually defines `symbol_name` before
    /// locking `FocusSeed::Symbol` to a single file.
    ///
    /// First checks already-indexed symbols in the store; for cold candidates,
    /// performs a lightweight in-memory `ExtractionMode::Manifest` probe on the
    /// Top-K ranked candidates so an importer/caller never shadows the true
    /// defining file.
    fn probe_defining_candidate(&self, symbol_name: &str, candidates: &[FileId]) -> Option<FileId> {
        if candidates.len() <= 1 {
            return candidates.first().copied();
        }
        let target_ident = terminal_identifier(symbol_name);

        // Fast path: symbol already exists in Store.
        if let Ok(existing) = self.store.find_symbols_by_name(target_ident) {
            for candidate in candidates {
                if existing.iter().any(|sym| {
                    sym.file_id == *candidate
                        && (sym.name == target_ident
                            || sym.qualified_name == symbol_name
                            || sym.name == symbol_name)
                }) {
                    return Some(*candidate);
                }
            }
        }

        let project_root = self.project_root.as_ref()?;
        for candidate in candidates.iter().take(SEED_MANIFEST_PROBE_LIMIT) {
            let rel_path = self
                .store
                .get_file(candidate)
                .ok()
                .flatten()
                .map(|f| f.path)
                .or_else(|| {
                    self.store
                        .find_file_inventory_path(candidate)
                        .ok()
                        .flatten()
                });
            let Some(rel_path) = rel_path else {
                continue;
            };
            let abs_path = project_root.join(&rel_path);
            let Some(lang) = Language::from_path(Path::new(&rel_path)) else {
                continue;
            };
            let Some(frontend) = extraction::create_frontend(lang) else {
                continue;
            };
            let Ok(source) = workspace::read_source(&abs_path) else {
                continue;
            };
            let Ok(facts) = extraction::extract_file_with_mode(
                &frontend,
                *candidate,
                Path::new(&rel_path),
                &source.text,
                &source.file_hash,
                extraction::ExtractionMode::Manifest,
                &(),
            ) else {
                continue;
            };
            if facts.symbols.iter().any(|sym| {
                sym.name == target_ident
                    || sym.qualified_name == symbol_name
                    || sym.name == symbol_name
            }) {
                return Some(*candidate);
            }
        }

        None
    }

    /// Ensure the closure engine is initialized.
    ///
    /// Creates the engine lazily on first call so that `include_roots` can be
    /// configured after construction. Uses empty `include_roots` by default.
    ///
    /// Also sets a second engine instance on the scheduler so the background
    /// worker can process jobs from all priority queues.
    fn ensure_closure_engine(&mut self) -> Result<()> {
        if self.closure_engine.is_some() {
            return Ok(());
        }
        // Share Arc materialize with foreground + scheduler ClosureEngines.
        let engine = ClosureEngine::new(self.store.clone(), self.materialize.clone());
        let sched_engine = ClosureEngine::new(self.store.clone(), self.materialize.clone());

        self.closure_engine = Some(engine);
        self.scheduler.lock().unwrap().set_engine(sched_engine);
        Ok(())
    }

    /// Resolve the language for a file by looking it up in `files` or `file_inventory`.
    fn resolve_language_for_file(&self, file_id: &FileId) -> Option<Language> {
        if let Some(lang) = self
            .store
            .get_file(file_id)
            .ok()
            .flatten()
            .map(|fi| fi.language)
        {
            return Some(lang);
        }
        self.store
            .find_file_inventory_by_id(file_id)
            .ok()
            .flatten()
            .and_then(|row| {
                Language::from_str(&row.language)
                    .or_else(|| Language::from_path(Path::new(&row.path)))
            })
    }
}

// ── Drop ────────────────────────────────────────────────────────────────────

/// Map a raw `closure_coverage.source` value to a human-readable coverage tier name.
fn map_coverage_source_to_tier(source: &str) -> String {
    match source {
        "extracted_structural" => "local_complete".to_string(),
        "extracted_resolution_symbols" => "boundary".to_string(),
        "extracted_manifest" => "basic".to_string(),
        other => other.to_string(),
    }
}

impl Drop for FocusRuntime {
    fn drop(&mut self) {
        // Signal BOTH background workers in parallel before joining so teardown
        // latency is max(bootstrap, scheduler) instead of their sum.
        self.bootstrap.cancel();
        if let Ok(s) = self.scheduler.lock() {
            s.stop_background();
        }
        if let Some(handle) = self.bg_handle.take() {
            let _ = handle.join();
        }
        self.bootstrap.stop_and_join();
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;

/// Integration test for request-scoped `include_roots` wiring.
///
/// Proves end-to-end through `FocusRuntime::prepare`:
/// 1. A query that supplies `include_roots` resolves an angle-bracket
///    `#include <net/dst.h>` to a project header (`include/net/dst.h`) and
///    materialises the header's resolution symbols into the closure coverage
///    (visible as the `"boundary"` tier in `coverage_counts`).
/// 2. A follow-up query on the same `FocusRuntime` (cached engine) that carries
///    NO roots does NOT resolve the header — proving per-query roots do not
///    leak across queries on reused focus runtime state.
#[cfg(test)]
mod include_roots_integration {
    use super::{AccessStrategy, FocusRuntime};
    use crate::closure_planner::IncludeRoot;
    use crate::focus::query::QueryIntent;
    use db::Store;
    use std::sync::Arc;
    use types::enums::{Language, ParseStatus};
    use types::ids::{FileId, ImportId};
    use types::structs::{FactCoverage, FileInfo, ImportDef};
    use types::{ImportKind, layer, status};

    fn test_store() -> Arc<Store> {
        let store = Store::open_in_memory().unwrap();
        store.init_schema().unwrap();
        Arc::new(store)
    }

    /// Insert a file and mark its structural layer complete so the focus
    /// closure treats it as already extracted (no disk read needed). A
    /// structurally-complete file also satisfies `has_resolution_symbols_layer`,
    /// so `materialize_import_dependencies` records it as a cached
    /// resolution-symbol dependency.
    fn insert_file_structural_complete(store: &Store, path: &str) -> FileId {
        let file_id = FileId::generate(path);
        store
            .upsert_file(&FileInfo {
                file_id,
                path: path.to_string(),
                language: Language::C,
                content_hash: "abc123".to_string(),
                status: ParseStatus::Success,
            })
            .unwrap();
        store
            .upsert_file_extraction_state(
                &file_id,
                layer::STRUCTURAL,
                "abc123",
                status::COMPLETE,
                FactCoverage::default(),
            )
            .unwrap();
        file_id
    }

    /// Insert an angle-bracket `#include <net/dst.h>` record on `seed`.
    fn insert_angle_include(store: &Store, seed: FileId) {
        let import_id = ImportId::generate(&seed, "include", "net/dst.h", None, 0);
        store
            .insert_imports(&[ImportDef {
                id: import_id,
                file_id: seed,
                kind: ImportKind::Include,
                module: "net/dst.h".to_string(),
                imported_name: String::new(),
                local_name: None,
                alias: None,
                is_wildcard: false,
                is_relative: false, // angle-bracket include
                range: types::structs::TextRange::default(),
            }])
            .unwrap();
    }

    fn test_runtime_focus_mode(store: Arc<Store>) -> FocusRuntime {
        let m = crate::FocusMaterialize::open(store.clone(), None);
        let mut rt = FocusRuntime::new(store, None, m);
        rt.detect_access_strategy_override = Some(AccessStrategy::Focus);
        rt
    }

    #[test]
    fn include_roots_resolve_angle_include_and_do_not_leak_across_queries() {
        let store = test_store();
        let seed_id = insert_file_structural_complete(&store, "src/main.c");
        let header_id = insert_file_structural_complete(&store, "include/net/dst.h");
        insert_angle_include(&store, seed_id);

        let mut rt = test_runtime_focus_mode(store.clone());

        let intent = QueryIntent::Context {
            symbol_name: "main".to_string(),
            file_id: Some(seed_id),
            symbol_id: None,
        };

        // ── Query 1: WITH include_roots ──────────────────────────────────
        // `#include <net/dst.h>` should resolve via the "include" root to
        // `include/net/dst.h`, so the header is materialised as resolution
        // symbols and recorded in closure coverage under the
        // "extracted_resolution_symbols" source (mapped to "boundary" tier).
        let q1 = rt
            .prepare(
                &intent,
                vec![IncludeRoot {
                    path: "include".to_string(),
                }],
            )
            .expect("prepare (q1) must succeed");
        assert_eq!(q1.access, AccessStrategy::Focus);
        let q1_counts: std::collections::HashMap<String, usize> =
            q1.coverage_counts.clone().unwrap_or_default();
        assert!(
            q1_counts.contains_key("boundary"),
            "q1 (with include_roots): expected a 'boundary' coverage entry from the resolved \
             angle-include header, got: {q1_counts:?}"
        );
        // Confirm the header specifically was recorded as a resolved dependency
        // (source = "extracted_resolution_symbols" after visibility commit).
        let closure_id = q1.closure_id.as_ref().expect("q1 closure_id");
        let cov_rows = store.get_visible_coverage(closure_id).unwrap_or_default();
        let header_bytes = header_id.as_bytes().to_vec();
        assert!(
            cov_rows
                .iter()
                .any(|r| r.file_id == header_bytes && r.source == "extracted_resolution_symbols"),
            "q1: the resolved header (include/net/dst.h) must appear in closure coverage as an \
             extracted_resolution_symbols entry, got rows: {:?}",
            cov_rows
                .iter()
                .map(|r| (r.source.clone(), r.file_id.len()))
                .collect::<Vec<_>>()
        );

        // ── Query 2: NO include_roots (leak check) ───────────────────────
        // On the SAME FocusRuntime (cached engine), a follow-up query with no
        // roots must NOT resolve the angle include. If roots leaked from q1,
        // the header would still be resolved here.
        let q2 = rt
            .prepare(&intent, Vec::new())
            .expect("prepare (q2) must succeed");
        assert_eq!(q2.access, AccessStrategy::Focus);
        let q2_closure_id = q2.closure_id.as_ref().expect("q2 closure_id");
        let q2_cov_rows = store
            .get_visible_coverage(q2_closure_id)
            .unwrap_or_default();
        assert!(
            !q2_cov_rows.iter().any(|r| {
                r.file_id == header_bytes && r.source == "extracted_resolution_symbols"
            }),
            "q2 (no include_roots): the header must NOT be resolved into q2's closure — \
             per-query roots must not leak across queries on the cached engine."
        );
        let q2_counts: std::collections::HashMap<String, usize> =
            q2.coverage_counts.clone().unwrap_or_default();
        assert!(
            !q2_counts.contains_key("boundary"),
            "q2 (no include_roots): 'boundary' coverage must be absent (no leaked roots), got: {q2_counts:?}"
        );
    }
}
