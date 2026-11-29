//! Call graph handlers: fixed one-hop callers/callees and bounded BFS expansion.

use std::collections::{HashMap, HashSet};

use atlas_engine::{EdgeKind, InvestigationFocus, NodeIx, SymbolId};
use serde_json::{Value, json};

use super::{
    not_found_resolution_qname, parse_edge_kind, parse_symbol_arg,
    resolution_to_symbol_ids_and_meta, symbol_input_qname,
};
use crate::tools::analysis_envelope::AnalysisEnvelope;
use crate::tools::symbol_selector::SymbolResolutionPolicy;
use crate::tools::{ToolRouter, bounded_usize_arg, get_str};

/// Check whether an edge kind is allowed by a configurable filter.
/// An empty `allowed` slice means *all* edge kinds are allowed.
fn is_allowed_edge(kind: &EdgeKind, allowed: &[EdgeKind]) -> bool {
    if allowed.is_empty() {
        return true; // wildcard / all edges
    }
    allowed.contains(kind)
}

/// Default edge kinds for call-graph traversal (call relationships).
const DEFAULT_CALL_EDGES: &[EdgeKind] = &[
    EdgeKind::Calls,
    EdgeKind::Instantiates,
    EdgeKind::Implements,
];

/// Parse the `edge_kinds` argument for call-graph tools.
/// Returns the list of allowed edge kinds; an empty vec means "all edges" (wildcard).
fn resolve_call_edge_kinds(args: &serde_json::Value) -> Result<Vec<EdgeKind>, String> {
    let raw = match args.get("edge_kinds") {
        None | Some(serde_json::Value::Null) => return Ok(DEFAULT_CALL_EDGES.to_vec()),
        Some(v) => v,
    };
    let arr = raw
        .as_array()
        .ok_or_else(|| "edge_kinds must be an array of strings".to_string())?;
    if arr.is_empty() {
        return Ok(vec![]); // all edge kinds
    }
    if arr.len() == 1 && arr[0].as_str() == Some("*") {
        return Ok(vec![]); // wildcard → all edge kinds
    }
    let mut kinds = Vec::with_capacity(arr.len());
    for v in arr {
        let s = v.as_str().unwrap_or("");
        if s == "*" {
            return Err("'*' must be the only value in edge_kinds".to_string());
        }
        kinds.push(parse_edge_kind(s)?);
    }
    Ok(kinds)
}

enum PendingCallNeighbor {
    Graph(NodeIx),
    Store(SymbolId),
}

impl ToolRouter {
    /// Render a deduplicated sequence of 1-hop call neighbors (from `GraphSnapshot`
    /// and/or SQLite `symbol_edges` / `candidate_edges`) using O(1) batched
    /// `Store::find_symbols_by_ids` queries instead of per-neighbor N+1 lookups.
    ///
    /// Returns `(total_resolved_count, rendered_nodes_up_to_limit)` preserving
    /// exact insertion order.
    fn render_batched_call_neighbors(
        &self,
        snap: Option<&atlas_engine::GraphSnapshot>,
        pending: Vec<PendingCallNeighbor>,
        limit: usize,
    ) -> (usize, Vec<serde_json::Value>) {
        if pending.is_empty() {
            return (0, Vec::new());
        }
        let project = self.project();

        let store_ids: Vec<SymbolId> = pending
            .iter()
            .filter_map(|item| match item {
                PendingCallNeighbor::Store(id) => Some(*id),
                PendingCallNeighbor::Graph(_) => None,
            })
            .collect();
        let store_symbols: HashMap<SymbolId, atlas_engine::SymbolDef> = if store_ids.is_empty() {
            HashMap::new()
        } else {
            project
                .store
                .find_symbols_by_ids(&store_ids)
                .unwrap_or_default()
                .into_iter()
                .map(|sym| (sym.id, sym))
                .collect()
        };

        let mut resolved: Vec<PendingCallNeighbor> = Vec::with_capacity(pending.len());
        for item in pending {
            match item {
                PendingCallNeighbor::Graph(ix) => {
                    if snap.is_some() {
                        resolved.push(PendingCallNeighbor::Graph(ix));
                    }
                }
                PendingCallNeighbor::Store(id) => {
                    if store_symbols.contains_key(&id) {
                        resolved.push(PendingCallNeighbor::Store(id));
                    }
                }
            }
        }

        let total = resolved.len();
        resolved.truncate(limit);

        let graph_items: Vec<(NodeIx, Option<&str>)> = resolved
            .iter()
            .filter_map(|item| match item {
                PendingCallNeighbor::Graph(ix) => Some((*ix, None)),
                PendingCallNeighbor::Store(_) => None,
            })
            .collect();
        let mut rendered_graph = match (snap, graph_items.is_empty()) {
            (Some(s), false) => {
                crate::tools::batch_node_json(&project.store_query_runtime, s, &graph_items)
                    .into_iter()
            }
            _ => Vec::new().into_iter(),
        };

        let mut nodes = Vec::with_capacity(resolved.len());
        for item in resolved {
            match item {
                PendingCallNeighbor::Graph(_) => {
                    if let Some(node) = rendered_graph.next() {
                        nodes.push(node);
                    }
                }
                PendingCallNeighbor::Store(id) => {
                    if let Some(sym) = store_symbols.get(&id) {
                        nodes.push(json!({
                            "name": sym.name,
                            "qualified_name": sym.qualified_name,
                            "kind": sym.kind.as_str(),
                            "file": project.store_query_runtime.resolve_file_path(&sym.file_id),
                            "line": sym.range.start_line,
                            "signature": sym.signature,
                        }));
                    }
                }
            }
        }
        (total, nodes)
    }

    fn candidate_outgoing_neighbors(
        &self,
        root_id: &SymbolId,
        allowed_edge_kinds: &[EdgeKind],
    ) -> Vec<SymbolId> {
        let Ok(candidates) = self
            .project()
            .store
            .find_visible_candidate_edges_by_source(root_id)
        else {
            return Vec::new();
        };

        candidates
            .into_iter()
            .filter_map(|candidate| {
                let edge_kind = parse_edge_kind(&candidate.kind).ok()?;
                if !is_allowed_edge(&edge_kind, allowed_edge_kinds) {
                    return None;
                }
                let target = candidate.target?;
                let bytes: [u8; 32] = target.as_slice().try_into().ok()?;
                Some(SymbolId::from_bytes(bytes))
            })
            .collect()
    }

    fn candidate_incoming_neighbors(
        &self,
        root_id: &SymbolId,
        allowed_edge_kinds: &[EdgeKind],
    ) -> Vec<SymbolId> {
        let Ok(candidates) = self
            .project()
            .store
            .find_visible_candidate_edges_by_target(root_id)
        else {
            return Vec::new();
        };

        candidates
            .into_iter()
            .filter_map(|candidate| {
                let edge_kind = parse_edge_kind(&candidate.kind).ok()?;
                if !is_allowed_edge(&edge_kind, allowed_edge_kinds) {
                    return None;
                }
                let bytes: [u8; 32] = candidate.source.as_slice().try_into().ok()?;
                Some(SymbolId::from_bytes(bytes))
            })
            .collect()
    }

    /// Store-indexed 1-hop neighbor lookup used in Focus mode when the
    /// full in-memory `GraphSnapshot` has not yet been initialized.
    /// Matches `GraphEngine::from_store(store, 0.3)` confidence and edge-kind
    /// semantics without loading the entire repository graph.
    fn store_one_hop_call_neighbors(
        &self,
        root_id: &SymbolId,
        incoming: bool,
        allowed_edge_kinds: &[EdgeKind],
    ) -> Vec<SymbolId> {
        const GRAPH_CONFIDENCE_THRESHOLD: f32 = 0.3;
        let project = self.project();
        let edges = if incoming {
            project.store.find_edges_by_target(root_id)
        } else {
            project.store.find_edges_by_source(root_id)
        };
        let Ok(edges) = edges else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for edge in edges {
            if edge.confidence.as_f32() < GRAPH_CONFIDENCE_THRESHOLD {
                continue;
            }
            if !is_allowed_edge(&edge.kind, allowed_edge_kinds) {
                continue;
            }
            let neighbor = if incoming { edge.source } else { edge.target };
            if seen.insert(neighbor) {
                out.push(neighbor);
            }
        }
        out
    }

    pub(crate) fn handle_callers(&self, args: &serde_json::Value) -> (String, bool) {
        let input = match parse_symbol_arg(args) {
            Ok(inp) => inp,
            Err(e) => return (e, true),
        };
        let qname = symbol_input_qname(&input);
        if let Err(e) = crate::tools::validate_symbol_name_length(qname) {
            return (e, true);
        }
        let limit = bounded_usize_arg(args, "limit", 20, 500);
        let (include_roots, mut tool_warnings) = self.include_roots_from_args(args);
        // callers/callees are fixed 1-hop; multi-hop is callgraph / direction=both+depth.
        // (tool_warnings: include_roots validation + call-depth policy; not roots-only.)
        if args.get("depth").is_some() {
            tool_warnings.push(
                "depth is not honored for calls(direction=incoming); \
                 use direction=both with depth, or the callgraph tool, for multi-hop"
                    .into(),
            );
        }

        let selector_file_id = self.resolve_selector_file_id(&input);
        let (resolution, retry_focus, retry_warnings) = match self
            .resolve_graph_symbol_with_focus_retry_and_intent(
                &input,
                SymbolResolutionPolicy::Aggregate,
                atlas_engine::QueryIntent::Calls {
                    symbol_name: qname.to_string(),
                    file_id: selector_file_id,
                    symbol_id: None,
                    direction: Some("incoming".to_string()),
                    depth: None,
                },
                &include_roots,
            ) {
            Ok(r) => r,
            Err(e) => return (e, true),
        };

        let (symbol_ids, resolution_meta_opt) = match resolution_to_symbol_ids_and_meta(
            &resolution,
            qname,
        ) {
            Ok(r) => r,
            Err(e) => {
                if let Some(qname) = not_found_resolution_qname(&resolution) {
                    return self.retryable_symbol_not_found_response(
                            "calls",
                            args,
                            qname,
                            Vec::new(),
                            Some("calls(direction=incoming) requires the symbol to be materialized first".into()),
                        );
                }
                return (e, true);
            }
        };

        let sid = symbol_ids[0];
        self.update_investigation(InvestigationFocus::Symbol(sid));
        let lr = AnalysisEnvelope::new("calls", args).with_root_warnings(tool_warnings);

        let (focus_result, mut focus_warnings) = if retry_focus.is_some() {
            (retry_focus, retry_warnings)
        } else {
            let intent = Some(atlas_engine::QueryIntent::Calls {
                symbol_name: qname.to_string(),
                file_id: self.resolve_selector_file_id(&input),
                symbol_id: Some(sid),
                direction: Some("incoming".to_string()),
                depth: None, // fixed 1-hop regardless of client depth arg
            });
            self.prepare_focus_query_with_roots(intent, include_roots)
        };

        let has_repo_call_graph = {
            let active = self.project();
            active
                .query_runtime
                .has_repo_cache_for(&active.store, atlas_engine::QueryNeed::CallGraph)
        };

        let project = self.project();
        let call_edge_kinds = DEFAULT_CALL_EDGES.to_vec();

        // Multi-root: union of callers from all matched SymbolIds, deduplicated.
        // In Focus mode before full graph initialization, serve 1-hop calls
        // directly from indexed SQLite `symbol_edges` without loading the
        // entire repository graph snapshot.
        let mut seen: HashSet<SymbolId> = HashSet::new();
        let mut pending_callers: Vec<PendingCallNeighbor> = Vec::new();
        let (total_callers, nodes) = if let Some(graph) =
            project.graph_runtime.provider().graph_snapshot()
        {
            let snap = graph.snapshot();
            for &root_id in &symbol_ids {
                let cg = graph.callers(&root_id);
                for &ix in &cg.callers {
                    let caller_id = snap.node(ix).symbol_id;
                    if seen.insert(caller_id) {
                        pending_callers.push(PendingCallNeighbor::Graph(ix));
                    }
                }
                if !has_repo_call_graph {
                    for caller_id in self.candidate_incoming_neighbors(&root_id, &call_edge_kinds) {
                        if seen.insert(caller_id) {
                            pending_callers.push(PendingCallNeighbor::Store(caller_id));
                        }
                    }
                }
            }
            self.render_batched_call_neighbors(Some(snap), pending_callers, limit)
        } else if !has_repo_call_graph {
            for &root_id in &symbol_ids {
                for caller_id in self.store_one_hop_call_neighbors(&root_id, true, &call_edge_kinds)
                {
                    if seen.insert(caller_id) {
                        pending_callers.push(PendingCallNeighbor::Store(caller_id));
                    }
                }
                for caller_id in self.candidate_incoming_neighbors(&root_id, &call_edge_kinds) {
                    if seen.insert(caller_id) {
                        pending_callers.push(PendingCallNeighbor::Store(caller_id));
                    }
                }
            }
            self.render_batched_call_neighbors(None, pending_callers, limit)
        } else {
            return ("Graph not initialized".to_string(), true);
        };
        // ── callers ────────────────────────────────────────────────────

        let mut resp = json!({
            "symbol": qname,
            "total_callers": total_callers,
            "returned": nodes.len(),
            "truncated": total_callers > nodes.len(),
            "callers": nodes,
        });
        if let Some(rm) = resolution_meta_opt
            && symbol_ids.len() > 1
        {
            resp["resolution"] = rm;
        }
        if !has_repo_call_graph {
            resp["note"] = json!(
                "Incoming calls are complete only within the current focus closure. Background refinement may discover additional callers outside this closure."
            );
            focus_warnings.push(
                "Incoming call results are scoped to the current focus closure; absence of additional callers is not a repo-wide proof until full indexing completes."
                    .to_string(),
            );
        }

        // Lazy structural response with focus-aware envelope
        let lr = lr.with_lazy_warnings(focus_warnings);
        let lr = if let Some(ref result) = focus_result {
            crate::tools::apply_focus_result_to_lr(lr, result)
        } else {
            lr
        };
        lr.build_with_args(resp, args, self)
    }

    pub(crate) fn handle_callees(&self, args: &serde_json::Value) -> (String, bool) {
        let input = match parse_symbol_arg(args) {
            Ok(inp) => inp,
            Err(e) => return (e, true),
        };
        let qname = symbol_input_qname(&input);
        if let Err(e) = crate::tools::validate_symbol_name_length(qname) {
            return (e, true);
        }
        let limit = bounded_usize_arg(args, "limit", 20, 500);
        let (include_roots, mut tool_warnings) = self.include_roots_from_args(args);
        // tool_warnings: include_roots validation + call-depth policy; not roots-only.
        if args.get("depth").is_some() {
            tool_warnings.push(
                "depth is not honored for calls(direction=outgoing); \
                 use direction=both with depth, or the callgraph tool, for multi-hop"
                    .into(),
            );
        }

        let selector_file_id = self.resolve_selector_file_id(&input);
        let (resolution, retry_focus, retry_warnings) = match self
            .resolve_graph_symbol_with_focus_retry_and_intent(
                &input,
                SymbolResolutionPolicy::Aggregate,
                atlas_engine::QueryIntent::Calls {
                    symbol_name: qname.to_string(),
                    file_id: selector_file_id,
                    symbol_id: None,
                    direction: Some("outgoing".to_string()),
                    depth: None,
                },
                &include_roots,
            ) {
            Ok(r) => r,
            Err(e) => return (e, true),
        };

        let (symbol_ids, resolution_meta_opt) = match resolution_to_symbol_ids_and_meta(
            &resolution,
            qname,
        ) {
            Ok(r) => r,
            Err(e) => {
                if let Some(qname) = not_found_resolution_qname(&resolution) {
                    return self.retryable_symbol_not_found_response(
                            "calls",
                            args,
                            qname,
                            Vec::new(),
                            Some("calls(direction=outgoing) requires the symbol to be materialized first".into()),
                        );
                }
                return (e, true);
            }
        };

        let sid = symbol_ids[0];
        self.update_investigation(InvestigationFocus::Symbol(sid));
        let lr = AnalysisEnvelope::new("calls", args).with_root_warnings(tool_warnings);

        let (focus_result, mut focus_warnings) = if retry_focus.is_some() {
            (retry_focus, retry_warnings)
        } else {
            let intent = Some(atlas_engine::QueryIntent::Calls {
                symbol_name: qname.to_string(),
                file_id: self.resolve_selector_file_id(&input),
                symbol_id: Some(sid),
                direction: Some("outgoing".to_string()),
                depth: None, // fixed 1-hop regardless of client depth arg
            });
            self.prepare_focus_query_with_roots(intent, include_roots)
        };

        let has_repo_call_graph = {
            let active = self.project();
            active
                .query_runtime
                .has_repo_cache_for(&active.store, atlas_engine::QueryNeed::CallGraph)
        };

        let project = self.project();
        let call_edge_kinds = DEFAULT_CALL_EDGES.to_vec();

        // Multi-root: union of callees from all matched SymbolIds, deduplicated.
        let mut seen: HashSet<SymbolId> = HashSet::new();
        let mut pending_callees: Vec<PendingCallNeighbor> = Vec::new();
        let (total_callees, nodes) = if let Some(graph) =
            project.graph_runtime.provider().graph_snapshot()
        {
            let snap = graph.snapshot();
            for &root_id in &symbol_ids {
                let cg = graph.callees(&root_id);
                for &ix in &cg.callees {
                    let callee_id = snap.node(ix).symbol_id;
                    if seen.insert(callee_id) {
                        pending_callees.push(PendingCallNeighbor::Graph(ix));
                    }
                }
                if !has_repo_call_graph {
                    for callee_id in self.candidate_outgoing_neighbors(&root_id, &call_edge_kinds) {
                        if seen.insert(callee_id) {
                            pending_callees.push(PendingCallNeighbor::Store(callee_id));
                        }
                    }
                }
            }
            self.render_batched_call_neighbors(Some(snap), pending_callees, limit)
        } else if !has_repo_call_graph {
            for &root_id in &symbol_ids {
                for callee_id in
                    self.store_one_hop_call_neighbors(&root_id, false, &call_edge_kinds)
                {
                    if seen.insert(callee_id) {
                        pending_callees.push(PendingCallNeighbor::Store(callee_id));
                    }
                }
                for callee_id in self.candidate_outgoing_neighbors(&root_id, &call_edge_kinds) {
                    if seen.insert(callee_id) {
                        pending_callees.push(PendingCallNeighbor::Store(callee_id));
                    }
                }
            }
            self.render_batched_call_neighbors(None, pending_callees, limit)
        } else {
            return ("Graph not initialized".to_string(), true);
        };
        // ── callees ────────────────────────────────────────────────────
        let (unresolved_callees, total_unresolved_callees) =
            self.unresolved_call_refs_json(&symbol_ids, limit);

        let mut resp = json!({
            "symbol": qname,
            "total_callees": total_callees,
            "returned": nodes.len(),
            "truncated": total_callees > nodes.len() || total_unresolved_callees > unresolved_callees.len(),
            "callees": nodes,
        });
        if total_unresolved_callees > 0 {
            resp["total_unresolved_callees"] = json!(total_unresolved_callees);
            resp["unresolved_callees"] = json!(unresolved_callees);
            resp["unresolved_callee_note"] = json!(
                "These call tokens were extracted from the function body but did not resolve to local symbols. They may be macros, builtins, external helpers, or code outside the current focus/full index."
            );
            if !has_repo_call_graph {
                focus_warnings.push(format!(
                    "{total_unresolved_callees} outgoing call token(s) remain unresolved in the current focus closure."
                ));
            }
        }
        if let Some(rm) = resolution_meta_opt
            && symbol_ids.len() > 1
        {
            resp["resolution"] = rm;
        }
        if !has_repo_call_graph {
            resp["note"] = json!(
                "Outgoing calls are complete only within the current focus closure. Unresolved callees mark the refinement frontier."
            );
        }

        // Lazy structural response with focus-aware envelope
        let lr = lr.with_lazy_warnings(focus_warnings);
        let lr = if let Some(ref result) = focus_result {
            crate::tools::apply_focus_result_to_lr(lr, result)
        } else {
            lr
        };
        lr.build_with_args(resp, args, self)
    }

    pub(crate) fn handle_callgraph(&self, args: &serde_json::Value) -> (String, bool) {
        let input = match parse_symbol_arg(args) {
            Ok(inp) => inp,
            Err(e) => return (e, true),
        };
        let qname = symbol_input_qname(&input);
        if let Err(e) = crate::tools::validate_symbol_name_length(qname) {
            return (e, true);
        }
        let depth = bounded_usize_arg(args, "depth", 3, 5);
        let limit = bounded_usize_arg(args, "limit", 100, 500).max(1);

        let direction = get_str(args, "direction");
        let edge_kinds = match resolve_call_edge_kinds(args) {
            Ok(k) => k,
            Err(e) => return (e, true),
        };
        let (include_roots, root_warnings) = self.include_roots_from_args(args);

        let retry_direction = if direction.is_empty() {
            None
        } else {
            Some(direction.to_string())
        };
        let selector_file_id = self.resolve_selector_file_id(&input);
        let (resolution, retry_focus, retry_warnings) = match self
            .resolve_graph_symbol_with_focus_retry_and_intent(
                &input,
                SymbolResolutionPolicy::Aggregate,
                atlas_engine::QueryIntent::Calls {
                    symbol_name: qname.to_string(),
                    file_id: selector_file_id,
                    symbol_id: None,
                    direction: retry_direction.clone(),
                    depth: Some(depth),
                },
                &include_roots,
            ) {
            Ok(r) => r,
            Err(e) => return (e, true),
        };

        let (symbol_ids, resolution_meta_opt) =
            match resolution_to_symbol_ids_and_meta(&resolution, qname) {
                Ok(r) => r,
                Err(e) => {
                    if let Some(qname) = not_found_resolution_qname(&resolution) {
                        return self.retryable_symbol_not_found_response(
                        "calls",
                        args,
                        qname,
                        Vec::new(),
                        Some(
                            "callgraph traversal requires the root symbol to be materialized first"
                                .into(),
                        ),
                    );
                    }
                    return (e, true);
                }
            };

        let sid = symbol_ids[0];
        self.update_investigation(InvestigationFocus::Symbol(sid));
        let lr = AnalysisEnvelope::new("calls", args).with_root_warnings(root_warnings);

        let (focus_result, lazy_warnings) = if retry_focus.is_some() {
            (retry_focus, retry_warnings)
        } else {
            let intent = Some(atlas_engine::QueryIntent::Calls {
                symbol_name: qname.to_string(),
                file_id: self.resolve_selector_file_id(&input),
                symbol_id: Some(sid),
                direction: retry_direction,
                depth: Some(depth),
            });
            self.prepare_focus_query_with_roots(intent, include_roots)
        };

        let project = self.project();
        let graph = match project.graph_runtime.provider().graph_snapshot() {
            Some(g) => g,
            None => return ("Graph not initialized".to_string(), true),
        };
        let snap = graph.snapshot();

        // Build hop-by-hop view: multi-root BFS.
        let mut hops: Vec<serde_json::Value> = Vec::new();
        let mut total_nodes = 0usize;

        // Hop 0: all root symbol(s)
        let mut root_items: Vec<(NodeIx, Option<&str>)> = Vec::new();
        let mut visited: HashSet<SymbolId> = HashSet::new();
        let mut frontier: Vec<SymbolId> = Vec::new();
        for &root_id in &symbol_ids {
            if total_nodes >= limit {
                break;
            }
            if let Some(ix) = snap.id_to_idx.get(&root_id).copied() {
                root_items.push((ix, None));
                visited.insert(root_id);
                frontier.push(root_id);
                total_nodes += 1;
            }
        }
        let root_nodes =
            crate::tools::batch_node_json(&self.project().store_query_runtime, snap, &root_items);
        if root_nodes.is_empty() {
            return (
                format!("symbol '{qname}' not found in graph snapshot"),
                true,
            );
        }
        if root_nodes.len() == 1 {
            hops.push(json!({
                "depth": 0,
                "symbol": &root_nodes[0],
                "callers": [],
                "callees": [],
            }));
        } else {
            hops.push(json!({
                "depth": 0,
                "roots": root_nodes,
                "callers": [],
                "callees": [],
            }));
        }

        for d in 1..=depth {
            if total_nodes >= limit {
                break;
            }
            let mut next_frontier: Vec<SymbolId> = Vec::new();
            let mut hop_callers: Vec<serde_json::Value> = Vec::new();
            let mut hop_callees: Vec<serde_json::Value> = Vec::new();

            // Respect direction filter: skip incoming/outgoing when direction
            // is explicitly set to the opposite.
            let want_incoming =
                direction.is_empty() || direction == "both" || direction == "incoming";
            let want_outgoing =
                direction.is_empty() || direction == "both" || direction == "outgoing";

            // Bound discovery itself, not just the serialized vectors. This
            // keeps the next frontier within the same node budget and avoids
            // traversing thousands of discarded neighbors at the next hop.
            let remaining = limit.saturating_sub(total_nodes);
            let incoming_budget = match (want_incoming, want_outgoing) {
                (true, true) => remaining / 2,
                (true, false) => remaining,
                _ => 0,
            };
            let outgoing_budget = match (want_incoming, want_outgoing) {
                (true, true) => remaining.saturating_sub(incoming_budget),
                (false, true) => remaining,
                _ => 0,
            };

            for fid in &frontier {
                if want_incoming && hop_callers.len() < incoming_budget {
                    // Incoming edges → callers
                    for (neighbor_ix, edge_kind) in snap.incoming_neighbors_with_kinds(fid) {
                        if hop_callers.len() >= incoming_budget {
                            break;
                        }
                        let neighbor_id = snap.node(neighbor_ix).symbol_id;
                        if visited.contains(&neighbor_id) {
                            continue;
                        }
                        // Only include edges matching the configured edge_kinds filter
                        if !is_allowed_edge(&edge_kind, &edge_kinds) {
                            continue;
                        }
                        visited.insert(neighbor_id);
                        next_frontier.push(neighbor_id);
                        hop_callers.push(json!({
                            "name": snap.node(neighbor_ix).name,
                            "qualified_name": snap.node(neighbor_ix).qualified_name,
                            "kind": snap.node(neighbor_ix).kind.as_str(),
                            "edge": edge_kind.as_str(),
                            "file": self.project().store_query_runtime.resolve_file_path(&snap.node(neighbor_ix).file_id),
                            "line": snap.node(neighbor_ix).start_line,
                        }));
                    }
                }
                if want_outgoing && hop_callees.len() < outgoing_budget {
                    // Outgoing edges → callees
                    for (neighbor_ix, edge_kind) in snap.outgoing_neighbors_with_kinds(fid) {
                        if hop_callees.len() >= outgoing_budget {
                            break;
                        }
                        let neighbor_id = snap.node(neighbor_ix).symbol_id;
                        if visited.contains(&neighbor_id) {
                            continue;
                        }
                        if !is_allowed_edge(&edge_kind, &edge_kinds) {
                            continue;
                        }
                        visited.insert(neighbor_id);
                        next_frontier.push(neighbor_id);
                        hop_callees.push(json!({
                            "name": snap.node(neighbor_ix).name,
                            "qualified_name": snap.node(neighbor_ix).qualified_name,
                            "kind": snap.node(neighbor_ix).kind.as_str(),
                            "edge": edge_kind.as_str(),
                            "file": self.project().store_query_runtime.resolve_file_path(&snap.node(neighbor_ix).file_id),
                            "line": snap.node(neighbor_ix).start_line,
                        }));
                    }
                }
            }

            total_nodes = total_nodes
                .saturating_add(hop_callers.len())
                .saturating_add(hop_callees.len());

            hops.push(json!({
                "depth": d,
                "callers": hop_callers,
                "callees": hop_callees,
            }));

            frontier = next_frontier;
            if frontier.is_empty() {
                break;
            }
        }

        let mut resp = json!({
            "symbol": qname,
            "max_depth": depth,
            "limit": limit,
            "total_nodes_visited": total_nodes,
            "truncated": total_nodes >= limit,
            "hops": hops,
        });
        if let Some(rm) = resolution_meta_opt
            && symbol_ids.len() > 1
        {
            resp["resolution"] = rm;
        }
        {
            let active = self.project();
            if !active
                .query_runtime
                .has_repo_cache_for(&active.store, atlas_engine::QueryNeed::CallGraph)
            {
                resp["note"] = json!(
                    "Graph expansion is complete only within the current focus closure. Background refinement may discover additional edges outside this closure; use CLI `atlas index --analysis structural` only when you want an explicit project-wide call-graph cache."
                );
            }
        }

        let lr = lr.with_lazy_warnings(lazy_warnings);
        let lr = if let Some(ref result) = focus_result {
            crate::tools::apply_focus_result_to_lr(lr, result)
        } else {
            lr
        };
        lr.build_with_args(resp, args, self)
    }
}

// ── calls dispatch ────────────────────────────────────────────────────

/// Result of [`resolve_calls_dispatch`] - which sub-handler should process the call.
pub(crate) enum CallsDispatch {
    CallGraph(serde_json::Value),
    Callers,
    Callees,
    Error(String),
}

// ── calls dispatch helper ─────────────────────────────────────────

pub(crate) fn resolve_calls_dispatch(args: &serde_json::Value) -> CallsDispatch {
    let direction = crate::tools::get_str(args, "direction");
    let depth = crate::tools::get_u64(args, "depth").unwrap_or(1);

    let raw_kinds = args.get("edge_kinds").and_then(|v| v.as_array());
    let (is_wildcard, edge_kinds): (bool, Vec<&str>) = match raw_kinds {
        Some(arr) => {
            let kinds: Vec<&str> = arr.iter().filter_map(|v| v.as_str()).collect();
            (kinds.is_empty(), kinds)
        }
        None => (false, vec!["calls", "instantiates", "implements"]),
    };
    let is_default_edges = !is_wildcard && edge_kinds == ["calls", "instantiates", "implements"];
    let is_custom_edges = !is_wildcard && !is_default_edges;

    if is_custom_edges || is_wildcard || depth > 1 || direction == "both" || direction.is_empty() {
        let call_args = if args.get("depth").is_none() {
            let mut m = serde_json::Map::new();
            if let Some(obj) = args.as_object() {
                m.clone_from(obj);
            }
            m.insert(
                "depth".into(),
                serde_json::Value::Number(serde_json::Number::from(depth)),
            );
            serde_json::Value::Object(m)
        } else {
            args.clone()
        };
        CallsDispatch::CallGraph(call_args)
    } else {
        match direction {
            "incoming" => CallsDispatch::Callers,
            "outgoing" => CallsDispatch::Callees,
            other => CallsDispatch::Error(format!(
                "Unknown direction: '{other}'. Must be one of: incoming, outgoing, both"
            )),
        }
    }
}

impl ToolRouter {
    // ── calls ────────────────────────────────────────────────────────

    /// Handle `calls` tool - dispatch by `direction`/`depth`/`edge_kinds`.
    pub(crate) fn handle_calls(&self, args: &Value) -> (String, bool) {
        match resolve_calls_dispatch(args) {
            CallsDispatch::CallGraph(call_args) => self.handle_callgraph(&call_args),
            CallsDispatch::Callers => self.handle_callers(args),
            CallsDispatch::Callees => self.handle_callees(args),
            CallsDispatch::Error(e) => (e, true),
        }
    }
}
