//! Lexical binder — per-file lexical binding extraction.
//!
//! The LexicalBinder extracts binding definitions (parameters, locals, import aliases,
//! catch variables, fields) from tree-sitter ASTs via the adapter's `lexical_query()`.
//!
//! # Architecture
//!
//! - Runs the adapter's `lexical_query()` to find binding definition sites.
//! - Resolves scope containment for each binding (innermost enclosing scope).
//! - Optionally coalesces repeated same-scope sites when the language uses
//!   namespace identity rather than declaration identity.
//! - Creates one [`BindingUse`] per declaration/write site for dataflow.
//! - Does NOT scan standalone identifier references; that happens downstream.
//! - Resolves `function_id` from the innermost enclosing callable symbol.
//! - Does NOT resolve `symbol_id`; declaration-to-project-symbol identity is
//!   handled separately.
//!
//! # Invariants
//!
//! - Every `BindingDef` has a non-empty `scope_id` (resolved here) and `name`.
//! - Every `BindingUse` has `file_id`, `scope_id`, `name`, and `range`.
//! - `BindingUse::binding_id` may be `None` if unresolved (e.g. external reference).
//! - Bindings inside callable ranges carry that callable's `function_id`;
//!   file/type-level bindings retain `None`.

use crate::extraction_ctx::ExtractionCtx;
use crate::frontend::{Capture, LexicalBindingSpec};
use std::collections::HashMap;
use types::bindings::{BindingDef, BindingUse};
use types::ids::{BindingId, BindingUseId};
use types::{ScopeDef, SymbolDef};

use super::query_helpers::collect_captures;

/// Result of lexical binding extraction.
#[derive(Debug, Clone)]
pub struct LexicalBindingResult {
    /// All binding definitions found in the file.
    pub bindings: Vec<BindingDef>,
    /// All binding use sites found in the file.
    pub uses: Vec<BindingUse>,
}

/// Extracts lexical bindings (parameters, locals, import aliases, etc.)
/// from tree-sitter AST captures.
///
/// # Usage
///
/// ```ignore
/// let result = LexicalBinder::extract(
///     &adapter, &ts_lang, &root_node, source, file_id, file_path,
///     &scopes, &symbols,
/// )?;
/// ```
pub struct LexicalBinder;

impl LexicalBinder {
    /// Extract lexical binding definitions and declaration-as-use sites.
    ///
    /// Runs the adapter's `lexical_query()`, normalizes captures into
    /// `BindingDef` structs, resolves scope containment, and creates
    /// one `BindingUse` per captured binding site.
    /// Extract lexical binding definitions and declaration-as-use sites,
    /// optionally skipping captures strictly inside sorted, disjoint sibling
    /// callable body ranges (`skip_ranges`) while retaining all module-level,
    /// enclosing-ancestor, and target-unit bindings.
    pub(crate) fn extract(
        lexical_spec: &dyn LexicalBindingSpec,
        ctx: &ExtractionCtx<'_>,
        scopes: &[ScopeDef],
        symbols: &[SymbolDef],
        skip_ranges: Option<&[(u32, u32)]>,
    ) -> anyhow::Result<LexicalBindingResult> {
        let query_src = lexical_spec.lexical_query();
        if query_src.trim().is_empty() {
            return Ok(LexicalBindingResult {
                bindings: vec![],
                uses: vec![],
            });
        }

        // Collect raw captures
        let captures = collect_captures(
            ctx.ts_lang,
            query_src,
            ctx.root,
            ctx.source_bytes(),
            "lexical",
            None,
        )
        .map_err(|failure| {
            use crate::error::ExtractionFailure;
            let filled = ExtractionFailure {
                file_path: ctx.file_path.to_string_lossy().to_string(),
                language: ctx.language,
                ..failure
            };
            anyhow::Error::new(filled)
        })?;

        // Normalize each capture into a BindingDef, skipping captures inside
        // disjoint sibling callable bodies when running in LazyDataflow mode.
        let mut bindings: Vec<BindingDef> = Vec::new();
        let nctx = ctx.normalize_ctx();
        for (name, node) in captures {
            if let Some(ranges) = skip_ranges
                && !ranges.is_empty()
                && inside_disjoint_range(node.start_byte() as u32, node.end_byte() as u32, ranges)
            {
                continue;
            }
            let capture = Capture { name, node };
            match lexical_spec.normalize(nctx, capture) {
                Some(binding) => bindings.push(binding),
                None => {
                    // Non-fatal: captures that don't produce a binding are normal
                    // (e.g., optional_parameter without an identifier)
                }
            }
        }

        let lexical_scopes: Vec<_> = scopes
            .iter()
            .filter(|scope| lexical_spec.is_lexical_scope(scope.kind))
            .cloned()
            .collect();

        // Resolve initial scope containment for each binding.
        for binding in &mut bindings {
            binding.scope_id =
                crate::languages::shared::innermost_scope(&lexical_scopes, binding.range)
                    .unwrap_or(binding.scope_id);
            binding.function_id =
                crate::languages::shared::innermost_callable_at(symbols, binding.range.start_byte);
        }

        // Finalize namespace ownership in source order. Most adapters retain
        // the innermost scope; languages such as Ruby may reuse a source-earlier
        // ancestor binding from inside a block.
        bindings.sort_by_key(|binding| binding.range.start_byte);
        for index in 0..bindings.len() {
            let (preceding, current) = bindings.split_at_mut(index);
            let binding = &mut current[0];
            binding.scope_id = lexical_spec.binding_scope(binding, &lexical_scopes, preceding);
            binding.id = BindingId::generate(
                &ctx.file_id,
                &binding.scope_id,
                binding.kind.as_str(),
                &binding.name,
                binding.range.start_byte,
            );
        }

        // Some languages have namespace identity rather than declaration
        // identity. Preserve every declaration as a use/write event, but keep
        // one canonical BindingDef for each (scope, name).
        let mut canonical_ids = HashMap::new();
        if lexical_spec.coalesce_same_scope_bindings() {
            for binding in &bindings {
                canonical_ids
                    .entry((binding.scope_id, binding.name.clone()))
                    .or_insert(binding.id);
            }
        }

        // For each raw binding site, create a BindingUse at the same point.
        let mut uses: Vec<BindingUse> = Vec::new();
        for binding in &bindings {
            let binding_id = canonical_ids
                .get(&(binding.scope_id, binding.name.clone()))
                .copied()
                .unwrap_or(binding.id);
            let use_id = BindingUseId::generate(
                &ctx.file_id,
                Some(&binding_id),
                None::<&types::ids::ReferenceId>,
                &binding.name,
                binding.range.start_byte,
            );
            uses.push(BindingUse {
                id: use_id,
                file_id: ctx.file_id,
                scope_id: binding.scope_id,
                binding_id: Some(binding_id),
                reference_id: None,
                name: binding.name.clone(),
                range: binding.range,
            });
        }

        if lexical_spec.coalesce_same_scope_bindings() {
            bindings.retain(|binding| {
                canonical_ids
                    .get(&(binding.scope_id, binding.name.clone()))
                    .is_some_and(|id| *id == binding.id)
            });
        }

        Ok(LexicalBindingResult { bindings, uses })
    }
}

/// Binary-search check whether `[start, end]` is contained inside any sorted,
/// merged disjoint `(rs, re)` skip interval.
#[inline]
fn inside_disjoint_range(start: u32, end: u32, sorted_disjoint: &[(u32, u32)]) -> bool {
    let idx = sorted_disjoint.partition_point(|&(rs, _)| rs <= start);
    if idx == 0 {
        return false;
    }
    let (rs, re) = sorted_disjoint[idx - 1];
    start >= rs && end <= re
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use types::Language;
    use types::enums::BindingKind;
    use types::ids::{FileId, ScopeId};
    use types::{ScopeKind, TextRange};

    #[test]
    fn test_innermost_scope_finds_correct_scope() {
        let file_id = FileId::generate("test.ts");
        let outer = ScopeDef {
            id: ScopeId::generate(&file_id, None, "file", 0),
            file_id,
            kind: ScopeKind::File,
            name: "file".into(),
            scope_path: "file".into(),
            parent_id: None,
            range: TextRange {
                start_byte: 0,
                end_byte: 100,
                start_line: 1,
                start_column: 0,
                end_line: 10,
                end_column: 0,
            },
        };
        let inner = ScopeDef {
            id: ScopeId::generate(&file_id, Some(&outer.id), "function", 10),
            file_id,
            kind: ScopeKind::Function,
            name: "func".into(),
            scope_path: "func".into(),
            parent_id: Some(outer.id),
            range: TextRange {
                start_byte: 10,
                end_byte: 80,
                start_line: 2,
                start_column: 0,
                end_line: 8,
                end_column: 0,
            },
        };

        let scopes = vec![outer, inner.clone()];
        let target = TextRange {
            start_byte: 30,
            end_byte: 35,
            start_line: 3,
            start_column: 5,
            end_line: 3,
            end_column: 10,
        };
        let result = crate::languages::shared::innermost_scope(&scopes, target);
        assert_eq!(result, Some(inner.id));
    }

    #[cfg(feature = "typescript")]
    #[test]
    fn test_lexical_binder_extracts_ts_bindings() {
        use crate::frontend::ParserSpec;
        use crate::languages::typescript::TypeScriptFrontendSpec;
        use tree_sitter::Parser;

        let source =
            "function handler(req: any) {\n  const name = req.body.name;\n  return name;\n}";
        let file_id = FileId::generate("test.ts");
        let spec = TypeScriptFrontendSpec;
        let ts_lang = spec.tree_sitter_language();
        let lexical_spec: &dyn LexicalBindingSpec = &spec;

        let mut parser = Parser::new();
        parser.set_language(&ts_lang).unwrap();
        let tree = parser.parse(source.as_bytes(), None).unwrap();
        let root = tree.root_node();

        // Need scopes for scope resolution
        let scopes: Vec<ScopeDef> = vec![];
        let symbols: Vec<SymbolDef> = vec![];
        let file_path = PathBuf::from("test.ts");

        let ctx = ExtractionCtx {
            ts_lang: &ts_lang,
            root,
            source,
            file_id,
            file_path: &file_path,
            language: Language::TypeScript,
        };

        let result = LexicalBinder::extract(lexical_spec, &ctx, &scopes, &symbols, None).unwrap();

        assert!(!result.bindings.is_empty(), "Should have lexical bindings");
        // Should have at least 'req' (parameter) and 'name' (local)
        let param_names: Vec<_> = result
            .bindings
            .iter()
            .filter(|b| b.kind == BindingKind::Parameter)
            .map(|b| b.name.as_str())
            .collect();
        let local_names: Vec<_> = result
            .bindings
            .iter()
            .filter(|b| b.kind == BindingKind::Local)
            .map(|b| b.name.as_str())
            .collect();

        assert!(
            param_names.contains(&"req"),
            "Expected parameter 'req', got: {param_names:?}"
        );
        assert!(
            local_names.contains(&"name"),
            "Expected local 'name', got: {local_names:?}"
        );
    }
}
