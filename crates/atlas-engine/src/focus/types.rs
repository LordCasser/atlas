//! Core focus-driven analysis types.
//!
//! These types form the foundation of the Atlas focus system. A user
//! provides a [`FocusSeed`] (what they're looking at), wrapped in a
//! [`FocusWindow`] with expansion strategies and a [`WindowBudget`].
//! The system builds a [`FocusClosure`] — the set of files and symbols
//! needed to answer queries about the seed.
//!
//! ## Relationship to existing types
//!
//! - [`FocusSeed`] upgrades [`InvestigationFocus`] with `File` variant + `language`.
//! - [`WindowBudget`] extends the existing lazy budget concepts.
//! - [`KnownGap`] is shared with the [`AnswerQuality`] model in `types::structs`.

use std::collections::HashSet;

use crate::closure_planner::IncludeRoot;

use types::enums::{Language, SymbolKind};
use types::ids::{FileId, SymbolId};
use types::structs::AnswerQuality;
use types::structs::KnownGap;

/// Unified user-facing Focus wait threshold.
///
/// MCP may wait for tracked refinement until this deadline. Work that cannot
/// finish within it continues in the scheduler and is resumed by query ticket.
pub const INTERACTIVE_QUERY_BUDGET_MS: u64 = 18_000;

// ---------------------------------------------------------------------------
// Direction — expansion direction for graph-based strategies
// ---------------------------------------------------------------------------

/// Direction of traversal for call-graph and type-graph expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Follow outgoing edges (callees, used types).
    Outgoing,
    /// Follow incoming edges (callers, users of a type).
    Incoming,
    /// Follow both directions.
    Both,
}

/// Bitmask describing which analytical directions/layers a [`HotRegion`] has
/// already covered so an outgoing-only closure never suppresses an incoming or
/// dataflow query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegionCoverage(u8);

impl RegionCoverage {
    pub const NONE: Self = Self(0);
    pub const OUTGOING: Self = Self(1 << 0);
    pub const INCOMING: Self = Self(1 << 1);
    pub const TYPE: Self = Self(1 << 2);
    pub const DATAFLOW: Self = Self(1 << 3);

    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn contains(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    #[inline]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Derive covered directions from closure expansion strategies and whether
    /// dataflow was materialized for this closure.
    pub fn from_strategies(strategies: &[ClosureStrategy], has_dataflow: bool) -> Self {
        let mut mask = if has_dataflow {
            Self::DATAFLOW
        } else {
            Self::NONE
        };
        for strategy in strategies {
            match strategy {
                ClosureStrategy::CallGraph { direction, .. } => match direction {
                    Direction::Outgoing => mask = mask.union(Self::OUTGOING),
                    Direction::Incoming => mask = mask.union(Self::INCOMING),
                    Direction::Both => mask = mask.union(Self::OUTGOING).union(Self::INCOMING),
                },
                ClosureStrategy::TypeGraph { .. } => mask = mask.union(Self::TYPE),
                ClosureStrategy::ImportNeighborhood { .. }
                | ClosureStrategy::SameDirectory
                | ClosureStrategy::StateChannel => {}
            }
        }
        mask
    }
}

// ---------------------------------------------------------------------------
// FocusSeed — what the user is looking at
// ---------------------------------------------------------------------------

/// What the user is looking at — the seed for focus analysis.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FocusSeed {
    /// A named symbol (function, struct, class, etc.).
    Symbol {
        name: String,
        kind: Option<SymbolKind>,
        language: Language,
        file_id: Option<FileId>,
    },
    /// A specific source position.
    Position {
        file_id: FileId,
        line: u32,
        column: u32,
    },
    /// A struct/class field.
    Field {
        struct_sym: SymbolId,
        field_path: String,
    },
    /// An entire file.
    File { file_id: FileId, language: Language },
    /// An explicit bounded batch of files to materialize without directory fanout.
    Files {
        file_ids: Vec<FileId>,
        language: Language,
    },
}

// ---------------------------------------------------------------------------
// ClosureStrategy — how to expand focus
// ---------------------------------------------------------------------------

/// Strategy for expanding the focus closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosureStrategy {
    /// Expand through imports/includes to the specified depth.
    ImportNeighborhood { depth: u32 },
    /// Include sibling files in the same directory.
    SameDirectory,
    /// Expand through call graph (callers or callees).
    CallGraph { direction: Direction, depth: u32 },
    /// Expand through type definitions.
    TypeGraph { max_depth: u32 },
    /// Expand through framework-managed state channels discovered from seed facts.
    StateChannel,
}

// ---------------------------------------------------------------------------
// WindowBudget — limits for expansion
// ---------------------------------------------------------------------------

/// Budget for a focus window — limits expansion.
#[derive(Debug, Clone)]
pub struct WindowBudget {
    pub max_files: usize,
    pub max_time_ms: u64,
    pub max_fanout_per_name: usize,
    pub max_iterations: u32,
}

impl Default for WindowBudget {
    /// Foreground-oriented defaults. `max_iterations` is **0**: prepare always
    /// overwrites via `iterations_for(intent, false)` which is 0 (seed-only
    /// foreground). Do not treat this as a free multi-round budget.
    fn default() -> Self {
        WindowBudget {
            max_files: 30,
            max_time_ms: INTERACTIVE_QUERY_BUDGET_MS,
            max_fanout_per_name: 20,
            max_iterations: 0,
        }
    }
}

impl WindowBudget {
    /// Background speculative work. `max_iterations` is a floor; prepare sets
    /// the real value via `iterations_for(intent, true)` (typically 1–5).
    pub fn background() -> Self {
        WindowBudget {
            max_files: 100,
            max_time_ms: 60_000,
            max_fanout_per_name: 20,
            max_iterations: 1,
        }
    }
}

// ---------------------------------------------------------------------------
// FocusWindow — seed + strategies + budget
// ---------------------------------------------------------------------------

/// A focus window — seed + strategies + budget.
#[derive(Debug, Clone)]
pub struct FocusWindow {
    pub seed: FocusSeed,
    pub strategies: Vec<ClosureStrategy>,
    pub include_roots: Vec<IncludeRoot>,
    pub budget: WindowBudget,
    pub language: Language,
    pub max_iterations: u32,
}

impl FocusWindow {
    /// Ad-hoc window; `max_iterations` matches foreground default (0).
    /// `FocusRuntime::prepare` always overwrites via `iterations_for`.
    pub fn new(seed: FocusSeed, language: Language) -> Self {
        FocusWindow {
            seed,
            strategies: vec![ClosureStrategy::ImportNeighborhood { depth: 2 }],
            include_roots: Vec::new(),
            budget: WindowBudget::default(),
            language,
            max_iterations: 0,
        }
    }
}

// ---------------------------------------------------------------------------
// FocusClosure — the built closure
// ---------------------------------------------------------------------------

/// The result of building a focus closure.
#[derive(Debug, Clone)]
pub struct FocusClosure {
    pub seed: FocusSeed,
    pub files: HashSet<FileId>,
    /// Files materialized only to the boundary (`resolution_symbols`) layer
    /// for import resolution; strictly disjoint from `files`.
    pub boundary_files: HashSet<FileId>,
    pub symbols: HashSet<SymbolId>,
    pub visited: HashSet<FileId>,
    pub gaps: Vec<KnownGap>,
    /// Raw extraction jobs encountered through LazyStructuralService
    /// in-flight de-duplication. These are retryable work, not terminal gaps.
    pub pending_extraction_job_ids: Vec<String>,
}

impl FocusClosure {
    pub fn new(seed: &FocusSeed) -> Self {
        FocusClosure {
            seed: seed.clone(),
            files: HashSet::new(),
            boundary_files: HashSet::new(),
            symbols: HashSet::new(),
            visited: HashSet::new(),
            gaps: Vec::new(),
            pending_extraction_job_ids: Vec::new(),
        }
    }

    pub fn mark_extracted(&mut self, file_id: FileId, _precision: &AnswerQuality) {
        self.files.insert(file_id);
        self.boundary_files.remove(&file_id);
        self.visited.insert(file_id);
    }

    pub fn mark_boundary(&mut self, file_id: FileId) {
        if !self.files.contains(&file_id) {
            self.boundary_files.insert(file_id);
        }
    }

    pub fn record_gap(&mut self, gap: KnownGap) {
        self.gaps.push(gap);
    }

    pub fn record_pending_extraction_jobs(&mut self, job_ids: impl IntoIterator<Item = String>) {
        for job_id in job_ids {
            if !self.pending_extraction_job_ids.contains(&job_id) {
                self.pending_extraction_job_ids.push(job_id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FocusJobState — lifecycle tracking
// ---------------------------------------------------------------------------

/// State of a focus job (currently always Planned — lifecycle tracking TBD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusJobState {
    Planned,
}
