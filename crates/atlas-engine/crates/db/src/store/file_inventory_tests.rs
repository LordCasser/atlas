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
