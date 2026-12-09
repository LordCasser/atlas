//! Tests for file_inventory store module.

use super::*;
use crate::{DiscoveredFile, TokenBloomUpdate};
use types::{Language, ids::FileId};

fn test_store() -> Store {
    let store = Store::open_in_memory().unwrap();
    store.init_schema().unwrap();
    store
}

fn make_file_id(name: &str) -> FileId {
    FileId::generate(name)
}

fn discovered_file(
    path: &str,
    language: Language,
    mtime: i64,
    size: i64,
    inode: i64,
    dev: i64,
) -> DiscoveredFile {
    DiscoveredFile {
        file_id: make_file_id(path),
        path: path.into(),
        language,
        mtime,
        size,
        inode,
        dev,
    }
}

#[test]
fn test_file_inventory_insert_and_query() {
    let store = test_store();
    let path = "src/main.rs";

    store
        .insert_file_inventory(&discovered_file(
            path,
            Language::Rust,
            1_700_000_000,
            1024,
            12345,
            42,
        ))
        .unwrap();

    let row = store
        .find_file_inventory_by_path(path)
        .unwrap()
        .expect("file should exist");
    assert_eq!(row.path, path);
    assert_eq!(row.language, "rust");
    assert_eq!(row.size, 1024);
    assert_eq!(row.mtime, 1_700_000_000);
    assert_eq!(row.inode, 12345);
    assert_eq!(row.dev, 42);
    assert!(row.content_hash.is_none());
}

#[test]
fn test_file_inventory_count() {
    let store = test_store();

    store
        .insert_file_inventory(&discovered_file("a.ts", Language::TypeScript, 1, 100, 1, 1))
        .unwrap();
    store
        .insert_file_inventory(&discovered_file("b.py", Language::Python, 2, 200, 2, 1))
        .unwrap();
    store
        .insert_file_inventory(&discovered_file("c.go", Language::Go, 3, 300, 3, 1))
        .unwrap();

    assert_eq!(store.file_inventory_count().unwrap(), 3);
}

#[test]
fn test_file_inventory_find_by_path_not_found() {
    let store = test_store();

    let result = store.find_file_inventory_by_path("nonexistent.rs").unwrap();
    assert!(result.is_none());
}

#[test]
fn test_set_fingerprint() {
    let store = test_store();
    let file_id = make_file_id("src/main.rs");
    let path = "src/main.rs";

    store
        .insert_file_inventory(&discovered_file(
            path,
            Language::Rust,
            1_700_000_000,
            1024,
            1,
            1,
        ))
        .unwrap();

    store
        .set_file_fingerprint(&file_id, "abc123def456")
        .unwrap();

    let row = store
        .find_file_inventory_by_path(path)
        .unwrap()
        .expect("file should exist");
    assert_eq!(row.content_hash.as_deref(), Some("abc123def456"));
}

#[test]
fn test_get_unfingerprinted() {
    let store = test_store();

    let f1 = make_file_id("hashed1.ts");
    let f2 = make_file_id("hashed2.ts");

    store
        .insert_file_inventory(&discovered_file(
            "hashed1.ts",
            Language::TypeScript,
            1,
            100,
            1,
            1,
        ))
        .unwrap();
    store
        .insert_file_inventory(&discovered_file(
            "hashed2.ts",
            Language::TypeScript,
            2,
            200,
            2,
            1,
        ))
        .unwrap();
    store
        .insert_file_inventory(&discovered_file(
            "unhashed.ts",
            Language::TypeScript,
            3,
            300,
            3,
            1,
        ))
        .unwrap();

    store.set_file_fingerprint(&f1, "aaa").unwrap();
    store.set_file_fingerprint(&f2, "bbb").unwrap();

    let unfingerprinted = store.get_unfingerprinted_files(10).unwrap();
    assert_eq!(unfingerprinted.len(), 1);
    assert_eq!(unfingerprinted[0].1, "unhashed.ts");
}

#[test]
fn test_file_inventory_replace() {
    let store = test_store();
    let path = "src/lib.rs";

    store
        .insert_file_inventory(&discovered_file(path, Language::Rust, 100, 500, 1, 1))
        .unwrap();

    store
        .insert_file_inventory(&discovered_file(path, Language::Rust, 200, 999, 2, 2))
        .unwrap();

    let row = store
        .find_file_inventory_by_path(path)
        .unwrap()
        .expect("file should exist");
    assert_eq!(row.size, 999);
    assert_eq!(row.mtime, 200);
}

#[test]
fn test_find_file_inventory_path() {
    let store = test_store();
    let file_id = make_file_id("src/utils.rs");

    store
        .insert_file_inventory(&discovered_file(
            "src/utils.rs",
            Language::Rust,
            1,
            100,
            1,
            1,
        ))
        .unwrap();

    let path = store
        .find_file_inventory_path(&file_id)
        .unwrap()
        .expect("path should be found");
    assert_eq!(path, "src/utils.rs");
}

#[test]
fn test_find_file_inventory_path_not_found() {
    let store = test_store();
    let unknown = make_file_id("nonexistent.rs");

    let result = store.find_file_inventory_path(&unknown).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_batch_insert_and_token_bloom_freshness_lifecycle() {
    let store = test_store();
    let files = vec![
        discovered_file("src/a.rs", Language::Rust, 100, 50, 1, 1),
        discovered_file("src/b.rs", Language::Rust, 200, 80, 2, 1),
        discovered_file("other/c.ts", Language::TypeScript, 300, 90, 3, 1),
    ];

    let inserted = store.insert_file_inventory_batch(&files).unwrap();
    assert_eq!(inserted, 3);
    assert_eq!(store.file_inventory_count().unwrap(), 3);

    // Initially all 3 lack blooms
    let unbloomed = store.get_unbloomed_inventory_files(10).unwrap();
    assert_eq!(unbloomed.len(), 3);

    // Persist bloom for src/a.rs
    let bloom_bytes = [0xA5u8; file_inventory::TOKEN_BLOOM_BYTES];
    let updated = store
        .update_file_token_blooms_batch(&[TokenBloomUpdate {
            file_id: files[0].file_id,
            mtime: 100,
            size: 50,
            bloom: bloom_bytes,
        }])
        .unwrap();
    assert_eq!(updated, 1);

    // Re-upserting with identical (mtime, size) preserves bloom
    store
        .insert_file_inventory_batch(&[discovered_file("src/a.rs", Language::Rust, 100, 50, 1, 1)])
        .unwrap();
    let scan_rows = store
        .list_file_inventory_for_scan_in_scope("src", None, 10)
        .unwrap();
    assert_eq!(scan_rows.len(), 2);
    assert!(scan_rows[0].has_fresh_bloom());
    assert_eq!(scan_rows[0].token_bloom, Some(bloom_bytes));
    assert!(!scan_rows[1].has_fresh_bloom());

    // Only 2 files remain unbloomed
    let unbloomed = store.get_unbloomed_inventory_files(10).unwrap();
    assert_eq!(unbloomed.len(), 2);

    // Updating (mtime, size) invalidates the stale bloom
    store
        .insert_file_inventory_batch(&[discovered_file("src/a.rs", Language::Rust, 101, 55, 1, 1)])
        .unwrap();
    let scan_rows = store
        .list_file_inventory_for_scan_in_scope("src", Some("rust"), 10)
        .unwrap();
    assert!(!scan_rows[0].has_fresh_bloom());
    assert!(scan_rows[0].token_bloom.is_none());
    assert_eq!(store.get_unbloomed_inventory_files(10).unwrap().len(), 3);
}

#[test]
fn test_lazy_read_pool_opens_connections_on_demand() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("lazy_pool.db");
    let store = Store::open_db(&db_path).unwrap();
    store.init_schema().unwrap();

    // Disk-backed store must open zero eager read connections until first read.
    assert_eq!(store.open_read_connection_count(), 0);

    // Sequential single-threaded reads reuse slot 0 and stay at 1 read connection.
    assert_eq!(store.file_inventory_count().unwrap(), 0);
    assert_eq!(store.file_inventory_count().unwrap(), 0);
    assert_eq!(store.open_read_connection_count(), 1);

    // Holding a read guard while a second read executes expands lazily to slot 1.
    let _guard1 = store.lock_read();
    let _guard2 = store.lock_read();
    assert_eq!(store.open_read_connection_count(), 2);
}

#[test]
fn test_inventory_scan_snapshot_cache_hits_and_invalidates() {
    let store = Store::open_in_memory().unwrap();
    store.init_schema().unwrap();
    let f1 = discovered_file("src/a.rs", Language::Rust, 100, 50, 1, 1);
    let f2 = discovered_file("src/b.rs", Language::Rust, 200, 60, 2, 1);
    store
        .insert_file_inventory_batch(&[f1.clone(), f2])
        .unwrap();

    assert!(store.try_get_cached_inventory_scan_snapshot(100).is_none());

    let (snap1, complete1) = store.get_cached_inventory_scan_snapshot(100).unwrap();
    assert!(complete1);
    assert_eq!(snap1.len(), 2);

    // Second call returns the exact same Arc without re-querying SQLite.
    let (snap2, complete2) = store.get_cached_inventory_scan_snapshot(100).unwrap();
    assert!(complete2);
    assert!(std::sync::Arc::ptr_eq(&snap1, &snap2));
    assert!(
        store
            .try_get_cached_inventory_scan_snapshot(100)
            .is_some_and(|(s, c)| c && std::sync::Arc::ptr_eq(&snap1, &s))
    );

    // TokenBloom update invalidates the cached snapshot atomically.
    let bloom = [0x42u8; file_inventory::TOKEN_BLOOM_BYTES];
    store
        .update_file_token_blooms_batch(&[TokenBloomUpdate {
            file_id: f1.file_id,
            mtime: 100,
            size: 50,
            bloom,
        }])
        .unwrap();
    assert!(store.try_get_cached_inventory_scan_snapshot(100).is_none());

    let (snap3, _) = store.get_cached_inventory_scan_snapshot(100).unwrap();
    assert!(!std::sync::Arc::ptr_eq(&snap1, &snap3));
    assert!(snap3[0].has_fresh_bloom());

    // Inserting a new file also invalidates the cached snapshot.
    store
        .insert_file_inventory(&discovered_file("src/c.rs", Language::Rust, 300, 70, 3, 1))
        .unwrap();
    assert!(store.try_get_cached_inventory_scan_snapshot(100).is_none());
    let (snap4, _) = store.get_cached_inventory_scan_snapshot(100).unwrap();
    assert_eq!(snap4.len(), 3);
}

#[test]
fn test_find_symbols_by_ids_handles_large_chunked_batches() {
    let store = Store::open_in_memory().unwrap();
    store.init_schema().unwrap();
    // 1,200 IDs exceeds SQLite's historical 999 variable limit; chunking keeps it safe.
    let ids: Vec<types::SymbolId> = (0..1200u32)
        .map(|i| {
            let mut raw = [0u8; 32];
            raw[..4].copy_from_slice(&i.to_le_bytes());
            types::SymbolId::from_bytes(raw)
        })
        .collect();
    let found = store.find_symbols_by_ids(&ids).unwrap();
    assert!(found.is_empty());
}

#[test]
fn test_open_db_with_options_applies_cache_and_mmap_budgets() {
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("budgeted.db");
    let opts = crate::StoreOpenOptions::with_budget_mb(16, 0);
    let store = Store::open_db_with_options(&db_path, opts).unwrap();
    store.init_schema().unwrap();
    assert_eq!(store.open_read_connection_count(), 0);

    let (write_cache_size, mmap_size): (i64, i64) = {
        let conn = store.reader.conn.lock().unwrap();
        let cache = conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        let mmap = conn
            .query_row("PRAGMA mmap_size", [], |r| r.get(0))
            .unwrap();
        (cache, mmap)
    };
    assert_eq!(write_cache_size, -(16 * 1024));
    assert_eq!(mmap_size, 0, "mmap_mb=0 must disable SQLite mmap");

    // Trigger a pooled read and verify read-connection budget + eviction.
    let stats = store.get_cache_stats().unwrap();
    let expected_read_kib = ((16 * 1024) / super::read_pool_size()).max(1024) as i64;
    assert_eq!(stats.cache_size_kib, expected_read_kib);
    assert_eq!(store.open_read_connection_count(), 1);
    let read_mmap: i64 = store
        .lock_read()
        .query_row("PRAGMA mmap_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(read_mmap, 0);

    // Populate inventory scan cache, then evict in-memory caches.
    store
        .insert_file_inventory(&discovered_file("src/a.rs", Language::Rust, 10, 20, 1, 1))
        .unwrap();
    let _ = store.get_cached_inventory_scan_snapshot(100).unwrap();
    assert!(store.has_inventory_scan_cache());

    store.evict_in_memory_caches();
    assert!(!store.has_inventory_scan_cache());
    assert_eq!(
        store.open_read_connection_count(),
        0,
        "evict_in_memory_caches must close idle pooled read connections"
    );

    // Subsequent reads still work cleanly by lazily reopening a read slot.
    assert_eq!(store.file_inventory_count().unwrap(), 1);
    assert_eq!(store.open_read_connection_count(), 1);

    // BulkWriteGuard::drop must restore this store's configured StoreOpenOptions,
    // not hardcoded 64 MiB / 256 MiB defaults.
    {
        let _guard = store.enter_bulk_write().unwrap();
    }
    let (restored_cache, restored_mmap): (i64, i64) = {
        let conn = store.reader.conn.lock().unwrap();
        let cache = conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .unwrap();
        let mmap = conn
            .query_row("PRAGMA mmap_size", [], |r| r.get(0))
            .unwrap();
        (cache, mmap)
    };
    assert_eq!(restored_cache, -(16 * 1024));
    assert_eq!(restored_mmap, 0);
}

#[test]
fn test_token_bloom_update_rejects_stale_mtime_or_size() {
    let store = test_store();
    let f1 = discovered_file("src/fresh.rs", Language::Rust, 200, 128, 1, 1);
    store.insert_file_inventory(&f1).unwrap();

    // Stale mtime must not overwrite the newer inventory row.
    let stale = store
        .update_file_token_blooms_batch(&[TokenBloomUpdate {
            file_id: f1.file_id,
            mtime: 199,
            size: 128,
            bloom: [0x11u8; file_inventory::TOKEN_BLOOM_BYTES],
        }])
        .unwrap();
    assert_eq!(stale, 0);
    let rows = store
        .list_file_inventory_for_scan_in_scope("src", None, 10)
        .unwrap();
    assert!(rows[0].token_bloom.is_none());

    // Matching (mtime, size) succeeds.
    let fresh_bloom = [0x22u8; file_inventory::TOKEN_BLOOM_BYTES];
    let updated = store
        .update_file_token_blooms_batch(&[TokenBloomUpdate {
            file_id: f1.file_id,
            mtime: 200,
            size: 128,
            bloom: fresh_bloom,
        }])
        .unwrap();
    assert_eq!(updated, 1);
    let rows = store
        .list_file_inventory_for_scan_in_scope("src", None, 10)
        .unwrap();
    assert_eq!(rows[0].token_bloom, Some(fresh_bloom));
}

#[test]
fn test_apply_delta_refresh_cleans_fk_annotations_focus_tables_and_revokes_full_cache() {
    use crate::DeltaRefreshUpsert;
    use types::enums::{Confidence, EdgeKind, ParseStatus, Provenance, ResolutionStrategy};
    use types::ids::{EdgeId, ReferenceId, SymbolId};
    use types::{
        FileFacts, FileInfo, FpAnnotation, ReferenceKind, ReferenceUse, SymbolDef, SymbolKind,
        TextRange,
    };

    let store = test_store();
    let f_mod = make_file_id("src/mod.c");
    let f_del = make_file_id("src/old.c");
    let f_caller = make_file_id("src/caller.c");
    let f_add = make_file_id("src/new.c");

    // Seed whole-repo cache authority metadata.
    store
        .set_metadata("indexed_pipeline_grade", "structural")
        .unwrap();
    store
        .set_metadata("last_index_time", "2026-12-09T00:00:00Z")
        .unwrap();
    store
        .set_metadata("indexed_scope", r#"{"include":[],"exclude":[]}"#)
        .unwrap();

    // Seed symbols in mod.c, old.c, and caller.c.
    let sym_field = SymbolId::generate(&f_mod, "c", "ops.handler", "field", None);
    let sym_target = SymbolId::generate(&f_del, "c", "old_handler", "function", None);
    let sym_caller = SymbolId::generate(&f_caller, "c", "run", "function", None);

    let make_sym = |id: SymbolId, file_id: FileId, kind: SymbolKind, name: &str| SymbolDef {
        id,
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
        exported: true,
        static_: false,
        async_: false,
        container: None,
        scope_id: None,
        package_name: None,
        namespace_path: vec![],
        layer: "structural".to_string(),
    };

    let ref_to_del = ReferenceId::generate(
        &f_caller,
        Some(&sym_caller),
        0,
        11,
        "old_handler",
        ReferenceKind::Call,
    );
    let caller_ref = ReferenceUse {
        id: ref_to_del,
        file_id: f_caller,
        source_symbol: Some(sym_caller),
        scope_id: None,
        kind: ReferenceKind::Call,
        text: "old_handler".to_string(),
        name: "old_handler".to_string(),
        receiver: None,
        arity: Some(0),
        range: TextRange::default(),
        binding_id: None,
        resolved: Some(types::ResolvedTarget {
            symbol_id: sym_target,
            confidence: Confidence::new(0.9),
            strategy: ResolutionStrategy::ImportResolved,
            provenance: Provenance::Heuristic,
        }),
    };

    for (fid, path, syms, refs) in [
        (
            f_mod,
            "src/mod.c",
            vec![make_sym(sym_field, f_mod, SymbolKind::Field, "ops.handler")],
            vec![],
        ),
        (
            f_del,
            "src/old.c",
            vec![make_sym(
                sym_target,
                f_del,
                SymbolKind::Function,
                "old_handler",
            )],
            vec![],
        ),
        (
            f_caller,
            "src/caller.c",
            vec![make_sym(sym_caller, f_caller, SymbolKind::Function, "run")],
            vec![caller_ref],
        ),
    ] {
        store
            .insert_file_facts(&FileFacts {
                file: FileInfo {
                    file_id: fid,
                    path: path.to_string(),
                    language: Language::C,
                    content_hash: format!("hash_{path}"),
                    status: ParseStatus::Success,
                },
                symbols: syms,
                references: refs,
                layer: "structural".to_string(),
                ..Default::default()
            })
            .unwrap();
        store
            .insert_file_inventory(&discovered_file(path, Language::C, 100, 50, 1, 1))
            .unwrap();
    }

    // Seed cross-file incoming edge, FP annotation (non-cascading FK!), and Focus session tables.
    let edge = types::RawEdge::new(
        EdgeId::generate(
            &sym_caller,
            &sym_target,
            "calls",
            Some(&ref_to_del),
            "heuristic",
        ),
        sym_caller,
        sym_target,
        EdgeKind::Calls,
        Confidence::new(0.9),
        Provenance::Heuristic,
    );
    store.insert_edges(&[edge]).unwrap();
    store
        .upsert_fp_annotation(&FpAnnotation {
            annotation_id: "fp_1".to_string(),
            source_symbol: sym_field,
            field_name: "handler".to_string(),
            target_symbol: sym_target,
            confidence: Confidence::new(0.9),
        })
        .unwrap();
    store.insert_closure_generation("c1").unwrap();
    store
        .insert_closure_coverage("c1", f_mod.as_bytes(), "extracted_structural", 1, None)
        .unwrap();

    let bloom_new = [0x5Au8; file_inventory::TOKEN_BLOOM_BYTES];
    let outcome = store
        .apply_delta_refresh(
            &[f_del],
            &[
                DeltaRefreshUpsert {
                    file_id: f_mod,
                    path: "src/mod.c".to_string(),
                    language: Language::C,
                    mtime: 200,
                    size: 90,
                    inode: 2,
                    dev: 1,
                    token_bloom: Some(bloom_new),
                    invalidate_existing_facts: true,
                },
                DeltaRefreshUpsert {
                    file_id: f_add,
                    path: "src/new.c".to_string(),
                    language: Language::C,
                    mtime: 201,
                    size: 40,
                    inode: 3,
                    dev: 1,
                    token_bloom: None,
                    invalidate_existing_facts: false,
                },
            ],
            true,
        )
        .unwrap();

    assert_eq!(outcome.deleted_files, 1);
    assert_eq!(outcome.invalidated_files, 1);
    assert_eq!(outcome.upserted_inventory, 2);
    assert_eq!(outcome.invalidated_annotations, 1);
    assert!(outcome.repo_cache_revoked);

    // Whole-repo authority metadata must be revoked.
    assert!(
        store
            .get_metadata("indexed_pipeline_grade")
            .unwrap()
            .is_none()
    );
    assert!(store.get_metadata("last_index_time").unwrap().is_none());
    // Deleted and modified files removed from `files`; caller stays intact.
    assert!(store.get_file(&f_del).unwrap().is_none());
    assert!(store.get_file(&f_mod).unwrap().is_none());
    assert!(store.get_file(&f_caller).unwrap().is_some());
    // Inventory reflects deleted removed, mod updated with bloom, new added.
    assert!(
        store
            .find_file_inventory_by_path("src/old.c")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .find_file_inventory_by_path("src/new.c")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store
            .find_file_inventory_by_path("src/mod.c")
            .unwrap()
            .unwrap()
            .mtime,
        200
    );
    // Dangling incoming edge and resolved reference in caller.c cleared.
    assert!(store.find_edges_by_source(&sym_caller).unwrap().is_empty());
    let caller_refs = store.find_references_by_file(&f_caller).unwrap();
    assert!(caller_refs[0].resolved.is_none());
    // FP annotations and Focus session tables cleared cleanly without FK error.
    assert!(store.get_all_fp_annotations().unwrap().is_empty());
    assert!(store.get_closure_generation("c1").unwrap().is_none());
}
