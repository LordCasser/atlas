//! File inventory store — lightweight file discovery index (Tier 0 bootstrap)
//! and persisted 256-byte dual-mode `TokenBloom` pre-filter bitmaps (Tier 1).
//!
//! Populated by bounded Focus bootstrap/discovery with cheap stat() data.
//! Provides fast file lookup and zero-false-negative pre-filtering without
//! full extraction or an eager scan during `project(action="open")`.

use rusqlite::{TransactionBehavior, params};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use types::{Language, ids::FileId};

use super::{InventoryScanCache, Store};

/// Fixed size of a persisted `TokenBloom` bitmap in bytes (2048 bits).
pub const TOKEN_BLOOM_BYTES: usize = 256;

const UPSERT_INVENTORY_SQL: &str = "
INSERT INTO file_inventory
    (file_id, path, language, mtime, size, inode, dev, discovered_at)
VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, datetime('now'))
ON CONFLICT(file_id) DO UPDATE SET
    path = excluded.path,
    language = excluded.language,
    mtime = excluded.mtime,
    size = excluded.size,
    inode = excluded.inode,
    dev = excluded.dev,
    discovered_at = excluded.discovered_at,
    content_hash = CASE
        WHEN file_inventory.mtime = excluded.mtime AND file_inventory.size = excluded.size
            THEN file_inventory.content_hash
        ELSE NULL
    END,
    last_fingerprinted_at = CASE
        WHEN file_inventory.mtime = excluded.mtime AND file_inventory.size = excluded.size
            THEN file_inventory.last_fingerprinted_at
        ELSE NULL
    END,
    token_bloom = CASE
        WHEN file_inventory.bloom_mtime = excluded.mtime AND file_inventory.bloom_size = excluded.size
            THEN file_inventory.token_bloom
        ELSE NULL
    END,
    bloom_mtime = CASE
        WHEN file_inventory.bloom_mtime = excluded.mtime AND file_inventory.bloom_size = excluded.size
            THEN file_inventory.bloom_mtime
        ELSE NULL
    END,
    bloom_size = CASE
        WHEN file_inventory.bloom_mtime = excluded.mtime AND file_inventory.bloom_size = excluded.size
            THEN file_inventory.bloom_size
        ELSE NULL
    END
";

impl Store {
    /// Insert or update a single file in the inventory (cheap stat, no content hash).
    ///
    /// Preserves an existing `token_bloom` (and `content_hash`) when `(mtime, size)`
    /// are unchanged, and clears stale values when the file changed on disk.
    pub fn insert_file_inventory(&self, file: &DiscoveredFile) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            UPSERT_INVENTORY_SQL,
            params![
                &file.file_id,
                &file.path,
                file.language.as_str(),
                file.mtime,
                file.size,
                file.inode,
                file.dev,
            ],
        )?;
        drop(conn);
        self.reader.invalidate_inventory_scan_cache();
        Ok(())
    }

    /// Insert or update a batch of discovered files in a single IMMEDIATE transaction.
    ///
    /// Preserves fresh `token_bloom` values whose `(bloom_mtime, bloom_size)` still
    /// match `(mtime, size)`.
    pub fn insert_file_inventory_batch(&self, files: &[DiscoveredFile]) -> anyhow::Result<usize> {
        if files.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare_cached(UPSERT_INVENTORY_SQL)?;
            for file in files {
                stmt.execute(params![
                    &file.file_id,
                    &file.path,
                    file.language.as_str(),
                    file.mtime,
                    file.size,
                    file.inode,
                    file.dev,
                ])?;
            }
        }
        tx.commit()?;
        drop(conn);
        self.reader.invalidate_inventory_scan_cache();
        Ok(files.len())
    }

    /// Fetch the persisted 256-byte `token_bloom` blob for `file_id`, if any.
    pub fn find_file_inventory_token_bloom(
        &self,
        file_id: &FileId,
    ) -> anyhow::Result<Option<Vec<u8>>> {
        let conn = self.lock_read();
        let res = conn.query_row(
            "SELECT token_bloom FROM file_inventory WHERE file_id = ?1",
            params![file_id],
            |row| row.get::<_, Option<Vec<u8>>>(0),
        );
        match res {
            Ok(bloom) => Ok(bloom),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Persist a batch of computed 256-byte `TokenBloom` bitmaps in a single transaction.
    pub fn update_file_token_blooms_batch(
        &self,
        updates: &[TokenBloomUpdate],
    ) -> anyhow::Result<usize> {
        if updates.is_empty() {
            return Ok(0);
        }
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE file_inventory
                 SET token_bloom = ?1, bloom_mtime = ?2, bloom_size = ?3
                 WHERE file_id = ?4 AND mtime = ?2 AND size = ?3",
            )?;
            for item in updates {
                updated += stmt.execute(params![
                    item.bloom.as_slice(),
                    item.mtime,
                    item.size,
                    &item.file_id,
                ])?;
            }
        }
        tx.commit()?;
        drop(conn);
        if updated > 0 {
            self.reader.invalidate_inventory_scan_cache();
        }
        Ok(updated)
    }

    /// Return inventory files whose `token_bloom` is missing or stale relative to
    /// `(mtime, size)`, ordered by path and capped by `limit`.
    pub fn get_unbloomed_inventory_files(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<(FileId, String, i64, i64)>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, mtime, size
             FROM file_inventory
             WHERE token_bloom IS NULL
                OR bloom_mtime IS NULL
                OR bloom_size IS NULL
                OR bloom_mtime != mtime
                OR bloom_size != size
             ORDER BY path
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, FileId>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Return a fresh, generation-validated cached snapshot if one is already
    /// populated in memory, without triggering a full-table SQLite scan.
    pub fn try_get_cached_inventory_scan_snapshot(
        &self,
        max_rows: usize,
    ) -> Option<(Arc<Vec<FileInventoryScanRow>>, bool)> {
        if max_rows == 0 {
            return None;
        }
        let current_gen = self.reader.inventory_generation.load(Ordering::Acquire);
        let guard = self.reader.inventory_scan_cache.read().ok()?;
        let cached = guard.as_ref()?;
        if cached.generation == current_gen && cached.max_rows >= max_rows {
            Some((Arc::clone(&cached.rows), cached.complete))
        } else {
            None
        }
    }

    /// Return a generation-validated, path-sorted in-memory snapshot of all
    /// `file_inventory` scan rows (up to `max_rows`), eliminating repeated
    /// SQLite BLOB deserialization across whole-repository `TokenBloom` scans.
    ///
    /// The returned boolean is `true` iff the snapshot covers every row in
    /// `file_inventory` (`rows.len() < max_rows`). Any mutation to
    /// `file_inventory` atomically invalidates the cached snapshot.
    pub fn get_cached_inventory_scan_snapshot(
        &self,
        max_rows: usize,
    ) -> anyhow::Result<(Arc<Vec<FileInventoryScanRow>>, bool)> {
        if max_rows == 0 {
            return Ok((Arc::new(Vec::new()), false));
        }
        if let Some(hit) = self.try_get_cached_inventory_scan_snapshot(max_rows) {
            return Ok(hit);
        }
        let current_gen = self.reader.inventory_generation.load(Ordering::Acquire);

        let rows = self.list_file_inventory_for_scan_in_scope("", None, max_rows)?;
        let complete = rows.len() < max_rows;
        let rows_arc = Arc::new(rows);
        // Only cache if no concurrent mutation occurred while reading SQLite.
        let post_gen = self.reader.inventory_generation.load(Ordering::Acquire);
        if post_gen == current_gen
            && let Ok(mut guard) = self.reader.inventory_scan_cache.write()
        {
            *guard = Some(Arc::new(InventoryScanCache {
                generation: current_gen,
                max_rows,
                complete,
                rows: Arc::clone(&rows_arc),
            }));
            self.reader
                .inventory_scan_cache_present
                .store(true, Ordering::Release);
        }
        Ok((rows_arc, complete))
    }

    /// Normalize a scope and compute `(normalized, lower_bound, upper_bound)`
    /// for binary-searching a path-sorted [`FileInventoryScanRow`] slice.
    pub fn inventory_scope_bounds(scope: &str) -> Option<(String, String, String)> {
        let normalized = normalize_inventory_scope(scope);
        if normalized.is_empty() {
            return None;
        }
        let (lower, upper) = super::files::scope_child_bounds(&normalized);
        Some((normalized, lower, upper))
    }

    /// List inventory rows with persisted `TokenBloom` metadata for in-process scanning
    /// within a project-relative scope.
    pub fn list_file_inventory_for_scan_in_scope(
        &self,
        scope: &str,
        language: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<FileInventoryScanRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let normalized = normalize_inventory_scope(scope);
        let language = language.unwrap_or_default();
        let conn = self.lock_read();
        if normalized.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT file_id, path, language, mtime, size, token_bloom, bloom_mtime, bloom_size
                 FROM file_inventory
                 WHERE ?1 = '' OR language = ?1
                 ORDER BY path
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![language, limit as i64], row_to_scan_row)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        }
        let (lower, upper) = super::files::scope_child_bounds(&normalized);
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, mtime, size, token_bloom, bloom_mtime, bloom_size
             FROM file_inventory
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
               AND (?4 = '' OR language = ?4)
             ORDER BY path
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![normalized, lower, upper, language, limit as i64],
            row_to_scan_row,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Set the content_hash for a file in inventory.
    pub fn set_file_fingerprint(&self, file_id: &FileId, hash: &str) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE file_inventory SET content_hash = ?1, last_fingerprinted_at = datetime('now')
             WHERE file_id = ?2",
            params![hash, file_id],
        )?;
        Ok(())
    }

    /// Get files that need fingerprinting (no content_hash yet).
    /// Returns (file_id, path) pairs up to `limit`.
    pub fn get_unfingerprinted_files(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path FROM file_inventory WHERE content_hash IS NULL LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// Get files that have been fingerprinted (content_hash IS NOT NULL),
    /// ordered by path.
    pub fn get_fingerprinted_files(
        &self,
        limit: usize,
        offset: usize,
    ) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path FROM file_inventory WHERE content_hash IS NOT NULL ORDER BY path LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt
            .query_map(params![limit as i64, offset as i64], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
            })?
            .filter_map(|r| r.ok())
            .collect();
        Ok(rows)
    }

    /// Get the file_inventory row count.
    pub fn file_inventory_count(&self) -> anyhow::Result<usize> {
        let conn = self.lock_read();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM file_inventory", [], |r| r.get(0))?;
        Ok(count as usize)
    }

    /// Look up a file in inventory by project-relative path.
    pub fn find_file_inventory_by_path(
        &self,
        path: &str,
    ) -> anyhow::Result<Option<FileInventoryRow>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, mtime, size, inode, dev, content_hash
             FROM file_inventory WHERE path = ?1",
        )?;
        let result = stmt.query_row(params![path], row_to_file_inventory);
        match result {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Look up a file inventory row by FileId.
    pub fn find_file_inventory_by_id(
        &self,
        file_id: &FileId,
    ) -> anyhow::Result<Option<FileInventoryRow>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, mtime, size, inode, dev, content_hash
             FROM file_inventory WHERE file_id = ?1",
        )?;
        let result = stmt.query_row(params![file_id], row_to_file_inventory);
        match result {
            Ok(row) => Ok(Some(row)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Count inventory files under a user-facing scope.
    pub fn count_file_inventory_in_scope(&self, scope: &str) -> anyhow::Result<usize> {
        let normalized = normalize_inventory_scope(scope);
        let conn = self.lock_read();
        if normalized.is_empty() {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM file_inventory", [], |r| r.get(0))?;
            return Ok(count as usize);
        }
        let (lower, upper) = super::files::scope_child_bounds(&normalized);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM file_inventory
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            params![normalized, lower, upper],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// Return inventory file IDs under a scope, ordered by path and capped by `limit`.
    pub fn list_file_inventory_ids_in_scope(
        &self,
        scope: &str,
        limit: usize,
    ) -> anyhow::Result<Vec<FileId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let normalized = normalize_inventory_scope(scope);
        let conn = self.lock_read();
        if normalized.is_empty() {
            let mut stmt = conn.prepare(&format!(
                "SELECT file_id FROM file_inventory ORDER BY path LIMIT {limit}"
            ))?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        }
        let (lower, upper) = super::files::scope_child_bounds(&normalized);
        let mut stmt = conn.prepare(&format!(
            "SELECT file_id FROM file_inventory
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)
             ORDER BY path
             LIMIT {limit}"
        ))?;
        let rows = stmt.query_map(params![normalized, lower, upper], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Return inventory rows under a scope, ordered by path and capped by `limit`.
    pub fn list_file_inventory_rows_in_scope(
        &self,
        scope: &str,
        language: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<FileInventoryRow>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let normalized = normalize_inventory_scope(scope);
        let language = language.unwrap_or_default();
        let conn = self.lock_read();
        if normalized.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT file_id, path, language, mtime, size, inode, dev, content_hash
                 FROM file_inventory
                 WHERE ?1 = '' OR language = ?1
                 ORDER BY path LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![language, limit as i64], row_to_file_inventory)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        }
        let (lower, upper) = super::files::scope_child_bounds(&normalized);
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, mtime, size, inode, dev, content_hash
             FROM file_inventory
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
               AND (?4 = '' OR language = ?4)
             ORDER BY path
             LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![normalized, lower, upper, language, limit as i64],
            row_to_file_inventory,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Look up a file in inventory by FileId — returns just the path.
    pub fn find_file_inventory_path(&self, file_id: &FileId) -> anyhow::Result<Option<String>> {
        let conn = self.lock_read();
        let result = conn.query_row(
            "SELECT path FROM file_inventory WHERE file_id = ?1",
            params![file_id],
            |row| row.get(0),
        );
        match result {
            Ok(path) => Ok(Some(path)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

fn normalize_inventory_scope(scope: &str) -> String {
    let trimmed = scope
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.trim_end_matches('/').to_string()
    }
}

/// A project-relative source file discovered from cheap filesystem metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFile {
    pub file_id: FileId,
    pub path: String,
    pub language: Language,
    pub mtime: i64,
    pub size: i64,
    pub inode: i64,
    pub dev: i64,
}

/// Batch update payload for a file's persisted 256-byte `TokenBloom` bitmap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenBloomUpdate {
    pub file_id: FileId,
    pub mtime: i64,
    pub size: i64,
    pub bloom: [u8; TOKEN_BLOOM_BYTES],
}

/// A row from the `file_inventory` table.
#[derive(Debug, Clone)]
pub struct FileInventoryRow {
    pub file_id: Vec<u8>,
    pub path: String,
    pub language: String,
    pub mtime: i64,
    pub size: i64,
    pub inode: i64,
    pub dev: i64,
    pub content_hash: Option<String>,
}

/// Compact scan projection from `file_inventory` including `TokenBloom` state.
#[derive(Debug, Clone)]
pub struct FileInventoryScanRow {
    pub file_id: FileId,
    pub path: String,
    pub language: String,
    pub mtime: i64,
    pub size: i64,
    pub token_bloom: Option<[u8; TOKEN_BLOOM_BYTES]>,
    pub bloom_mtime: Option<i64>,
    pub bloom_size: Option<i64>,
}

impl FileInventoryScanRow {
    /// Returns `true` iff a 256-byte bitmap is present and matches `(mtime, size)`.
    pub fn has_fresh_bloom(&self) -> bool {
        self.token_bloom.is_some()
            && self.bloom_mtime == Some(self.mtime)
            && self.bloom_size == Some(self.size)
    }
}

fn row_to_file_inventory(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileInventoryRow> {
    Ok(FileInventoryRow {
        file_id: row.get(0)?,
        path: row.get(1)?,
        language: row.get(2)?,
        mtime: row.get(3)?,
        size: row.get(4)?,
        inode: row.get(5)?,
        dev: row.get(6)?,
        content_hash: row.get(7)?,
    })
}

fn row_to_scan_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileInventoryScanRow> {
    let raw_bloom: Option<Vec<u8>> = row.get(5)?;
    let token_bloom = raw_bloom.and_then(|bytes| bytes.try_into().ok());
    Ok(FileInventoryScanRow {
        file_id: row.get(0)?,
        path: row.get(1)?,
        language: row.get(2)?,
        mtime: row.get(3)?,
        size: row.get(4)?,
        token_bloom,
        bloom_mtime: row.get(6)?,
        bloom_size: row.get(7)?,
    })
}
