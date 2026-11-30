//! Pure-Rust in-process file discovery built on `ignore::WalkBuilder`.
//!
//! Respects `.gitignore`, `.git/info/exclude`, `.atlasignore`, and built-in
//! excluded build/vendor directories without spawning any external binary
//! (no `git`, no `rg`). Supports subtree-rooted discovery and metadata
//! collection directly from directory entries.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

use ignore::{WalkBuilder, WalkState};
use types::Language;

/// Configuration for file discovery.
#[derive(Debug, Clone, Default)]
pub struct DiscoveryConfig {
    /// Only include files matching these glob patterns (e.g. `["src/**"]`).
    pub include_patterns: Vec<String>,
    /// Exclude files matching these glob patterns.
    pub exclude_patterns: Vec<String>,
    /// Explicit language selections also admit files without a recognized extension.
    /// These files still obey discovery scope and ignore rules.
    pub file_languages: BTreeMap<PathBuf, Language>,
}

/// Discovered source file with filesystem stat metadata collected during walk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredEntry {
    /// Project-relative path.
    pub path: PathBuf,
    /// Resolved language (from explicit `file_languages` or extension).
    pub language: Language,
    /// Last modification time as seconds since UNIX epoch.
    pub mtime: i64,
    /// File size in bytes.
    pub size: i64,
    /// Unix inode (0 on non-Unix).
    pub inode: i64,
    /// Unix device ID (0 on non-Unix).
    pub dev: i64,
}

const ALWAYS_EXCLUDE_DIRS: &[&str] = &[
    ".git",
    ".atlas",
    "node_modules",
    "target",
    "__pycache__",
    "venv",
    ".venv",
    ".env",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".cache",
    ".mypy_cache",
    ".pytest_cache",
    ".tox",
    ".eggs",
    "bower_components",
    "vendor",
];

fn is_supported_source_path(path: &Path) -> bool {
    Language::from_path(path).is_some()
}

/// Discover all source files in a project root.
///
/// Returns relative file paths (relative to `root`).
pub fn discover_files(root: &Path, config: &DiscoveryConfig) -> anyhow::Result<Vec<PathBuf>> {
    let entries = discover_files_with_metadata(root, config)?;
    Ok(entries.into_iter().map(|entry| entry.path).collect())
}

/// Discover all source files in a project root with stat metadata.
pub fn discover_files_with_metadata(
    root: &Path,
    config: &DiscoveryConfig,
) -> anyhow::Result<Vec<DiscoveredEntry>> {
    discover_files_with_metadata_while(root, config, None)
}

/// Discover source files in a project root with stat metadata while `keep_running`
/// remains `true` (used by background `BootstrapManager` for responsive shutdown).
pub fn discover_files_with_metadata_while(
    root: &Path,
    config: &DiscoveryConfig,
    keep_running: Option<&AtomicBool>,
) -> anyhow::Result<Vec<DiscoveredEntry>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let walk_roots = infer_walk_roots(root, None, config);
    if walk_roots.is_empty() {
        return Ok(Vec::new());
    }
    let atlasignore = load_atlasignore(root);
    discover_files_with_metadata_parallel(root, &walk_roots, config, &atlasignore, keep_running)
}

/// Discover source files without allowing a request path to scan indefinitely.
///
/// The boolean is `true` only when discovery reached the end of the selected
/// scope. A `false` result is a usable partial snapshot, never proof that the
/// returned paths are the complete project inventory.
pub fn discover_files_bounded(
    root: &Path,
    config: &DiscoveryConfig,
    max_files: usize,
    timeout: Duration,
) -> anyhow::Result<(Vec<PathBuf>, bool)> {
    let (entries, complete) =
        discover_files_with_metadata_bounded(root, None, config, max_files, timeout)?;
    Ok((entries.into_iter().map(|e| e.path).collect(), complete))
}

/// Discover source files with stat metadata inside an optional project-relative
/// `scope` (file or directory) under hard file-count and wall-clock limits.
///
/// When `scope` is provided, traversal starts directly at `root.join(scope)`
/// while still applying ancestor `.gitignore` / `.atlasignore` / `.git/info/exclude`
/// rules from `root` down to `scope`.
pub fn discover_files_with_metadata_bounded(
    root: &Path,
    scope: Option<&str>,
    config: &DiscoveryConfig,
    max_files: usize,
    timeout: Duration,
) -> anyhow::Result<(Vec<DiscoveredEntry>, bool)> {
    if max_files == 0 {
        return Ok((Vec::new(), false));
    }
    if !root.exists() {
        return Ok((Vec::new(), true));
    }

    let walk_roots = infer_walk_roots(root, scope, config);
    if walk_roots.is_empty() {
        return Ok((Vec::new(), true));
    }

    let deadline = Instant::now() + timeout;
    let atlasignore = load_atlasignore(root);

    // For smaller caps, a sequential walk avoids thread-pool startup latency.
    if max_files <= 512 {
        return discover_bounded_sequential(
            root,
            &walk_roots,
            config,
            &atlasignore,
            max_files,
            deadline,
        );
    }

    discover_bounded_parallel(root, &walk_roots, config, &atlasignore, max_files, deadline)
}

// ── internal walker implementations ───────────────────────────────────

struct ThreadLocalCollector<'a> {
    local: Vec<DiscoveredEntry>,
    shared: &'a Mutex<Vec<DiscoveredEntry>>,
}

impl Drop for ThreadLocalCollector<'_> {
    fn drop(&mut self) {
        if !self.local.is_empty()
            && let Ok(mut guard) = self.shared.lock()
        {
            guard.append(&mut self.local);
        }
    }
}

struct WalkTarget {
    dir: PathBuf,
    single_file: Option<PathBuf>,
}

fn should_walk_sequentially(target: &WalkTarget) -> bool {
    if target.single_file.is_some() {
        return true;
    }
    let Ok(read_dir) = std::fs::read_dir(&target.dir) else {
        return true;
    };
    let mut subdirs = 0usize;
    for entry in read_dir.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            let name = entry.file_name();
            if name.to_str().is_some_and(|s| s.starts_with('.')) {
                continue;
            }
            subdirs += 1;
            if subdirs > 2 {
                return false;
            }
        }
    }
    true
}

fn discover_files_with_metadata_parallel(
    root: &Path,
    walk_targets: &[WalkTarget],
    config: &DiscoveryConfig,
    atlasignore: &[String],
    keep_running: Option<&AtomicBool>,
) -> anyhow::Result<Vec<DiscoveredEntry>> {
    let shared = Mutex::new(Vec::<DiscoveredEntry>::new());
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);

    for target in walk_targets {
        if keep_running.is_some_and(|flag| !flag.load(Ordering::Relaxed)) {
            break;
        }
        let mut builder = build_walker(root, &target.dir);
        if target.single_file.is_some() {
            builder.max_depth(Some(1));
        }
        let single_file = target.single_file.as_deref();
        if should_walk_sequentially(target) {
            let mut local = Vec::new();
            for entry_res in builder.build() {
                if keep_running.is_some_and(|flag| !flag.load(Ordering::Relaxed)) {
                    break;
                }
                let Ok(entry) = entry_res else {
                    continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                if let Some(only) = single_file
                    && entry.path() != only
                {
                    continue;
                }
                if let Some(item) = entry_to_discovered(root, &entry, config, atlasignore) {
                    local.push(item);
                }
            }
            if !local.is_empty()
                && let Ok(mut guard) = shared.lock()
            {
                guard.append(&mut local);
            }
            continue;
        }
        builder.threads(threads);
        builder.build_parallel().run(|| {
            let mut collector = ThreadLocalCollector {
                local: Vec::with_capacity(64),
                shared: &shared,
            };
            Box::new(move |entry_res| {
                if keep_running.is_some_and(|flag| !flag.load(Ordering::Relaxed)) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry_res else {
                    return WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                if let Some(only) = single_file
                    && entry.path() != only
                {
                    return WalkState::Continue;
                }
                if let Some(item) = entry_to_discovered(root, &entry, config, atlasignore) {
                    collector.local.push(item);
                    if collector.local.len() >= 256
                        && let Ok(mut guard) = collector.shared.lock()
                    {
                        guard.append(&mut collector.local);
                    }
                }
                WalkState::Continue
            })
        });
    }

    let mut entries = shared.into_inner().unwrap_or_default();
    dedup_entries(&mut entries);
    Ok(entries)
}

fn discover_bounded_sequential(
    root: &Path,
    walk_targets: &[WalkTarget],
    config: &DiscoveryConfig,
    atlasignore: &[String],
    max_files: usize,
    deadline: Instant,
) -> anyhow::Result<(Vec<DiscoveredEntry>, bool)> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut complete = true;

    for target in walk_targets {
        if Instant::now() >= deadline {
            complete = false;
            break;
        }
        let mut builder = build_walker(root, &target.dir);
        if target.single_file.is_some() {
            builder.max_depth(Some(1));
        }
        let walker = builder.build();
        for entry_res in walker {
            if Instant::now() >= deadline {
                complete = false;
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            if let Some(only) = target.single_file.as_deref()
                && entry.path() != only
            {
                continue;
            }
            let Some(item) = entry_to_discovered(root, &entry, config, atlasignore) else {
                continue;
            };
            if !seen.insert(item.path.clone()) {
                continue;
            }
            if entries.len() >= max_files {
                complete = false;
                break;
            }
            entries.push(item);
        }
        if !complete {
            break;
        }
    }

    Ok((entries, complete))
}

fn discover_bounded_parallel(
    root: &Path,
    walk_targets: &[WalkTarget],
    config: &DiscoveryConfig,
    atlasignore: &[String],
    max_files: usize,
    deadline: Instant,
) -> anyhow::Result<(Vec<DiscoveredEntry>, bool)> {
    let shared = Mutex::new(Vec::<DiscoveredEntry>::new());
    let accepted = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4);

    for target in walk_targets {
        if truncated.load(Ordering::Acquire) || Instant::now() >= deadline {
            truncated.store(true, Ordering::Release);
            break;
        }
        let mut builder = build_walker(root, &target.dir);
        if target.single_file.is_some() {
            builder.max_depth(Some(1));
        }
        builder.threads(threads);
        let single_file = target.single_file.as_deref();
        builder.build_parallel().run(|| {
            let mut collector = ThreadLocalCollector {
                local: Vec::with_capacity(64),
                shared: &shared,
            };
            let accepted_ref = &accepted;
            let truncated_ref = &truncated;
            Box::new(move |entry_res| {
                if truncated_ref.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    truncated_ref.store(true, Ordering::Release);
                    return WalkState::Quit;
                }
                let Ok(entry) = entry_res else {
                    return WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    return WalkState::Continue;
                }
                if let Some(only) = single_file
                    && entry.path() != only
                {
                    return WalkState::Continue;
                }
                let Some(item) = entry_to_discovered(root, &entry, config, atlasignore) else {
                    return WalkState::Continue;
                };
                let prev = accepted_ref.fetch_add(1, Ordering::AcqRel);
                if prev >= max_files {
                    truncated_ref.store(true, Ordering::Release);
                    return WalkState::Quit;
                }
                collector.local.push(item);
                if collector.local.len() >= 128
                    && let Ok(mut guard) = collector.shared.lock()
                {
                    guard.append(&mut collector.local);
                }
                WalkState::Continue
            })
        });
    }

    let mut entries = shared.into_inner().unwrap_or_default();
    dedup_entries(&mut entries);
    if entries.len() > max_files {
        entries.truncate(max_files);
        truncated.store(true, Ordering::Release);
    }
    Ok((entries, !truncated.load(Ordering::Acquire)))
}

fn build_walker(project_root: &Path, walk_root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(walk_root);
    builder
        .current_dir(project_root)
        .hidden(false)
        .follow_links(false)
        .parents(false)
        .git_ignore(true)
        .git_exclude(false)
        .git_global(false)
        .ignore(false)
        .require_git(false)
        .add_custom_ignore_filename(".atlasignore");

    // Load `info/exclude` from the resolved Git common directory (supports
    // standard `.git` directories, linked worktrees via `.git` pointer +
    // `commondir`, and submodules / `--separate-git-dir` checkouts).
    if let Some(git_exclude) = resolve_git_exclude_path(project_root) {
        builder.add_ignore(git_exclude);
    }

    // When walking a nested subtree, explicitly register ancestor `.gitignore`
    // and `.atlasignore` files between `project_root` and `walk_root` without
    // reading ignore files above `project_root`.
    if walk_root != project_root
        && let Ok(rel) = walk_root.strip_prefix(project_root)
    {
        let mut cur = project_root.to_path_buf();
        let mut ancestors = vec![cur.clone()];
        let components: Vec<_> = rel.components().collect();
        let stop = components.len().saturating_sub(1);
        for comp in components.into_iter().take(stop) {
            cur.push(comp.as_os_str());
            ancestors.push(cur.clone());
        }
        for dir in ancestors {
            builder.current_dir(&dir);
            let gi = dir.join(".gitignore");
            if gi.is_file() {
                builder.add_ignore(gi);
            }
            let ai = dir.join(".atlasignore");
            if ai.is_file() {
                builder.add_ignore(ai);
            }
        }
    }

    builder.filter_entry(|entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            let name = entry.file_name().to_str().unwrap_or("");
            if name.starts_with('.') || ALWAYS_EXCLUDE_DIRS.contains(&name) {
                return false;
            }
        }
        true
    });

    builder
}

/// Resolve the Git common directory (`$GIT_COMMON_DIR`) for `project_root`.
///
/// Supports standard `.git` directories, linked worktrees (`.git` pointer file
/// and `commondir`), and submodules or `--separate-git-dir` checkouts (`.git`
/// pointer file without `commondir`).
fn resolve_git_common_dir(project_root: &Path) -> Option<PathBuf> {
    let dot_git = project_root.join(".git");
    let metadata = std::fs::metadata(&dot_git).ok()?;
    if metadata.is_dir() {
        return Some(dot_git);
    }
    if !metadata.is_file() {
        return None;
    }

    let gitfile = std::fs::read_to_string(&dot_git).ok()?;
    let raw_gitdir = gitfile
        .lines()
        .next()?
        .strip_prefix("gitdir:")?
        .trim_start_matches([' ', '\t']);
    if raw_gitdir.is_empty() {
        return None;
    }

    let gitdir_path = Path::new(raw_gitdir);
    let git_dir = if gitdir_path.is_absolute() {
        gitdir_path.to_path_buf()
    } else {
        project_root.join(gitdir_path)
    };
    if !git_dir.is_dir() {
        return None;
    }

    let commondir_file = git_dir.join("commondir");
    if commondir_file.is_file() {
        let commondir_raw = std::fs::read_to_string(&commondir_file).ok()?;
        let raw_commondir = commondir_raw.lines().next()?;
        if raw_commondir.is_empty() {
            return None;
        }
        let commondir_path = Path::new(raw_commondir);
        let common_dir = if commondir_path.is_absolute() {
            commondir_path.to_path_buf()
        } else {
            git_dir.join(commondir_path)
        };
        return common_dir.is_dir().then_some(common_dir);
    }

    Some(git_dir)
}

fn resolve_git_exclude_path(project_root: &Path) -> Option<PathBuf> {
    let exclude = resolve_git_common_dir(project_root)?
        .join("info")
        .join("exclude");
    exclude.is_file().then_some(exclude)
}

fn entry_to_discovered(
    root: &Path,
    entry: &ignore::DirEntry,
    config: &DiscoveryConfig,
    atlasignore: &[String],
) -> Option<DiscoveredEntry> {
    let rel = entry.path().strip_prefix(root).ok()?;
    if !should_include(rel, config, atlasignore) {
        return None;
    }
    let language = config
        .file_languages
        .get(rel)
        .copied()
        .or_else(|| Language::from_path(rel))?;

    let metadata = entry.metadata().ok()?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default();

    #[cfg(unix)]
    let (inode, dev) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.ino() as i64, metadata.dev() as i64)
    };
    #[cfg(not(unix))]
    let (inode, dev) = (0i64, 0i64);

    Some(DiscoveredEntry {
        path: rel.to_path_buf(),
        language,
        mtime,
        size: metadata.len() as i64,
        inode,
        dev,
    })
}

fn dedup_entries(entries: &mut Vec<DiscoveredEntry>) {
    let mut seen = HashSet::with_capacity(entries.len());
    entries.retain(|entry| seen.insert(entry.path.clone()));
}

/// Resolve concrete directory walk targets within `root` from an optional explicit
/// `scope` or concrete directory prefixes in `config.include_patterns`.
///
/// Always walks directories (never passing a file directly as `WalkBuilder`'s root)
/// so `.gitignore` / `.atlasignore` rules are uniformly enforced on every file.
fn infer_walk_roots(root: &Path, scope: Option<&str>, config: &DiscoveryConfig) -> Vec<WalkTarget> {
    if let Some(scope_raw) = scope {
        let normalized = normalize_scope(scope_raw);
        if !normalized.is_empty() {
            let Some(candidate) = safe_join_subpath(root, &normalized) else {
                return Vec::new();
            };
            if !candidate.exists() {
                return Vec::new();
            }
            if candidate.is_dir() {
                return vec![WalkTarget {
                    dir: candidate,
                    single_file: None,
                }];
            }
            if let Some(parent) = candidate.parent() {
                return vec![WalkTarget {
                    dir: parent.to_path_buf(),
                    single_file: Some(candidate),
                }];
            }
            return Vec::new();
        }
    }

    if !config.include_patterns.is_empty() {
        let mut subdirs = Vec::new();
        let mut all_concrete = true;
        for pattern in &config.include_patterns {
            match concrete_prefix_from_glob(pattern) {
                Some(prefix) => {
                    if let Some(candidate) = safe_join_subpath(root, &prefix)
                        && candidate.exists()
                    {
                        if candidate.is_dir() {
                            subdirs.push(candidate);
                        } else if let Some(parent) = candidate.parent() {
                            subdirs.push(parent.to_path_buf());
                        }
                    }
                }
                None => {
                    all_concrete = false;
                    break;
                }
            }
        }
        if all_concrete {
            subdirs.sort();
            subdirs.dedup();
            let mut minimal: Vec<PathBuf> = Vec::with_capacity(subdirs.len());
            for path in subdirs {
                if !minimal.iter().any(|existing| path.starts_with(existing)) {
                    minimal.push(path);
                }
            }
            return minimal
                .into_iter()
                .map(|dir| WalkTarget {
                    dir,
                    single_file: None,
                })
                .collect();
        }
    }

    vec![WalkTarget {
        dir: root.to_path_buf(),
        single_file: None,
    }]
}

fn normalize_scope(scope: &str) -> String {
    let trimmed = scope
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string();
    if trimmed == "." {
        String::new()
    } else {
        trimmed
    }
}

fn safe_join_subpath(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    for comp in rel_path.components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    let joined = root.join(rel_path);
    if !joined.exists() {
        return Some(joined);
    }
    let canonical_root = root.canonicalize().ok()?;
    let canonical_target = joined.canonicalize().ok()?;
    if canonical_target.starts_with(&canonical_root) {
        Some(joined)
    } else {
        None
    }
}

fn concrete_prefix_from_glob(pattern: &str) -> Option<String> {
    let trimmed = pattern
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string();
    if trimmed.is_empty() || trimmed.starts_with('*') {
        return None;
    }
    if let Some(star_pos) = trimmed.find('*') {
        let before = &trimmed[..star_pos];
        let dir = before.rsplit_once('/').map(|(head, _)| head).unwrap_or("");
        if dir.is_empty() {
            None
        } else {
            Some(dir.to_string())
        }
    } else {
        Some(trimmed.trim_end_matches('/').to_string())
    }
}

// ── .atlasignore ──────────────────────────────────────────────────────

fn load_atlasignore(root: &Path) -> Vec<String> {
    let path = root.join(".atlasignore");
    match std::fs::read_to_string(&path) {
        Ok(content) => content
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
        Err(_) => Vec::new(),
    }
}

// ── helpers ───────────────────────────────────────────────────────────

/// Simple glob matching (supports `*` wildcard and `**` for any depth).
fn matches_any_glob(path: &Path, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let path_str = path.to_string_lossy();
    #[cfg(windows)]
    let path_str = path_str.replace('\\', "/");
    patterns.iter().any(|pat| glob_match(&path_str, pat))
}

fn should_include(path: &Path, config: &DiscoveryConfig, atlasignore: &[String]) -> bool {
    (config.file_languages.contains_key(path) || is_supported_source_path(path))
        && !matches_any_glob(path, atlasignore)
        && !matches_any_glob(path, &config.exclude_patterns)
        && (config.include_patterns.is_empty() || matches_any_glob(path, &config.include_patterns))
}

fn glob_match(path: &str, pattern: &str) -> bool {
    // No wildcards: exact match or directory prefix
    if !pattern.contains('*') {
        return path == pattern || path.starts_with(&format!("{pattern}/"));
    }

    // "**.ext" — match any-depth file extension
    if pattern.starts_with("**.") {
        let ext = &pattern[2..];
        return path.ends_with(ext);
    }
    // "**" alone — match everything
    if pattern == "**" {
        return true;
    }

    // "**/" inside — match prefix then any filename segment that matches suffix
    if let Some(pos) = pattern.find("**/") {
        let prefix = &pattern[..pos];
        let suffix = &pattern[pos + 3..]; // skip "**/"
        if !prefix.is_empty() && !path.starts_with(prefix) {
            return false;
        }
        let rest = if prefix.is_empty() {
            path
        } else {
            &path[prefix.len()..]
        };
        return rest.split('/').any(|segment| glob_match(segment, suffix));
    }

    // "/**" at end — match a directory prefix
    if let Some(pos) = pattern.find("/**") {
        let dir = &pattern[..pos];
        return path.starts_with(dir);
    }

    // Simple * matching — * does NOT cross directory boundaries
    if let Some(pos) = pattern.find('*') {
        let prefix = &pattern[..pos];
        let suffix = &pattern[pos + 1..];

        if !path.starts_with(prefix) {
            return false;
        }
        let rest = &path[prefix.len()..];

        if suffix.is_empty() {
            return !rest.contains('/');
        }

        if !rest.ends_with(suffix) {
            return false;
        }
        let middle = &rest[..rest.len() - suffix.len()];

        return !middle.contains('/');
    }

    false
}

// ── tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_match_exact() {
        assert!(glob_match("foo.ts", "foo.ts"));
        assert!(!glob_match("foo.ts", "bar.ts"));
    }

    #[test]
    fn test_glob_match_wildcard() {
        assert!(glob_match("foo.ts", "*.ts"));
        assert!(!glob_match("foo.js", "*.ts"));
        assert!(glob_match("src/foo.ts", "src/*.ts"));
        assert!(!glob_match("src/bar/foo.ts", "src/*.ts"));
    }

    #[test]
    fn test_glob_match_double_star() {
        assert!(glob_match("foo.ts", "**.ts"));
        assert!(glob_match("a/b/c/foo.ts", "**.ts"));
        assert!(!glob_match("foo.js", "**.ts"));

        assert!(glob_match("src/foo.ts", "src/**/*.ts"));
        assert!(glob_match("src/a/b/foo.ts", "src/**/*.ts"));
        assert!(!glob_match("lib/foo.ts", "src/**/*.ts"));
        assert!(!glob_match("src/foo.js", "src/**/*.ts"));
    }

    #[test]
    fn test_glob_match_trailing_star() {
        assert!(glob_match("foobar", "foo*"));
        assert!(glob_match("foo", "foo*"));
        assert!(glob_match("foo.ts", "foo*"));
        assert!(!glob_match("bar", "foo*"));
    }

    #[test]
    fn bounded_discovery_reports_limit_as_partial() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/nested")).unwrap();
        for index in 0..4 {
            std::fs::write(
                root.path().join(format!("src/nested/file_{index}.ts")),
                "export const value = 1;\n",
            )
            .unwrap();
        }

        let (files, complete) = discover_files_bounded(
            root.path(),
            &DiscoveryConfig {
                include_patterns: vec!["src/nested/**".into()],
                exclude_patterns: Vec::new(),
                ..Default::default()
            },
            2,
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(files.len(), 2);
        assert!(!complete);
        assert!(files.iter().all(|path| path.starts_with("src/nested")));
    }

    #[test]
    fn scoped_metadata_discovery_respects_root_gitignore_and_atlasignore() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src/sub")).unwrap();
        std::fs::create_dir_all(root.path().join("other")).unwrap();
        std::fs::write(root.path().join(".gitignore"), "ignored_by_git.ts\n").unwrap();
        std::fs::write(root.path().join(".atlasignore"), "ignored_by_atlas.ts\n").unwrap();
        std::fs::write(
            root.path().join("src/sub/keep.ts"),
            "export function keep() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/sub/ignored_by_git.ts"),
            "export function skip1() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("src/sub/ignored_by_atlas.ts"),
            "export function skip2() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.path().join("other/outside.ts"),
            "export function out() {}\n",
        )
        .unwrap();

        let (entries, complete) = discover_files_with_metadata_bounded(
            root.path(),
            Some("src/sub"),
            &DiscoveryConfig::default(),
            100,
            Duration::from_secs(2),
        )
        .unwrap();

        assert!(complete);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("src/sub/keep.ts"));
        assert_eq!(entries[0].language, Language::TypeScript);
        assert!(entries[0].size > 0);
    }

    #[test]
    fn explicit_languages_share_bounded_and_unbounded_discovery_filters() {
        for with_gitignore in [false, true] {
            let root = tempfile::tempdir().unwrap();
            if with_gitignore {
                std::fs::write(root.path().join(".gitignore"), "git_ignored\n").unwrap();
                std::fs::write(root.path().join("git_ignored"), "int ignored();").unwrap();
            }
            for path in [
                "api",
                "api.custom",
                "unconfigured",
                "excluded",
                "ignored",
                "outside",
            ] {
                std::fs::write(root.path().join(path), "int answer();").unwrap();
            }
            std::fs::write(root.path().join(".atlasignore"), "ignored\n").unwrap();
            let config = DiscoveryConfig {
                file_languages: [
                    "api",
                    "api.custom",
                    "excluded",
                    "ignored",
                    "outside",
                    "git_ignored",
                ]
                .into_iter()
                .map(|path| (path.into(), Language::Cpp))
                .collect(),
                include_patterns: vec![
                    "api".into(),
                    "api.custom".into(),
                    "excluded".into(),
                    "ignored".into(),
                    "git_ignored".into(),
                ],
                exclude_patterns: vec!["excluded".into()],
            };
            let mut normal = discover_files(root.path(), &config).unwrap();
            let (mut bounded, complete) =
                discover_files_bounded(root.path(), &config, 10, Duration::from_secs(2)).unwrap();
            normal.sort();
            bounded.sort();
            assert_eq!(
                normal,
                vec![PathBuf::from("api"), PathBuf::from("api.custom")]
            );
            assert_eq!(normal, bounded);
            assert!(complete);
        }
    }

    #[test]
    fn linked_worktree_respects_common_git_info_exclude() {
        let base = tempfile::tempdir().unwrap();
        let main_root = base.path().join("main");
        let common_git = main_root.join(".git");
        std::fs::create_dir_all(common_git.join("info")).unwrap();
        std::fs::write(
            common_git.join("info/exclude"),
            "local_scratch.ts\n/root_only.ts\nsrc/nested_scratch.ts\n",
        )
        .unwrap();

        // Worktree 1: absolute gitdir + relative commondir (standard `git worktree add`).
        let wt_abs_gitdir = common_git.join("worktrees/wt-abs");
        std::fs::create_dir_all(&wt_abs_gitdir).unwrap();
        std::fs::write(wt_abs_gitdir.join("commondir"), "../..\n").unwrap();
        let wt_abs_root = base.path().join("wt-abs");
        std::fs::create_dir_all(&wt_abs_root).unwrap();
        std::fs::write(
            wt_abs_root.join(".git"),
            format!("gitdir: {}\n", wt_abs_gitdir.display()),
        )
        .unwrap();

        // Worktree 2: relative gitdir + absolute commondir (`--relative-paths`).
        let wt_rel_gitdir = common_git.join("worktrees/wt-rel");
        std::fs::create_dir_all(&wt_rel_gitdir).unwrap();
        std::fs::write(
            wt_rel_gitdir.join("commondir"),
            format!("{}\n", common_git.display()),
        )
        .unwrap();
        let wt_rel_root = base.path().join("wt-rel");
        std::fs::create_dir_all(&wt_rel_root).unwrap();
        std::fs::write(
            wt_rel_root.join(".git"),
            "gitdir: ../main/.git/worktrees/wt-rel\n",
        )
        .unwrap();

        let expected_all = vec![
            PathBuf::from("keep.ts"),
            PathBuf::from("src/keep_sub.ts"),
            PathBuf::from("src/root_only.ts"),
        ];
        let expected_src = vec![
            PathBuf::from("src/keep_sub.ts"),
            PathBuf::from("src/root_only.ts"),
        ];

        for (label, checkout) in [
            ("main", &main_root),
            ("wt-abs", &wt_abs_root),
            ("wt-rel", &wt_rel_root),
        ] {
            std::fs::create_dir_all(checkout.join("src")).unwrap();
            for rel in [
                "keep.ts",
                "local_scratch.ts",
                "root_only.ts",
                "src/keep_sub.ts",
                "src/root_only.ts",
                "src/nested_scratch.ts",
            ] {
                std::fs::write(checkout.join(rel), "export function item() {}\n").unwrap();
            }

            let mut discovered = discover_files(checkout, &DiscoveryConfig::default()).unwrap();
            discovered.sort();
            assert_eq!(discovered, expected_all, "{label}: discover_files mismatch");

            let (mut bounded, complete) = discover_files_bounded(
                checkout,
                &DiscoveryConfig::default(),
                100,
                Duration::from_secs(2),
            )
            .unwrap();
            bounded.sort();
            assert!(complete, "{label}: bounded discovery should complete");
            assert_eq!(
                bounded, expected_all,
                "{label}: discover_files_bounded mismatch"
            );

            let (scoped_entries, scoped_complete) = discover_files_with_metadata_bounded(
                checkout,
                Some("src"),
                &DiscoveryConfig::default(),
                100,
                Duration::from_secs(2),
            )
            .unwrap();
            let mut scoped: Vec<PathBuf> = scoped_entries.into_iter().map(|e| e.path).collect();
            scoped.sort();
            assert!(scoped_complete, "{label}: scoped discovery should complete");
            assert_eq!(
                scoped, expected_src,
                "{label}: scoped discovery should respect anchored info/exclude"
            );
        }
    }

    #[test]
    fn separate_git_dir_and_malformed_git_file_handle_info_exclude() {
        let base = tempfile::tempdir().unwrap();

        // Submodule / --separate-git-dir: `.git` file without `commondir`.
        let sep_git = base.path().join("external.git");
        std::fs::create_dir_all(sep_git.join("info")).unwrap();
        std::fs::write(sep_git.join("info/exclude"), "local_scratch.ts\n").unwrap();

        let sub_root = base.path().join("submodule");
        std::fs::create_dir_all(&sub_root).unwrap();
        std::fs::write(sub_root.join(".git"), "gitdir: ../external.git\n").unwrap();
        std::fs::write(sub_root.join("keep.ts"), "export function keep() {}\n").unwrap();
        std::fs::write(
            sub_root.join("local_scratch.ts"),
            "export function skip() {}\n",
        )
        .unwrap();

        let discovered = discover_files(&sub_root, &DiscoveryConfig::default()).unwrap();
        assert_eq!(discovered, vec![PathBuf::from("keep.ts")]);

        // Malformed `.git` pointer file must be ignored gracefully without failing discovery.
        for bad_contents in ["garbage", "gitdir: ", "gitdir: /nonexistent/atlas/gitdir"] {
            let bad_root = tempfile::tempdir().unwrap();
            std::fs::write(bad_root.path().join(".git"), bad_contents).unwrap();
            std::fs::write(
                bad_root.path().join("keep.ts"),
                "export function keep() {}\n",
            )
            .unwrap();
            let files = discover_files(bad_root.path(), &DiscoveryConfig::default()).unwrap();
            assert_eq!(files, vec![PathBuf::from("keep.ts")]);
        }
    }

    #[test]
    fn native_git_worktree_excludes_info_exclude_files() {
        use std::process::Command;

        let base = tempfile::tempdir().unwrap();
        let main_root = base.path().join("main");
        let wt_root = base.path().join("linked-wt");
        std::fs::create_dir_all(&main_root).unwrap();

        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&main_root)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(main_root.join("keep.ts"), "export function keep() {}\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", "keep.ts"])
                .current_dir(&main_root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-c",
                    "user.name=Atlas Test",
                    "-c",
                    "user.email=atlas@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "init",
                ])
                .current_dir(&main_root)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    "wt-branch",
                    wt_root.to_str().unwrap(),
                ])
                .current_dir(&main_root)
                .status()
                .unwrap()
                .success()
        );

        std::fs::write(
            main_root.join(".git/info/exclude"),
            "local_scratch.ts\n/root_only.ts\n",
        )
        .unwrap();

        for checkout in [&main_root, &wt_root] {
            std::fs::write(
                checkout.join("local_scratch.ts"),
                "export function scratch() {}\n",
            )
            .unwrap();
            std::fs::write(
                checkout.join("root_only.ts"),
                "export function root_only() {}\n",
            )
            .unwrap();
            let discovered = discover_files(checkout, &DiscoveryConfig::default()).unwrap();
            assert_eq!(discovered, vec![PathBuf::from("keep.ts")]);
        }
    }
}
