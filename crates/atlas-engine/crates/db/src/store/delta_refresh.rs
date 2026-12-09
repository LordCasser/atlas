//! Single-transaction, foreign-key-safe delta refresh for incremental path updates.
//!
//! Used by MCP `project(action="refresh", changed_paths=[...])` after callers
//! fast-forward or mutate a known set of repository-relative files. Keeps all
//! 28 Schema V6 tables consistent without scanning the whole workspace.

use rusqlite::{TransactionBehavior, params};
use types::{FileId, Language};

use super::Store;
use super::file_inventory::TOKEN_BLOOM_BYTES;

/// One existing on-disk file to upsert into `file_inventory` (and invalidate if modified).
#[derive(Debug, Clone)]
pub struct DeltaRefreshUpsert {
    pub file_id: FileId,
    pub path: String,
    pub language: Language,
    pub mtime: i64,
    pub size: i64,
    pub inode: i64,
    pub dev: i64,
    /// Optional freshly computed 256-byte `TokenBloom`; `None` leaves bloom
    /// `NULL` for asynchronous Tier 1 population.
    pub token_bloom: Option<[u8; TOKEN_BLOOM_BYTES]>,
    /// Whether an existing row in `files` had a different `content_hash` and
    /// therefore requires invalidating its persisted structural/dataflow facts.
    pub invalidate_existing_facts: bool,
}

/// Summary of mutations committed by [`Store::apply_delta_refresh`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeltaRefreshOutcome {
    /// Number of deleted files cleaned from `files` / `file_inventory`.
    pub deleted_files: usize,
    /// Number of modified files whose stale persisted facts were invalidated.
    pub invalidated_files: usize,
    /// Number of `file_inventory` rows upserted.
    pub upserted_inventory: usize,
    /// Number of `function_pointer_annotations` rows removed because their
    /// source or target symbol belonged to a modified or deleted file.
    pub invalidated_annotations: usize,
    /// Whether whole-repository cache authority metadata (`indexed_pipeline_grade`,
    /// `last_index_time`) was revoked.
    pub repo_cache_revoked: bool,
}

const UPSERT_INVENTORY_WITH_BLOOM_SQL: &str = "\
INSERT INTO file_inventory (
    file_id, path, language, mtime, size, inode, dev,
    token_bloom, bloom_mtime, bloom_size
)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
ON CONFLICT(file_id) DO UPDATE SET
    path         = excluded.path,
    language     = excluded.language,
    mtime        = excluded.mtime,
    size         = excluded.size,
    inode        = excluded.inode,
    dev          = excluded.dev,
    content_hash = NULL,
    token_bloom  = excluded.token_bloom,
    bloom_mtime  = excluded.bloom_mtime,
    bloom_size   = excluded.bloom_size";

impl Store {
    /// Atomically apply delta changes (deleted, modified, added files) in one
    /// SQLite transaction using strict Schema V6 foreign-key order:
    ///
    /// 1. Reset transient Focus session tables (`symbol_edge_candidates`,
    ///    `reference_resolutions`, `closure_coverage`, `closure_generations`).
    /// 2. Remove `function_pointer_annotations` referencing symbols in any
    ///    modified or deleted file (no `ON DELETE CASCADE` on that table).
    /// 3. Clear cross-file importers' `resolution_fingerprint`, nullify dangling
    ///    `"references".resolved_symbol_id`, and delete outgoing/incoming
    ///    `symbol_edges` for modified and deleted files.
    /// 4. `DELETE FROM files` for modified and deleted files (cascading all
    ///    file-owned tables and triggering `symbols_ad` for `symbols_fts`),
    ///    plus any orphan `extraction_state` rows.
    /// 5. Delete `file_inventory` rows for deleted files and upsert fresh
    ///    `file_inventory` rows for added/modified files.
    /// 6. If any file was added, modified, or deleted, revoke whole-repo cache
    ///    authority keys (`indexed_pipeline_grade`, `last_index_time`) so
    ///    `has_finalized_repo_cache_for` honestly downgrades to Focus.
    pub fn apply_delta_refresh(
        &self,
        deleted_file_ids: &[FileId],
        upserts: &[DeltaRefreshUpsert],
        has_semantic_changes: bool,
    ) -> anyhow::Result<DeltaRefreshOutcome> {
        let mut outcome = DeltaRefreshOutcome::default();
        if deleted_file_ids.is_empty() && upserts.is_empty() {
            return Ok(outcome);
        }

        let files_to_invalidate: Vec<FileId> = deleted_file_ids
            .iter()
            .copied()
            .chain(
                upserts
                    .iter()
                    .filter(|u| u.invalidate_existing_facts)
                    .map(|u| u.file_id),
            )
            .collect();

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 1. Always clear transient Focus session state when any path is refreshed.
        tx.execute("DELETE FROM symbol_edge_candidates", [])?;
        tx.execute("DELETE FROM reference_resolutions", [])?;
        tx.execute("DELETE FROM closure_coverage", [])?;
        tx.execute("DELETE FROM closure_generations", [])?;

        // 2 & 3. Clean FK-blocking annotations and cross-file dangling edges/refs
        // BEFORE deleting from `files`.
        for fid in &files_to_invalidate {
            outcome.invalidated_annotations += tx.execute(
                "DELETE FROM function_pointer_annotations
                 WHERE source_symbol IN (SELECT symbol_id FROM symbols WHERE file_id = ?1)
                    OR target_symbol IN (SELECT symbol_id FROM symbols WHERE file_id = ?1)",
                params![fid],
            )?;

            tx.execute(
                r#"UPDATE extraction_state SET resolution_fingerprint = NULL
                   WHERE layer = 'resolution' AND unit_id IS NULL
                     AND file_id IN (
                       SELECT DISTINCT r.file_id FROM "references" r
                       WHERE r.resolved_symbol_id IN (
                           SELECT symbol_id FROM symbols WHERE file_id = ?1
                       )
                   )"#,
                params![fid],
            )?;
            tx.execute(
                r#"UPDATE "references" SET
                    resolved_symbol_id = NULL,
                    resolved_confidence = NULL,
                    resolved_strategy = NULL,
                    resolved_provenance = NULL,
                    failure_json = NULL
                   WHERE resolved_symbol_id IN (
                       SELECT symbol_id FROM symbols WHERE file_id = ?1
                   )"#,
                params![fid],
            )?;
            tx.execute(
                r#"DELETE FROM symbol_edges WHERE ref_id IN (
                    SELECT reference_id FROM "references" WHERE file_id = ?1
                )"#,
                params![fid],
            )?;
            tx.execute(
                r#"DELETE FROM symbol_edges WHERE target IN (
                    SELECT symbol_id FROM symbols WHERE file_id = ?1
                )"#,
                params![fid],
            )?;
        }

        // 4. Delete stale `files` rows (cascades symbols + FTS5 trigger, scopes,
        // references, imports, callsites, bindings, dataflow, cfg, summaries,
        // cpp_type_facts, file_diagnostics, extraction_state, extraction_jobs).
        for fid in &files_to_invalidate {
            tx.execute("DELETE FROM files WHERE file_id = ?1", params![fid])?;
            tx.execute(
                "DELETE FROM extraction_state WHERE file_id = ?1",
                params![fid],
            )?;
            tx.execute(
                "DELETE FROM extraction_jobs WHERE file_id = ?1",
                params![fid],
            )?;
        }
        outcome.invalidated_files = upserts
            .iter()
            .filter(|u| u.invalidate_existing_facts)
            .count();

        // 5. Update `file_inventory` for deleted and added/modified files.
        for fid in deleted_file_ids {
            tx.execute(
                "DELETE FROM file_inventory WHERE file_id = ?1",
                params![fid],
            )?;
        }
        outcome.deleted_files = deleted_file_ids.len();

        {
            let mut stmt = tx.prepare_cached(UPSERT_INVENTORY_WITH_BLOOM_SQL)?;
            for item in upserts {
                let (bloom_slice, bloom_mtime, bloom_size) = match item.token_bloom.as_ref() {
                    Some(bytes) => (Some(bytes.as_slice()), Some(item.mtime), Some(item.size)),
                    None => (None, None, None),
                };
                stmt.execute(params![
                    &item.file_id,
                    &item.path,
                    item.language.as_str(),
                    item.mtime,
                    item.size,
                    item.inode,
                    item.dev,
                    bloom_slice,
                    bloom_mtime,
                    bloom_size,
                ])?;
            }
        }
        outcome.upserted_inventory = upserts.len();

        // 6. Revoke whole-repo cache authority so `has_finalized_repo_cache_for`
        // honestly downgrades to Focus whenever the tree changed.
        if has_semantic_changes {
            let removed = tx.execute(
                "DELETE FROM project_metadata
                 WHERE key IN ('indexed_pipeline_grade', 'last_index_time')",
                [],
            )?;
            outcome.repo_cache_revoked = removed > 0;
        }

        tx.commit()?;
        drop(conn);
        self.reader.invalidate_inventory_scan_cache();
        Ok(outcome)
    }
}
