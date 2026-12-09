//! Content-addressed sharded file cache (CAS) for cross-worktree sharing of
//! single-file `FileFacts`.
//!
//! # Scope & Safety Contract
//!
//! - Caches **only** default, unannotated single-file `FileFacts` produced by
//!   `extraction::create_frontend(language)` (`Structural`, `ResolutionSymbols`,
//!   `Full`). Callers MUST NOT read or write CAS entries for
//!   `cpp_annotations::frontend(...)` (whose output depends on cross-file macro
//!   state) or `ExtractionMode::LazyDataflow`.
//! - `TokenBloom` bitmaps are intentionally **not** stored in disk CAS:
//!   in-memory byte scanning runs at GB/s, whereas per-file 256-byte CAS files
//!   waste syscalls and 4 KiB filesystem blocks.
//! - Storage is sharded immutable files under `<dir>/facts/<hh>/` — zero SQLite
//!   lock contention across linked worktrees or processes.
//! - Writes go to a unique sibling temp file and atomically replace via
//!   `std::fs::rename`, preventing torn/partial reads.
//! - Entries exceeding `max_entry_bytes` (default 8 MiB) are skipped to protect
//!   memory and disk budgets against giant generated files.
//! - All reads are **fail-open**: missing, truncated, corrupted, path-mismatched,
//!   or version-mismatched entries return `None` (and are best-effort unlinked),
//!   falling back transparently to normal tree-sitter extraction.
//! - Capacity cap (`max_bytes > 0`) enforces a 60-second cooldown and
//!   1.1x -> 0.8x high/low watermark mtime eviction tolerating cross-process
//!   `ENOENT`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use db::CURRENT_SCHEMA_VERSION;
use extraction::PostExtractPolicy;
use serde::{Deserialize, Serialize};
use types::lazy::DATAFLOW_ANALYZER_VERSION;
use types::{FileFacts, FileId, Language};

/// Default CAS disk cap (1 GiB).
pub const DEFAULT_CAS_MAX_MB: u64 = 1024;
/// Default single-entry serialized size cap (8 MiB).
pub const DEFAULT_CAS_MAX_ENTRY_BYTES: u64 = 8 * 1024 * 1024;
/// Bump when CAS envelope semantics or extraction normalization changes without
/// a crate version, schema version, or dataflow analyzer version bump.
const CAS_FORMAT_VERSION: u32 = 1;
const CAS_SWEEP_COOLDOWN_SECS: u64 = 60;
const CAS_SWEEP_WRITE_THRESHOLD: u64 = 64;
const TMP_PREFIX: &str = ".tmp-atlas-cas-";

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for [`CasCache`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasCacheConfig {
    /// Root directory for sharded cache files (auto-created if missing).
    pub dir: PathBuf,
    /// Maximum total cache size in bytes (`0` = unlimited).
    pub max_bytes: u64,
    /// Maximum serialized size of a single entry in bytes (`0` = unlimited).
    pub max_entry_bytes: u64,
}

impl CasCacheConfig {
    /// Construct a config from directory path and MiB cap (`0` = unlimited),
    /// using [`DEFAULT_CAS_MAX_ENTRY_BYTES`] as the per-entry cap.
    pub fn from_mb(dir: PathBuf, max_mb: u64) -> Self {
        Self {
            dir,
            max_bytes: max_mb.saturating_mul(1024 * 1024),
            max_entry_bytes: DEFAULT_CAS_MAX_ENTRY_BYTES,
        }
    }
}

/// Composite lookup key for cached single-file [`FileFacts`].
///
/// Keying on `(file_id, rel_path, content_hash, language, mode_tag, policy)`
/// avoids rewriting 12+ cross-referencing BLAKE3 ID types while hitting 80-95%
/// of unchanged files that keep the same relative path across linked worktrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasFactsKey<'a> {
    pub file_id: FileId,
    pub rel_path: &'a str,
    pub content_hash: &'a str,
    pub language: Language,
    pub mode_tag: &'a str,
    pub policy: PostExtractPolicy,
}

#[derive(Debug, Serialize, Deserialize)]
struct CasFactsEnvelope {
    format_version: u32,
    extractor_version: String,
    key_hex: String,
    file_id_hex: String,
    content_hash: String,
    language: String,
    mode_tag: String,
    policy_tag: String,
    facts: FileFacts,
}

/// Shared content-addressed disk cache for single-file [`FileFacts`].
#[derive(Debug)]
pub struct CasCache {
    dir: PathBuf,
    facts_dir: PathBuf,
    max_bytes: u64,
    max_entry_bytes: u64,
    extractor_version: String,
    approx_bytes_since_sweep: AtomicU64,
    writes_since_sweep: AtomicU64,
    last_sweep_epoch_secs: AtomicU64,
    sweep_in_progress: AtomicBool,
}

impl CasCache {
    /// Open or create a sharded CAS cache directory.
    pub fn open(config: CasCacheConfig) -> anyhow::Result<Self> {
        let facts_dir = config.dir.join("facts");
        fs::create_dir_all(&facts_dir)
            .with_context(|| format!("failed to create CAS facts dir {}", facts_dir.display()))?;
        crate::StoreRegistry::record_cas_dir_best_effort(&config.dir);
        let extractor_version = compute_extractor_version();
        Ok(Self {
            dir: config.dir,
            facts_dir,
            max_bytes: config.max_bytes,
            max_entry_bytes: config.max_entry_bytes,
            extractor_version,
            approx_bytes_since_sweep: AtomicU64::new(0),
            writes_since_sweep: AtomicU64::new(0),
            last_sweep_epoch_secs: AtomicU64::new(0),
            sweep_in_progress: AtomicBool::new(false),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn max_entry_bytes(&self) -> u64 {
        self.max_entry_bytes
    }

    pub fn extractor_version(&self) -> &str {
        &self.extractor_version
    }

    /// Look up cached single-file [`FileFacts`].
    ///
    /// Fail-open: returns `None` on miss, corrupt JSON, version mismatch,
    /// `facts.file.path` mismatch, or envelope metadata mismatch.
    pub fn get_facts(&self, key: &CasFactsKey<'_>) -> Option<FileFacts> {
        let key_hex = self.compute_facts_key_hex(key);
        let path = self.facts_path(&key_hex);
        let raw = fs::read(&path).ok()?;
        let envelope: CasFactsEnvelope = match serde_json::from_slice(&raw) {
            Ok(env) => env,
            Err(_) => {
                let _ = fs::remove_file(&path);
                return None;
            }
        };
        if envelope.format_version != CAS_FORMAT_VERSION
            || envelope.extractor_version != self.extractor_version
            || envelope.key_hex != key_hex
            || envelope.file_id_hex != key.file_id.to_hex()
            || envelope.content_hash != key.content_hash
            || envelope.language != key.language.as_str()
            || envelope.mode_tag != key.mode_tag
            || envelope.policy_tag != key.policy.tag()
            || envelope.facts.file.file_id != key.file_id
            || envelope.facts.file.path != key.rel_path
            || envelope.facts.file.content_hash != key.content_hash
            || envelope.facts.file.language != key.language
        {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(envelope.facts)
    }

    /// Atomically persist single-file [`FileFacts`] under its composite key.
    ///
    /// Skips entries exceeding `max_entry_bytes` to prevent giant generated
    /// files from evicting useful cache entries or spiking RSS.
    pub fn put_facts(&self, key: &CasFactsKey<'_>, facts: &FileFacts) {
        if facts.file.file_id != key.file_id
            || facts.file.path != key.rel_path
            || facts.file.content_hash != key.content_hash
            || facts.file.language != key.language
        {
            return;
        }
        let key_hex = self.compute_facts_key_hex(key);
        let path = self.facts_path(&key_hex);
        if path.exists() {
            return;
        }
        let envelope = CasFactsEnvelope {
            format_version: CAS_FORMAT_VERSION,
            extractor_version: self.extractor_version.clone(),
            key_hex,
            file_id_hex: key.file_id.to_hex(),
            content_hash: key.content_hash.to_string(),
            language: key.language.as_str().to_string(),
            mode_tag: key.mode_tag.to_string(),
            policy_tag: key.policy.tag().to_string(),
            facts: facts.clone(),
        };
        let Ok(bytes) = serde_json::to_vec(&envelope) else {
            return;
        };
        if self.max_entry_bytes > 0 && bytes.len() as u64 > self.max_entry_bytes {
            return;
        }
        if atomic_write_bytes(&path, &bytes).is_ok() {
            self.maybe_sweep_capacity(bytes.len() as u64);
        }
    }

    /// Force an immediate capacity sweep (used periodically on writes and by tests).
    ///
    /// Evicts oldest entries by mtime down to an 80% low watermark when total
    /// size exceeds `max_bytes`. Tolerates concurrent cross-process `ENOENT`.
    pub fn sweep_if_over_capacity(&self) -> usize {
        if self.max_bytes == 0 {
            return 0;
        }
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut total_bytes = 0u64;
        collect_cache_entries(&self.facts_dir, &mut entries, &mut total_bytes);
        if total_bytes <= self.max_bytes {
            self.approx_bytes_since_sweep.store(0, Ordering::Relaxed);
            return 0;
        }

        // Evict oldest files by mtime down to 80% low watermark.
        let target_bytes = (self.max_bytes.saturating_mul(80)) / 100;
        entries.sort_by_key(|(_, _, mtime)| *mtime);
        let mut removed = 0usize;
        for (path, size, _) in entries {
            if total_bytes <= target_bytes {
                break;
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    total_bytes = total_bytes.saturating_sub(size);
                    removed += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    total_bytes = total_bytes.saturating_sub(size);
                }
                Err(_) => {}
            }
        }
        self.approx_bytes_since_sweep.store(0, Ordering::Relaxed);
        removed
    }

    fn maybe_sweep_capacity(&self, written_bytes: u64) {
        if self.max_bytes == 0 {
            return;
        }
        let approx = self
            .approx_bytes_since_sweep
            .fetch_add(written_bytes, Ordering::Relaxed)
            .saturating_add(written_bytes);
        let writes = self.writes_since_sweep.fetch_add(1, Ordering::Relaxed) + 1;
        let high_watermark = self.max_bytes.saturating_add(self.max_bytes / 10);

        let should_check = approx >= high_watermark || writes >= CAS_SWEEP_WRITE_THRESHOLD;
        if !should_check {
            return;
        }

        let now_secs = now_epoch_secs();
        let last_secs = self.last_sweep_epoch_secs.load(Ordering::Relaxed);
        if last_secs != 0 && now_secs.saturating_sub(last_secs) < CAS_SWEEP_COOLDOWN_SECS {
            return;
        }

        if self
            .sweep_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        struct SweepFlagGuard<'a>(&'a AtomicBool);
        impl Drop for SweepFlagGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _sweep_guard = SweepFlagGuard(&self.sweep_in_progress);

        self.writes_since_sweep.store(0, Ordering::Relaxed);
        let _ = self.sweep_if_over_capacity();
        self.last_sweep_epoch_secs
            .store(now_epoch_secs(), Ordering::Release);
    }

    fn compute_facts_key_hex(&self, key: &CasFactsKey<'_>) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"atlas-cas-facts-v1\0");
        hasher.update(key.file_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(key.rel_path.as_bytes());
        hasher.update(b"\0");
        hasher.update(key.content_hash.as_bytes());
        hasher.update(b"\0");
        hasher.update(key.language.as_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(key.mode_tag.as_bytes());
        hasher.update(b"\0");
        hasher.update(key.policy.tag().as_bytes());
        hasher.update(b"\0");
        hasher.update(self.extractor_version.as_bytes());
        hasher.finalize().to_hex().to_string()
    }

    fn facts_path(&self, key_hex: &str) -> PathBuf {
        let shard = &key_hex[..2];
        self.facts_dir
            .join(shard)
            .join(format!("{key_hex}.v{CAS_FORMAT_VERSION}.json"))
    }
}

fn compute_extractor_version() -> String {
    format!(
        "{}:schema{}:df{}:langs[{}]:cas{}",
        env!("CARGO_PKG_VERSION"),
        CURRENT_SCHEMA_VERSION,
        DATAFLOW_ANALYZER_VERSION,
        compiled_language_features_fingerprint(),
        CAS_FORMAT_VERSION,
    )
}

fn compiled_language_features_fingerprint() -> String {
    let mut langs = Vec::with_capacity(14);
    if cfg!(feature = "arkts") {
        langs.push("arkts");
    }
    if cfg!(feature = "c") {
        langs.push("c");
    }
    if cfg!(feature = "cangjie") {
        langs.push("cangjie");
    }
    if cfg!(feature = "cpp") {
        langs.push("cpp");
    }
    if cfg!(feature = "csharp") {
        langs.push("csharp");
    }
    if cfg!(feature = "go") {
        langs.push("go");
    }
    if cfg!(feature = "java") {
        langs.push("java");
    }
    if cfg!(feature = "javascript") {
        langs.push("js");
    }
    if cfg!(feature = "kotlin") {
        langs.push("kotlin");
    }
    if cfg!(feature = "php") {
        langs.push("php");
    }
    if cfg!(feature = "python") {
        langs.push("py");
    }
    if cfg!(feature = "ruby") {
        langs.push("ruby");
    }
    if cfg!(feature = "rust") {
        langs.push("rust");
    }
    if cfg!(feature = "typescript") {
        langs.push("ts");
    }
    langs.join(",")
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn atomic_write_bytes(target: &Path, data: &[u8]) -> std::io::Result<()> {
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{TMP_PREFIX}{}-{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);
    fs::write(&tmp_path, data)?;
    match fs::rename(&tmp_path, target) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            // Concurrent writer created the same content-addressed file first.
            if target.exists() { Ok(()) } else { Err(err) }
        }
    }
}

fn collect_cache_entries(
    root: &Path,
    out: &mut Vec<(PathBuf, u64, SystemTime)>,
    total_bytes: &mut u64,
) {
    let Ok(shards) = fs::read_dir(root) else {
        return;
    };
    for shard in shards.flatten() {
        let shard_path = shard.path();
        if !shard_path.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&shard_path) else {
            continue;
        };
        for entry in files.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with(TMP_PREFIX) {
                // Reap orphaned temp files older than 60s.
                if meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|age| age.as_secs() > 60)
                {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            let len = meta.len();
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            *total_bytes = total_bytes.saturating_add(len);
            out.push((path, len, mtime));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use types::{FileInfo, ParseStatus};

    fn dummy_facts(file_id: FileId, path: &str, hash: &str) -> FileFacts {
        FileFacts {
            file: FileInfo {
                file_id,
                path: path.to_string(),
                language: Language::Rust,
                content_hash: hash.to_string(),
                status: ParseStatus::Success,
            },
            layer: "structural".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn facts_round_trip_policy_isolation_and_fail_open_on_corruption_or_path_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = CasCache::open(CasCacheConfig::from_mb(tmp.path().join("cas"), 64)).unwrap();

        assert!(
            !cas.dir().join("bloom").exists(),
            "TokenBloom disk CAS must not be created"
        );
        assert!(cas.extractor_version().contains(":df"));
        assert!(cas.extractor_version().contains(":langs["));

        let hash = workspace::file_content_hash(b"fn hello() {}");
        let fid = FileId::generate("src/lib.rs");
        let facts = dummy_facts(fid, "src/lib.rs", &hash);
        let key_linux = CasFactsKey {
            file_id: fid,
            rel_path: "src/lib.rs",
            content_hash: &hash,
            language: Language::Rust,
            mode_tag: "structural",
            policy: PostExtractPolicy::LinuxKernel,
        };
        let key_none = CasFactsKey {
            policy: PostExtractPolicy::None,
            ..key_linux.clone()
        };
        let key_other_path = CasFactsKey {
            rel_path: "src/other.rs",
            ..key_linux.clone()
        };

        cas.put_facts(&key_linux, &facts);
        let loaded = cas.get_facts(&key_linux).expect("should hit CAS");
        assert_eq!(loaded.file.file_id, fid);
        assert_eq!(loaded.file.path, "src/lib.rs");
        assert_eq!(loaded.file.content_hash, hash);
        assert!(
            cas.get_facts(&key_none).is_none(),
            "different PostExtractPolicy must not share CAS entry"
        );
        assert!(
            cas.get_facts(&key_other_path).is_none(),
            "different rel_path must not share CAS entry"
        );

        // Tamper facts.file.path inside cached envelope -> fail-open & unlink.
        let facts_file = cas.facts_path(&cas.compute_facts_key_hex(&key_linux));
        let raw = fs::read_to_string(&facts_file).unwrap();
        let tampered = raw.replace("src/lib.rs", "src/tampered.rs");
        fs::write(&facts_file, tampered).unwrap();
        assert!(cas.get_facts(&key_linux).is_none());
        assert!(!facts_file.exists());

        // Re-populate and corrupt JSON -> fail-open & unlink.
        cas.put_facts(&key_linux, &facts);
        assert!(facts_file.exists());
        fs::write(&facts_file, b"{corrupt").unwrap();
        assert!(cas.get_facts(&key_linux).is_none());
        assert!(!facts_file.exists());
    }

    #[test]
    fn oversized_entry_is_skipped_by_max_entry_bytes_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = CasCache::open(CasCacheConfig {
            dir: tmp.path().join("cas"),
            max_bytes: 64 * 1024 * 1024,
            max_entry_bytes: 64, // tiny cap smaller than any FileFacts JSON envelope
        })
        .unwrap();

        let hash = workspace::file_content_hash(b"fn big() {}");
        let fid = FileId::generate("src/big.rs");
        let facts = dummy_facts(fid, "src/big.rs", &hash);
        let key = CasFactsKey {
            file_id: fid,
            rel_path: "src/big.rs",
            content_hash: &hash,
            language: Language::Rust,
            mode_tag: "structural",
            policy: PostExtractPolicy::LinuxKernel,
        };
        cas.put_facts(&key, &facts);
        assert!(
            cas.get_facts(&key).is_none(),
            "entry exceeding max_entry_bytes must not be cached"
        );
    }

    #[test]
    fn concurrent_writers_produce_valid_atomic_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let cas =
            Arc::new(CasCache::open(CasCacheConfig::from_mb(tmp.path().join("cas"), 64)).unwrap());
        let hash = workspace::file_content_hash(b"pub fn concurrent_fn() {}");
        let fid = FileId::generate("src/c.rs");

        let mut handles = Vec::new();
        for _ in 0..8 {
            let cas = Arc::clone(&cas);
            let h = hash.clone();
            handles.push(std::thread::spawn(move || {
                let key = CasFactsKey {
                    file_id: fid,
                    rel_path: "src/c.rs",
                    content_hash: &h,
                    language: Language::Rust,
                    mode_tag: "structural",
                    policy: PostExtractPolicy::LinuxKernel,
                };
                let facts = dummy_facts(fid, "src/c.rs", &h);
                cas.put_facts(&key, &facts);
                let got = cas.get_facts(&key).expect("entry must remain readable");
                assert_eq!(got.file.file_id, fid);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn capacity_sweep_evicts_oldest_facts_entries_down_to_low_watermark() {
        let tmp = tempfile::tempdir().unwrap();
        let cas = CasCache::open(CasCacheConfig {
            dir: tmp.path().join("cas"),
            max_bytes: 1_500, // fits ~2-3 small envelopes, forces eviction on 5th
            max_entry_bytes: DEFAULT_CAS_MAX_ENTRY_BYTES,
        })
        .unwrap();

        let mut keys_owned = Vec::new();
        for i in 0..5u8 {
            let rel = format!("src/f{i}.rs");
            let hash = workspace::file_content_hash(&[i; 16]);
            let fid = FileId::generate(&rel);
            let facts = dummy_facts(fid, &rel, &hash);
            let key = CasFactsKey {
                file_id: fid,
                rel_path: &rel,
                content_hash: &hash,
                language: Language::Rust,
                mode_tag: "structural",
                policy: PostExtractPolicy::LinuxKernel,
            };
            cas.put_facts(&key, &facts);
            std::thread::sleep(std::time::Duration::from_millis(20));
            keys_owned.push((fid, rel, hash));
        }

        let evicted = cas.sweep_if_over_capacity();
        assert!(
            evicted >= 2,
            "expected oldest facts entries to be evicted, got {evicted}"
        );
        // Most recent entry must survive.
        let (fid, rel, hash) = &keys_owned[4];
        let latest_key = CasFactsKey {
            file_id: *fid,
            rel_path: rel,
            content_hash: hash,
            language: Language::Rust,
            mode_tag: "structural",
            policy: PostExtractPolicy::LinuxKernel,
        };
        assert!(cas.get_facts(&latest_key).is_some());
    }
}
