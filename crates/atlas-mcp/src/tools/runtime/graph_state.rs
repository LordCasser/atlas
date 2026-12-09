//! Graph state management: lifecycle of in-memory graph snapshots.
//!
//! Uses interior mutability (`Mutex`, `AtomicBool`) so that methods take
//! `&self`, enabling `Arc<ActiveProject>` to share state without external locks.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use atlas_engine::{
    ContextBuilder, ContextView, FileId, GraphEngine, SearchEngine, SourceExtractor, Store,
};

use crate::tools::lazy_refresh;
use crate::tools::runtime::graph_provider::GraphProvider;

type PendingGraphRebuild = Arc<Mutex<Option<(u64, Arc<GraphEngine>)>>>;

pub(crate) struct GraphState {
    pub(crate) search: Mutex<Option<SearchEngine>>,
    pub(crate) context: Mutex<Option<ContextBuilder>>,
    pub(crate) graph_initialized: AtomicBool,
    pub(crate) last_graph_signature: Mutex<String>,
    pub(crate) pending_graph_rebuild: PendingGraphRebuild,
    /// Monotonically increasing epoch bumped on every soft eviction, delta
    /// refresh, or shutdown so stale background rebuilds can never overwrite
    /// fresh post-eviction / post-refresh state.
    epoch: Arc<AtomicU64>,
    rebuild_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
}

impl GraphState {
    pub(crate) fn new(last_graph_signature: String) -> Self {
        Self {
            search: Mutex::new(None),
            context: Mutex::new(None),
            graph_initialized: AtomicBool::new(false),
            last_graph_signature: Mutex::new(last_graph_signature),
            pending_graph_rebuild: Arc::new(Mutex::new(None)),
            epoch: Arc::new(AtomicU64::new(1)),
            rebuild_handle: Mutex::new(None),
            shutdown: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn init_with(&self, search: SearchEngine, context: ContextBuilder) {
        *self.search.lock().unwrap() = Some(search);
        *self.context.lock().unwrap() = Some(context);
        self.graph_initialized.store(true, Ordering::Release);
    }

    pub(crate) fn ensure_initialized(
        &self,
        store: &Arc<Store>,
        source_extractor: &SourceExtractor,
        project_root: &Path,
    ) -> anyhow::Result<()> {
        if self.graph_initialized.load(Ordering::Acquire) {
            return Ok(());
        }
        tracing::info!("Building graph snapshot (first request)...");
        let graph = Arc::new(GraphEngine::from_store(store, 0.3)?);
        *self.search.lock().unwrap() =
            Some(SearchEngine::new(Arc::clone(store), Arc::clone(&graph)));
        let ctx = ContextBuilder::new(Arc::clone(store), graph)
            .with_project_root(project_root.to_path_buf());
        let ext = source_extractor.clone();
        *self.context.lock().unwrap() = Some(ctx.with_source_fn(Arc::new(ext)));
        *self.last_graph_signature.lock().unwrap() = store.index_signature().unwrap_or_default();
        self.graph_initialized.store(true, Ordering::Release);
        tracing::info!("Graph snapshot ready.");
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn edge_count(&self) -> usize {
        self.search
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.graph_snapshot().edge_count()))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn symbol_count(&self) -> usize {
        self.search
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.graph_snapshot().node_count()))
            .unwrap_or(0)
    }

    pub(crate) fn swap_graph(&self, store: &Store, graph: Arc<GraphEngine>) {
        if let Ok(mut g) = self.search.lock()
            && let Some(ref mut s) = *g
        {
            s.refresh_graph(Arc::clone(&graph));
        }
        if let Ok(mut g) = self.context.lock()
            && let Some(ref mut c) = *g
        {
            c.refresh_graph(graph);
        }
        *self.last_graph_signature.lock().unwrap() = store.index_signature().unwrap_or_default();
    }

    pub(crate) fn try_apply_or_spawn_rebuild(
        &self,
        store: Arc<Store>,
        lazy_refresh_queue: Arc<lazy_refresh::LazyRefreshQueue>,
    ) {
        if let Some((built_epoch, graph)) = self
            .pending_graph_rebuild
            .lock()
            .ok()
            .and_then(|mut p| p.take())
        {
            let current_epoch = self.epoch.load(Ordering::Acquire);
            if built_epoch == current_epoch
                && self.graph_initialized.load(Ordering::Acquire)
                && !self.shutdown.load(Ordering::Acquire)
            {
                tracing::info!("Applying background-built graph snapshot");
                self.swap_graph(&store, graph);
                lazy_refresh_queue.mark_rebuild_applied();
            } else {
                tracing::debug!(
                    built_epoch,
                    current_epoch,
                    "Discarding stale background-built graph snapshot"
                );
            }
            lazy_refresh_queue.mark_rebuild_finished_for_epoch(built_epoch);
            return;
        }

        if self.shutdown.load(Ordering::Acquire) {
            return;
        }

        // Reap any previously finished rebuild thread handle before spawning.
        let finished_handle = self.rebuild_handle.lock().ok().and_then(|mut slot| {
            if slot.as_ref().is_some_and(|h| h.is_finished()) {
                slot.take()
            } else {
                None
            }
        });
        if let Some(handle) = finished_handle {
            let _ = handle.join();
        }

        let spawn_epoch = self.epoch.load(Ordering::Acquire);
        if lazy_refresh_queue.needs_full_rebuild()
            && lazy_refresh_queue.try_start_rebuild_for_epoch(spawn_epoch)
        {
            let mut handle_slot = self
                .rebuild_handle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if self.shutdown.load(Ordering::Acquire)
                || self.epoch.load(Ordering::Acquire) != spawn_epoch
                || handle_slot.is_some()
            {
                let rearm = handle_slot.is_some()
                    && !self.shutdown.load(Ordering::Acquire)
                    && self.epoch.load(Ordering::Acquire) == spawn_epoch;
                lazy_refresh_queue.mark_rebuild_finished_for_epoch(spawn_epoch);
                if rearm {
                    lazy_refresh_queue.schedule_full_rebuild();
                }
                return;
            }
            tracing::info!("Spawning background full graph rebuild (non-blocking)");
            let pending = Arc::clone(&self.pending_graph_rebuild);
            let queue = Arc::clone(&lazy_refresh_queue);
            let shutdown = Arc::clone(&self.shutdown);
            let epoch_ref = Arc::clone(&self.epoch);
            let handle = std::thread::spawn(move || {
                if shutdown.load(Ordering::Acquire)
                    || epoch_ref.load(Ordering::Acquire) != spawn_epoch
                {
                    queue.mark_rebuild_finished_for_epoch(spawn_epoch);
                    return;
                }
                match GraphEngine::from_store(&store, 0.3) {
                    Ok(graph) => {
                        if shutdown.load(Ordering::Acquire)
                            || epoch_ref.load(Ordering::Acquire) != spawn_epoch
                        {
                            queue.mark_rebuild_finished_for_epoch(spawn_epoch);
                            return;
                        }
                        if let Ok(mut slot) = pending.lock()
                            && epoch_ref.load(Ordering::Acquire) == spawn_epoch
                            && !shutdown.load(Ordering::Acquire)
                        {
                            *slot = Some((spawn_epoch, Arc::new(graph)));
                            return;
                        }
                        queue.mark_rebuild_finished_for_epoch(spawn_epoch);
                    }
                    Err(e) => {
                        tracing::error!("Background graph rebuild failed: {:#}", e);
                        queue.mark_rebuild_finished_for_epoch(spawn_epoch);
                        if !shutdown.load(Ordering::Acquire)
                            && epoch_ref.load(Ordering::Acquire) == spawn_epoch
                        {
                            queue.schedule_full_rebuild();
                        }
                    }
                }
            });
            *handle_slot = Some(handle);
        }
    }

    /// Release the in-memory `GraphSnapshot` / `SearchEngine` / `ContextBuilder`
    /// so idle project slots reclaim heap memory. Advances `epoch` and resets
    /// `LazyRefreshQueue` so stale background rebuilds are discarded and cannot
    /// lock out future rebuilds.
    pub(crate) fn evict_in_memory_snapshot(&self, queue: &lazy_refresh::LazyRefreshQueue) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let mut search_guard = self.search.lock().unwrap_or_else(|e| e.into_inner());
        let mut context_guard = self.context.lock().unwrap_or_else(|e| e.into_inner());
        *search_guard = None;
        *context_guard = None;
        if let Ok(mut pending) = self.pending_graph_rebuild.lock() {
            *pending = None;
        }
        if let Ok(mut sig) = self.last_graph_signature.lock() {
            sig.clear();
        }
        self.graph_initialized.store(false, Ordering::Release);
        queue.reset();
    }

    /// Quiesce and join any in-flight background graph rebuild thread for a
    /// delta refresh WITHOUT permanently setting `shutdown`, then clear all
    /// cached graph state and reset `LazyRefreshQueue`.
    pub(crate) fn quiesce_rebuild_for_refresh(&self, queue: &lazy_refresh::LazyRefreshQueue) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let handle = self
            .rebuild_handle
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        let mut search_guard = self.search.lock().unwrap_or_else(|e| e.into_inner());
        let mut context_guard = self.context.lock().unwrap_or_else(|e| e.into_inner());
        *search_guard = None;
        *context_guard = None;
        if let Ok(mut pending) = self.pending_graph_rebuild.lock() {
            *pending = None;
        }
        if let Ok(mut sig) = self.last_graph_signature.lock() {
            sig.clear();
        }
        self.graph_initialized.store(false, Ordering::Release);
        queue.reset();
    }

    /// Stop and synchronously join any in-flight background graph rebuild thread
    /// so its cloned `Arc<Store>` is released before SQLite handles must close.
    pub(crate) fn join_rebuild_thread(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        let handle = self
            .rebuild_handle
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        if let Ok(mut pending) = self.pending_graph_rebuild.lock() {
            *pending = None;
        }
    }

    pub(crate) fn refresh_graph_for_files(
        &self,
        store: &Store,
        file_ids: &[FileId],
    ) -> anyhow::Result<()> {
        if !self.graph_initialized.load(Ordering::Acquire) || file_ids.is_empty() {
            return Ok(());
        }

        const REPLACE_THRESHOLD: usize = 500;
        if file_ids.len() > REPLACE_THRESHOLD {
            let current = store.index_signature().unwrap_or_default();
            if current != *self.last_graph_signature.lock().unwrap() {
                tracing::info!("Index signature changed, refreshing graph (large batch fallback)");
                let graph = Arc::new(GraphEngine::from_store(store, 0.3)?);
                self.swap_graph(store, graph);
            }
            return Ok(());
        }

        // Load ONLY file paths for `file_ids` (no full `list_files()` scan).
        let file_paths: std::collections::HashMap<FileId, String> = store
            .find_files_by_ids(file_ids)
            .unwrap_or_default()
            .into_iter()
            .map(|(fid, info)| (fid, info.path))
            .collect();

        // Lock both engines in canonical order (search → context), extract the
        // `Arc<GraphSnapshot>`, and swap a lightweight empty placeholder into
        // both slots so `Arc::strong_count` drops to 1 whenever no concurrent
        // query holds a read handle. `Arc::make_mut` then mutates the snapshot
        // in-place with ZERO deep copy (and safely falls back to CoW if a
        // concurrent reader still holds the previous snapshot).
        let mut search_guard = self.search.lock().unwrap_or_else(|e| e.into_inner());
        let mut context_guard = self.context.lock().unwrap_or_else(|e| e.into_inner());

        let Some(search_engine) = search_guard.as_mut() else {
            drop(context_guard);
            drop(search_guard);
            let current = store.index_signature().unwrap_or_default();
            if current != *self.last_graph_signature.lock().unwrap() {
                tracing::info!("Index signature changed, refreshing graph (no existing snapshot)");
                let graph = Arc::new(GraphEngine::from_store(store, 0.3)?);
                self.swap_graph(store, graph);
            }
            return Ok(());
        };

        let mut snap_arc = search_engine.graph_snapshot().snapshot_arc();
        let placeholder = Arc::new(GraphEngine::empty());
        search_engine.refresh_graph(Arc::clone(&placeholder));
        if let Some(ref mut ctx) = *context_guard {
            ctx.refresh_graph(placeholder);
        }

        let update_res =
            Arc::make_mut(&mut snap_arc).replace_files_in_place(store, file_ids, 0.3, &file_paths);

        let updated_graph = Arc::new(GraphEngine::from_arc_snapshot(snap_arc));
        search_engine.refresh_graph(Arc::clone(&updated_graph));
        if let Some(ref mut ctx) = *context_guard {
            ctx.refresh_graph(updated_graph);
        }
        drop(context_guard);
        drop(search_guard);

        update_res?;
        *self.last_graph_signature.lock().unwrap() = store.index_signature().unwrap_or_default();
        Ok(())
    }

    /// Lock and access the search engine for a closure.
    fn with_search<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&SearchEngine) -> R,
    {
        let guard = self.search.lock().ok()?;
        guard.as_ref().map(f)
    }

    /// Lock and access the context builder for a closure.
    fn with_context<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&ContextBuilder) -> R,
    {
        let guard = self.context.lock().ok()?;
        guard.as_ref().map(f)
    }
}

impl Drop for GraphState {
    fn drop(&mut self) {
        self.join_rebuild_thread();
    }
}

impl GraphProvider for GraphState {
    fn is_initialized(&self) -> bool {
        self.graph_initialized.load(Ordering::Acquire)
    }

    fn graph_snapshot(&self) -> Option<Arc<GraphEngine>> {
        self.with_search(|s| s.graph_snapshot())
    }

    fn build_context_for_symbol(
        &self,
        sid: &atlas_engine::SymbolId,
        include_file_peers: bool,
    ) -> Option<Result<ContextView, anyhow::Error>> {
        self.with_context(|c| c.build_context_for_symbol(sid, include_file_peers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_engine::{
        FileInfo, Language, ParseStatus, SymbolDef, SymbolId, SymbolKind, TextRange,
    };

    fn seed_file_with_symbol(store: &Store, path: &str, name: &str) -> FileId {
        let fid = FileId::generate(path);
        store
            .upsert_file(&FileInfo {
                file_id: fid,
                path: path.to_string(),
                language: Language::TypeScript,
                content_hash: format!("hash_{name}"),
                status: ParseStatus::Success,
            })
            .unwrap();
        let sid = SymbolId::generate(&fid, "ts", name, "function", None);
        store
            .insert_symbols(&[SymbolDef {
                id: sid,
                kind: SymbolKind::Function,
                name: name.to_string(),
                qualified_name: name.to_string(),
                symbol_path: vec![name.to_string()],
                file_id: fid,
                language: Language::TypeScript,
                range: TextRange::default(),
                name_range: TextRange::default(),
                signature: Some("()".into()),
                visibility: None,
                exported: true,
                static_: false,
                async_: false,
                container: None,
                scope_id: None,
                package_name: None,
                namespace_path: vec![],
                layer: "structural".into(),
            }])
            .unwrap();
        fid
    }

    #[test]
    fn refresh_graph_for_files_zero_copy_without_readers_and_cow_with_reader() {
        let store = Arc::new(Store::open_in_memory().unwrap());
        store.init_schema().unwrap();
        let f1 = seed_file_with_symbol(&store, "src/one.ts", "fnOne");

        let state = GraphState::new(String::new());
        let extractor = SourceExtractor::new(store.clone(), std::path::PathBuf::from("."));
        state
            .ensure_initialized(&store, &extractor, Path::new("."))
            .unwrap();
        assert_eq!(state.symbol_count(), 1);

        // 1. No external reader holds an Arc<GraphEngine>: Arc::make_mut
        //    mutates the GraphSnapshot IN-PLACE (identical heap address!).
        let ptr_before = {
            let g = state.graph_snapshot().unwrap();
            Arc::as_ptr(&g.snapshot_arc())
        };
        let f2 = seed_file_with_symbol(&store, "src/two.ts", "fnTwo");
        state.refresh_graph_for_files(&store, &[f2]).unwrap();
        let ptr_after_in_place = {
            let g = state.graph_snapshot().unwrap();
            Arc::as_ptr(&g.snapshot_arc())
        };
        assert_eq!(
            ptr_before, ptr_after_in_place,
            "refresh without external readers must mutate GraphSnapshot in-place with zero deep clone"
        );
        assert_eq!(state.symbol_count(), 2);

        // 2. External reader holds a live Arc<GraphEngine>: Arc::make_mut
        //    transparently performs CoW without disturbing the reader's view.
        let held_reader = state.graph_snapshot().unwrap();
        let reader_ptr = Arc::as_ptr(&held_reader.snapshot_arc());
        assert_eq!(held_reader.node_count(), 2);

        let f3 = seed_file_with_symbol(&store, "src/three.ts", "fnThree");
        state.refresh_graph_for_files(&store, &[f3]).unwrap();

        let ptr_after_cow = {
            let g = state.graph_snapshot().unwrap();
            Arc::as_ptr(&g.snapshot_arc())
        };
        assert_ne!(
            reader_ptr, ptr_after_cow,
            "refresh with an active concurrent reader must CoW to a new snapshot"
        );
        assert_eq!(
            held_reader.node_count(),
            2,
            "concurrent reader snapshot must remain immutable"
        );
        assert_eq!(state.symbol_count(), 3);
        let _ = f1;
    }
}
