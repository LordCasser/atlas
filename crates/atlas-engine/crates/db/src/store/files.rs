//! File CRUD: insert, query, delete files and their associated data.

use std::collections::{HashMap, HashSet};

use rusqlite::{OptionalExtension, params};
use types::*;

use super::Store;
use crate::store_rows::row_to_file_info;

impl Store {
    /// Serialized diagnostic size for graph-cache admission before decoding.
    pub fn file_diagnostics_bytes(&self) -> anyhow::Result<usize> {
        let conn = self.lock_read();
        let bytes: i64 = conn.query_row(
            "SELECT COALESCE(SUM(length(CAST(d.diagnostics_json AS BLOB))), 0)
             FROM file_diagnostics d JOIN files f ON f.file_id = d.file_id
             WHERE d.content_hash = f.content_hash
               AND (d.dataflow_version IS NULL OR d.dataflow_version = ?1)",
            params![types::lazy::DATAFLOW_ANALYZER_VERSION],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(bytes).unwrap_or(usize::MAX))
    }

    /// Diagnostics produced by extraction of the current file contents.
    /// Empty does not establish complete semantic coverage.
    pub fn file_diagnostics(&self, file_id: &FileId) -> anyhow::Result<Vec<ExtractDiagnostic>> {
        let conn = self.lock_read();
        let json: Option<String> = conn.query_row(
            "SELECT d.diagnostics_json FROM file_diagnostics d JOIN files f ON f.file_id = d.file_id
             WHERE d.file_id = ?1 AND d.content_hash = f.content_hash
               AND (d.dataflow_version IS NULL OR d.dataflow_version = ?2)",
            params![file_id, types::lazy::DATAFLOW_ANALYZER_VERSION], |row| row.get(0),
        ).optional()?;
        match json {
            Some(json) => Ok(serde_json::from_str(&json)?),
            None => Ok(Vec::new()),
        }
    }

    /// Insert or update a file record.
    pub fn upsert_file(&self, file: &FileInfo) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            r#"INSERT OR REPLACE INTO files
               (file_id, path, language, content_hash, status, index_time)
               VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'))"#,
            params![
                file.file_id,
                file.path,
                file.language.as_str(),
                file.content_hash,
                file.status.as_str(),
            ],
        )?;
        Ok(())
    }

    /// Delete all data associated with a file (FOREIGN KEY CASCADE handles most).
    pub fn delete_file_data(&self, file_id: &FileId) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute("DELETE FROM files WHERE file_id = ?1", params![file_id])?;
        Ok(())
    }

    /// Delete all data for multiple files in a single transaction.
    ///
    /// Uses the store's `with_transaction` for RAII rollback — if any
    /// `DELETE` fails, the entire batch is rolled back automatically.
    ///
    /// Used before re-indexing modified files to ensure stale rows
    /// (symbols, references, dataflow, CFG, etc.) are removed atomically.
    pub fn delete_files_batch(&self, file_ids: &[FileId]) -> anyhow::Result<()> {
        self.with_transaction(|tx| {
            for file_id in file_ids {
                tx.execute("DELETE FROM files WHERE file_id = ?1", params![file_id])?;
            }
            Ok(())
        })
    }

    /// Get file info by ID.
    pub fn get_file(&self, file_id: &FileId) -> anyhow::Result<Option<FileInfo>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, content_hash, status
             FROM files WHERE file_id = ?1",
        )?;
        let mut rows = stmt.query_map(params![file_id], row_to_file_info)?;
        match rows.next() {
            Some(Ok(f)) => Ok(Some(f)),
            Some(Err(e)) => Err(e.into()),
            None => Ok(None),
        }
    }

    /// Fetch file records for a bounded set of `file_ids` in chunked `IN`
    /// queries, avoiding full-table `list_files()` scans during incremental
    /// graph refreshes.
    pub fn find_files_by_ids(
        &self,
        file_ids: &[FileId],
    ) -> anyhow::Result<HashMap<FileId, FileInfo>> {
        if file_ids.is_empty() {
            return Ok(HashMap::new());
        }
        const CHUNK_SIZE: usize = 400;
        let mut unique = HashSet::with_capacity(file_ids.len());
        let deduped: Vec<FileId> = file_ids
            .iter()
            .copied()
            .filter(|fid| unique.insert(*fid))
            .collect();

        let conn = self.lock_read();
        let mut result = HashMap::with_capacity(deduped.len());
        for chunk in deduped.chunks(CHUNK_SIZE) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "SELECT file_id, path, language, content_hash, status
                 FROM files WHERE file_id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows =
                stmt.query_map(rusqlite::params_from_iter(chunk.iter()), row_to_file_info)?;
            for row in rows {
                let info = row?;
                result.insert(info.file_id, info);
            }
        }
        Ok(result)
    }

    /// List all indexed files.
    pub fn list_files(&self) -> anyhow::Result<Vec<FileInfo>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, content_hash, status FROM files ORDER BY path",
        )?;
        let rows = stmt.query_map([], row_to_file_info)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// List indexed files under a scope with filtering and limiting in SQLite.
    pub fn list_files_in_scope(
        &self,
        scope: &str,
        language: Option<&str>,
        limit: usize,
    ) -> anyhow::Result<Vec<FileInfo>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let normalized = normalize_scope(scope);
        let language = language.unwrap_or_default();
        let conn = self.lock_read();
        if normalized.is_empty() {
            let mut stmt = conn.prepare(
                "SELECT file_id, path, language, content_hash, status
                 FROM files
                 WHERE ?1 = '' OR language = ?1
                 ORDER BY path LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![language, limit as i64], row_to_file_info)?;
            return rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        }
        let (lower, upper) = scope_child_bounds(&normalized);
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, content_hash, status
             FROM files
             WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
               AND (?4 = '' OR language = ?4)
             ORDER BY path LIMIT ?5",
        )?;
        let rows = stmt.query_map(
            params![normalized, lower, upper, language, limit as i64],
            row_to_file_info,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Return the dominant indexed language for the whole project.
    ///
    /// Ties return `None`; callers should not apply an arbitrary language boost
    /// when the project is evenly mixed.
    pub fn dominant_language(&self) -> anyhow::Result<Option<Language>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT language, COUNT(*) AS n
             FROM files
             GROUP BY language
             ORDER BY n DESC, language",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        dominant_language_from_counts(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Find files whose path starts with the given prefix.
    ///
    /// Uses a SQL `LIKE` query with the prefix escaped for LIKE special chars
    /// to avoid loading all files into memory for O(n) linear scans.
    pub fn find_files_by_path_prefix(&self, prefix: &str) -> anyhow::Result<Vec<FileInfo>> {
        let pattern = format!("{}%", escape_like(prefix));
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, content_hash, status
             FROM files WHERE path LIKE ?1 ESCAPE '\\' ORDER BY path",
        )?;
        let rows = stmt.query_map(rusqlite::params![pattern], row_to_file_info)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Count indexed files under a user-facing scope.
    ///
    /// Scope is a project-relative directory or file path. Directory scopes
    /// match descendants with `scope/%`; exact file scopes match `scope`.
    pub fn count_files_in_scope(&self, scope: &str) -> anyhow::Result<usize> {
        let normalized = normalize_scope(scope);
        if normalized.is_empty() {
            return self.count_files();
        }
        let (lower, upper) = scope_child_bounds(&normalized);
        let conn = self.lock_read();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM files
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            params![normalized, lower, upper],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    /// Return the dominant indexed language under a user-facing scope.
    ///
    /// Ties return `None` for the same reason as [`Store::dominant_language`].
    pub fn dominant_language_in_scope(&self, scope: &str) -> anyhow::Result<Option<Language>> {
        let normalized = normalize_scope(scope);
        if normalized.is_empty() {
            return self.dominant_language();
        }
        let (lower, upper) = scope_child_bounds(&normalized);
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT language, COUNT(*) AS n
             FROM files
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)
             GROUP BY language
             ORDER BY n DESC, language",
        )?;
        let rows = stmt.query_map(params![normalized, lower, upper], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        dominant_language_from_counts(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Return file IDs under a scope, ordered by path and capped by `limit`.
    pub fn list_file_ids_in_scope(&self, scope: &str, limit: usize) -> anyhow::Result<Vec<FileId>> {
        let normalized = normalize_scope(scope);
        if normalized.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let (lower, upper) = scope_child_bounds(&normalized);
        let conn = self.lock_read();
        let mut stmt = conn.prepare(&format!(
            "SELECT file_id FROM files
             WHERE path = ?1 OR (path >= ?2 AND path < ?3)
             ORDER BY path
             LIMIT {limit}"
        ))?;
        let rows = stmt.query_map(params![normalized, lower, upper], |row| row.get(0))?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Resolve a relative module path against a source file to find matching indexed files.
    ///
    /// For barrel re-export chain walking: given `src/barrel/index.ts` and `./lib`,
    /// resolves to files matching `src/barrel/lib%` (handles `lib.ts`, `lib/index.ts`, etc.).
    /// Handles `../` parent directory traversal.
    pub fn resolve_relative_module(
        &self,
        source_file_id: &FileId,
        relative_module: &str,
    ) -> anyhow::Result<Vec<FileInfo>> {
        // Get source file path
        let source_path: String = self.lock_read().query_row(
            "SELECT path FROM files WHERE file_id = ?1",
            rusqlite::params![source_file_id],
            |row| row.get(0),
        )?;

        // Extract directory from source path
        let source_dir = std::path::Path::new(&source_path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        // Resolve relative path against source directory
        let resolved = normalize_joined_project_path(&source_dir, relative_module);

        // Normalize and build LIKE pattern (handles extension variations:
        // "lib" → matches "lib.ts", "lib/index.ts", "lib.js", etc.)
        let pattern = format!("{}%", escape_like(&resolved));

        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT file_id, path, language, content_hash, status
             FROM files WHERE path LIKE ?1 ESCAPE '\\'",
        )?;
        let rows = stmt.query_map(rusqlite::params![pattern], row_to_file_info)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

impl Store {
    /// Resolve a literal C/C++ include. Quotes search the importing directory
    /// first; both forms then use the explicit ordered include path. Header
    /// prefixes/suffixes and other directories are not substitutes.
    pub fn resolve_include_file(
        &self,
        import: &ImportDef,
        include_paths: &[String],
    ) -> anyhow::Result<Option<FileInfo>> {
        use std::path::{Component, Path, PathBuf};
        let Some(source) = self.get_file(&import.file_id)? else {
            return Ok(None);
        };
        let module = import
            .module
            .strip_prefix('<')
            .and_then(|s| s.strip_suffix('>'))
            .unwrap_or(&import.module);
        if module.is_empty() || Path::new(module).is_absolute() || module.contains('\\') {
            return Ok(None);
        }
        let mut search = Vec::new();
        if import.is_relative {
            search.push(
                Path::new(&source.path)
                    .parent()
                    .unwrap_or(Path::new(""))
                    .to_path_buf(),
            );
        }
        search.extend(include_paths.iter().map(PathBuf::from));
        for directory in search {
            let mut candidate = PathBuf::new();
            let mut valid = true;
            for component in directory.join(module).components() {
                match component {
                    Component::Normal(part) => candidate.push(part),
                    Component::CurDir => {}
                    Component::ParentDir if candidate.pop() => {}
                    _ => {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }
            let path = candidate.to_string_lossy().replace('\\', "/");
            let result = self.lock_read().query_row(
                "SELECT file_id, path, language, content_hash, status FROM files WHERE path = ?1",
                params![path], row_to_file_info,
            ).optional()?;
            if result.is_some() {
                return Ok(result);
            }
        }
        Ok(None)
    }
}

fn normalize_joined_project_path(source_dir: &str, relative_module: &str) -> String {
    use std::path::{Component, Path, PathBuf};

    let relative_module = relative_module.replace('\\', "/");
    let joined = Path::new(source_dir).join(relative_module.trim_start_matches('/'));
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
            Component::RootDir | Component::Prefix(_) => {}
        }
    }
    normalized.to_string_lossy().replace('\\', "/")
}

/// Normalize a scope path for database lookups.  `"."` (project root)
/// normalizes to `""` so we count all files.
pub(crate) fn normalize_scope(scope: &str) -> String {
    let s = scope.trim();
    if s == "." {
        return String::new();
    }
    s.trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .replace('\\', "/")
}

pub(crate) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

pub(crate) fn scope_child_bounds(scope: &str) -> (String, String) {
    let lower = format!("{scope}/");
    let mut upper = lower.clone();
    upper.push(char::MAX);
    (lower, upper)
}

fn dominant_language_from_counts(rows: Vec<(String, i64)>) -> anyhow::Result<Option<Language>> {
    let Some((lang, top_count)) = rows.first() else {
        return Ok(None);
    };
    if rows.get(1).is_some_and(|(_, count)| count == top_count) {
        return Ok(None);
    }
    Ok(Language::from_str(lang))
}

#[cfg(test)]
mod tests {
    use super::normalize_joined_project_path;

    #[test]
    fn relative_module_path_is_normalized_lexically() {
        assert_eq!(
            normalize_joined_project_path("src", "./lib/helper"),
            "src/lib/helper"
        );
        assert_eq!(
            normalize_joined_project_path("src/barrel", "../lib/helper"),
            "src/lib/helper"
        );
        assert_eq!(
            normalize_joined_project_path("src", "../../../include/api"),
            "include/api"
        );
    }
}
