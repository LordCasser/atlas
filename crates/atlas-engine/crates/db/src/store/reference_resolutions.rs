//! Reference resolutions store — scoped reference resolution for focus closures.
//!
//! The `reference_resolutions` table records resolution results for references
//! within focus closures. Entries start as staged (is_visible=0) and are
//! atomically promoted to visible when the closure's resolution phase completes.

use std::collections::HashSet;

use super::Store;
use rusqlite::params;
use types::TextRange;
use types::enums::{Provenance, ReferenceKind, SymbolKind};
use types::ids::{FileId, ReferenceId, SymbolId};

/// A row from the reference_resolutions table.
#[derive(Debug, Clone)]
pub struct ReferenceResolution {
    pub id: i64,
    pub reference_id: Vec<u8>,
    pub closure_id: String,
    pub generation: i64,
    pub resolution_scope: String,
    pub target_symbol_id: Option<Vec<u8>>,
    pub coverage_tier: String,
    pub semantic_confidence: String,
    pub resolution_strategy: String,
    pub provenance: Option<String>,
    pub is_visible: bool,
    pub created_at: String,
}

/// Lightweight row for focus graph building — only the fields needed
/// to construct edges from reference_resolutions.
#[derive(Debug, Clone)]
pub struct ClosureResolution {
    pub reference_id: Vec<u8>,
    pub target_symbol_id: Vec<u8>,
    pub coverage_tier: String,
    pub semantic_confidence: String,
    pub resolution_strategy: String,
    pub resolution_scope: String,
    pub provenance: Option<String>,
}

/// Pre-joined edge input row returned in a single SQL query for
/// [`FocusGraphBuilder::build_for_closure`], eliminating per-resolution
/// lookups against `references`, `symbols`, and `symbol_edges`.
#[derive(Debug, Clone)]
pub struct ClosureEdgeInput {
    pub reference_id: ReferenceId,
    pub source_symbol: Option<SymbolId>,
    pub reference_kind: ReferenceKind,
    pub reference_range: TextRange,
    pub target_symbol_id: SymbolId,
    pub target_symbol_kind: SymbolKind,
    pub coverage_tier: String,
    pub semantic_confidence: String,
    pub resolution_strategy: String,
    pub resolution_scope: String,
    pub provenance: Option<String>,
    pub existing_edge_provenance: Option<Provenance>,
    pub existing_edge_confidence: Option<f32>,
}

impl Store {
    /// Insert a staged reference resolution (is_visible = 0).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_reference_resolution(
        &self,
        reference_id: &[u8],
        closure_id: &str,
        generation: i64,
        resolution_scope: &str,
        target_symbol_id: Option<&[u8]>,
        coverage_tier: &str,
        semantic_confidence: &str,
        resolution_strategy: &str,
        provenance: Option<&str>,
    ) -> anyhow::Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO reference_resolutions
                (reference_id, closure_id, generation, resolution_scope,
                 target_symbol_id, coverage_tier, semantic_confidence,
                 resolution_strategy, provenance, is_visible)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
            params![
                reference_id,
                closure_id,
                generation,
                resolution_scope,
                target_symbol_id,
                coverage_tier,
                semantic_confidence,
                resolution_strategy,
                provenance,
            ],
        )?;
        Ok(())
    }

    /// Batch-insert staged reference resolutions in a single transaction.
    ///
    /// Parameters: `(closure_id, generation, reference_id_bytes, resolution_scope,
    /// target_symbol_id_bytes, coverage_tier, semantic_confidence, resolution_strategy,
    /// provenance)`
    ///
    /// All rows are inserted with `is_visible = 0` (staged). Call
    /// [`make_resolutions_visible`] to promote them to visible atomically.
    #[allow(clippy::type_complexity)]
    pub fn batch_insert_reference_resolutions(
        &self,
        resolutions: &[(
            String,
            i64,
            Vec<u8>,
            String,
            Option<Vec<u8>>,
            String,
            String,
            String,
            Option<String>,
        )],
    ) -> anyhow::Result<usize> {
        if resolutions.is_empty() {
            return Ok(0);
        }
        self.with_transaction(|tx| {
            let mut stmt = tx.prepare(
                "INSERT INTO reference_resolutions
                    (closure_id, generation, reference_id, resolution_scope,
                     target_symbol_id, coverage_tier, semantic_confidence,
                     resolution_strategy, provenance, is_visible)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)",
            )?;
            for (
                closure_id,
                generation,
                ref_id_bytes,
                scope,
                target_bytes,
                tier,
                confidence,
                strategy,
                provenance,
            ) in resolutions.iter()
            {
                stmt.execute(rusqlite::params![
                    closure_id,
                    generation,
                    ref_id_bytes,
                    scope,
                    target_bytes,
                    tier,
                    confidence,
                    strategy,
                    provenance,
                ])?;
            }
            let count = resolutions.len();
            Ok(count)
        })
    }

    /// Count all reference_resolutions for a closure+generation (including staged).
    /// Used for test verification.
    pub fn count_reference_resolutions(
        &self,
        closure_id: &str,
        generation: i64,
    ) -> anyhow::Result<i64> {
        let conn = self.lock_read();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM reference_resolutions WHERE closure_id = ?1 AND generation = ?2",
            rusqlite::params![closure_id, generation],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    /// Make all staged resolutions for a closure+generation visible.
    /// Returns the number of rows updated.
    pub fn make_resolutions_visible(
        &self,
        closure_id: &str,
        generation: i64,
    ) -> anyhow::Result<usize> {
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE reference_resolutions
                SET is_visible = 1
             WHERE closure_id = ?1 AND generation = ?2 AND is_visible = 0",
            params![closure_id, generation],
        )?;
        Ok(updated)
    }

    /// Make all staged reference resolutions for a closure visible.
    ///
    /// Closure builds can resolve seed and expansion files across multiple
    /// generations.  Commit needs the complete closure-scoped resolution set,
    /// not only the final generation, for graph edge construction.
    pub fn make_all_staged_resolutions_visible(&self, closure_id: &str) -> anyhow::Result<usize> {
        let conn = self.lock();
        let updated = conn.execute(
            "UPDATE reference_resolutions
                SET is_visible = 1
             WHERE closure_id = ?1 AND is_visible = 0",
            params![closure_id],
        )?;
        Ok(updated)
    }

    /// Get all visible resolutions for a specific reference within a closure.
    pub fn get_visible_resolution(
        &self,
        reference_id: &[u8],
        closure_id: &str,
    ) -> anyhow::Result<Vec<ReferenceResolution>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT id, reference_id, closure_id, generation, resolution_scope,
                    target_symbol_id, coverage_tier, semantic_confidence,
                    resolution_strategy, provenance, is_visible, created_at
             FROM reference_resolutions
             WHERE reference_id = ?1 AND closure_id = ?2 AND is_visible = 1",
        )?;
        let rows = stmt.query_map(
            params![reference_id, closure_id],
            row_to_reference_resolution,
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Get ALL visible resolutions for a closure (every reference with a target).
    ///
    /// Returns only rows where `is_visible = 1` AND `target_symbol_id IS NOT NULL`.
    /// Used by [`FocusGraphBuilder`] to construct edges from closure resolutions.
    pub fn get_visible_resolutions_for_closure(
        &self,
        closure_id: &str,
    ) -> anyhow::Result<Vec<ClosureResolution>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "WITH latest AS (
                 SELECT reference_id, MAX(id) AS id
                 FROM reference_resolutions
                 WHERE closure_id = ?1
                   AND is_visible = 1
                   AND target_symbol_id IS NOT NULL
                 GROUP BY reference_id
             )
             SELECT current.reference_id, current.target_symbol_id,
                    current.coverage_tier, current.semantic_confidence,
                    current.resolution_strategy, current.resolution_scope,
                    current.provenance
             FROM latest
             JOIN reference_resolutions current ON current.id = latest.id",
        )?;
        let rows = stmt.query_map(params![closure_id], |row| {
            Ok(ClosureResolution {
                reference_id: row.get(0)?,
                target_symbol_id: row.get(1)?,
                coverage_tier: row.get(2)?,
                semantic_confidence: row.get(3)?,
                resolution_strategy: row.get(4)?,
                resolution_scope: row.get(5)?,
                provenance: row.get::<_, Option<String>>(6)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Set-based single-SQL JOIN returning all visible closure resolution rows
    /// pre-joined with `references`, target `symbols`, and any existing
    /// canonical `symbol_edges` row matching `(source, target, derived_kind)`.
    ///
    /// Eliminates the 3N per-resolution round-trips previously performed by
    /// `FocusGraphBuilder::build_for_closure`.
    pub fn get_visible_closure_edge_inputs(
        &self,
        closure_id: &str,
    ) -> anyhow::Result<Vec<ClosureEdgeInput>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            r#"WITH latest AS (
                 SELECT reference_id, MAX(id) AS id
                 FROM reference_resolutions
                 WHERE closure_id = ?1
                   AND is_visible = 1
                   AND target_symbol_id IS NOT NULL
                 GROUP BY reference_id
             ),
             joined AS (
                 SELECT current.reference_id,
                        r.source_symbol,
                        r.kind AS ref_kind,
                        r.range_start_byte, r.range_end_byte,
                        r.range_start_line, r.range_start_column,
                        r.range_end_line, r.range_end_column,
                        current.target_symbol_id,
                        target.kind AS target_kind,
                        current.coverage_tier,
                        current.semantic_confidence,
                        current.resolution_strategy,
                        current.resolution_scope,
                        current.provenance,
                        CASE
                            WHEN r.kind = 'call' THEN
                                CASE target.kind
                                    WHEN 'class' THEN 'instantiates'
                                    WHEN 'struct' THEN 'instantiates'
                                    WHEN 'interface' THEN 'implements'
                                    WHEN 'trait' THEN 'implements'
                                    WHEN 'function' THEN 'calls'
                                    WHEN 'method' THEN 'calls'
                                    WHEN 'constructor' THEN 'calls'
                                    ELSE NULL
                                END
                            WHEN r.kind = 'inheritance' THEN 'extends'
                            WHEN r.kind = 'implementation' THEN 'implements'
                            ELSE 'references'
                        END AS derived_edge_kind
                 FROM latest
                 JOIN reference_resolutions current ON current.id = latest.id
                 JOIN "references" r ON r.reference_id = current.reference_id
                 JOIN symbols target ON target.symbol_id = current.target_symbol_id
             ),
             matched_edge AS (
                 SELECT j.*,
                        (SELECT se.edge_id
                         FROM symbol_edges se
                         WHERE j.source_symbol IS NOT NULL
                           AND j.derived_edge_kind IS NOT NULL
                           AND se.source = j.source_symbol
                           AND se.target = j.target_symbol_id
                           AND se.kind = j.derived_edge_kind
                         LIMIT 1) AS existing_edge_id
                 FROM joined j
             )
             SELECT m.reference_id,
                    m.source_symbol,
                    m.ref_kind,
                    m.range_start_byte, m.range_end_byte,
                    m.range_start_line, m.range_start_column,
                    m.range_end_line, m.range_end_column,
                    m.target_symbol_id,
                    m.target_kind,
                    m.coverage_tier,
                    m.semantic_confidence,
                    m.resolution_strategy,
                    m.resolution_scope,
                    m.provenance,
                    se.provenance,
                    se.confidence
             FROM matched_edge m
             LEFT JOIN symbol_edges se ON se.edge_id = m.existing_edge_id"#,
        )?;
        let rows = stmt.query_map(params![closure_id], |row| {
            let ref_kind_str: String = row.get(2)?;
            let target_kind_str: String = row.get(10)?;
            let existing_prov_str: Option<String> = row.get(16)?;
            let existing_conf: Option<f64> = row.get(17)?;
            Ok(ClosureEdgeInput {
                reference_id: row.get(0)?,
                source_symbol: row.get(1)?,
                reference_kind: ReferenceKind::from_str(&ref_kind_str)
                    .unwrap_or(ReferenceKind::Usage),
                reference_range: TextRange {
                    start_byte: row.get(3)?,
                    end_byte: row.get(4)?,
                    start_line: row.get(5)?,
                    start_column: row.get(6)?,
                    end_line: row.get(7)?,
                    end_column: row.get(8)?,
                },
                target_symbol_id: row.get(9)?,
                target_symbol_kind: SymbolKind::from_str(&target_kind_str)
                    .unwrap_or(SymbolKind::Variable),
                coverage_tier: row.get(11)?,
                semantic_confidence: row.get(12)?,
                resolution_strategy: row.get(13)?,
                resolution_scope: row.get(14)?,
                provenance: row.get(15)?,
                existing_edge_provenance: existing_prov_str.and_then(|p| Provenance::from_str(&p)),
                existing_edge_confidence: existing_conf.map(|c| c as f32),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Batched set-based counterpart to per-symbol target lookup during focus
    /// expansion (`expand_callgraph` outgoing & `expand_types`).
    ///
    /// Joins `reference_resolutions`, `"references"`, and `symbols` directly to
    /// return distinct `(target_symbol_id, target_file_id, target_kind)` tuples
    /// across all `source_symbol_ids` and `reference_kinds`, reading both
    /// staged and visible rows.
    pub fn get_resolved_targets_for_symbols_in_closure(
        &self,
        closure_id: &str,
        source_symbol_ids: &[SymbolId],
        reference_kinds: &[ReferenceKind],
    ) -> anyhow::Result<Vec<(SymbolId, FileId, SymbolKind)>> {
        if source_symbol_ids.is_empty() || reference_kinds.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK_SIZE: usize = 400;
        let conn = self.lock_read();
        let kind_strs: Vec<String> = reference_kinds
            .iter()
            .map(|k| k.as_str().to_string())
            .collect();
        let kind_placeholders = vec!["?"; kind_strs.len()].join(",");
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for chunk in source_symbol_ids.chunks(CHUNK_SIZE) {
            let sym_placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                r#"SELECT DISTINCT target.symbol_id, target.file_id, target.kind
                   FROM reference_resolutions rr
                   JOIN "references" r ON rr.reference_id = r.reference_id
                   JOIN symbols target ON rr.target_symbol_id = target.symbol_id
                   WHERE rr.closure_id = ?
                     AND r.source_symbol IN ({sym_placeholders})
                     AND r.kind IN ({kind_placeholders})
                     AND rr.target_symbol_id IS NOT NULL"#
            );
            let mut params: Vec<&dyn rusqlite::types::ToSql> =
                Vec::with_capacity(1 + chunk.len() + kind_strs.len());
            params.push(&closure_id as &dyn rusqlite::types::ToSql);
            for sym_id in chunk {
                params.push(sym_id as &dyn rusqlite::types::ToSql);
            }
            for kind_str in &kind_strs {
                params.push(kind_str as &dyn rusqlite::types::ToSql);
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params.as_slice(), |row| {
                let sym_id: SymbolId = row.get(0)?;
                let file_id: FileId = row.get(1)?;
                let kind_str: String = row.get(2)?;
                Ok((
                    sym_id,
                    file_id,
                    SymbolKind::from_str(&kind_str).unwrap_or(SymbolKind::Variable),
                ))
            })?;
            for row in rows {
                let (sym_id, file_id, kind) = row?;
                if seen.insert(sym_id) {
                    out.push((sym_id, file_id, kind));
                }
            }
        }
        Ok(out)
    }

    /// Batched set-based counterpart to per-symbol incoming caller lookup during
    /// focus expansion (`expand_callgraph` incoming).
    ///
    /// Returns distinct `(source_symbol_id, source_file_id)` pairs across all
    /// `target_symbol_ids`, reading both staged and visible rows.
    pub fn get_callers_for_symbols_in_closure(
        &self,
        closure_id: &str,
        target_symbol_ids: &[SymbolId],
        reference_kind: ReferenceKind,
    ) -> anyhow::Result<Vec<(SymbolId, FileId)>> {
        if target_symbol_ids.is_empty() {
            return Ok(Vec::new());
        }
        const CHUNK_SIZE: usize = 400;
        let conn = self.lock_read();
        let kind_str = reference_kind.as_str();
        let mut seen = HashSet::new();
        let mut out = Vec::new();

        for chunk in target_symbol_ids.chunks(CHUNK_SIZE) {
            let sym_placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                r#"SELECT DISTINCT src.symbol_id, src.file_id
                   FROM reference_resolutions rr
                   JOIN "references" r ON rr.reference_id = r.reference_id
                   JOIN symbols src ON r.source_symbol = src.symbol_id
                   WHERE rr.closure_id = ?
                     AND rr.target_symbol_id IN ({sym_placeholders})
                     AND r.kind = ?
                     AND r.source_symbol IS NOT NULL"#
            );
            let mut params: Vec<&dyn rusqlite::types::ToSql> = Vec::with_capacity(2 + chunk.len());
            params.push(&closure_id as &dyn rusqlite::types::ToSql);
            for sym_id in chunk {
                params.push(sym_id as &dyn rusqlite::types::ToSql);
            }
            params.push(&kind_str as &dyn rusqlite::types::ToSql);
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params.as_slice(), |row| {
                Ok((row.get::<_, SymbolId>(0)?, row.get::<_, FileId>(1)?))
            })?;
            for row in rows {
                let (sym_id, file_id) = row?;
                if seen.insert(sym_id) {
                    out.push((sym_id, file_id));
                }
            }
        }
        Ok(out)
    }

    /// Get resolution counts grouped by resolution strategy for a closure.
    pub fn get_resolution_counts(&self, closure_id: &str) -> anyhow::Result<Vec<(String, i64)>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT resolution_strategy, COUNT(*) FROM reference_resolutions
             WHERE closure_id = ?1 AND is_visible = 1
             GROUP BY resolution_strategy",
        )?;
        let rows = stmt.query_map(params![closure_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Get resolved target symbol IDs for references of a specific kind
    /// made by a source symbol within a closure.
    ///
    /// Queries ALL rows (staged or visible) so that incremental resolution
    /// results are readable during the fixed-point expansion loop.
    pub fn get_resolved_targets_for_symbol_in_closure(
        &self,
        closure_id: &str,
        source_symbol_id: &[u8],
        reference_kind: &str,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT rr.target_symbol_id
             FROM reference_resolutions rr
             JOIN \"references\" r ON rr.reference_id = r.reference_id
             WHERE rr.closure_id = ?1 AND r.source_symbol = ?2 AND r.kind = ?3
               AND rr.target_symbol_id IS NOT NULL",
        )?;
        let rows = stmt.query_map(
            params![closure_id, source_symbol_id, reference_kind],
            |row| row.get(0),
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Get source symbols that call a given target symbol within a closure.
    ///
    /// Queries ALL rows (staged or visible) so that incremental resolution
    /// results are readable during the fixed-point expansion loop.
    pub fn get_callers_for_symbol_in_closure(
        &self,
        closure_id: &str,
        target_symbol_id: &[u8],
        reference_kind: &str,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT r.source_symbol
             FROM reference_resolutions rr
             JOIN \"references\" r ON rr.reference_id = r.reference_id
             WHERE rr.closure_id = ?1 AND rr.target_symbol_id = ?2 AND r.kind = ?3
               AND r.source_symbol IS NOT NULL",
        )?;
        let rows = stmt.query_map(
            params![closure_id, target_symbol_id, reference_kind],
            |row| row.get(0),
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Get source symbols that call any target defined in a file within a
    /// closure. This is the batched counterpart to per-symbol incoming graph
    /// expansion and reads staged rows during fixed-point planning.
    pub fn get_callers_for_target_file_in_closure(
        &self,
        closure_id: &str,
        target_file_id: &FileId,
        reference_kind: ReferenceKind,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let conn = self.lock_read();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT r.source_symbol
             FROM reference_resolutions rr
             JOIN \"references\" r ON rr.reference_id = r.reference_id
             JOIN symbols target ON rr.target_symbol_id = target.symbol_id
             WHERE rr.closure_id = ?1
               AND target.file_id = ?2
               AND r.kind = ?3
               AND r.source_symbol IS NOT NULL",
        )?;
        let rows = stmt.query_map(
            params![closure_id, target_file_id, reference_kind.as_str()],
            |row| row.get(0),
        )?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// Get resolved target symbol IDs for type-kind references from a file
    /// within a closure scope.
    ///
    /// Joins `reference_resolutions` with `references` to find references
    /// of the given kinds (`Usage`, `Inheritance`, `Implementation`) that
    /// belong to `file_id` and have been resolved within `closure_id`.
    ///
    /// Queries ALL rows (staged or visible) so that pre-computed TypeGraph
    /// expansion works before `make_resolutions_visible` is called.
    ///
    /// Returns a vector of `(target_symbol_id_blob, reference_kind_str)` pairs.
    pub fn get_resolved_targets_for_file_and_kinds_in_closure(
        &self,
        closure_id: &str,
        file_id: &FileId,
        kinds: &[ReferenceKind],
    ) -> anyhow::Result<Vec<(Vec<u8>, String)>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock_read();
        let placeholders: Vec<String> = kinds.iter().map(|_| "?".to_string()).collect();
        let sql = format!(
            "SELECT rr.target_symbol_id, r.kind
             FROM reference_resolutions rr
             JOIN \"references\" r ON rr.reference_id = r.reference_id
             WHERE rr.closure_id = ?1 AND r.file_id = ?2
               AND r.kind IN ({})
               AND rr.target_symbol_id IS NOT NULL",
            placeholders.join(",")
        );
        let kind_strs: Vec<String> = kinds.iter().map(|k| k.as_str().to_string()).collect();
        let mut params: Vec<&dyn rusqlite::types::ToSql> = Vec::with_capacity(2 + kinds.len());
        params.push(&closure_id as &dyn rusqlite::types::ToSql);
        params.push(file_id as &dyn rusqlite::types::ToSql);
        for k in &kind_strs {
            params.push(k as &dyn rusqlite::types::ToSql);
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }
}

// ── Row mapping ─────────────────────────────────────────────────────────────

fn row_to_reference_resolution(row: &rusqlite::Row<'_>) -> rusqlite::Result<ReferenceResolution> {
    Ok(ReferenceResolution {
        id: row.get(0)?,
        reference_id: row.get(1)?,
        closure_id: row.get(2)?,
        generation: row.get(3)?,
        resolution_scope: row.get(4)?,
        target_symbol_id: row.get(5)?,
        coverage_tier: row.get(6)?,
        semantic_confidence: row.get(7)?,
        resolution_strategy: row.get(8)?,
        provenance: row.get(9)?,
        is_visible: row.get::<_, i64>(10)? != 0,
        created_at: row.get(11)?,
    })
}
