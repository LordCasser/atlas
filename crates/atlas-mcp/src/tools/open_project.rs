//! `project` tool lifecycle handlers: `open`, `close`, `list`, `status`, `files`, `refresh`.
//!
//! MCP `open` is intentionally lightweight: it canonicalizes the project path,
//! opens (or reuses) the slot in [`ProjectRegistry`] backed by
//! `project/.atlas/atlas.db` using the server's configured SQLite memory budget,
//! attaches any shared [`CasCache`], initializes schema, and starts non-blocking
//! Tier 0/1 Focus bootstrap BEFORE exposing the slot.
//!
//! MCP `close` enforces strict synchronous draining: it transitions the target
//! slot to `Closing` (rejecting new requests with `project_busy`), waits up to
//! `drain_timeout_ms` for in-flight calls to finish, then synchronously drops
//! `ActiveProject` (joining Focus/Bootstrap/GraphState threads and closing all
//! SQLite connections) before returning `ok: true`.
//!
//! MCP `refresh` performs exclusive, symlink-safe, foreign-key-safe incremental
//! synchronization for an explicit list of repository-relative `changed_paths`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use atlas_engine::focus::candidate_scanner::TokenBloom;
use atlas_engine::{
    CasCache, DeltaRefreshUpsert, FileId, Language, Store, StoreOpenOptions, decode_source,
};
use serde_json::{Value, json};

use super::active_project::ActiveProject;
use super::project_slot::{ProjectSlot, SlotError, explicit_project_path, parse_drain_timeout};
use super::{MAX_FILE_PATH_LENGTH, ToolRouter, get_str};

/// Maximum number of deduplicated paths accepted in one `project(action="refresh")`.
const MAX_REFRESH_CHANGED_PATHS: usize = 1_000;
/// Compute synchronous 256-byte TokenBlooms when upserting at most this many files;
/// larger batches defer bloom computation to asynchronous Tier 1 bootstrap.
const SYNC_BLOOM_PATH_LIMIT: usize = 100;
const MAX_BLOOM_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(serde::Serialize)]
struct OpenProjectResult {
    ok: bool,
    active_project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default_active_project: Option<String>,
    db_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    open_slots: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_slots: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evicted_project: Option<String>,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

impl ToolRouter {
    /// Handle `project(action="open")`.
    ///
    /// Parameters:
    ///   project_path (required): absolute path to the project directory.
    ///   activate (optional, default true): whether to set this project as the
    ///     default active project for subsequent calls omitting `project_path`.
    pub(crate) fn handle_open_project(&self, args: &Value) -> (String, bool) {
        let (raw_path, canonical) = match validate_open_project_path(args) {
            Ok(pair) => pair,
            Err(resp) => {
                return (
                    serde_json::to_string_pretty(&resp).unwrap_or_else(|e| e.to_string()),
                    true,
                );
            }
        };

        let activate = args
            .get("activate")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let Some(registry) = self.project.registry() else {
            let err =
                open_error("Project registry is unavailable on a pinned request-scoped router.");
            return (
                serde_json::to_string_pretty(&err).unwrap_or_else(|e| e.to_string()),
                true,
            );
        };

        let outcome = registry.open_or_reuse(
            Some(raw_path.as_str()),
            canonical,
            activate,
            open_active_project_on_disk,
        );
        match outcome {
            Ok(opened) => {
                let default_active_project = registry
                    .default_active_path()
                    .map(|p| p.display().to_string());
                let resp = OpenProjectResult {
                    ok: true,
                    active_project: opened.project_path.clone(),
                    project_path: Some(opened.project_path),
                    default_active_project,
                    db_path: opened.db_path,
                    reused: Some(opened.reused),
                    open_slots: Some(opened.open_slots),
                    max_slots: Some(opened.max_slots),
                    evicted_project: opened.evicted_project,
                    error: None,
                    note: Some(if opened.reused {
                        "Reused open project slot backed by project/.atlas/atlas.db.".to_string()
                    } else {
                        "Opened persistent project/.atlas/atlas.db; scoped queries populate it on demand."
                            .to_string()
                    }),
                };
                (
                    serde_json::to_string_pretty(&resp).unwrap_or_else(|e| e.to_string()),
                    false,
                )
            }
            Err(Ok(slot_err)) => (slot_err.to_json_string(), true),
            Err(Err(open_err)) => (
                serde_json::to_string_pretty(&open_err).unwrap_or_else(|e| e.to_string()),
                true,
            ),
        }
    }

    /// Handle `project(action="close")`.
    ///
    /// Synchronously drains in-flight requests, joins background threads, and
    /// closes SQLite handles before returning `ok: true`.
    pub(crate) fn handle_close_project(&self, args: &Value) -> (String, bool) {
        let Some(registry) = self.project.registry() else {
            return (
                SlotError::NotOpen {
                    project_path: explicit_project_path(args).map(str::to_string),
                    message: "Project registry is unavailable on a pinned router.".to_string(),
                }
                .to_json_string(),
                true,
            );
        };
        let target = explicit_project_path(args);
        let timeout = parse_drain_timeout(args);
        match registry.close_project(target, timeout) {
            Ok(outcome) => (
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "closed_project": outcome.closed_project,
                    "open_slots": outcome.open_slots,
                    "max_slots": outcome.max_slots,
                    "active_project": outcome.active_project,
                }))
                .unwrap_or_else(|e| e.to_string()),
                false,
            ),
            Err(slot_err) => (slot_err.to_json_string(), true),
        }
    }

    /// Handle `project(action="list")`.
    pub(crate) fn handle_list_projects(&self) -> (String, bool) {
        let Some(registry) = self.project.registry() else {
            let active = self
                .project
                .get()
                .ok()
                .map(|p| p.root.display().to_string());
            let open_slots = usize::from(active.is_some());
            return (
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "active_project": active,
                    "open_slots": open_slots,
                    "max_slots": 1,
                    "projects": [],
                }))
                .unwrap_or_else(|e| e.to_string()),
                false,
            );
        };
        let (projects, default_active, max_slots) = registry.list_slots();
        (
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "active_project": default_active,
                "open_slots": projects.len(),
                "max_slots": max_slots,
                "projects": projects,
            }))
            .unwrap_or_else(|e| e.to_string()),
            false,
        )
    }

    /// Handle `project(action="refresh", project_path?, changed_paths, drain_timeout_ms?)`.
    pub(crate) fn handle_refresh_project(&self, args: &Value) -> (String, bool) {
        let changed_paths = match parse_and_validate_changed_paths(args) {
            Ok(paths) => paths,
            Err(msg) => {
                return (
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "error": msg,
                    }))
                    .unwrap_or_else(|e| e.to_string()),
                    true,
                );
            }
        };

        let Some(registry) = self.project.registry() else {
            return (
                SlotError::NotOpen {
                    project_path: explicit_project_path(args).map(str::to_string),
                    message: "Project registry is unavailable on a pinned router.".to_string(),
                }
                .to_json_string(),
                true,
            );
        };

        let target = explicit_project_path(args);
        let timeout = parse_drain_timeout(args);
        let lease = match registry.begin_refresh(target, timeout) {
            Ok(lease) => lease,
            Err(slot_err) => return (slot_err.to_json_string(), true),
        };

        let project = lease.project();
        let canonical_root = match project.root.canonicalize() {
            Ok(p) => p,
            Err(err) => {
                return (
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "project_path": lease.root().display().to_string(),
                        "error": format!("Failed to canonicalize project root: {err}"),
                    }))
                    .unwrap_or_else(|e| e.to_string()),
                    true,
                );
            }
        };

        // Validate ALL paths for symlink / directory traversal escape BEFORE any DB mutation.
        for rel in &changed_paths {
            if let Err(err_msg) = validate_no_symlink_escape(&canonical_root, rel) {
                return (
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "project_path": lease.root().display().to_string(),
                        "error": err_msg,
                    }))
                    .unwrap_or_else(|e| e.to_string()),
                    true,
                );
            }
        }

        // Pre-classify disk state vs persisted SQLite facts.
        let plan = match build_delta_refresh_plan(&project.store, &canonical_root, &changed_paths) {
            Ok(plan) => plan,
            Err(err) => {
                return (
                    serde_json::to_string_pretty(&json!({
                        "ok": false,
                        "project_path": lease.root().display().to_string(),
                        "error": format!("Failed to inspect changed_paths on disk: {err:#}"),
                    }))
                    .unwrap_or_else(|e| e.to_string()),
                    true,
                );
            }
        };

        let has_semantic_changes = plan.added > 0 || plan.modified > 0 || plan.deleted > 0;
        if !has_semantic_changes {
            return (
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "project_path": lease.root().display().to_string(),
                    "added": 0,
                    "modified": 0,
                    "deleted": 0,
                    "unchanged": plan.unchanged,
                    "skipped": plan.skipped,
                    "invalidated_annotations": 0,
                    "graph_invalidated": false,
                }))
                .unwrap_or_else(|e| e.to_string()),
                false,
            );
        }

        let changed_file_ids: Vec<FileId> = plan
            .deleted_file_ids
            .iter()
            .copied()
            .chain(plan.upserts.iter().map(|u| u.file_id))
            .collect();

        // Clear registry query ownership entries for this slot alongside query snapshots.
        registry.clear_query_owners_for_root(lease.root());

        let db_res = project.query_runtime.quiesce_and_reset_for_refresh(
            &project.graph_runtime,
            &project.job_runtime,
            &changed_file_ids,
            || {
                project
                    .store
                    .apply_delta_refresh(&plan.deleted_file_ids, &plan.upserts, true)
            },
        );

        // Clear cached source text snippets so subsequent trace/snippet calls
        // read updated file contents from disk instead of stale in-memory lines.
        project
            .engine
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear_file_cache();

        match db_res {
            Ok(outcome) => (
                serde_json::to_string_pretty(&json!({
                    "ok": true,
                    "project_path": lease.root().display().to_string(),
                    "added": plan.added,
                    "modified": plan.modified,
                    "deleted": plan.deleted,
                    "unchanged": plan.unchanged,
                    "skipped": plan.skipped,
                    "invalidated_annotations": outcome.invalidated_annotations,
                    "graph_invalidated": true,
                }))
                .unwrap_or_else(|e| e.to_string()),
                false,
            ),
            Err(err) => (
                serde_json::to_string_pretty(&json!({
                    "ok": false,
                    "project_path": lease.root().display().to_string(),
                    "error": format!("Delta refresh failed: {err:#}"),
                }))
                .unwrap_or_else(|e| e.to_string()),
                true,
            ),
        }
    }

    /// Handle `project` tool - dispatch by `action`.
    pub(crate) fn handle_project(&self, args: &Value) -> (String, bool) {
        let action = get_str(args, "action");
        match action {
            "open" => self.handle_open_project(args),
            "close" => self.handle_close_project(args),
            "list" => self.handle_list_projects(),
            "status" => self.handle_project_status(args),
            "files" => self.handle_project_files(args),
            "refresh" => self.handle_refresh_project(args),
            "" => (
                "Missing required 'action' parameter. Must be one of: open, close, list, status, files, refresh"
                    .to_string(),
                true,
            ),
            other => (
                format!(
                    "Unknown action: '{other}'. Must be one of: open, close, list, status, files, refresh"
                ),
                true,
            ),
        }
    }

    fn handle_project_status(&self, args: &Value) -> (String, bool) {
        match &self.project {
            ProjectSlot::Registry(reg) => match reg.acquire_lease_for_args(args) {
                Ok(lease) => {
                    let scoped = ToolRouter::from_lease(lease, Some(reg.clone()));
                    scoped.handle_status()
                }
                Err(SlotError::NotOpen {
                    project_path,
                    message,
                }) => {
                    let default_active = reg.default_active_path().map(|p| p.display().to_string());
                    let mut body = json!({
                        "state": "not_open",
                        "code": "project_not_open",
                        "active_project": default_active,
                        "open_required": true,
                        "message": if project_path.is_some() {
                            message
                        } else {
                            "Open a project before using code-analysis tools.".to_string()
                        }
                    });
                    if let Some(path) = project_path {
                        body["project_path"] = json!(path);
                    }
                    (
                        serde_json::to_string_pretty(&body).unwrap_or_else(|e| e.to_string()),
                        false,
                    )
                }
                Err(slot_err) => (slot_err.to_json_string(), true),
            },
            ProjectSlot::Pinned { .. } => self.handle_status(),
            #[cfg(test)]
            ProjectSlot::Unopened => (
                serde_json::to_string_pretty(&json!({
                    "state": "not_open",
                    "code": "project_not_open",
                    "active_project": null,
                    "open_required": true,
                    "message": "Open a project before using code-analysis tools."
                }))
                .unwrap_or_else(|e| e.to_string()),
                false,
            ),
        }
    }

    fn handle_project_files(&self, args: &Value) -> (String, bool) {
        match &self.project {
            ProjectSlot::Registry(reg) => match reg.acquire_lease_for_args(args) {
                Ok(lease) => {
                    let scoped = ToolRouter::from_lease(lease, Some(reg.clone()));
                    scoped.handle_files(args)
                }
                Err(slot_err) => (slot_err.to_json_string(), true),
            },
            ProjectSlot::Pinned { .. } => self.handle_files(args),
            #[cfg(test)]
            ProjectSlot::Unopened => (
                SlotError::NotOpen {
                    project_path: explicit_project_path(args).map(str::to_string),
                    message: "No active project. Call project(action=\"open\") first.".to_string(),
                }
                .to_json_string(),
                true,
            ),
        }
    }
}

struct DeltaRefreshPlan {
    deleted_file_ids: Vec<FileId>,
    upserts: Vec<DeltaRefreshUpsert>,
    added: usize,
    modified: usize,
    deleted: usize,
    unchanged: usize,
    skipped: usize,
}

fn parse_and_validate_changed_paths(args: &Value) -> Result<Vec<String>, String> {
    let arr = args
        .get("changed_paths")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "Missing required 'changed_paths' array parameter for project(action=\"refresh\")."
                .to_string()
        })?;

    let mut seen = HashSet::with_capacity(arr.len());
    let mut normalized = Vec::with_capacity(arr.len());

    for (idx, item) in arr.iter().enumerate() {
        let raw = item.as_str().ok_or_else(|| {
            format!("changed_paths[{idx}] must be a non-empty repository-relative path string.")
        })?;
        let rel = normalize_refresh_relative_path(raw)
            .map_err(|reason| format!("Invalid changed_paths[{idx}] '{raw}': {reason}"))?;
        if seen.insert(rel.clone()) {
            normalized.push(rel);
            if normalized.len() > MAX_REFRESH_CHANGED_PATHS {
                return Err(format!(
                    "changed_paths exceeds maximum of {MAX_REFRESH_CHANGED_PATHS} unique paths; split into smaller batches or call project(action=\"close\") and run `atlas sync`."
                ));
            }
        }
    }

    Ok(normalized)
}

fn normalize_refresh_relative_path(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() {
        return Err("path must not be empty");
    }
    if raw.len() > MAX_FILE_PATH_LENGTH {
        return Err("path exceeds maximum length");
    }
    if raw.contains('\0') {
        return Err("path must not contain NUL bytes");
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err("absolute paths are not allowed; pass repository-relative POSIX paths");
    }
    if raw.len() >= 2 && raw.as_bytes()[0].is_ascii_alphabetic() && raw.as_bytes()[1] == b':' {
        return Err("drive-letter absolute paths are not allowed");
    }

    let posix = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for comp in posix.split('/') {
        match comp {
            "" | "." => continue,
            ".." => return Err("parent directory traversal ('..') is not allowed"),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err("path resolves to repository root instead of a file");
    }
    Ok(parts.join("/"))
}

fn validate_no_symlink_escape(canonical_root: &Path, rel_path: &str) -> Result<(), String> {
    let mut cur = canonical_root.to_path_buf();
    for comp in rel_path.split('/') {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "Refusing to refresh '{rel_path}': path traverses or targets a symbolic link ('{}').",
                        cur.display()
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // Component does not exist (deleted file or removed subdir);
                // all existing ancestor prefixes inside canonical_root were non-symlinks.
                return Ok(());
            }
            Err(err) => {
                return Err(format!("Failed to inspect '{rel_path}' on disk: {err}"));
            }
        }
    }

    let canonical_target = cur
        .canonicalize()
        .map_err(|err| format!("Failed to canonicalize '{rel_path}' on disk: {err}"))?;
    if !canonical_target.starts_with(canonical_root) {
        return Err(format!(
            "Refusing to refresh '{rel_path}': resolved path '{}' escapes project root '{}'.",
            canonical_target.display(),
            canonical_root.display()
        ));
    }
    Ok(())
}

fn build_delta_refresh_plan(
    store: &Store,
    canonical_root: &Path,
    changed_paths: &[String],
) -> anyhow::Result<DeltaRefreshPlan> {
    let mut deleted_file_ids = Vec::new();
    let mut pending_upserts: Vec<(DeltaRefreshUpsert, Option<Vec<u8>>)> = Vec::new();
    let mut added = 0usize;
    let mut modified = 0usize;
    let mut deleted = 0usize;
    let mut unchanged = 0usize;
    let mut skipped = 0usize;

    for rel in changed_paths {
        let abs = canonical_root.join(rel);
        let file_id = FileId::generate(rel);

        let meta = match fs::symlink_metadata(&abs) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let existed = store.get_file(&file_id)?.is_some()
                    || store.find_file_inventory_by_id(&file_id)?.is_some();
                if existed {
                    deleted += 1;
                    deleted_file_ids.push(file_id);
                } else {
                    unchanged += 1;
                }
                continue;
            }
            Err(err) => return Err(err.into()),
        };

        if !meta.is_file() {
            let existed = store.get_file(&file_id)?.is_some()
                || store.find_file_inventory_by_id(&file_id)?.is_some();
            if existed {
                deleted += 1;
                deleted_file_ids.push(file_id);
            } else {
                skipped += 1;
            }
            continue;
        }

        let Some(language) = Language::from_path(Path::new(rel)) else {
            skipped += 1;
            continue;
        };

        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or_default();
        let size = meta.len() as i64;
        #[cfg(unix)]
        let (inode, dev) = {
            use std::os::unix::fs::MetadataExt;
            (meta.ino() as i64, meta.dev() as i64)
        };
        #[cfg(not(unix))]
        let (inode, dev) = (0i64, 0i64);

        let existing_file = store.get_file(&file_id)?;
        let existing_inv = store.find_file_inventory_by_id(&file_id)?;

        let raw_bytes = fs::read(&abs)?;
        let disk_hash = decode_source(&raw_bytes).file_hash;

        if let Some(ref fi) = existing_file {
            if fi.content_hash == disk_hash {
                unchanged += 1;
                continue;
            }
            modified += 1;
            let keep_bytes = if (raw_bytes.len() as u64) <= MAX_BLOOM_FILE_BYTES {
                Some(raw_bytes)
            } else {
                None
            };
            pending_upserts.push((
                DeltaRefreshUpsert {
                    file_id,
                    path: rel.clone(),
                    language,
                    mtime,
                    size,
                    inode,
                    dev,
                    token_bloom: None,
                    invalidate_existing_facts: true,
                },
                keep_bytes,
            ));
        } else if let Some(ref inv) = existing_inv {
            let bloom_candidate = if (raw_bytes.len() as u64) <= MAX_BLOOM_FILE_BYTES {
                Some(TokenBloom::from_source_bytes(&raw_bytes).to_bytes())
            } else {
                None
            };
            let is_unchanged = if inv.mtime != mtime || inv.size != size {
                false
            } else if let Some(ref inv_hash) = inv.content_hash {
                inv_hash == disk_hash.as_str()
            } else {
                let existing_bloom = store.find_file_inventory_token_bloom(&file_id)?;
                match (&existing_bloom, &bloom_candidate) {
                    (Some(existing), Some(fresh)) => existing.as_slice() == fresh.as_slice(),
                    (None, _) => true,
                    (Some(_), None) => false,
                }
            };
            if is_unchanged {
                unchanged += 1;
                continue;
            }
            modified += 1;
            pending_upserts.push((
                DeltaRefreshUpsert {
                    file_id,
                    path: rel.clone(),
                    language,
                    mtime,
                    size,
                    inode,
                    dev,
                    token_bloom: bloom_candidate,
                    invalidate_existing_facts: false,
                },
                None,
            ));
        } else {
            added += 1;
            let keep_bytes = if (raw_bytes.len() as u64) <= MAX_BLOOM_FILE_BYTES {
                Some(raw_bytes)
            } else {
                None
            };
            pending_upserts.push((
                DeltaRefreshUpsert {
                    file_id,
                    path: rel.clone(),
                    language,
                    mtime,
                    size,
                    inode,
                    dev,
                    token_bloom: None,
                    invalidate_existing_facts: false,
                },
                keep_bytes,
            ));
        }
    }

    // Compute synchronous 256-byte TokenBlooms only when batch <= SYNC_BLOOM_PATH_LIMIT;
    // larger batches leave token_bloom = NULL for asynchronous Tier 1 population.
    let compute_sync_bloom = pending_upserts.len() <= SYNC_BLOOM_PATH_LIMIT;
    let upserts: Vec<DeltaRefreshUpsert> = pending_upserts
        .into_iter()
        .map(|(mut upsert, maybe_bytes)| {
            if !compute_sync_bloom {
                upsert.token_bloom = None;
            } else if upsert.token_bloom.is_none()
                && let Some(bytes) = maybe_bytes
            {
                upsert.token_bloom = Some(TokenBloom::from_source_bytes(&bytes).to_bytes());
            }
            upsert
        })
        .collect();

    Ok(DeltaRefreshPlan {
        deleted_file_ids,
        upserts,
        added,
        modified,
        deleted,
        unchanged,
        skipped,
    })
}

#[allow(clippy::result_large_err)]
fn validate_open_project_path(args: &Value) -> Result<(String, PathBuf), OpenProjectResult> {
    let project_path = args["project_path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| open_error("Missing required parameter: project_path"))?;

    if project_path.len() > MAX_FILE_PATH_LENGTH {
        return Err(open_error(&format!(
            "project_path exceeds maximum length of {MAX_FILE_PATH_LENGTH} characters"
        )));
    }

    if let Some(param) = unsupported_open_param(args) {
        return Err(open_error(&format!(
            "Unsupported project open parameter '{param}'. MCP project open always activates project/.atlas/atlas.db without storage selection; use scoped queries for focus extraction and the CLI 'atlas index' command for explicit indexing."
        )));
    }

    let canonical = Path::new(project_path).canonicalize().map_err(|e| {
        open_error(&format!(
            "Project path not found or not accessible: {project_path} ({e})"
        ))
    })?;

    if !canonical.is_dir() {
        return Err(open_error(&format!(
            "Not a directory: {}",
            canonical.display()
        )));
    }

    Ok((project_path.to_string(), canonical))
}

#[allow(clippy::result_large_err)]
fn open_active_project_on_disk(
    canonical: &Path,
    store_options: StoreOpenOptions,
    cas_cache: Option<Arc<CasCache>>,
) -> Result<Arc<ActiveProject>, OpenProjectResult> {
    let atlas_dir = canonical.join(".atlas");
    std::fs::create_dir_all(&atlas_dir).map_err(|e| {
        open_error(&format!(
            "Failed to create .atlas directory at {}: {}",
            atlas_dir.display(),
            e
        ))
    })?;
    let db_path = atlas_dir.join("atlas.db");
    let store: Arc<Store> = Arc::new(
        Store::open_db_with_options(&db_path, store_options).map_err(|e| {
            open_error(&format!(
                "Failed to open database {}: {e:#}",
                db_path.display()
            ))
        })?,
    );

    store.init_schema().map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("schema version is") && msg.contains("expected v") {
            open_error(&format!(
                "{msg}\n\nFor MCP: remove the project .atlas/atlas.db (or the whole .atlas/ directory), then re-call project(action=\"open\") — the MCP open will create a fresh database automatically. No CLI indexing is needed."
            ))
        } else {
            open_error(&format!("Schema init failed: {msg}"))
        }
    })?;

    store
        .reset_focus_session_state()
        .map_err(|e| open_error(&format!("Failed to reset stale focus session state: {e:#}")))?;

    atlas_engine::StoreRegistry::record_db_best_effort(&db_path, Some(canonical));

    let active = ActiveProject::new_with_cas(store, canonical.to_path_buf(), cas_cache)
        .map_err(|e| open_error(&format!("Failed to construct ActiveProject: {e:#}")))?;

    // Start non-blocking Tier 0/1 Focus bootstrap INSIDE `open_fn` BEFORE the
    // slot is published to `ProjectRegistry` (no bare Arc escapes `open`).
    active.query_runtime.ensure_focus_started();

    Ok(active)
}

fn unsupported_open_param(args: &Value) -> Option<&'static str> {
    [
        "index",
        "analysis",
        "include",
        "exclude",
        "background",
        "scan_files",
        "force_memory",
        "storage",
    ]
    .into_iter()
    .find(|key| args.get(*key).is_some())
}

fn open_error(message: &str) -> OpenProjectResult {
    OpenProjectResult {
        ok: false,
        active_project: String::new(),
        project_path: None,
        default_active_project: None,
        db_path: String::new(),
        reused: None,
        open_slots: None,
        max_slots: None,
        evicted_project: None,
        error: Some(message.to_string()),
        note: None,
    }
}
