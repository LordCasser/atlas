//! Tests for BootstrapManager — lightweight Tier 0 `file_inventory` + Tier 1 `token_bloom`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use db::{DiscoveredFile, Store};
use types::FileId;

use super::bootstrap::BootstrapManager;
use super::candidate_scanner::TokenBloom;

fn test_store() -> Arc<Store> {
    let store = Store::open_in_memory().unwrap();
    store.init_schema().unwrap();
    Arc::new(store)
}

fn write_file(dir: &std::path::Path, name: &str, content: &str) {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, content).unwrap();
}

fn wait_for(predicate: impl Fn() -> bool, timeout_ms: u64) -> bool {
    let start = Instant::now();
    while !predicate() {
        if start.elapsed().as_millis() as u64 > timeout_ms {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
    true
}

#[test]
fn test_bootstrap_new_not_started() {
    let store = test_store();
    let mgr = BootstrapManager::new(store, None);
    assert!(!mgr.is_minimum_ready());
}

#[test]
fn test_bootstrap_start_tier0_completes() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "main.c", "int main() { return 0; }");
    write_file(&root, "lib.c", "int add(int a, int b) { return a + b; }");
    write_file(&root, "util.c", "void helper() {}");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    assert!(!mgr.is_minimum_ready());
    mgr.start();

    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(ready, "tier0 did not complete within 5s");
}

#[test]
fn test_bootstrap_start_idempotent() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "main.c", "int main() { return 0; }");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    mgr.start();

    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(ready, "tier0 did not complete within 5s");
}

#[test]
fn test_bootstrap_cancel_stops_thread() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    for i in 0..200 {
        write_file(&root, &format!("file_{i}.c"), "int x;");
    }

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    thread::sleep(Duration::from_millis(20));
    mgr.cancel();
    // Drop joins cleanly without hanging.
}

#[test]
fn test_bootstrap_tier0_populates_inventory() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "main.c", "int main() { return 0; }");
    write_file(&root, "lib.c", "int add(int a, int b) { return a + b; }");
    write_file(&root, "src/util.c", "void helper() {}");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(ready, "tier0 did not complete within 5s");

    assert_eq!(store.file_inventory_count().unwrap(), 3);

    let row = store
        .find_file_inventory_by_path("main.c")
        .unwrap()
        .expect("main.c should exist");
    assert_eq!(row.language, "c");

    let row = store
        .find_file_inventory_by_path("src/util.c")
        .unwrap()
        .expect("src/util.c should exist");
    assert_eq!(row.language, "c");
}

#[test]
fn test_bootstrap_tier0_noop_when_already_done() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "main.c", "int main() { return 0; }");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(ready, "first tier0 did not complete within 5s");

    mgr.start();
    assert!(mgr.is_minimum_ready());
    assert_eq!(store.file_inventory_count().unwrap(), 1);
}

#[test]
fn test_bootstrap_skips_project_wide_work_for_persistent_inventory() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();
    write_file(&root, "already_known.c", "void known(void) {}");
    write_file(&root, "must_not_be_discovered.c", "void hidden(void) {}");

    let store = test_store();
    let known_id = FileId::generate("already_known.c");
    store
        .insert_file_inventory(&DiscoveredFile {
            file_id: known_id,
            path: "already_known.c".into(),
            language: types::Language::C,
            mtime: 0,
            size: 20,
            inode: 0,
            dev: 0,
        })
        .unwrap();
    let mut manager = BootstrapManager::new(store.clone(), Some(root));

    manager.start();

    assert!(manager.is_minimum_ready());
    assert!(manager.is_tier1_hot_complete());
    assert_eq!(store.file_inventory_count().unwrap(), 1);
    assert!(
        store
            .find_file_inventory_by_path("must_not_be_discovered.c")
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_ensure_minimum_ready_blocks_with_condvar() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "main.c", "int main() { return 0; }");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    mgr.ensure_minimum_ready();
    assert!(mgr.is_minimum_ready());

    let start2 = Instant::now();
    mgr.ensure_minimum_ready();
    assert!(
        start2.elapsed().as_millis() < 100,
        "ensure_minimum_ready should return immediately when already ready"
    );
}

#[test]
fn test_bootstrap_tier1_populates_token_blooms() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(
        &root,
        "hello.rs",
        "pub struct PaymentEngine; pub fn hello_world() -> i32 { 42 }",
    );

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();
    mgr.ensure_minimum_ready();

    let tier1_done = wait_for(|| mgr.is_tier1_hot_complete(), 5000);
    assert!(tier1_done, "tier1 token_bloom did not complete within 5s");
    assert_eq!(mgr.bloom_built_count(), 1);

    let rows = store
        .list_file_inventory_for_scan_in_scope("", None, 10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].has_fresh_bloom());
    let bloom = TokenBloom::from_bytes(rows[0].token_bloom.as_ref().unwrap()).unwrap();
    assert!(bloom.may_contain_exact_token(b"paymentengine"));
    assert!(bloom.may_contain_exact_token(b"hello_world"));
    assert!(bloom.may_contain_substring(b"payment"));
    assert!(!bloom.may_contain_substring(b"completely_absent_symbol_xyz"));
}

#[test]
fn test_bootstrap_empty_project() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));

    mgr.start();

    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(ready, "tier0 did not complete within 5s (empty project)");
    assert_eq!(store.file_inventory_count().unwrap(), 0);
}

#[test]
fn test_bootstrap_non_existent_project() {
    let non_existent = PathBuf::from("/tmp/atlas_test_nonexistent_dir_12345");

    let store = test_store();
    let mut mgr = BootstrapManager::new(store.clone(), Some(non_existent));

    mgr.start();

    let ready = wait_for(|| mgr.is_minimum_ready(), 5000);
    assert!(
        ready,
        "tier0 did not complete within 5s (non-existent project)"
    );
    assert_eq!(store.file_inventory_count().unwrap(), 0);
}

#[test]
fn test_bootstrap_tier1_blooms_skips_already_fresh_and_respects_cancellation() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();

    write_file(&root, "one.rs", "pub fn one_fn() -> i32 { 1 }");
    let abs = root.join("one.rs");
    let meta = fs::metadata(&abs).unwrap();
    let mtime = meta
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let store = test_store();
    store
        .insert_file_inventory(&DiscoveredFile {
            file_id: FileId::generate("one.rs"),
            path: "one.rs".into(),
            language: types::Language::Rust,
            mtime,
            size: meta.len() as i64,
            inode: 0,
            dev: 0,
        })
        .unwrap();

    let fg = AtomicBool::new(false);

    // Cancelled before start → 0 built
    let running_false = AtomicBool::new(false);
    let c0 = super::bootstrap::bootstrap_tier1_blooms(&store, &root, &running_false, &fg).unwrap();
    assert_eq!(c0, 0);

    // First run → 1 built
    let running_true = AtomicBool::new(true);
    let c1 = super::bootstrap::bootstrap_tier1_blooms(&store, &root, &running_true, &fg).unwrap();
    assert_eq!(c1, 1);

    // Second run → 0 built (already fresh)
    let c2 = super::bootstrap::bootstrap_tier1_blooms(&store, &root, &running_true, &fg).unwrap();
    assert_eq!(c2, 0);
}

#[test]
fn test_bootstrap_tier1_yields_while_foreground_active() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();
    write_file(&root, "yield_me.rs", "pub fn yield_target() {}");

    let store = test_store();
    let fg = Arc::new(AtomicBool::new(true));
    let mut mgr = BootstrapManager::new(store.clone(), Some(root));
    mgr.set_foreground_active_flag(Arc::clone(&fg));
    mgr.start();
    mgr.ensure_minimum_ready();

    // While foreground_active is true, Tier 1 must yield and NOT finish.
    thread::sleep(Duration::from_millis(60));
    assert!(!mgr.is_tier1_hot_complete());

    // Release foreground flag → Tier 1 resumes and completes quickly.
    fg.store(false, Ordering::Release);
    assert!(wait_for(|| mgr.is_tier1_hot_complete(), 3000));
    assert_eq!(mgr.bloom_built_count(), 1);
}

#[test]
fn test_bootstrap_start_after_refresh_backfills_missing_inventory_for_cli_indexed_db() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();
    write_file(&root, "a.rs", "pub fn alpha() {}");
    write_file(&root, "b.rs", "pub fn beta() {}");

    // Simulate a CLI-indexed DB where `files` has rows (`count_files() == 1`)
    // while `file_inventory` is completely empty (`file_inventory_count() == 0`).
    let store = test_store();
    store
        .upsert_file(&types::FileInfo {
            file_id: FileId::generate("a.rs"),
            path: "a.rs".into(),
            language: types::Language::Rust,
            content_hash: "h_a".into(),
            status: types::ParseStatus::Success,
        })
        .unwrap();
    assert_eq!(store.count_files().unwrap(), 1);
    assert_eq!(store.file_inventory_count().unwrap(), 0);

    let mut mgr = BootstrapManager::new(store.clone(), Some(root));
    // Even if `tier0_was_complete` is passed as true, `file_inventory_count() < count_files()`
    // MUST force Tier 0 backfill so untouched CLI-indexed files enter `file_inventory`.
    mgr.start_after_refresh(true);

    assert!(
        wait_for(|| mgr.is_minimum_ready(), 5000),
        "tier0 backfill did not complete after refresh"
    );
    assert_eq!(store.file_inventory_count().unwrap(), 2);
}

#[test]
fn test_bootstrap_stop_and_join_cancelled_tier0_does_not_mark_complete_and_resumes_cleanly() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path().to_path_buf();
    write_file(&root, "only.rs", "pub fn only_fn() {}");

    // Pre-populate `files` so `count_files() > 0` while `file_inventory` is empty.
    let store = test_store();
    store
        .upsert_file(&types::FileInfo {
            file_id: FileId::generate("only.rs"),
            path: "only.rs".into(),
            language: types::Language::Rust,
            content_hash: "h_only".into(),
            status: types::ParseStatus::Success,
        })
        .unwrap();

    let mut mgr = BootstrapManager::new(store.clone(), Some(root));
    // Stop before starting (never completed Tier 0), then call `start_after_refresh(false)`.
    mgr.stop_and_join();
    assert!(!mgr.is_minimum_ready());

    mgr.start_after_refresh(false);
    assert!(
        wait_for(|| mgr.is_minimum_ready(), 5000),
        "tier0 must resume after start_after_refresh(false) even when files > 0"
    );
    assert_eq!(store.file_inventory_count().unwrap(), 1);
}
