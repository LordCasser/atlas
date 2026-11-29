//! Tests for FocusRuntime — query preparation and index mode detection.
//!
//! Test strategy:
//! - Index mode detection is tested by manipulating `project_metadata`.
//! - Focus seed location uses in-memory stores with pre-inserted symbols.
//! - Closure building requires structural extraction state to be marked complete.

use std::sync::Arc;

use db::Store;
use tempfile::TempDir;
use types::enums::{Language, ParseStatus};
use types::ids::{FileId, SymbolId};
use types::structs::{FactCoverage, FileInfo, SymbolDef, TextRange};
use types::{layer, status};

use crate::FocusMaterialize;
use crate::focus::bootstrap::BootstrapManager;
use crate::focus::query::{QueryIntent, QueryNeed};
use crate::focus::runtime::{AccessStrategy, FocusRuntime};
use crate::focus::scheduler::FocusPriority;

// ── Helpers ─────────────────────────────────────────────────────────────────

fn test_store() -> Arc<Store> {
    let store = Store::open_in_memory().unwrap();
    store.init_schema().unwrap();
    Arc::new(store)
}

fn test_runtime(store: Arc<Store>) -> FocusRuntime {
    let m = FocusMaterialize::open(store.clone(), None);
    FocusRuntime::new(store, None, m)
}

fn mark_finalized_index(
    store: &Store,
    grade: &str,
    include_patterns: &[&str],
    exclude_patterns: &[&str],
) {
    if matches!(grade, "structural" | "full") {
        for file in store.list_files().unwrap() {
            store
                .update_resolution_fingerprint(&file.file_id, &file.content_hash)
                .unwrap();
        }
    }
    store.set_metadata("last_index_time", "1").unwrap();
    store
        .set_metadata(
            "indexed_scope",
            &serde_json::json!({
                "include": include_patterns,
                "exclude": exclude_patterns,
            })
            .to_string(),
        )
        .unwrap();
    store.set_metadata("indexed_pipeline_grade", grade).unwrap();
}

fn persistent_test_store() -> (Arc<Store>, TempDir) {
    let temp_dir = tempfile::tempdir().unwrap();
    let db_path = temp_dir.path().join("atlas.db");
    let store = Store::open_db(&db_path).unwrap();
    store.init_schema().unwrap();
    (Arc::new(store), temp_dir)
}

/// Insert a file and mark its structural layer as complete so that
/// `ensure_structural_for_file` returns cached (no actual extraction needed).
fn insert_file_structural_complete(store: &Store, path: &str) -> FileId {
    let file_id = FileId::generate(path);
    let file_info = FileInfo {
        file_id,
        path: path.to_string(),
        language: Language::C,
        content_hash: "abc123".to_string(),
        status: ParseStatus::Success,
    };
    store.upsert_file(&file_info).unwrap();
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

/// Insert a symbol definition into the store so that `find_symbols_by_name`
/// and `find_symbol_by_id` can find it.
fn insert_symbol(
    store: &Store,
    file_id: FileId,
    name: &str,
    kind: types::enums::SymbolKind,
) -> SymbolId {
    let sym_id = SymbolId::generate(&file_id, Language::C.as_str(), name, kind.as_str(), None);
    let sym = SymbolDef {
        id: sym_id,
        kind,
        name: name.to_string(),
        qualified_name: name.to_string(),
        symbol_path: vec![name.to_string()],
        file_id,
        language: Language::C,
        range: TextRange::default(),
        name_range: TextRange::default(),
        signature: None,
        visibility: None,
        exported: false,
        static_: false,
        async_: false,
        container: None,
        scope_id: None,
        package_name: None,
        namespace_path: vec![],
        layer: layer::STRUCTURAL.to_string(),
    };
    store.insert_symbols(&[sym]).unwrap();
    sym_id
}

/// Create a FocusRuntime with index mode overridden to Focus.
///
/// Used by tests that pre-populate structural extraction state (so closure
/// building can use cached results) but need `detect_access_strategy()` to return
/// `AccessStrategy::Focus` for exercising the Focus code path.
fn test_runtime_focus_mode(store: Arc<Store>) -> FocusRuntime {
    let mut rt = test_runtime(store);
    rt.detect_access_strategy_override = Some(AccessStrategy::Focus);
    rt
}

// ── Tests: index mode detection ─────────────────────────────────────────────

#[test]
fn test_detect_focus_when_metadata_present_but_no_extraction() {
    // Metadata keys that the old buggy code used to check — they must
    // NOT fool the new detection into returning FullIndex.
    let store = test_store();
    store
        .set_metadata("resolution_generation_version", "1")
        .unwrap();
    store
        .set_metadata("resolution_config_hash", "abc123")
        .unwrap();
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus,
        "metadata keys should not fool detection; must check fresh extraction state"
    );
}

#[test]
fn test_detect_focus_when_no_metadata() {
    let store = test_store();
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus
    );
}

#[test]
fn test_detect_full_index_with_finalized_structural_extraction() {
    // A file with fresh complete structural extraction plus CLI finalization
    // metadata should make read_catalog_tier() return a reusable rich mode,
    // triggering FullIndex.
    let store = test_store();
    insert_file_structural_complete(&store, "src/main.c");
    mark_finalized_index(&store, "structural", &[], &[]);
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::FullCache,
        "finalized structural extraction should be detected as FullIndex"
    );
}

#[test]
fn test_detect_focus_with_unfinalized_structural_extraction() {
    // Focus can materialize a small rich closure. Without index-finalization
    // metadata, those rows must remain Focus mode rather than masquerading as
    // project-wide full coverage.
    let store = test_store();
    insert_file_structural_complete(&store, "src/main.c");
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus,
        "unfinalized structural extraction is a focus cache, not a full index"
    );
}

#[test]
fn test_detect_focus_with_only_manifest_extraction() {
    // Manifest extraction alone is not rich — should return Focus.
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/a.c");
    // Remove the structural layer to leave only manifest-like state
    store.delete_file_extraction_state(&file_id).unwrap();
    // Insert only manifest
    store
        .upsert_file_extraction_state(
            &file_id,
            types::layer::MANIFEST,
            "abc123",
            types::status::COMPLETE,
            FactCoverage::default(),
        )
        .unwrap();
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus,
        "manifest-only extraction should not be detected as FullIndex"
    );
}

#[test]
fn test_detect_access_strategy_respects_stale_metadata() {
    // Simulate a degraded DB: metadata keys suggest full index,
    // but extraction state is stale (no structural/dataflow rows).
    // detect_access_strategy() MUST return Focus because read_catalog_tier()
    // only counts fresh extraction state rows.
    let store = test_store();
    store
        .set_metadata("resolution_config_hash", "abc123")
        .unwrap();
    store
        .set_metadata("resolution_generation_version", "5")
        .unwrap();
    // No extraction state rows — simulates a DB where the index was
    // downgraded or files were changed, making old metadata irrelevant.
    let rt = test_runtime(store);
    let mode = rt.detect_access_strategy(QueryNeed::CallGraph);
    assert_eq!(
        mode,
        AccessStrategy::Focus,
        "stale metadata keys should not fool detection; must check fresh extraction state"
    );
}

// ── Tests: bootstrap lifecycle ──────────────────────────────────────────────

#[test]
fn test_ensure_started_idempotent() {
    let store = test_store();
    let mut rt = test_runtime(store);
    // First call sets started flag and starts bootstrap
    rt.ensure_started();
    assert!(
        rt.is_ready(),
        "bootstrap should be ready after ensure_started"
    );

    // Second call should be a no-op (no panic)
    rt.ensure_started();
    assert!(
        rt.is_ready(),
        "bootstrap should still be ready after second call"
    );
}

#[test]
fn test_is_ready_false_before_bootstrap() {
    let store = test_store();
    let rt = test_runtime(store);
    assert!(
        !rt.is_ready(),
        "should not be ready before bootstrap is started"
    );
}

#[test]
fn test_is_ready_true_after_bootstrap() {
    let store = test_store();
    let mut rt = test_runtime(store);
    rt.ensure_started();
    assert!(rt.is_ready(), "should be ready after bootstrap is started");
}

// ── Tests: prepare — full index ─────────────────────────────────────────────

#[test]
fn test_prepare_full_index_returns_immediately() {
    let store = test_store();
    // FullIndex requires both rich extraction state (structural layer) AND
    // index-finalization metadata (last_index_time).  Focus-written rich layers
    // alone must NOT trigger FullIndex (detect_access_strategy hardening).
    insert_file_structural_complete(&store, "src/main.c");
    mark_finalized_index(&store, "structural", &[], &[]);
    let mut rt = test_runtime(store);
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: None,
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::FullCache);
    assert!(
        result.quality.is_none(),
        "FullIndex mode should have no precision"
    );
    assert!(result.gaps.is_empty());
    assert!(result.closure_id.is_none());
}

// ── Tests: prepare — focus path with file seed ──────────────────────────────

#[test]
fn test_prepare_focus_with_calls_file_id() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.closure_id.is_some(),
        "focus path should produce a closure_id"
    );
    assert_eq!(
        result.seed_file_id,
        Some(file_id),
        "seed file should match provided file_id"
    );
}

// ── Tests: prepare — focus path with symbol_name only ───────────────────────

#[test]
fn test_prepare_focus_with_calls_symbol_name() {
    let store = test_store();
    // Insert a file with structural complete so candidate search + extraction work
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    // Also insert a symbol so FTS5 candidate provider finds it
    insert_symbol(&store, file_id, "main", types::enums::SymbolKind::Function);
    let mut rt = test_runtime_focus_mode(store);
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: None,
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.closure_id.is_some(),
        "focus path with symbol_name should produce a closure_id"
    );
}

// ── Tests: prepare — focus path with symbol_id ──────────────────────────────

#[test]
fn test_prepare_focus_with_calls_symbol_id() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let sym_id = insert_symbol(&store, file_id, "main", types::enums::SymbolKind::Function);
    let mut rt = test_runtime_focus_mode(store);
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: None,
        symbol_id: Some(sym_id),
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert_eq!(
        result.seed_symbol_id,
        Some(sym_id),
        "seed symbol should match provided symbol_id"
    );
    assert_eq!(
        result.seed_file_id,
        Some(file_id),
        "seed file should be resolved from symbol"
    );
}

// ── Tests: precision, gaps, closure_id ─────────────────────────────────────

#[test]
fn test_prepare_focus_returns_precision_and_closure_id() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.quality.is_some(),
        "focus path should return precision"
    );
    let precision = result.quality.unwrap();
    // Confidence is High because the test store has coverage entries
    // for the closure that was built synchronously.
    assert_eq!(
        precision.confidence,
        types::structs::SemanticConfidence::High
    );
    assert!(result.closure_id.is_some(), "should have closure_id");
}

// ── Tests: background enqueue ───────────────────────────────────────────────

#[test]
fn test_prepare_focus_enqueues_background() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    // After prepare, the scheduler should have enqueued a background expansion
    // job (which may already have been popped and completed by the Condvar worker).
    assert_eq!(result.pending_closure_ids.len(), 1);
    assert!(
        rt.has_pending_jobs()
            || result.job_tracker.as_ref().is_some_and(|t| {
                t.wait_until_done_or_deadline(
                    &result.pending_closure_ids,
                    std::time::Instant::now() + std::time::Duration::from_secs(2),
                )
            }),
        "scheduler should have pending or Condvar-completed background job after prepare() on focus path"
    );
}

#[test]
fn semantic_function_prepare_enqueues_dataflow_without_graph_expansion() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/semantic.c");
    let mut rt = test_runtime_focus_mode(store);
    let result = rt
        .prepare(
            &QueryIntent::SemanticFunction {
                symbol_name: "semantic".into(),
                file_id: Some(file_id),
                symbol_id: None,
            },
            Vec::new(),
        )
        .unwrap();

    assert_eq!(result.pending_closure_ids.len(), 1);
    assert!(
        rt.has_pending_jobs()
            || result.job_tracker.as_ref().is_some_and(|t| {
                t.wait_until_done_or_deadline(
                    &result.pending_closure_ids,
                    std::time::Instant::now() + std::time::Duration::from_secs(2),
                )
            }),
        "Sync job must be queued or completed by the Condvar-woken background worker"
    );
    assert_eq!(result.built_files, vec![file_id]);
}

#[test]
fn test_prepare_reuses_existing_hot_region_work() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };

    let first = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(
        first.pending_closure_ids.len(),
        1,
        "first query should return only background expansion (foreground is marked done immediately)"
    );
    assert_eq!(
        rt.hot_regions.regions.len(),
        1,
        "first query should establish one hot region"
    );
    let first_depth = rt.hot_regions.regions[0].depth;

    let second = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(
        second.pending_closure_ids, first.pending_closure_ids,
        "same-depth query should reuse the active background closure"
    );
    assert_eq!(
        rt.hot_regions.regions.len(),
        1,
        "boundary hit should expand the existing region instead of creating a new one"
    );
    assert_eq!(
        rt.hot_regions.regions[0].depth, first_depth,
        "reusing work must not pretend the region expanded"
    );

    for job_id in &first.pending_closure_ids {
        rt.job_tracker.mark_done(job_id);
    }
    let third = rt.prepare(&intent, Vec::new()).unwrap();
    assert!(
        third.pending_closure_ids.is_empty(),
        "a completed region with sufficient depth must not enqueue replacement work"
    );
}

#[test]
fn test_memory_hot_region_lru_keeps_recent_region() {
    let store = test_store();
    let files: Vec<FileId> = (0..=10)
        .map(|i| insert_file_structural_complete(&store, &format!("src/file_{i}.c")))
        .collect();
    let mut rt = test_runtime_focus_mode(store);

    for file_id in files.iter().take(10) {
        let intent = QueryIntent::Calls {
            symbol_name: "main".to_string(),
            file_id: Some(*file_id),
            symbol_id: None,
            direction: None,
            depth: None,
        };
        rt.prepare(&intent, Vec::new()).unwrap();
    }
    assert_eq!(rt.hot_regions.regions.len(), 10);

    let recent_intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(files[0]),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    rt.prepare(&recent_intent, Vec::new()).unwrap();

    let cold_intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(files[10]),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    rt.prepare(&cold_intent, Vec::new()).unwrap();

    assert_eq!(
        rt.hot_regions.regions.len(),
        10,
        "in-memory hot regions must stay bounded"
    );
    assert!(
        rt.hot_regions
            .regions
            .iter()
            .any(|region| region.core_files.contains(&files[0])),
        "recently touched region must not be evicted"
    );
    assert!(
        !rt.hot_regions
            .regions
            .iter()
            .any(|region| region.core_files.contains(&files[1])),
        "oldest shallow untouched region should be evicted first"
    );
}

#[test]
fn test_prepare_after_memory_hot_region_eviction_still_commits_closure() {
    let store = test_store();
    let files: Vec<FileId> = (0..=10)
        .map(|i| insert_file_structural_complete(&store, &format!("src/evict_{i}.c")))
        .collect();
    let mut rt = test_runtime_focus_mode(store.clone());

    for file_id in &files {
        let intent = QueryIntent::Calls {
            symbol_name: "main".to_string(),
            file_id: Some(*file_id),
            symbol_id: None,
            direction: None,
            depth: None,
        };
        rt.prepare(&intent, Vec::new()).unwrap();
    }
    assert_eq!(rt.hot_regions.regions.len(), 10);
    assert!(
        !rt.hot_regions
            .regions
            .iter()
            .any(|region| region.core_files.contains(&files[0])),
        "first region should have been evicted from in-memory hot-region state"
    );

    let replay_intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(files[0]),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let replay = rt.prepare(&replay_intent, Vec::new()).unwrap();
    let closure_id = replay
        .closure_id
        .expect("prepare should return a foreground closure id");
    let generation = store
        .get_committed_generation(&closure_id)
        .unwrap()
        .expect("replayed evicted region should still commit to the DB");

    assert!(
        generation > 0,
        "closure generation must be committed after memory LRU eviction"
    );
}

#[test]
fn test_persistent_hot_regions_are_not_lru_evicted() {
    let (store, _temp_dir) = persistent_test_store();
    let files: Vec<FileId> = (0..=10)
        .map(|i| insert_file_structural_complete(&store, &format!("src/persist_{i}.c")))
        .collect();
    let mut rt = test_runtime_focus_mode(store);

    for file_id in files {
        let intent = QueryIntent::Calls {
            symbol_name: "main".to_string(),
            file_id: Some(file_id),
            symbol_id: None,
            direction: None,
            depth: None,
        };
        rt.prepare(&intent, Vec::new()).unwrap();
    }

    assert_eq!(
        rt.hot_regions.regions.len(),
        11,
        "persistent stores should retain all hot regions instead of applying the in-memory LRU cap"
    );
}

// ── Tests: TracePoint intent ────────────────────────────────────────────────

#[test]
fn test_prepare_focus_with_trace_point() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::TracePoint {
        file_id,
        line: 10,
        column: 5,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert_eq!(
        result.seed_file_id,
        Some(file_id),
        "seed file should match trace point file"
    );
    assert!(result.closure_id.is_some(), "should produce a closure_id");
}

// ── Tests: BootstrapManager standalone ──────────────────────────────────────

#[test]
fn test_bootstrap_manager_initial_state() {
    let store = test_store();
    let bm = BootstrapManager::new(store, None);
    assert!(
        !bm.is_minimum_ready(),
        "bootstrap should not be ready initially"
    );
}

#[test]
fn test_bootstrap_manager_start_makes_ready() {
    let store = test_store();
    let mut bm = BootstrapManager::new(store, None);
    bm.start();
    assert!(
        bm.is_minimum_ready(),
        "bootstrap should be ready after start"
    );
}

#[test]
fn test_bootstrap_manager_start_idempotent() {
    let store = test_store();
    let mut bm = BootstrapManager::new(store, None);
    bm.start();
    bm.start(); // should not panic
    assert!(bm.is_minimum_ready());
}

#[test]
fn test_bootstrap_manager_ensure_minimum_ready() {
    let store = test_store();
    let mut bm = BootstrapManager::new(store, None);
    // Start bootstrap first, then ensure_minimum_ready returns immediately
    bm.start();
    bm.ensure_minimum_ready();
    assert!(bm.is_minimum_ready());
}

// ── Tests: coverage_counts ──────────────────────────────────────────────────

#[test]
fn test_prepare_full_index_returns_no_coverage_counts() {
    let store = test_store();
    // FullIndex requires both rich extraction state (structural layer) AND
    // index-finalization metadata (last_index_time).  Focus-written rich layers
    // alone must NOT trigger FullIndex (detect_access_strategy hardening).
    insert_file_structural_complete(&store, "src/main.c");
    mark_finalized_index(&store, "structural", &[], &[]);
    let mut rt = test_runtime(store);
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: None,
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::FullCache);
    assert!(
        result.coverage_counts.is_none(),
        "FullIndex mode should have no coverage_counts"
    );
}

#[test]
fn test_prepare_focus_populates_coverage_counts() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.coverage_counts.is_some(),
        "focus path should populate coverage_counts"
    );
    let counts = result.coverage_counts.unwrap();
    // Seed file + extracted file(s) should appear. The default strategies
    // produce at least one entry (seed_file source).
    assert!(!counts.is_empty(), "coverage_counts should not be empty");
    // The seed_file source string maps as-is (no special mapping).
    // We expect at least a key like "seed_file" with count > 0.
    let total: usize = counts.values().sum();
    assert!(total > 0, "total coverage count should be positive");
}

#[test]
fn test_prepare_focus_coverage_counts_with_symbol_id() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let sym_id = insert_symbol(&store, file_id, "main", types::enums::SymbolKind::Function);
    let mut rt = test_runtime_focus_mode(store);
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: None,
        symbol_id: Some(sym_id),
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.coverage_counts.is_some(),
        "coverage_counts should be populated for symbol_id seed"
    );
}

// ── Tests: tracked background expansion via prepare() ───────────────────

#[test]
fn test_prepare_does_not_enqueue_redundant_recent_closures() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();

    // The single tracked UserFocus expansion is sufficient. Re-enqueuing one
    // Recent closure per foreground file creates hidden N+1 work after tasks
    // reports the query complete.
    assert_eq!(result.pending_closure_ids.len(), 1);
    assert!(
        rt.has_pending_jobs()
            || result.job_tracker.as_ref().is_some_and(|t| {
                t.wait_until_done_or_deadline(
                    &result.pending_closure_ids,
                    std::time::Instant::now() + std::time::Duration::from_secs(2),
                )
            }),
        "scheduler should have pending or Condvar-completed job after prepare()"
    );

    let depths = rt.queue_depths();
    assert_eq!(depths[2], (FocusPriority::Recent, 0));
}

#[test]
fn test_on_file_read_queues_recent_job() {
    let store = test_store();
    let file_id = FileId::generate("src/read_file.rs");
    let rt = test_runtime(store);

    rt.on_file_read(file_id);

    assert!(
        rt.has_pending_jobs(),
        "scheduler should have pending jobs after on_file_read"
    );

    let depths = rt.queue_depths();
    assert_eq!(
        depths[2],
        (FocusPriority::Recent, 1),
        "on_file_read should create one Recent-priority job"
    );
}

// ── Tests: Explore intent ────────────────────────────────────────────────────

#[test]
fn test_prepare_explore_intent() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Explore {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.closure_id.is_some(),
        "focus path should produce a closure_id"
    );
    assert_eq!(
        result.seed_file_id,
        Some(file_id),
        "seed file should match provided file_id"
    );
}

// ── Tests: Context intent ────────────────────────────────────────────────────

#[test]
fn test_prepare_context_intent() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Context {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(
        result.closure_id.is_some(),
        "focus path should produce a closure_id"
    );
}

// ── Tests: TraceVariable intent ──────────────────────────────────────────────

#[test]
fn test_prepare_trace_variable_intent() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::TraceVariable {
        file_id,
        line: 10,
        column: 5,
        max_depth: 30,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert_eq!(
        result.seed_file_id,
        Some(file_id),
        "seed file should match trace variable file"
    );
}

// ── Tests: Search intent ─────────────────────────────────────────────────────

#[test]
fn test_prepare_search_intent() {
    let store = test_store();
    let _file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store);
    let intent = QueryIntent::Search {
        query: "foo".to_string(),
        scope: None,
    };
    let result = rt.prepare(&intent, Vec::new()).unwrap();
    assert_eq!(
        result.access,
        AccessStrategy::Focus,
        "search should enter focus path"
    );
    assert!(
        result.closure_id.is_some(),
        "search should produce a closure_id"
    );
}

// ── Tests: pre-index reuse by query need ─────────────────────────────────────

#[test]
fn test_structural_index_serves_graph_queries_but_focus_continues_for_dataflow() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    mark_finalized_index(&store, "structural", &[], &[]);
    let mut rt = test_runtime(store);

    let cache_satisfied_intents: Vec<QueryIntent> = vec![
        QueryIntent::Calls {
            symbol_name: "test".into(),
            file_id: Some(file_id),
            symbol_id: None,
            direction: None,
            depth: None,
        },
        QueryIntent::Path {
            from_name: "test".into(),
            to_name: "other".into(),
            max_depth: None,
        },
        QueryIntent::Impact {
            symbol_name: "test".into(),
            depth: None,
            semantic: false,
        },
        QueryIntent::Explore {
            symbol_name: "test".into(),
            file_id: Some(file_id),
            symbol_id: None,
        },
        QueryIntent::Search {
            query: "test".into(),
            scope: None,
        },
        QueryIntent::Context {
            symbol_name: "test".into(),
            file_id: Some(file_id),
            symbol_id: None,
        },
        QueryIntent::TracePoint {
            file_id,
            line: 1,
            column: 1,
        },
    ];

    for intent in &cache_satisfied_intents {
        let result = rt.prepare(intent, Vec::new()).unwrap();
        assert_eq!(
            result.access,
            AccessStrategy::FullCache,
            "a finalized structural Index should directly satisfy {:?}",
            intent.required_analysis()
        );
        assert!(
            result.quality.is_none(),
            "FullIndex mode should have no precision"
        );
    }

    assert_eq!(
        rt.detect_access_strategy(QueryNeed::Dataflow),
        AccessStrategy::Focus,
        "structural pre-index facts must remain a Focus base for dataflow expansion"
    );
    let result = rt
        .prepare(
            &QueryIntent::TraceVariable {
                file_id,
                line: 1,
                column: 1,
                max_depth: 30,
            },
            Vec::new(),
        )
        .unwrap();
    assert_eq!(result.access, AccessStrategy::Focus);
    assert!(result.built_files.contains(&file_id));
}

#[test]
fn test_manifest_preindex_with_partial_focus_upgrade_stays_in_focus() {
    let store = test_store();
    insert_file_structural_complete(&store, "src/hot.c");
    let cold_id = FileId::generate("src/cold.c");
    store
        .upsert_file(&FileInfo {
            file_id: cold_id,
            path: "src/cold.c".into(),
            language: Language::C,
            content_hash: "abc123".into(),
            status: ParseStatus::Success,
        })
        .unwrap();
    store
        .upsert_file_extraction_state(
            &cold_id,
            layer::MANIFEST,
            "abc123",
            status::COMPLETE,
            FactCoverage::default(),
        )
        .unwrap();
    mark_finalized_index(&store, "manifest", &[], &[]);

    assert_eq!(store.read_catalog_tier().unwrap(), "partial_structural");
    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus,
        "one Focus-upgraded file must not turn a manifest pre-index into a full cache"
    );
}

#[test]
fn test_scoped_structural_preindex_stays_in_focus() {
    let store = test_store();
    insert_file_structural_complete(&store, "src/hot.c");
    mark_finalized_index(&store, "structural", &["src/**"], &[]);

    let rt = test_runtime(store);
    assert_eq!(
        rt.detect_access_strategy(QueryNeed::CallGraph),
        AccessStrategy::Focus,
        "scoped structural facts are reusable seeds, not repository-complete proof"
    );
}

// ── Tests: Explore vs Calls same seed behavior ───────────────────────────────

#[test]
fn test_locate_seed_explore_vs_calls_same_behavior() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());

    let calls_intent = QueryIntent::Calls {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
        direction: None,
        depth: None,
    };
    let explore_intent = QueryIntent::Explore {
        symbol_name: "main".to_string(),
        file_id: Some(file_id),
        symbol_id: None,
    };

    let calls_result = rt.prepare(&calls_intent, Vec::new()).unwrap();
    let explore_result = rt.prepare(&explore_intent, Vec::new()).unwrap();

    assert_eq!(calls_result.access, AccessStrategy::Focus);
    assert_eq!(explore_result.access, AccessStrategy::Focus);
    assert_eq!(
        calls_result.seed_file_id, explore_result.seed_file_id,
        "Explore and Calls should produce same seed_file_id"
    );
}

// ── Tests: shared lazy dataflow ──────────────────────────────────────────

#[test]
fn test_shared_materialize_passed_to_closure_engine() {
    let store = test_store();
    let materialize = FocusMaterialize::open(store.clone(), None);
    let store_ptr = std::sync::Arc::as_ptr(materialize.structural().store());
    let runtime = FocusRuntime::new(store, None, materialize);
    // Shared stack identity (not has_structural_rebuilder — that is always true).
    assert!(std::ptr::eq(
        std::sync::Arc::as_ptr(runtime.materialize().structural().store()),
        store_ptr,
    ));
}

#[test]
fn construction_requires_materialize_no_silent_second_stack() {
    // Compile-time: FocusRuntime::new requires FocusMaterialize.
    // Runtime: prepare path uses the same materialize identity provided at construction.
    let store = test_store();
    let m = FocusMaterialize::open(store.clone(), None);
    let ptr = std::sync::Arc::as_ptr(m.dataflow().store());
    let rt = FocusRuntime::new(store, None, m);
    assert!(std::ptr::eq(
        std::sync::Arc::as_ptr(rt.materialize().dataflow().store()),
        ptr,
    ));
}

// ── Tests: Calls direction maps to CallGraph strategy ─────────────────────────

#[test]
fn calls_direction_incoming_maps_to_callgraph_strategy() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "test_func".into(),
        direction: Some("incoming".into()),
        depth: None,
        file_id: Some(file_id),
        symbol_id: None,
    };
    let result = rt.prepare(&intent, Vec::new());
    assert!(
        result.is_ok(),
        "prepare() should succeed for Calls with incoming direction"
    );
}

#[test]
fn calls_direction_outgoing_maps_to_callgraph_strategy() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "test_func".into(),
        direction: Some("outgoing".into()),
        depth: None,
        file_id: Some(file_id),
        symbol_id: None,
    };
    let result = rt.prepare(&intent, Vec::new());
    assert!(
        result.is_ok(),
        "prepare() should succeed for Calls with outgoing direction"
    );
}

#[test]
fn calls_direction_none_maps_to_callgraph_strategy() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());
    let intent = QueryIntent::Calls {
        symbol_name: "test_func".into(),
        direction: None,
        depth: None,
        file_id: Some(file_id),
        symbol_id: None,
    };
    let result = rt.prepare(&intent, Vec::new());
    assert!(
        result.is_ok(),
        "prepare() should succeed for Calls with None direction (maps to Both)"
    );
}

#[test]
fn impact_focus_plan_expands_the_call_graph() {
    let intent = QueryIntent::Impact {
        symbol_name: "root".into(),
        depth: Some(4),
        semantic: false,
    };
    let strategies = super::strategies_for(&intent, true, Language::C);

    assert!(strategies.iter().any(|strategy| matches!(
        strategy,
        crate::focus::types::ClosureStrategy::CallGraph { .. }
    )));
    assert!(matches!(
        strategies.first(),
        Some(crate::focus::types::ClosureStrategy::CallGraph { .. })
    ));
    assert_eq!(super::iterations_for(&intent, true), 4);
}

#[test]
fn path_and_calls_depth_drive_background_fixed_point() {
    let calls = QueryIntent::Calls {
        symbol_name: "root".into(),
        file_id: None,
        symbol_id: None,
        direction: Some("outgoing".into()),
        depth: Some(5),
    };
    let path = QueryIntent::Path {
        from_name: "root".into(),
        to_name: "leaf".into(),
        max_depth: Some(8),
    };

    assert_eq!(super::iterations_for(&calls, true), 5);
    assert_eq!(super::iterations_for(&path, true), 8);
    assert_eq!(
        super::iterations_for(&calls, false),
        0,
        "foreground preparation must stop at the seed; requested graph depth belongs to background refinement"
    );
    assert!(
        super::strategies_for(&calls, true, Language::C)
            .iter()
            .any(|strategy| {
                matches!(
                    strategy,
                    crate::focus::types::ClosureStrategy::ImportNeighborhood { depth: 1 }
                )
            })
    );
}

#[test]
fn arkts_variable_trace_expands_framework_state_channels() {
    let file_id = FileId::generate("MainPage.ets");
    let intent = QueryIntent::TraceVariable {
        file_id,
        line: 10,
        column: 5,
        max_depth: 30,
    };

    let strategies = super::strategies_for(&intent, true, Language::ArkTS);
    assert!(
        strategies
            .iter()
            .any(|strategy| matches!(strategy, crate::focus::types::ClosureStrategy::StateChannel))
    );
    assert!(
        !super::strategies_for(&intent, true, Language::TypeScript)
            .iter()
            .any(|strategy| matches!(strategy, crate::focus::types::ClosureStrategy::StateChannel))
    );
}

#[test]
fn variable_trace_hot_region_follows_cross_file_dependencies() {
    let intent = QueryIntent::TraceVariable {
        file_id: FileId::generate("src/main.rs"),
        line: 10,
        column: 5,
        max_depth: 30,
    };
    let strategies = super::strategies_for(&intent, true, Language::Rust);
    assert!(strategies.iter().any(|strategy| matches!(
        strategy,
        crate::focus::types::ClosureStrategy::CallGraph {
            direction: crate::focus::types::Direction::Both,
            ..
        }
    )));
    assert_eq!(super::iterations_for(&intent, true), 5);
}

#[test]
fn foreground_complete_intents_route_expansion_to_warming_not_blocking() {
    let store = test_store();
    let file_id = insert_file_structural_complete(&store, "src/main.c");
    let mut rt = test_runtime_focus_mode(store.clone());

    // SymbolDetail: foreground is complete -> warming only, 0 blocking pending
    let detail = rt
        .prepare(
            &QueryIntent::SymbolDetail {
                symbol_name: "main".into(),
                file_id: Some(file_id),
                symbol_id: None,
            },
            Vec::new(),
        )
        .unwrap();
    assert!(
        detail.pending_closure_ids.is_empty(),
        "SymbolDetail must not block on background expansion: {:?}",
        detail.pending_closure_ids
    );
    assert_eq!(detail.warming_closure_ids.len(), 1);
    assert_eq!(detail.pending_work_count_and_eta_ms().0, 0);

    // TracePoint on a fresh file: foreground is complete -> warming only
    let trace_file = insert_file_structural_complete(&store, "src/trace.c");
    let tp = rt
        .prepare(
            &QueryIntent::TracePoint {
                file_id: trace_file,
                line: 1,
                column: 1,
            },
            Vec::new(),
        )
        .unwrap();
    assert!(tp.pending_closure_ids.is_empty());
    assert_eq!(tp.warming_closure_ids.len(), 1);

    // Calls(outgoing, 1-hop) on a fresh file -> warming only
    let out_file = insert_file_structural_complete(&store, "src/out.c");
    let out = rt
        .prepare(
            &QueryIntent::Calls {
                symbol_name: "main".into(),
                file_id: Some(out_file),
                symbol_id: None,
                direction: Some("outgoing".into()),
                depth: None,
            },
            Vec::new(),
        )
        .unwrap();
    assert!(out.pending_closure_ids.is_empty());
    assert_eq!(out.warming_closure_ids.len(), 1);

    // Calls(incoming) on a fresh file -> MUST remain blocking in pending_closure_ids
    let in_file = insert_file_structural_complete(&store, "src/in.c");
    let incoming = rt
        .prepare(
            &QueryIntent::Calls {
                symbol_name: "main".into(),
                file_id: Some(in_file),
                symbol_id: None,
                direction: Some("incoming".into()),
                depth: None,
            },
            Vec::new(),
        )
        .unwrap();
    assert_eq!(incoming.pending_closure_ids.len(), 1);
    assert!(incoming.warming_closure_ids.is_empty());
}

#[test]
fn locate_seed_manifest_probe_prefers_true_definition_over_consumer() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("src")).unwrap();
    // Consumer file with alphabetically earlier name and a call
    std::fs::write(
        temp.path().join("src/a_consumer.rs"),
        "use crate::z_def::TargetConfig;\nfn use_it(c: TargetConfig) {}\n",
    )
    .unwrap();
    // Actual defining file
    std::fs::write(
        temp.path().join("src/z_def.rs"),
        "pub struct TargetConfig { pub enabled: bool }\n",
    )
    .unwrap();

    let store = test_store();
    let m = FocusMaterialize::open(store.clone(), Some(temp.path().to_path_buf()));
    let mut rt = FocusRuntime::new(store, Some(temp.path().to_path_buf()), m);
    rt.detect_access_strategy_override = Some(AccessStrategy::Focus);

    let res = rt
        .prepare(
            &QueryIntent::SymbolDetail {
                symbol_name: "TargetConfig".into(),
                file_id: None,
                symbol_id: None,
            },
            Vec::new(),
        )
        .unwrap();
    assert_eq!(
        res.seed_file_id,
        Some(FileId::generate("src/z_def.rs")),
        "seed must resolve to defining file, not consumer"
    );
    assert!(res.pending_closure_ids.is_empty());
}

#[test]
fn semantic_function_runs_foreground_sync_dataflow_on_cold_c_file() {
    let temp = tempfile::tempdir().unwrap();
    let file_path = temp.path().join("src/alloc.c");
    std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    std::fs::write(
        &file_path,
        "void free(void *p);\nvoid *malloc(unsigned long n);\nint cleanup_fn(int flag) {\n    void *buf = malloc(16);\n    if (flag) {\n        free(buf);\n        return 1;\n    }\n    free(buf);\n    return 0;\n}\n",
    )
    .unwrap();

    let store = test_store();
    let m = FocusMaterialize::open(store.clone(), Some(temp.path().to_path_buf()));
    let mut rt = FocusRuntime::new(store.clone(), Some(temp.path().to_path_buf()), m);
    rt.detect_access_strategy_override = Some(AccessStrategy::Focus);

    let res = rt
        .prepare(
            &QueryIntent::SemanticFunction {
                symbol_name: "cleanup_fn".into(),
                file_id: None,
                symbol_id: None,
            },
            Vec::new(),
        )
        .unwrap();

    assert!(
        res.pending_closure_ids.is_empty(),
        "cold C SemanticFunction should complete dataflow/CFG synchronously in foreground: {:?}",
        res.pending_closure_ids
    );
    let syms = store.find_symbols_by_name("cleanup_fn").unwrap();
    assert_eq!(syms.len(), 1);
    let cfg_nodes = store.find_cfg_nodes_by_function(&syms[0].id).unwrap();
    assert!(!cfg_nodes.is_empty(), "CFG must be persisted synchronously");
}

#[test]
fn foreground_zero_iteration_closure_resolves_references_once() {
    let temp = tempfile::tempdir().unwrap();
    let file_path = temp.path().join("src/single_pass.c");
    std::fs::create_dir_all(file_path.parent().unwrap()).unwrap();
    std::fs::write(
        &file_path,
        "void helper(void) {}\nvoid caller(void) { helper(); }\n",
    )
    .unwrap();

    let store = test_store();
    let m = FocusMaterialize::open(store.clone(), Some(temp.path().to_path_buf()));
    let mut rt = FocusRuntime::new(store.clone(), Some(temp.path().to_path_buf()), m);
    rt.detect_access_strategy_override = Some(AccessStrategy::Focus);

    let res = rt
        .prepare(
            &QueryIntent::Calls {
                symbol_name: "caller".into(),
                file_id: None,
                symbol_id: None,
                direction: Some("outgoing".into()),
                depth: None,
            },
            Vec::new(),
        )
        .unwrap();

    let closure_id = res.closure_id.expect("foreground closure_id");
    // Only 1 call reference (`helper()`) exists -> generation 0 must record 1 row, NOT 2!
    let count = store.count_reference_resolutions(&closure_id, 0).unwrap();
    assert_eq!(
        count, 1,
        "zero-iteration foreground closure must not run duplicate scoped resolution"
    );
}

#[test]
fn test_hot_region_core_boundary_direction_reflow_and_investigation_warm() {
    use crate::focus::job_tracker::CompletedJobRegion;
    use crate::focus::types::RegionCoverage;
    use std::sync::atomic::Ordering;

    let store = test_store();
    let f_core = insert_file_structural_complete(&store, "src/core.c");
    let f_boundary = insert_file_structural_complete(&store, "src/dep.h");
    let f_expanded = insert_file_structural_complete(&store, "src/caller.c");
    let f_inv = insert_file_structural_complete(&store, "src/investigated.c");

    let mut rt = test_runtime_focus_mode(store);

    // 1. Outgoing-only region must keep core & boundary strictly disjoint and
    //    must NOT falsely satisfy an Incoming query.
    rt.hot_regions.observe_closure(
        Some(f_core),
        &[f_core],
        &[f_boundary],
        &[],
        2,
        RegionCoverage::OUTGOING,
        0,
        RegionCoverage::NONE,
    );
    assert_eq!(rt.hot_regions.regions.len(), 1);
    let region = &rt.hot_regions.regions[0];
    assert!(region.core_files.contains(&f_core));
    assert!(region.boundary_files.contains(&f_boundary));
    assert!(!region.boundary_files.contains(&f_core));
    assert!(!region.core_files.contains(&f_boundary));

    let hit_core = rt.hot_regions.boundary_hit(Some(f_core)).unwrap();
    assert!(hit_core.covers(2, RegionCoverage::OUTGOING));
    assert!(
        !hit_core.covers(1, RegionCoverage::INCOMING),
        "Outgoing-only region must not suppress an Incoming query"
    );

    let hit_boundary = rt.hot_regions.boundary_hit(Some(f_boundary)).unwrap();
    assert!(!hit_boundary.in_core);
    assert!(
        !hit_boundary.covers(1, RegionCoverage::OUTGOING),
        "boundary-only file hit must still promote to core before suppressing work"
    );

    // 2. Completed background job reflow merges new core & boundary files,
    //    promotes `f_boundary` out of `boundary_files` into `core_files`, and
    //    unions INCOMING coverage.
    rt.job_tracker.record_completed_region(CompletedJobRegion {
        seed_file_id: Some(f_core),
        core_files: vec![f_core, f_boundary, f_expanded],
        boundary_files: vec![f_boundary], // already in core -> must stay disjoint
        coverage_mask: RegionCoverage::INCOMING,
        depth: 3,
    });
    rt.drain_completed_hot_regions();

    let region = &rt.hot_regions.regions[0];
    assert!(region.core_files.contains(&f_boundary));
    assert!(region.core_files.contains(&f_expanded));
    assert!(
        !region.boundary_files.contains(&f_boundary),
        "promoted file must be removed from boundary_files"
    );
    let hit_after = rt.hot_regions.boundary_hit(Some(f_expanded)).unwrap();
    assert!(hit_after.covers(3, RegionCoverage::OUTGOING.union(RegionCoverage::INCOMING)));

    // 3. Investigation warming enqueues low-priority `Recent` job when started
    //    and deduplicates repeated updates for the same file.
    rt.started.store(true, Ordering::SeqCst);
    rt.warm_investigation_files(&[f_inv]);
    let recent_after_first = rt
        .queue_depths()
        .into_iter()
        .find(|(p, _)| *p == FocusPriority::Recent)
        .map(|(_, c)| c)
        .unwrap_or(0);
    assert_eq!(recent_after_first, 1);

    rt.warm_investigation_files(&[f_inv]);
    let recent_after_dup = rt
        .queue_depths()
        .into_iter()
        .find(|(p, _)| *p == FocusPriority::Recent)
        .map(|(_, c)| c)
        .unwrap_or(0);
    assert_eq!(
        recent_after_dup, 1,
        "duplicate investigation warming must be deduplicated"
    );
}

#[test]
fn explore_required_coverage_matches_strategies_for_hot_region_reuse() {
    use crate::focus::runtime::required_region_coverage;
    use crate::focus::types::RegionCoverage;

    let store = test_store();
    let mut rt = test_runtime_focus_mode(store);
    let seed_file = FileId::generate("io_uring/io_uring.c");

    let explore_intent = QueryIntent::Explore {
        symbol_name: "io_submit_sqes".to_string(),
        file_id: Some(seed_file),
        symbol_id: None,
    };
    let required = required_region_coverage(&explore_intent);
    assert_eq!(
        required,
        RegionCoverage::OUTGOING.union(RegionCoverage::INCOMING),
        "Explore coverage must match strategies_for(Explore) (CallGraph Both, without TypeGraph)"
    );

    // Record a completed Explore closure (depth 2, OUTGOING | INCOMING).
    rt.hot_regions.observe_closure(
        Some(seed_file),
        &[seed_file],
        &[],
        &[],
        2,
        RegionCoverage::OUTGOING.union(RegionCoverage::INCOMING),
        0,
        RegionCoverage::NONE,
    );
    let hit = rt
        .hot_regions
        .boundary_hit(Some(seed_file))
        .expect("seed file should hit recorded hot region");
    assert!(
        hit.covers(2, required),
        "repeat Explore at depth 2 must hit HotRegionTracker instead of re-expanding"
    );
}
