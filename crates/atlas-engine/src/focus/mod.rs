//! Focus-driven incremental analysis types.
//!
//! This module defines the core types for Atlas's focus-driven analysis:
//! - [`FocusSeed`] — what the user is looking at
//! - [`FocusWindow`] — seed + strategies + budget
//! - [`FocusClosure`] — the built closure with files/symbols/gaps
//! Sub-modules:
//! - [`types`] — core types: `FocusSeed`, `FocusWindow`, `FocusClosure`
//! - [`query`] — `QueryIntent`: maps MCP tool calls to focus strategies
//! - [`runtime`] — `FocusRuntime`: focus lifecycle, index-mode detection, `prepare()`
//! - [`engine`] — closure ingestion, graph extraction, dataflow orchestration
//! - [`bootstrap`] — initial workspace bootstrap (tiered file discovery)
//! - [`focus_graph_builder`] — builds the focus closure graph from seeds + strategies
//! - [`visibility_filter`] — language-specific visibility rules for closure symbols
//! - [`edge_policy`] — edge conflict resolution when building focus graphs
//! - [`scheduler`] — priority-queue scheduling for background focus jobs
//! - [`writer_coordinator`] — serialized DB write access
//! - [`work_registry`] — work item tracking: `WorkRegistry`, `WorkItem`, `WorkSource`
//! - [`materialize`] — Focus-owned on-demand structural/dataflow ensure stack

pub mod bootstrap;
pub mod candidate_scanner;
pub mod edge_policy;
pub mod engine;
pub mod focus_graph_builder;
pub mod job_tracker;
/// On-demand structural + dataflow materialize (internal Focus mechanism).
pub mod materialize;
pub mod query;
pub mod runtime;
pub mod scheduler;
pub mod types;
pub mod visibility_filter;
pub mod work_registry;
pub mod writer_coordinator;

pub use job_tracker::JobTracker;
pub use materialize::{
    CandidateProvider, DefaultCandidateProvider, EnsureStructuralResult, FocusMaterialize,
    LazyDataflowService, LazyStructuralService, rebuild_structural_for_file,
};
pub use work_registry::{WorkItem, WorkRegistry, WorkSource, WorkStatus, WorkView};

#[cfg(test)]
mod bootstrap_tests;
#[cfg(test)]
mod edge_policy_tests;
#[cfg(test)]
mod engine_tests;
#[cfg(test)]
mod focus_graph_builder_tests;
#[cfg(test)]
mod integration_tests;
#[cfg(test)]
mod integration_tests_extended;
#[cfg(test)]
mod scheduler_tests;
#[cfg(test)]
mod scoped_resolver_tests;
#[cfg(test)]
mod types_tests;
#[cfg(test)]
mod visibility_filter_tests;
#[cfg(test)]
mod writer_coordinator_tests;
